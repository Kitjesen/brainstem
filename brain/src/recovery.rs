use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use doso_core::{JointVec16, MitCmd16, ProprioFrame, WalkCommand};
use doso_policy::{LoadedPolicyPackage, PolicyEvalContext};
use serde::{Deserialize, Serialize};

use crate::stance_transition::{is_all_elbow_pose, leg12_to_joint16, E_POSE};

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Generates an opaque 128-bit hex session token (from OS entropy on Unix, mixed fallback elsewhere).
pub(crate) fn generate_session_token(prefix: &str, now_us: u64) -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut bytes).is_ok() {
                return format!(
                    "{prefix}-{:016x}{:016x}",
                    u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                    u64::from_le_bytes(bytes[8..].try_into().unwrap())
                );
            }
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let a = splitmix64(now_us ^ nanos ^ seq);
    let b = splitmix64(a ^ (seq.wrapping_mul(0xD6E8_FEB8_6659_FD93)));
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    format!("{prefix}-{a:016x}{b:016x}")
}

/// 1-to-1 discriminant match with `brainstem.api.v1.RecoveryPhase` in `recovery.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum RecoveryPhase {
    Unknown = 0,
    Disabled = 1,
    Preparing = 2,
    Waiting = 3,
    Recovering = 4,
    Balanced = 5,
    Lowering = 6,
    ProneHold = 7,
    StandUp = 8,
    Standing = 9,
    SitDown = 10,
    Grounded = 11,
    Failed = 12,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverySnapshot {
    pub availability: i32,
    pub phase: i32,
    pub operation_id: String,
    pub unavailable_reason: String,
    pub selected: bool,
    pub session_token: String,
    pub motor_disable_confirmed: bool,
}

/// Decoupled 11-phase RobotRecovery state machine backed by the declarative `doso-policy` engine.
pub struct RecoveryRuntime {
    policy_name: Option<String>,
    verified: bool,
    selected: bool,
    phase: RecoveryPhase,
    session_token: String,
    operation_id: String,
    expires_us: u64,
    hold_pose: JointVec16,
    lerp_start_pose: JointVec16,
    upright_ticks: usize,
    recovering_ticks: usize,
    phase_ticks: usize,
    motor_disable_confirmed: bool,
    failed_since_us: Option<u64>,
    allpose_target_elbow: bool,
    allpose_prev_leg_target: [f64; 12],
}

impl Default for RecoveryRuntime {
    fn default() -> Self {
        Self::new(None, false)
    }
}

impl RecoveryRuntime {
    pub const LEASE_TIMEOUT_US: u64 = 1_500_000;
    pub const UPRIGHT_REQUIRED_TICKS: usize = 15;
    /// Maximum per-leg-joint deviation from `standing_pose` allowed before declaring upright convergence.
    /// Prevents false-positive upright handover when starting flat prone (`-g_z ≈ 1.0`, `q ≈ 0`).
    pub const UPRIGHT_MAX_LEG_ERR_RAD: f64 = 0.65;
    pub const UPRIGHT_MAX_WHEEL_DQ_RAD_S: f64 = 1.5;
    pub const HANDOVER_MIN_UPRIGHT_COS: f64 = 0.70;
    pub const RECOVERING_TIMEOUT_TICKS: usize = 500;
    pub const BALANCED_HOLD_TICKS: usize = 15;
    /// Smooth direct handover from recovered standing pose/gains to canonical `standing_pose` + `stand_kp/kd` (0.8s @ 50Hz).
    pub const STAND_UP_TICKS: usize = 40;
    pub const SIT_DOWN_TICKS: usize = 50;

    pub fn new(policy_name: Option<String>, verified: bool) -> Self {
        Self {
            policy_name,
            verified,
            selected: false,
            phase: RecoveryPhase::Disabled,
            session_token: String::new(),
            operation_id: String::new(),
            expires_us: 0,
            hold_pose: JointVec16::zero(),
            lerp_start_pose: JointVec16::zero(),
            upright_ticks: 0,
            recovering_ticks: 0,
            phase_ticks: 0,
            motor_disable_confirmed: true,
            failed_since_us: None,
            allpose_target_elbow: false,
            allpose_prev_leg_target: [0.0; 12],
        }
    }

    pub fn set_target_elbow(&mut self, target_elbow: bool) {
        self.allpose_target_elbow = target_elbow;
    }

    pub fn target_elbow(&self) -> bool {
        self.allpose_target_elbow
    }

    pub fn set_policy(&mut self, policy_name: String, verified: bool) {
        self.policy_name = Some(policy_name);
        self.verified = verified;
    }

    pub fn clear_policy(&mut self) {
        self.policy_name = None;
        self.verified = false;
    }

    pub fn policy_name(&self) -> Option<&str> {
        self.policy_name.as_deref()
    }

    pub fn selected(&self) -> bool {
        self.selected
    }

    pub fn phase(&self) -> RecoveryPhase {
        self.phase
    }

    pub fn validate_op_id(op_id: &str) -> Result<()> {
        if op_id.is_empty()
            || op_id.len() > 80
            || !op_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            bail!("Invalid recovery operation_id '{op_id}' (expected 1..=80 ASCII [A-Za-z0-9_-])");
        }
        Ok(())
    }

    pub fn snapshot(&self, grounded_and_free: bool) -> RecoverySnapshot {
        let (availability, reason) = if self.policy_name.is_none() || !self.verified {
            (1, "recovery_not_configured".to_string())
        } else if self.selected {
            (2, String::new())
        } else if !grounded_and_free {
            (1, "requires_grounded_and_idle".to_string())
        } else {
            (2, String::new())
        };
        RecoverySnapshot {
            availability,
            phase: self.phase as i32,
            operation_id: self.operation_id.clone(),
            unavailable_reason: reason,
            selected: self.selected,
            session_token: self.session_token.clone(),
            motor_disable_confirmed: self.motor_disable_confirmed,
        }
    }

    pub fn enter(&mut self, op_id: &str, grounded_and_free: bool, now_us: u64) -> Result<String> {
        Self::validate_op_id(op_id)?;
        if self.policy_name.is_none() || !self.verified {
            bail!("Recovery model is not configured or verified");
        }
        if self.selected
            && self.operation_id == op_id
            && now_us < self.expires_us
            && self.phase != RecoveryPhase::Failed
        {
            return Ok(self.session_token.clone());
        }
        if self.selected && self.phase == RecoveryPhase::Failed && self.motor_disable_confirmed {
            self.force_abort();
        }
        if self.selected {
            bail!("Recovery session already selected");
        }
        if !grounded_and_free {
            bail!("Recovery requires Grounded state with motors disabled and no active owner");
        }
        self.selected = true;
        self.phase = RecoveryPhase::Preparing;
        self.operation_id = op_id.to_string();
        self.session_token = generate_session_token("rec", now_us);
        self.expires_us = now_us + Self::LEASE_TIMEOUT_US;
        self.hold_pose = JointVec16::zero();
        self.lerp_start_pose = JointVec16::zero();
        self.upright_ticks = 0;
        self.recovering_ticks = 0;
        self.phase_ticks = 0;
        self.motor_disable_confirmed = false;
        self.failed_since_us = None;
        Ok(self.session_token.clone())
    }

    pub fn heartbeat(&mut self, token: &str, now_us: u64) -> Result<()> {
        self.authorize(token, now_us)?;
        self.expires_us = now_us + Self::LEASE_TIMEOUT_US;
        Ok(())
    }

    pub fn authorize_for_enable(&self, token: &str, now_us: u64) -> Result<()> {
        self.authorize(token, now_us)?;
        if self.phase != RecoveryPhase::Preparing {
            bail!(
                "Recovery enable requires Preparing phase (current={:?})",
                self.phase
            );
        }
        Ok(())
    }

    pub fn enable(&mut self, token: &str, current_pos: JointVec16, now_us: u64) -> Result<()> {
        self.authorize_for_enable(token, now_us)?;
        self.hold_pose = current_pos.discard_wheels();
        self.phase = RecoveryPhase::Waiting;
        self.phase_ticks = 0;
        self.expires_us = now_us + Self::LEASE_TIMEOUT_US;
        Ok(())
    }

    pub fn start(
        &mut self,
        token: &str,
        op_id: &str,
        pkg: &mut LoadedPolicyPackage,
        now_us: u64,
    ) -> Result<()> {
        self.authorize(token, now_us)?;
        Self::validate_op_id(op_id)?;
        if self.phase != RecoveryPhase::Waiting {
            bail!("Recovery must be in Waiting phase before Start");
        }
        self.operation_id = op_id.to_string();
        pkg.reset();
        pkg.seed_previous_target(self.hold_pose);
        for k in 0..12 {
            self.allpose_prev_leg_target[k] = self.hold_pose.0[k];
        }
        if pkg.graph.manifest().capabilities.all_pose.is_some()
            && is_all_elbow_pose(&self.hold_pose.0)
        {
            self.allpose_target_elbow = true;
        }
        self.phase = RecoveryPhase::Recovering;
        self.upright_ticks = 0;
        self.recovering_ticks = 0;
        self.phase_ticks = 0;
        self.expires_us = now_us + Self::LEASE_TIMEOUT_US;
        Ok(())
    }

    pub fn sit_down(&mut self, token: &str, now_us: u64) -> Result<()> {
        self.authorize(token, now_us)?;
        if self.phase != RecoveryPhase::Standing {
            bail!("Recovery sit_down requires Standing phase");
        }
        self.lerp_start_pose = self.hold_pose.discard_wheels();
        self.phase = RecoveryPhase::SitDown;
        self.phase_ticks = 0;
        self.expires_us = now_us + Self::LEASE_TIMEOUT_US;
        Ok(())
    }

    pub fn verify_token(&self, token: &str) -> Result<()> {
        if !self.selected || token.is_empty() || token != self.session_token {
            bail!("Recovery session mismatch");
        }
        Ok(())
    }

    pub fn abort_to_failed(&mut self, motor_disable_confirmed: bool) {
        if self.selected {
            self.phase = RecoveryPhase::Failed;
            self.motor_disable_confirmed = motor_disable_confirmed;
        }
    }

    pub fn set_motor_disable_confirmed(&mut self, confirmed: bool) {
        self.motor_disable_confirmed = confirmed;
    }

    pub fn note_failed_at(&mut self, now_us: u64) {
        if self.phase == RecoveryPhase::Failed && self.failed_since_us.is_none() {
            self.failed_since_us = Some(now_us);
        }
    }

    pub fn can_auto_clear_failed(&self, now_us: u64) -> bool {
        self.selected
            && self.phase == RecoveryPhase::Failed
            && self.motor_disable_confirmed
            && (now_us >= self.expires_us
                || self
                    .failed_since_us
                    .is_some_and(|t| now_us.saturating_sub(t) >= Self::LEASE_TIMEOUT_US))
    }

    pub fn hold_pose(&self) -> JointVec16 {
        self.hold_pose
    }

    pub fn cancel(&mut self, token: &str) -> Result<()> {
        self.verify_token(token)?;
        self.phase = RecoveryPhase::Failed;
        Ok(())
    }

    pub fn exit(&mut self, token: &str) -> Result<()> {
        self.verify_token(token)?;
        self.force_abort();
        Ok(())
    }

    /// Unconditionally aborts any active Recovery session (used by hardware Red E-stop,
    /// `Damp`, `clear_motor_fault`, and graceful shutdown).
    pub fn force_abort(&mut self) {
        self.selected = false;
        self.phase = RecoveryPhase::Disabled;
        self.session_token.clear();
        self.operation_id.clear();
        self.upright_ticks = 0;
        self.recovering_ticks = 0;
        self.phase_ticks = 0;
        self.motor_disable_confirmed = true;
        self.failed_since_us = None;
    }

    /// 50Hz tick while selected; returns `Some(MitCmd16)` when motors should be driven, or `Err` on expiry/timeout/fault.
    pub fn tick(
        &mut self,
        proprio: &ProprioFrame,
        pkg: &mut LoadedPolicyPackage,
        now_us: u64,
    ) -> Result<Option<MitCmd16>> {
        if !self.selected || self.phase == RecoveryPhase::Failed {
            return Ok(None);
        }
        if now_us >= self.expires_us {
            self.phase = RecoveryPhase::Failed;
            bail!("Recovery session heartbeat expired");
        }

        let manifest = pkg.graph.manifest();
        let rec_kp = JointVec16(manifest.gains.infer_kp).discard_wheels();
        let rec_kd = JointVec16(manifest.gains.infer_kd);
        let stand_kp = JointVec16(manifest.gains.stand_kp).discard_wheels();
        let stand_kd = JointVec16(manifest.gains.stand_kd);
        let sitting_pose = JointVec16(manifest.kinematics.sitting_pose).discard_wheels();
        let standing_pose = if manifest.capabilities.all_pose.is_some() && self.allpose_target_elbow
        {
            leg12_to_joint16(&E_POSE)
        } else {
            JointVec16(manifest.kinematics.standing_pose).discard_wheels()
        };

        match self.phase {
            RecoveryPhase::Unknown
            | RecoveryPhase::Disabled
            | RecoveryPhase::Preparing
            | RecoveryPhase::Failed => Ok(None),

            RecoveryPhase::Waiting => {
                let pose = self.hold_pose.discard_wheels();
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &rec_kp, &rec_kd,
                )))
            }

            RecoveryPhase::Recovering => {
                if self.recovering_ticks >= Self::RECOVERING_TIMEOUT_TICKS {
                    self.phase = RecoveryPhase::Failed;
                    bail!(
                        "Recovery timed out after {} ticks (10s)",
                        Self::RECOVERING_TIMEOUT_TICKS
                    );
                }

                let allpose_spec = manifest.capabilities.all_pose;
                let zero_wheels = if allpose_spec.is_some() {
                    false
                } else {
                    manifest.action_decode.force_zero_wheel_on_stop
                };
                let cmd_vel = if allpose_spec.is_some() {
                    if self.allpose_target_elbow {
                        WalkCommand {
                            vx: 0.0,
                            vy: 1.0,
                            yaw: 0.0,
                        }
                    } else {
                        WalkCommand {
                            vx: 1.0,
                            vy: 0.0,
                            yaw: 0.0,
                        }
                    }
                } else {
                    WalkCommand::default()
                };
                let ctx = PolicyEvalContext::from_proprio(proprio, cmd_vel, 0.0, zero_wheels);
                let step_out = match pkg.step(&ctx) {
                    Ok(out) => out,
                    Err(e) => {
                        self.phase = RecoveryPhase::Failed;
                        return Err(e);
                    }
                };
                let mut target = if zero_wheels {
                    step_out.target_action.discard_wheels()
                } else {
                    step_out.target_action
                };
                if let Some(ap) = allpose_spec {
                    let max_step = (ap.max_leg_rate_rad_s.max(0.5) * 0.02).clamp(0.01, 1.0);
                    for k in 0..12 {
                        let clamped = self.allpose_prev_leg_target[k]
                            + (target.0[k] - self.allpose_prev_leg_target[k])
                                .clamp(-max_step, max_step);
                        self.allpose_prev_leg_target[k] = clamped;
                        target.0[k] = clamped;
                    }
                }
                self.hold_pose = target.discard_wheels();
                self.recovering_ticks += 1;

                let gyro_norm_sq: f64 = proprio.imu.gyro_rad_s.iter().map(|w| w * w).sum();
                let max_leg_err = proprio
                    .joints
                    .iter()
                    .take(12)
                    .zip(standing_pose.0.iter())
                    .fold(0.0_f64, |acc, (j, &s)| acc.max((j.q - s).abs()));
                let max_wheel_dq = proprio.joints[12..16]
                    .iter()
                    .filter(|j| j.online && j.dq.is_finite())
                    .map(|j| j.dq.abs())
                    .fold(0.0_f64, f64::max);
                let upright = (-proprio.imu.projected_gravity[2]) >= 0.88
                    && gyro_norm_sq <= 0.25
                    && max_leg_err <= Self::UPRIGHT_MAX_LEG_ERR_RAD
                    && max_wheel_dq <= Self::UPRIGHT_MAX_WHEEL_DQ_RAD_S;
                if upright {
                    self.upright_ticks += 1;
                    if self.upright_ticks >= Self::UPRIGHT_REQUIRED_TICKS {
                        self.phase = RecoveryPhase::Balanced;
                        self.phase_ticks = 0;
                    }
                } else {
                    self.upright_ticks = self.upright_ticks.saturating_sub(1);
                }
                Ok(Some(MitCmd16::from_action_and_gains(
                    &target, &rec_kp, &rec_kd,
                )))
            }

            RecoveryPhase::Balanced => {
                if proprio.imu.online
                    && (!proprio.imu.projected_gravity[2].is_finite()
                        || (-proprio.imu.projected_gravity[2]) < Self::HANDOVER_MIN_UPRIGHT_COS)
                {
                    self.phase = RecoveryPhase::Failed;
                    bail!(
                        "Lost upright stability during Recovery Balanced hold (cos={:.2})",
                        -proprio.imu.projected_gravity[2]
                    );
                }
                let pose = self.hold_pose.discard_wheels();
                self.phase_ticks += 1;
                if self.phase_ticks >= Self::BALANCED_HOLD_TICKS {
                    self.lerp_start_pose = pose;
                    self.phase = RecoveryPhase::StandUp;
                    self.phase_ticks = 0;
                }
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &rec_kp, &rec_kd,
                )))
            }

            // Legacy enum variants preserved for proto wire compatibility; direct handover skips them.
            RecoveryPhase::Lowering | RecoveryPhase::ProneHold => {
                let pose = self.hold_pose.discard_wheels();
                self.lerp_start_pose = pose;
                self.phase = RecoveryPhase::StandUp;
                self.phase_ticks = 0;
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &rec_kp, &rec_kd,
                )))
            }

            RecoveryPhase::StandUp => {
                if proprio.imu.online
                    && (!proprio.imu.projected_gravity[2].is_finite()
                        || (-proprio.imu.projected_gravity[2]) < Self::HANDOVER_MIN_UPRIGHT_COS)
                {
                    self.phase = RecoveryPhase::Failed;
                    bail!(
                        "Lost upright stability during Recovery StandUp handover (cos={:.2})",
                        -proprio.imu.projected_gravity[2]
                    );
                }
                self.phase_ticks += 1;
                let s = smoothstep(self.phase_ticks, Self::STAND_UP_TICKS);
                let pose =
                    JointVec16::lerp(&self.lerp_start_pose, &standing_pose, s).discard_wheels();
                let kp = JointVec16::lerp(&rec_kp, &stand_kp, s).discard_wheels();
                let kd = JointVec16::lerp(&rec_kd, &stand_kd, s);
                self.hold_pose = pose;
                if self.phase_ticks >= Self::STAND_UP_TICKS {
                    self.phase = RecoveryPhase::Standing;
                    self.phase_ticks = 0;
                }
                Ok(Some(MitCmd16::from_action_and_gains(&pose, &kp, &kd)))
            }

            RecoveryPhase::Standing => {
                let pose = standing_pose;
                self.hold_pose = pose;
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &stand_kp, &stand_kd,
                )))
            }

            RecoveryPhase::SitDown => {
                self.phase_ticks += 1;
                let s = smoothstep(self.phase_ticks, Self::SIT_DOWN_TICKS);
                let pose =
                    JointVec16::lerp(&self.lerp_start_pose, &sitting_pose, s).discard_wheels();
                self.hold_pose = pose;
                if self.phase_ticks >= Self::SIT_DOWN_TICKS {
                    self.phase = RecoveryPhase::Grounded;
                    self.phase_ticks = 0;
                }
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &stand_kp, &stand_kd,
                )))
            }

            RecoveryPhase::Grounded => {
                let pose = sitting_pose;
                self.hold_pose = pose;
                Ok(Some(MitCmd16::from_action_and_gains(
                    &pose, &stand_kp, &stand_kd,
                )))
            }
        }
    }

    fn authorize(&self, token: &str, now_us: u64) -> Result<()> {
        if !self.selected || token.is_empty() || token != self.session_token {
            bail!("Recovery session mismatch");
        }
        if now_us >= self.expires_us {
            bail!("Recovery authority expired");
        }
        Ok(())
    }
}

#[inline]
fn smoothstep(step: usize, total: usize) -> f64 {
    if total == 0 {
        return 1.0;
    }
    let t = (step as f64 / total as f64).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
