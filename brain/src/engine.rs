use std::collections::VecDeque;

use anyhow::{bail, Result};
use doso_core::{
    BodyTransitionKind, ControlArbiter, ControlOwner, FsmState, JointVec16, MitCmd16, MitTarget,
    ProprioFrame, RemotePadState, WalkCommand, NUM_JOINTS, WHEEL_START_INDEX,
};
use doso_hal::{shape_signed_command, HalBackend};
use doso_policy::{
    CommandLimitsSpec, JoystickJumpSpec, LoadedPolicyPackage, MotionJumpSpec, PolicyEvalContext,
    PolicyLoadReport, PolicyRegistry, ShadowEvalReport, ShadowEvaluator,
};
use doso_safety::{SafetyConfig, SafetyGate};
use serde::{Deserialize, Serialize};

use crate::gestures::{GestureCatalog, GestureClip, GesturePlayer, GesturePose};
use crate::handover::{blend_walk_entry, BodyHeightController};
use crate::recovery::{RecoveryRuntime, RecoverySnapshot};
use crate::stance_transition::{
    crosses_rear_knee_branch, is_all_elbow_pose, leg12_to_joint16, pitch_from_projected_gravity,
    StanceDirection, StanceTransitionController, E_POSE, X_POSE, X_SIT_POSE,
};

type JointBounds = ([f64; NUM_JOINTS], [f64; NUM_JOINTS]);
type PolicyStepTarget = (JointVec16, JointBounds);

const DAMP_RAMP_COUNTS: usize = 5;
const DAMP_SETTLE_COUNTS: usize = 50;
const DAMP_MAX_POST_RAMP_TICKS: usize = 250;
const DAMP_LEG_VEL_THRESH_RAD_S: f64 = 0.15;
const DAMP_WHEEL_VEL_THRESH_RAD_S: f64 = 0.25;
const DAMP_GYRO_THRESH_RAD_S: f64 = 0.15;

/// Walking -> StandUp settle thresholds matching legacy Dart `real_control_dog.dart:192-196`.
const STAND_UP_SETTLE_WHEEL_MAX_RAD_S: f64 = 0.5;
const STAND_UP_SETTLE_GYRO_MAX_RAD_S: f64 = 0.15;
const STAND_UP_SETTLE_REQUIRED_TICKS: usize = 15; // 300ms @ 50Hz
const STAND_UP_SETTLE_TIMEOUT_TICKS: usize = 100; // 2.0s @ 50Hz

/// Two-tier 14S battery protection:
/// - Tier 1 (`44.5V` default, hysteresis release `45.2V`): early low-battery alert for audio/HUD.
/// - Tier 2 (`43.0V` default, 3.0s debounce): graceful SitDown -> motor disable -> stand lockout
///   before BMS undervoltage cutoff can drop power mid-stand.
pub const DEFAULT_LOW_VOLTAGE_WARN_V: f32 = 44.5;
pub const DEFAULT_LOW_VOLTAGE_WARN_CLEAR_V: f32 = 45.2;
pub const DEFAULT_LOW_VOLTAGE_CRITICAL_V: f32 = 43.0;
pub const DEFAULT_LOW_VOLTAGE_LOCKOUT_RELEASE_V: f32 = 44.2;
const LOW_VOLTAGE_WARN_DEBOUNCE_TICKS: usize = 100; // 2.0s continuous @ 50Hz
const LOW_VOLTAGE_CLEAR_DEBOUNCE_TICKS: usize = 75; // 1.5s continuous @ 50Hz
const LOW_VOLTAGE_DEBOUNCE_TICKS: usize = 150; // 3.0s continuous @ 50Hz
const LOW_VOLTAGE_SIT_TIMEOUT_TICKS: usize = 650; // 13.0s @ 50Hz (allows All-Elbow->X flip + X SitDown)
const REMOTE_LOSS_MAX_BRAKE_TICKS: usize = 125; // 2.5s active wheel braking before SitDown @ 50Hz
const REMOTE_LOSS_SIT_TIMEOUT_TICKS: usize = 650; // 13.0s max SitDown wait on RF loss @ 50Hz
const REMOTE_LOSS_HANDSTAND_LAND_UPRIGHT_COS: f64 = 0.85;
const REMOTE_LOSS_HANDSTAND_LAND_TIMEOUT_TICKS: usize = 200; // 4.0s @ 50Hz

/// Global 200Hz regenerative braking limits (voltage-derated above 53.5V for 14S packs).
const DEFAULT_WALK_REGEN_POWER_CAP_W: f64 = 900.0;
const DEFAULT_WALK_REGEN_JOINT_CAP_W: f64 = 300.0;
const DAMP_REGEN_POWER_CAP_W: f64 = 600.0;
const DAMP_REGEN_JOINT_CAP_W: f64 = 200.0;
const REGEN_VBUS_DERATE_START_V: f64 = 53.5;
const REGEN_VBUS_DERATE_END_V: f64 = 58.0;
const REGEN_VBUS_DERATE_MIN_SCALE: f64 = 0.25;

/// Asymmetric braking slew rates for locomotion velocity commands (accelerations remain instant).
const WALK_CMD_MAX_DECEL_VX_MPS2: f64 = 3.5;
const WALK_CMD_MAX_DECEL_VY_MPS2: f64 = 2.5;
const WALK_CMD_MAX_DECEL_YAW_RPS2: f64 = 5.0;

/// Level-ground & stationary safety interlock thresholds for 4-wheel StanceFlip (MuJoCo verified <=4.0 deg).
const STANCE_FLIP_MAX_TILT_SIN: f64 = 0.075; // ~4.3 deg max pitch/roll gravity projection
const STANCE_FLIP_MAX_WHEEL_DQ_RAD_S: f64 = 0.50;
const STANCE_FLIP_MAX_GYRO_RAD_S: f64 = 0.25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatteryAlertLevel {
    #[default]
    Normal,
    Low,
    Critical,
}

impl BatteryAlertLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Low => "low",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LowVoltageConfig {
    pub warn_v: f32,
    pub warn_clear_v: f32,
    pub critical_v: f32,
    pub lockout_release_v: f32,
    pub warn_debounce_ticks: usize,
    pub clear_debounce_ticks: usize,
    pub critical_debounce_ticks: usize,
    pub sit_timeout_ticks: usize,
}

impl Default for LowVoltageConfig {
    fn default() -> Self {
        Self {
            warn_v: DEFAULT_LOW_VOLTAGE_WARN_V,
            warn_clear_v: DEFAULT_LOW_VOLTAGE_WARN_CLEAR_V,
            critical_v: DEFAULT_LOW_VOLTAGE_CRITICAL_V,
            lockout_release_v: DEFAULT_LOW_VOLTAGE_LOCKOUT_RELEASE_V,
            warn_debounce_ticks: LOW_VOLTAGE_WARN_DEBOUNCE_TICKS,
            clear_debounce_ticks: LOW_VOLTAGE_CLEAR_DEBOUNCE_TICKS,
            critical_debounce_ticks: LOW_VOLTAGE_DEBOUNCE_TICKS,
            sit_timeout_ticks: LOW_VOLTAGE_SIT_TIMEOUT_TICKS,
        }
    }
}

impl LowVoltageConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("DOSO_LOW_VOLTAGE_CRITICAL_V") {
            if let Ok(val) = raw.trim().parse::<f32>() {
                if val.is_finite() && (35.0..=52.0).contains(&val) {
                    cfg.critical_v = val;
                    cfg.lockout_release_v = val + 1.2;
                }
            }
        }
        if let Ok(raw) = std::env::var("DOSO_LOW_VOLTAGE_WARN_V") {
            if let Ok(val) = raw.trim().parse::<f32>() {
                if val.is_finite() && val >= cfg.critical_v + 0.5 && val <= 56.0 {
                    cfg.warn_v = val;
                    cfg.warn_clear_v = val + 0.7;
                }
            }
        } else if cfg.warn_v < cfg.critical_v + 0.5 {
            cfg.warn_v = cfg.critical_v + 1.5;
            cfg.warn_clear_v = cfg.warn_v + 0.7;
        }
        cfg
    }
}

/// Online smooth profile switching & body-height standing dock parameters (@ 50Hz).
const PROFILE_SWITCH_BLEND_FRAMES: usize = 40; // 0.8s smoothstep (pose, kp, kd) handover
const HEIGHT_DOCK_RISE_RATE_MPS: f64 = 0.15; // Smooth rise to standard standing height
const HEIGHT_DOCK_TOL_M: f64 = 0.015; // Within 1.5 cm of standard height counts as docked
const HEIGHT_DOCK_SETTLE_TICKS: usize = 8; // 160ms settle at dock height before gain blend
const HEIGHT_DOCK_MAX_RISE_TICKS: usize = 250; // 5.0s cap for height rise phase
const HEIGHT_SIT_STAND_BLEND_COUNTS: usize = 35; // 0.7s blend into standard Standing before SitDown

/// Pre-jump safety interlock thresholds enforced identically by GET /v1/jump, arm, and trigger.
const JUMP_ARM_TTL_US: u64 = 15_000_000;
const JUMP_COOLDOWN_US: u64 = 2_000_000;
const JUMP_REQUIRED_STABLE_TICKS: usize = 25; // 0.50s continuous upright stationary Standing @ 50Hz
const JUMP_MIN_UPRIGHT_COS: f64 = 0.96; // <= ~16 deg tilt
const JUMP_MAX_ABS_ROLL_GY: f64 = 0.15; // <= ~8.6 deg lateral roll
const JUMP_MAX_GYRO_RAD_S: f64 = 0.15;
const JUMP_MAX_LEG_DQ_RAD_S: f64 = 0.35;
const JUMP_MAX_WHEEL_DQ_RAD_S: f64 = 0.50;
const JUMP_MAX_POSE_ERR_RAD: f64 = 0.25;
const JUMP_MIN_VBUS_V: f32 = 46.5;
const JUMP_MAX_TEMP_C: f32 = 70.0;

#[derive(Debug, Clone, Copy)]
struct PendingWalkStandUp {
    button: &'static str,
    stable_ticks: usize,
    waited_ticks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum SpeedMode {
    #[default]
    Normal = 0,
    High = 1,
}

#[derive(Debug, Clone)]
pub struct HistoryFrameSnapshot {
    pub monotonic_us: u64,
    pub gyro_rad_s: [f64; 3],
    pub projected_gravity: [f64; 3],
    pub walk_cmd: WalkCommand,
    pub joint_pos: JointVec16,
    pub joint_vel: JointVec16,
    pub action: JointVec16,
    pub next_action: JointVec16,
    pub kp: JointVec16,
    pub kd: JointVec16,
    pub observation: Vec<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct BodyHeightState {
    pub supported: bool,
    pub current_height_m: f64,
    pub target_height_m: f64,
    pub min_height_m: f64,
    pub max_height_m: f64,
    pub rate_mps: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ExternalSessionState {
    pub active: bool,
    pub session_id: String,
    pub last_sequence: u64,
    pub expires_us: u64,
    pub latest_cmd: Option<MitCmd16>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteStickSnapshot {
    pub active: bool,
    pub stick_active: bool,
    pub delegated: bool,
    pub remaining_ms: u64,
    pub h_enabled: Option<bool>,
    pub damp_btn: bool,
    pub lx: f64,
    pub ly: f64,
    pub rx: f64,
    pub ry: f64,
    pub vx_mps: f64,
    pub vy_mps: f64,
    pub yaw_rps: f64,
    pub handstand_cmd: bool,
    pub sample_us: u64,
}

#[derive(Debug, Clone)]
pub struct BrainStatusSnapshot {
    pub fsm_state: FsmState,
    pub transition: BodyTransitionKind,
    pub gesture_name: String,
    pub motor_output_enabled: bool,
    pub critical_motor_fault: bool,
    pub source_owner: ControlOwner,
    pub source_owner_id: String,
    pub grpc_lease_active: bool,
    pub lease_remaining_ms: u32,
    pub last_accepted_sequence: u64,
    pub accepted_count: u64,
    pub rejected_count: u64,
    pub active_profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JumpStatusSnapshot {
    pub policy_name: Option<String>,
    pub active: bool,
    pub armed: bool,
    pub arm_remaining_ms: u64,
    pub ready_for_jump: bool,
    pub block_reasons: Vec<String>,
    pub stable_ticks: usize,
    pub required_stable_ticks: usize,
    pub step: usize,
    pub total_steps: usize,
    pub in_blend: bool,
    pub upright_cos: f64,
    pub max_leg_pose_err_rad: f64,
    pub max_leg_dq: f64,
    pub max_wheel_dq: f64,
    pub max_gyro: f64,
    pub min_vbus_v: Option<f32>,
    pub max_temp_c: f32,
    pub peak_leg_tau_nm: f64,
    pub peak_wheel_tau_nm: f64,
    pub min_upright_cos: f64,
    pub last_outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BroadjumpStatusSnapshot {
    pub supported: bool,
    pub policy_name: String,
    pub active: bool,
    pub pending_settle_ticks: usize,
    pub step: usize,
    pub total_steps: usize,
    pub phase: f64,
    pub cmd_dx: f64,
    pub cmd_dy: f64,
    pub cooldown_remaining_ms: u64,
    pub ready: bool,
    pub block_reasons: Vec<String>,
    pub last_outcome: String,
}

#[derive(Debug, Clone)]
struct BroadjumpState {
    active_step: Option<usize>,
    pending_delay_ticks: usize,
    cmd_dx: f64,
    cmd_dy: f64,
    total_steps: usize,
    last_completed_us: Option<u64>,
    last_outcome: String,
}

impl Default for BroadjumpState {
    fn default() -> Self {
        Self {
            active_step: None,
            pending_delay_ticks: 0,
            cmd_dx: 0.0,
            cmd_dy: 0.0,
            total_steps: 80,
            last_completed_us: None,
            last_outcome: "idle".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::large_enum_variant)]
enum MitDispatchMode {
    Normal {
        leg_bounds: Option<([f64; NUM_JOINTS], [f64; NUM_JOINTS])>,
    },
    ProtectiveDamp,
    Gesture,
}

#[allow(clippy::large_enum_variant)]
enum TransitionTask {
    StandUp {
        start: JointVec16,
        target: JointVec16,
        step: usize,
        total: usize,
        pending_sit_down: bool,
        pending_stance_flip_to: Option<String>,
    },
    SitDown {
        start: JointVec16,
        target: JointVec16,
        step: usize,
        total: usize,
    },
    StanceFlip {
        target_profile: String,
        controller: Box<StanceTransitionController>,
        wheel_q_rel: [f64; 4],
        prev_wheel_dq: [f64; 4],
        last_tick_us: u64,
        started: bool,
        pending_sit_down: bool,
    },
    Damp {
        entry: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
        tick: usize,
        ramp_counts: usize,
        settled_ticks: usize,
        settle_counts: usize,
        post_ramp_ticks: usize,
    },
    Gesture(GesturePlayer),
    ProfileSwitch {
        target_profile: String,
        settling_walk: bool,
        settle_ticks: usize,
        waited_settle_ticks: usize,
        rising_to_dock: bool,
        dock_height_m: f64,
        rise_ticks: usize,
        dock_settled_ticks: usize,
        entry_pose: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
        step: usize,
        total: usize,
    },
    HeightRiseThenSit {
        dock_height_m: f64,
        rise_ticks: usize,
        settled_ticks: usize,
    },
    MotionJump {
        policy_name: String,
        step: usize,
        total_policy_steps: usize,
        in_blend: bool,
        blend_step: usize,
        blend_total: usize,
        blend_entry_pose: JointVec16,
        blend_entry_kp: JointVec16,
        blend_entry_kd: JointVec16,
        wheel_q_rel: [f64; 4],
        prev_wheel_dq: [f64; 4],
        wheel_q_des: [f64; 4],
        wheel_virtual_kp: f64,
        wheel_kd: [f64; 4],
        landing_min_upright_cos: f64,
        last_tick_us: u64,
        gyro_gravity: [f64; 3],
        prev_gyro_rad_s: [f64; 3],
        gyro_low_rate_hold_s: f64,
        peak_leg_tau_nm: f64,
        peak_wheel_tau_nm: f64,
        min_upright_cos: f64,
    },
}

const JUMP_TRACE_CAPACITY: usize = 1200;

#[derive(Debug, Clone, Copy)]
struct JumpTraceSample {
    t_ms: f32,
    step: u16,
    in_blend: u8,
    vbus_min: f32,
    vbus_max: f32,
    p_net_w: f32,
    p_regen_w: f32,
    pg: [f32; 3],
    gyro: [f32; 3],
    q: [f32; NUM_JOINTS],
    dq: [f32; NUM_JOINTS],
    tau: [f32; NUM_JOINTS],
    q_des: [f32; NUM_JOINTS],
    fault_mask: u16,
}

/// Complete, decoupled deterministic Brainstem control engine!
/// Owns FSM, PolicyRegistry, Gestures, BodyHeight, Recovery, External MIT, SafetyGate, and ring history for Shadow Mode.
pub struct BrainEngine {
    pub hal: Box<dyn HalBackend>,
    pub safety: SafetyGate,
    pub arbiter: ControlArbiter,
    pub policies: PolicyRegistry,
    pub gestures: GestureCatalog,
    pub height: BodyHeightController,
    pub recovery: RecoveryRuntime,
    pub external: ExternalSessionState,

    fsm: FsmState,
    speed_mode: SpeedMode,
    transition_task: Option<TransitionTask>,
    walk_cmd: WalkCommand,
    ramped_walk_cmd: WalkCommand,
    handstand_cmd: bool,
    handstand_ramped_yaw: f64,
    force_wheel_stop: bool,
    walk_entry_pose: JointVec16,
    walk_entry_frame: usize,
    last_commanded_pose: JointVec16,
    last_commanded_kp: JointVec16,
    last_commanded_kd: JointVec16,
    /// Cached `(cmd, dispatch_mode)` re-dispatched on 200Hz non-policy ticks.
    last_active_mit: Option<(MitCmd16, MitDispatchMode)>,
    grounded_hold_pose: Option<JointVec16>,
    trace_tick_counter: u64,
    latest_proprio: ProprioFrame,
    has_proprio: bool,
    sim_proprio_override: Option<ProprioFrame>,
    recent_proprio_ring: VecDeque<ProprioFrame>,
    latest_history: Option<HistoryFrameSnapshot>,
    history_seq: u64,
    prev_pad_l1: bool,
    prev_pad_l2: bool,
    prev_pad_r1: bool,
    prev_pad_r2: bool,
    prev_pad_red: bool,
    prev_yunzhuo_h: Option<bool>,
    yunzhuo_h_saw_low: bool,
    remote_stick_delegated_until_us: u64,
    remote_stick_delegated_was_active: bool,
    latest_remote_snapshot: RemoteStickSnapshot,
    pending_walk_stand_up: Option<PendingWalkStandUp>,
    low_voltage_cfg: LowVoltageConfig,
    battery_alert: BatteryAlertLevel,
    low_voltage_warn_ticks: usize,
    low_voltage_clear_ticks: usize,
    low_voltage_ticks: usize,
    low_voltage_shutdown_ticks: Option<usize>,
    low_voltage_stand_lockout: bool,
    remote_loss_shutdown_ticks: Option<usize>,
    remote_loss_settle_ticks: usize,
    jump_armed_until_us: u64,
    jump_stable_ticks: usize,
    last_jump_completed_us: Option<u64>,
    last_jump_outcome: String,
    last_jump_peak_leg_tau: f64,
    last_jump_peak_wheel_tau: f64,
    last_jump_min_upright_cos: f64,
    jump_trace_start_us: u64,
    jump_trace: Vec<JumpTraceSample>,
    broadjump: BroadjumpState,
    tick_counter: u64,
}

impl BrainEngine {
    pub fn new(hal: Box<dyn HalBackend>, safety_cfg: SafetyConfig) -> Self {
        let nominal_stand = [
            -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0,
            0.0, 0.0,
        ];
        Self {
            hal,
            safety: SafetyGate::new(safety_cfg),
            arbiter: ControlArbiter::new(350),
            policies: PolicyRegistry::default(),
            gestures: GestureCatalog::with_builtins(&nominal_stand),
            height: BodyHeightController::default(),
            recovery: RecoveryRuntime::default(),
            external: ExternalSessionState::default(),
            fsm: FsmState::Grounded,
            speed_mode: SpeedMode::Normal,
            transition_task: None,
            walk_cmd: WalkCommand::default(),
            ramped_walk_cmd: WalkCommand::default(),
            handstand_cmd: false,
            handstand_ramped_yaw: 0.0,
            force_wheel_stop: false,
            walk_entry_pose: JointVec16(nominal_stand),
            walk_entry_frame: 0,
            last_commanded_pose: JointVec16::zero(),
            last_commanded_kp: JointVec16::zero(),
            last_commanded_kd: JointVec16::zero(),
            last_active_mit: None,
            grounded_hold_pose: None,
            trace_tick_counter: 0,
            latest_proprio: ProprioFrame::default(),
            has_proprio: false,
            sim_proprio_override: None,
            recent_proprio_ring: VecDeque::with_capacity(512),
            latest_history: None,
            history_seq: 0,
            prev_pad_l1: false,
            prev_pad_l2: false,
            prev_pad_r1: false,
            prev_pad_r2: false,
            prev_pad_red: false,
            prev_yunzhuo_h: None,
            yunzhuo_h_saw_low: false,
            remote_stick_delegated_until_us: 0,
            remote_stick_delegated_was_active: false,
            latest_remote_snapshot: RemoteStickSnapshot::default(),
            pending_walk_stand_up: None,
            low_voltage_cfg: LowVoltageConfig::from_env(),
            battery_alert: BatteryAlertLevel::Normal,
            low_voltage_warn_ticks: 0,
            low_voltage_clear_ticks: 0,
            low_voltage_ticks: 0,
            low_voltage_shutdown_ticks: None,
            low_voltage_stand_lockout: false,
            remote_loss_shutdown_ticks: None,
            remote_loss_settle_ticks: 0,
            jump_armed_until_us: 0,
            jump_stable_ticks: 0,
            last_jump_completed_us: None,
            last_jump_outcome: "idle".to_string(),
            last_jump_peak_leg_tau: 0.0,
            last_jump_peak_wheel_tau: 0.0,
            last_jump_min_upright_cos: 1.0,
            jump_trace_start_us: 0,
            jump_trace: Vec::with_capacity(JUMP_TRACE_CAPACITY),
            broadjump: BroadjumpState::default(),
            tick_counter: 0,
        }
    }

    pub fn register_policy(
        &mut self,
        pkg: LoadedPolicyPackage,
        slot: Option<&str>,
    ) -> Result<PolicyLoadReport> {
        let kind = pkg.graph.manifest().kind;
        let has_jump = pkg.graph.manifest().capabilities.motion_jump.is_some();
        let report = self.policies.register(pkg);
        if kind == doso_policy::PolicyKind::Recovery {
            self.recovery.set_policy(report.name.clone(), true);
        }
        if let Some(s) = slot {
            self.policies.bind_slot(s, &report.name)?;
        } else if has_jump {
            self.policies.bind_slot("backflip", &report.name)?;
        }
        self.sync_height_spec();
        Ok(report)
    }

    /// Captures a lightweight snapshot of the recent proprioception ring and command context
    /// so callers can drop any `BrainEngine` lock before running Shadow Mode ONNX inference.
    pub fn shadow_snapshot(&self, max_frames: usize) -> (Vec<ProprioFrame>, WalkCommand, f64) {
        let frames: Vec<ProprioFrame> = if self.recent_proprio_ring.is_empty() {
            vec![self.latest_proprio; max_frames.max(10)]
        } else {
            self.recent_proprio_ring
                .iter()
                .rev()
                .take(max_frames.max(1))
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };
        let bh = if self.height.supported {
            self.height.target_m
        } else {
            0.375
        };
        (frames, self.walk_cmd, bh)
    }

    /// Evaluates a candidate policy in Shadow Mode against the most recent live proprioception buffer (zero motor risk!).
    pub fn shadow_evaluate_candidate(
        &self,
        candidate: &mut LoadedPolicyPackage,
        max_frames: usize,
    ) -> Result<ShadowEvalReport> {
        let (frames, walk_cmd, bh) = self.shadow_snapshot(max_frames);
        ShadowEvaluator::evaluate_frames(candidate, &frames, walk_cmd, bh)
    }

    pub fn switch_profile(&mut self, name_or_slot: &str) -> Result<String> {
        if self.recovery.selected() || self.external.active {
            bail!("Profile switch refused while Recovery or External control session is active");
        }
        if self.is_broadjump_active() {
            bail!("Profile switch refused while Broadjump is active");
        }
        if let Some(reason) = self.safety.latched_fault() {
            bail!("Profile switch refused: latched safety fault {reason:?}");
        }
        self.cancel_broadjump("profile_switch");
        self.jump_armed_until_us = 0;
        let resolved = self.policies.resolve_locomotion(name_or_slot)?;

        match self.fsm {
            FsmState::Grounded => {
                let active = self.policies.switch_active(&resolved)?;
                self.sync_height_spec();
                self.height.anchor_height(self.height.max_m);
                self.height.clear_handover();
                if let Some(pkg) = self.policies.active() {
                    self.gestures
                        .reanchor_builtins(&pkg.graph.manifest().kinematics.standing_pose);
                }
                Ok(active)
            }
            FsmState::Standing => {
                if self.policies.active_name() == resolved {
                    return Ok(resolved);
                }
                let target_has_height = self
                    .policies
                    .get(&resolved)
                    .and_then(|p| p.graph.manifest().capabilities.body_height.as_ref())
                    .is_some();
                let (stand_kp, stand_kd) = self.active_stand_gains();
                let entry_pose = self.last_commanded_pose.discard_wheels();
                let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
                    self.last_commanded_kp
                } else {
                    stand_kp
                };
                let entry_kd = if self.last_commanded_kd.0[0] > 0.0 {
                    self.last_commanded_kd
                } else {
                    stand_kd
                };
                let target_stand_pose = self
                    .policies
                    .get(&resolved)
                    .map(|p| {
                        JointVec16(p.graph.manifest().kinematics.standing_pose).discard_wheels()
                    })
                    .unwrap_or(entry_pose);
                let current_pose = if self.has_proprio {
                    self.latest_proprio.positions().discard_wheels()
                } else {
                    entry_pose
                };
                let need_stance_flip =
                    crosses_rear_knee_branch(&current_pose.0, &target_stand_pose.0);

                if need_stance_flip {
                    self.validate_stance_flip_preconditions("Profile switch (StanceFlip)")?;
                }

                // Fast path: non-height Standing (same rear-knee branch) -> body-height policy (0.8s bumpless handover in Standing).
                if !self.height.supported && target_has_height && !need_stance_flip {
                    let active = self.policies.switch_active(&resolved)?;
                    self.sync_height_spec();
                    self.height.anchor_height(self.height.max_m);
                    self.height.start_handover(entry_pose, entry_kp, entry_kd);
                    if let Some(pkg) = self.policies.active() {
                        self.gestures
                            .reanchor_builtins(&pkg.graph.manifest().kinematics.standing_pose);
                    }
                    tracing::info!(
                        target = %active,
                        handover_frames = self.height.supported,
                        "Online profile switch in Standing -> body-height bumpless handover"
                    );
                    return Ok(active);
                }

                // Height -> non-height (or non-height -> non-height): smoothly rise to dock height if low, then either 4W StanceFlip or 0.8s blend.
                let need_rise = self.height.supported
                    && self.height.current_m < self.height.max_m - HEIGHT_DOCK_TOL_M;
                let dock_height_m = self.height.max_m;
                self.walk_cmd = WalkCommand::default();
                self.pending_walk_stand_up = None;
                self.fsm = FsmState::Transitioning;
                if need_rise {
                    self.height.target_m = dock_height_m;
                    tracing::info!(
                        target = %resolved,
                        from_h = format_args!("{:.3}", self.height.current_m),
                        dock_h = format_args!("{:.3}", dock_height_m),
                        need_stance_flip,
                        "Online profile switch: rising smoothly to standard standing height first"
                    );
                    self.transition_task = Some(TransitionTask::ProfileSwitch {
                        target_profile: resolved.clone(),
                        settling_walk: false,
                        settle_ticks: 0,
                        waited_settle_ticks: 0,
                        rising_to_dock: true,
                        dock_height_m,
                        rise_ticks: 0,
                        dock_settled_ticks: 0,
                        entry_pose,
                        entry_kp,
                        entry_kd,
                        step: 0,
                        total: PROFILE_SWITCH_BLEND_FRAMES,
                    });
                } else {
                    self.policies.switch_active(&resolved)?;
                    self.sync_height_spec();
                    self.height.clear_handover();
                    if let Some(pkg) = self.policies.active() {
                        self.gestures
                            .reanchor_builtins(&pkg.graph.manifest().kinematics.standing_pose);
                    }
                    if need_stance_flip {
                        let direction = if is_all_elbow_pose(&target_stand_pose.0) {
                            StanceDirection::XToElbow
                        } else {
                            StanceDirection::ElbowToX
                        };
                        self.begin_stance_flip(
                            resolved.clone(),
                            direction,
                            entry_pose,
                            entry_kp,
                            entry_kd,
                            false,
                        );
                    } else {
                        tracing::info!(
                            target = %resolved,
                            frames = PROFILE_SWITCH_BLEND_FRAMES,
                            "Online profile switch in Standing -> 0.8s bumpless gain/pose blend"
                        );
                        self.transition_task = Some(TransitionTask::ProfileSwitch {
                            target_profile: resolved.clone(),
                            settling_walk: false,
                            settle_ticks: 0,
                            waited_settle_ticks: 0,
                            rising_to_dock: false,
                            dock_height_m,
                            rise_ticks: 0,
                            dock_settled_ticks: 0,
                            entry_pose,
                            entry_kp,
                            entry_kd,
                            step: 0,
                            total: PROFILE_SWITCH_BLEND_FRAMES,
                        });
                    }
                }
                Ok(resolved)
            }
            FsmState::Walking => {
                if !self.walk_cmd.is_zero() {
                    bail!("Profile switch refused while moving: stop walking first");
                }
                if self.policies.active_name() == resolved {
                    return Ok(resolved);
                }
                let target_stand_pose = self
                    .policies
                    .get(&resolved)
                    .map(|p| {
                        JointVec16(p.graph.manifest().kinematics.standing_pose).discard_wheels()
                    })
                    .unwrap_or(self.last_commanded_pose.discard_wheels());
                let current_pose = if self.has_proprio {
                    self.latest_proprio.positions().discard_wheels()
                } else {
                    self.last_commanded_pose.discard_wheels()
                };
                if crosses_rear_knee_branch(&current_pose.0, &target_stand_pose.0) {
                    self.validate_stance_flip_level_ground("Walking profile switch (StanceFlip)")?;
                }
                let need_rise = self.height.supported
                    && self.height.current_m < self.height.max_m - HEIGHT_DOCK_TOL_M;
                let dock_height_m = self.height.max_m;
                if need_rise {
                    self.height.target_m = dock_height_m;
                }
                self.pending_walk_stand_up = None;
                self.ramped_walk_cmd = WalkCommand::default();
                self.fsm = FsmState::Transitioning;
                let (infer_kp, infer_kd) = self.active_infer_gains();
                let entry_pose = self.last_commanded_pose.discard_wheels();
                let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
                    self.last_commanded_kp
                } else {
                    infer_kp
                };
                let entry_kd = if self.last_commanded_kd.0[0] > 0.0 {
                    self.last_commanded_kd
                } else {
                    infer_kd
                };
                tracing::info!(
                    target = %resolved,
                    need_rise,
                    "Online profile switch from zero-command Walking: settling before handover"
                );
                self.transition_task = Some(TransitionTask::ProfileSwitch {
                    target_profile: resolved.clone(),
                    settling_walk: true,
                    settle_ticks: 0,
                    waited_settle_ticks: 0,
                    rising_to_dock: need_rise,
                    dock_height_m,
                    rise_ticks: 0,
                    dock_settled_ticks: 0,
                    entry_pose,
                    entry_kp,
                    entry_kd,
                    step: 0,
                    total: PROFILE_SWITCH_BLEND_FRAMES,
                });
                Ok(resolved)
            }
            other => {
                bail!(
                    "Profile switch requires Grounded, Standing, or stationary Walking state (current={other:?})"
                );
            }
        }
    }

    pub fn rollback_slot(&mut self, slot: &str) -> Result<String> {
        if self.fsm != FsmState::Grounded || self.safety.motor_output_enabled() {
            bail!("Policy rollback requires Grounded state and disabled motors");
        }
        let prev = self.policies.rollback_slot(slot)?;
        if slot == "recovery" {
            self.recovery.set_policy(prev.clone(), true);
        }
        self.sync_height_spec();
        Ok(prev)
    }

    pub fn set_speed_mode(&mut self, mode: SpeedMode) {
        self.speed_mode = mode;
        self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, mode);
    }

    pub fn speed_mode(&self) -> SpeedMode {
        self.speed_mode
    }

    pub fn walk_command(&self) -> WalkCommand {
        self.walk_cmd
    }

    pub fn latest_history(&self) -> Option<&HistoryFrameSnapshot> {
        self.latest_history.as_ref()
    }

    pub fn history_seq(&self) -> u64 {
        self.history_seq
    }

    pub fn inject_sim_state(&mut self, mut sim_proprio: ProprioFrame) {
        sim_proprio.imu.online = true;
        for j in &mut sim_proprio.joints {
            j.online = true;
        }
        self.record_proprio(sim_proprio);
        self.sim_proprio_override = Some(sim_proprio);
    }

    /// Deterministically steps one full 50Hz control/policy frame in simulation mode and returns its `HistoryFrameSnapshot`.
    pub fn tick_sim(&mut self, now_us: u64) -> HistoryFrameSnapshot {
        let proprio = if let Some(mut p) = self.sim_proprio_override {
            p.monotonic_us = now_us;
            p.imu.timestamp_us = now_us;
            p.imu.online = true;
            for j in &mut p.joints {
                j.last_seen_us = now_us;
                j.online = true;
            }
            self.sim_proprio_override = Some(p);
            p
        } else {
            self.hal.sample_proprio(now_us)
        };
        let pad = self.hal.sample_remote(now_us);
        if !self.tick_counter.is_multiple_of(4) {
            self.tick_counter = self.tick_counter.wrapping_add(4 - (self.tick_counter % 4));
        }
        self.step_with_inputs(proprio, pad, now_us, true);
        self.tick_counter = self.tick_counter.wrapping_add(3);
        self.latest_history
            .clone()
            .expect("50Hz tick_sim always populates latest_history")
    }

    pub fn calibrate_set_zero(&mut self) -> Result<()> {
        if self.fsm != FsmState::Grounded
            || self.safety.motor_output_enabled()
            || !self.hal.motor_disable_confirmed()
            || self.recovery.selected()
            || self.external.active
        {
            bail!(
                "SetZero requires Grounded state, disabled motors, and confirmed hardware disable (fsm={:?}, motors_enabled={}, disable_confirmed={})",
                self.fsm,
                self.safety.motor_output_enabled(),
                self.hal.motor_disable_confirmed()
            );
        }
        self.safety.disable_motors(self.hal.as_mut(), false)?;
        if !self.hal.motor_disable_confirmed() {
            bail!("SetZero refused: hardware motor disable is not confirmed");
        }
        self.hal.calibrate_set_zero()
    }

    pub fn body_height_status(&self) -> BodyHeightState {
        BodyHeightState {
            supported: self.height.supported,
            current_height_m: self.height.current_m,
            target_height_m: self.height.target_m,
            min_height_m: self.height.min_m,
            max_height_m: self.height.max_m,
            rate_mps: self.height.rate_mps,
        }
    }

    pub fn set_body_height(&mut self, height_m: f64) -> Result<BodyHeightState> {
        self.height
            .set_target(height_m, self.fsm == FsmState::Grounded)?;
        Ok(self.body_height_status())
    }

    pub fn recovery_status(&self) -> RecoverySnapshot {
        let grounded_free = self.fsm == FsmState::Grounded
            && !self.safety.motor_output_enabled()
            && self.arbiter.owner() == ControlOwner::None
            && !self.external.active;
        self.recovery.snapshot(grounded_free)
    }

    pub fn status_snapshot(&self, now_us: u64) -> BrainStatusSnapshot {
        let (transition, gesture_name) = match &self.transition_task {
            Some(TransitionTask::StandUp { .. }) => (BodyTransitionKind::StandUp, String::new()),
            Some(TransitionTask::SitDown { .. })
            | Some(TransitionTask::HeightRiseThenSit { .. }) => {
                (BodyTransitionKind::SitDown, String::new())
            }
            Some(TransitionTask::StanceFlip {
                controller,
                pending_sit_down,
                ..
            }) => {
                if *pending_sit_down {
                    (
                        BodyTransitionKind::SitDown,
                        controller.direction.label().to_string(),
                    )
                } else {
                    (
                        BodyTransitionKind::Gesture,
                        controller.direction.label().to_string(),
                    )
                }
            }
            Some(TransitionTask::Gesture(g)) => (BodyTransitionKind::Gesture, g.name().to_string()),
            Some(TransitionTask::MotionJump { policy_name, .. }) => {
                (BodyTransitionKind::Gesture, policy_name.clone())
            }
            _ => (BodyTransitionKind::None, String::new()),
        };
        let (acc, rej) = self.arbiter.counts();
        BrainStatusSnapshot {
            fsm_state: self.fsm,
            transition,
            gesture_name,
            motor_output_enabled: self.safety.motor_output_enabled(),
            critical_motor_fault: self.safety.latched_fault().is_some(),
            source_owner: self.arbiter.owner(),
            source_owner_id: self.arbiter.owner_id().to_string(),
            grpc_lease_active: self.arbiter.grpc_lease_active(now_us),
            lease_remaining_ms: self.arbiter.lease_remaining_ms(now_us),
            last_accepted_sequence: self.arbiter.last_sequence(),
            accepted_count: acc,
            rejected_count: rej,
            active_profile: self.policies.active_name().to_string(),
        }
    }

    pub fn latest_proprio(&self) -> &ProprioFrame {
        &self.latest_proprio
    }

    fn validate_enable_proprio(&self) -> Result<()> {
        if !self.has_proprio && !self.hal.name().starts_with("socketcan") {
            return Ok(());
        }
        let mask = self.latest_proprio.online_mask();
        if mask != 0xFFFF || !self.latest_proprio.imu.online {
            bail!(
                "EnableMotors refused: incomplete proprioception (online_mask=0x{mask:04x}, imu_online={})",
                self.latest_proprio.imu.online
            );
        }
        for (i, j) in self.latest_proprio.joints.iter().enumerate() {
            if j.status_code == 1 || j.status_code == 3 {
                bail!(
                    "EnableMotors refused: joint {i} unsafe status_code={}",
                    j.status_code
                );
            }
            if j.error_bits != 0 || j.fault_bits != 0 {
                bail!(
                    "EnableMotors refused: joint {i} active error_bits=0x{:02x} fault_bits=0x{:08x}",
                    j.error_bits,
                    j.fault_bits
                );
            }
            if !j.q.is_finite() || !j.dq.is_finite() || !j.tau.is_finite() {
                bail!("EnableMotors refused: joint {i} non-finite position/velocity/torque");
            }
        }
        Ok(())
    }

    pub fn enable_motors(&mut self) -> Result<()> {
        if self.fsm != FsmState::Grounded {
            bail!(
                "EnableMotors requires Grounded state (current={:?})",
                self.fsm
            );
        }
        self.validate_enable_proprio()?;
        self.safety.enable_motors(self.hal.as_mut())?;
        self.grounded_hold_pose = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        tracing::info!(
            online_mask = format_args!("0x{:04x}", self.latest_proprio.online_mask()),
            "Motors enabled in Grounded state"
        );
        Ok(())
    }

    pub fn external_enable_motors(&mut self) -> Result<()> {
        if self.fsm != FsmState::External || !self.external.active {
            bail!(
                "ExternalControl.Enable requires active External session (current={:?})",
                self.fsm
            );
        }
        self.safety.enable_motors(self.hal.as_mut())
    }

    pub fn disable_motors(&mut self, clear_errors: bool) -> Result<()> {
        let now_us = self.latest_proprio.monotonic_us;
        self.record_jump_abort(now_us, "motors_disabled");
        self.cancel_broadjump("motors_disabled");
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.hal.set_vbus_high_rate(false);
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.transition_task = None;
        self.pending_walk_stand_up = None;
        self.low_voltage_ticks = 0;
        self.low_voltage_shutdown_ticks = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        self.grounded_hold_pose = None;
        self.last_active_mit = None;
        if self.fsm != FsmState::External && self.fsm != FsmState::Recovery {
            self.fsm = FsmState::Grounded;
        }
        tracing::info!(clear_errors, fsm = ?self.fsm, "Motors disabled");
        self.safety.disable_motors(self.hal.as_mut(), clear_errors)
    }

    pub fn clear_motor_fault(&mut self) -> Result<()> {
        let now_us = self.latest_proprio.monotonic_us;
        self.record_jump_abort(now_us, "fault_cleared_estop");
        self.cancel_broadjump("fault_cleared_estop");
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.hal.set_vbus_high_rate(false);
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.transition_task = None;
        self.pending_walk_stand_up = None;
        self.low_voltage_ticks = 0;
        self.low_voltage_shutdown_ticks = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        self.grounded_hold_pose = None;
        self.last_active_mit = None;
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.fsm = FsmState::Grounded;
        tracing::info!("Motor fault latch cleared; FSM reset to Grounded");
        self.safety.clear_fault(self.hal.as_mut())
    }

    pub fn stand_up(&mut self) -> Result<()> {
        let is_gesture = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)));
        if self.fsm != FsmState::Grounded && self.fsm != FsmState::Walking && !is_gesture {
            bail!(
                "StandUp requires Grounded, Walking, or active Gesture state (current={:?})",
                self.fsm
            );
        }
        self.jump_armed_until_us = 0;
        if !self.safety.motor_output_enabled() {
            bail!("StandUp requires motors to be enabled first");
        }
        if let Some(reason) = self.safety.latched_fault() {
            bail!("StandUp refused: latched safety fault {reason:?}");
        }
        if self.low_voltage_stand_lockout {
            bail!(
                "StandUp refused: low_battery_lockout (recharge above {:.1}V before standing)",
                self.low_voltage_cfg.lockout_release_v
            );
        }
        if self.has_proprio || self.hal.name().starts_with("socketcan") {
            let mask = self.latest_proprio.online_mask();
            if mask != 0xFFFF || !self.latest_proprio.imu.online {
                bail!(
                    "StandUp refused: incomplete proprioception (online_mask=0x{mask:04x}, imu_online={})",
                    self.latest_proprio.imu.online
                );
            }
        }
        let Some(pkg) = self.policies.active() else {
            bail!("No active locomotion policy loaded");
        };
        let active_name = self.policies.active_name().to_string();
        let target = JointVec16(pkg.graph.manifest().kinematics.standing_pose).discard_wheels();
        let counts = pkg.graph.manifest().kinematics.stand_up_counts;
        let start = self.latest_proprio.positions().discard_wheels();
        let from_grounded = self.fsm == FsmState::Grounded;
        let start_elbow = is_all_elbow_pose(&start.0);
        let target_elbow = is_all_elbow_pose(&target.0);

        if from_grounded && start_elbow {
            bail!(
                "StandUp refused: rear calves are on All-Elbow branch while Grounded (RR_calf={:.2}, RL_calf={:.2}); disable motors and return rear legs to X-zero before standing",
                start.0[8],
                start.0[11]
            );
        } else if from_grounded && !start_elbow && target_elbow {
            self.validate_stance_flip_level_ground("All-Elbow StandUp")?;
            self.begin_stand_up_chained(
                start,
                leg12_to_joint16(&X_POSE),
                counts,
                false,
                Some(active_name),
            );
        } else if crosses_rear_knee_branch(&start.0, &target.0) {
            self.validate_stance_flip_preconditions("StandUp (StanceFlip)")?;
            let (stand_kp, stand_kd) = self.active_stand_gains();
            let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
                self.last_commanded_kp
            } else {
                stand_kp
            };
            let entry_kd = if self.last_commanded_kd.0[0] > 0.0 {
                self.last_commanded_kd
            } else {
                stand_kd
            };
            let direction = if target_elbow {
                StanceDirection::XToElbow
            } else {
                StanceDirection::ElbowToX
            };
            self.begin_stance_flip(active_name, direction, start, entry_kp, entry_kd, false);
        } else {
            self.begin_stand_up_from(start, target, counts, false);
        }
        Ok(())
    }

    fn begin_stand_up_from(
        &mut self,
        start: JointVec16,
        target: JointVec16,
        total: usize,
        pending_sit_down: bool,
    ) {
        self.begin_stand_up_chained(start, target, total, pending_sit_down, None);
    }

    fn begin_stand_up_chained(
        &mut self,
        start: JointVec16,
        target: JointVec16,
        total: usize,
        pending_sit_down: bool,
        pending_stance_flip_to: Option<String>,
    ) {
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("stand_up");
        self.force_wheel_stop = false;
        self.pending_walk_stand_up = None;
        self.grounded_hold_pose = None;
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;
        tracing::info!(
            counts = total,
            pending_sit_down,
            chain_stance_flip = pending_stance_flip_to.as_deref().unwrap_or("none"),
            start_thigh = format_args!(
                "[{:.3},{:.3},{:.3},{:.3}]",
                start.0[1], start.0[4], start.0[7], start.0[10]
            ),
            target_thigh = format_args!(
                "[{:.3},{:.3},{:.3},{:.3}]",
                target.0[1], target.0[4], target.0[7], target.0[10]
            ),
            start_calf = format_args!(
                "[{:.3},{:.3},{:.3},{:.3}]",
                start.0[2], start.0[5], start.0[8], start.0[11]
            ),
            target_calf = format_args!(
                "[{:.3},{:.3},{:.3},{:.3}]",
                target.0[2], target.0[5], target.0[8], target.0[11]
            ),
            "StandUp started"
        );
        self.transition_task = Some(TransitionTask::StandUp {
            start,
            target,
            step: 0,
            total,
            pending_sit_down,
            pending_stance_flip_to,
        });
    }

    fn begin_stance_flip(
        &mut self,
        target_profile: String,
        direction: StanceDirection,
        entry_pose: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
        pending_sit_down: bool,
    ) {
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("stance_flip");
        self.force_wheel_stop = false;
        self.pending_walk_stand_up = None;
        self.grounded_hold_pose = None;
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;

        let (target_stand_kp, target_stand_kd) = self.active_stand_gains();
        let q12_entry: [f64; 12] = std::array::from_fn(|k| entry_pose.0[k]);
        let q12_meas: [f64; 12] = if self.has_proprio {
            std::array::from_fn(|k| self.latest_proprio.joints[k].q)
        } else {
            q12_entry
        };
        let pitch_init = if self.has_proprio {
            pitch_from_projected_gravity(self.latest_proprio.imu.projected_gravity)
        } else {
            0.0
        };
        let prev_wheel_dq: [f64; 4] = if self.has_proprio {
            std::array::from_fn(|w| {
                let dq = self.latest_proprio.joints[WHEEL_START_INDEX + w].dq;
                if dq.is_finite() {
                    dq
                } else {
                    0.0
                }
            })
        } else {
            [0.0; 4]
        };
        let entry_kp12: [f64; 12] = std::array::from_fn(|k| {
            if entry_kp.0[k] > 1.0 {
                entry_kp.0[k]
            } else {
                target_stand_kp.0[k].max(90.0)
            }
        });
        let entry_kd12: [f64; 12] = std::array::from_fn(|k| {
            if entry_kd.0[k] > 0.1 {
                entry_kd.0[k]
            } else {
                target_stand_kd.0[k].max(6.93)
            }
        });
        let target_kp12: [f64; 12] = std::array::from_fn(|k| target_stand_kp.0[k].max(90.0));
        let target_kd12: [f64; 12] = std::array::from_fn(|k| target_stand_kd.0[k].max(6.93));
        let target_wkd: [f64; 4] =
            std::array::from_fn(|w| target_stand_kd.0[WHEEL_START_INDEX + w].clamp(1.0, 5.0));

        let controller = StanceTransitionController::new(
            direction,
            q12_entry,
            q12_meas,
            entry_kp12,
            entry_kd12,
            target_kp12,
            target_kd12,
            target_wkd,
            pitch_init,
        );
        tracing::info!(
            target = %target_profile,
            direction = direction.label(),
            duration_s = format_args!("{:.2}", controller.total_duration()),
            pending_sit_down,
            "4-wheel rear-stationary StanceFlip started"
        );
        self.transition_task = Some(TransitionTask::StanceFlip {
            target_profile,
            controller: Box::new(controller),
            wheel_q_rel: [0.0; 4],
            prev_wheel_dq,
            last_tick_us: self.latest_proprio.monotonic_us,
            started: false,
            pending_sit_down,
        });
    }

    fn validate_stance_flip_level_ground(&self, op: &str) -> Result<()> {
        if !self.has_proprio {
            return Ok(());
        }
        let pg = self.latest_proprio.imu.projected_gravity;
        if !pg[0].is_finite()
            || !pg[1].is_finite()
            || !pg[2].is_finite()
            || (-pg[2]) < 0.98
            || pg[0].abs() > STANCE_FLIP_MAX_TILT_SIN
            || pg[1].abs() > STANCE_FLIP_MAX_TILT_SIN
        {
            bail!(
                "{op} refused: place robot on level ground (|pitch|,|roll| <= 4.3 deg; pg=[{:.3},{:.3},{:.3}])",
                pg[0],
                pg[1],
                pg[2]
            );
        }
        Ok(())
    }

    fn validate_stance_flip_preconditions(&self, op: &str) -> Result<()> {
        self.validate_stance_flip_level_ground(op)?;
        if !self.has_proprio {
            return Ok(());
        }
        let max_wheel_dq = self.latest_proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .map(|j| {
                if j.dq.is_finite() {
                    j.dq.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        let max_gyro = self
            .latest_proprio
            .imu
            .gyro_rad_s
            .iter()
            .map(|g| {
                if g.is_finite() {
                    g.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        if max_wheel_dq > STANCE_FLIP_MAX_WHEEL_DQ_RAD_S || max_gyro > STANCE_FLIP_MAX_GYRO_RAD_S {
            bail!(
                "{op} refused: robot must be stationary first (wheel_dq={max_wheel_dq:.2}, gyro={max_gyro:.2})"
            );
        }
        Ok(())
    }

    fn begin_sit_down_from(&mut self, start: JointVec16, target: JointVec16, total: usize) {
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("sit_down");
        self.force_wheel_stop = false;
        self.pending_walk_stand_up = None;
        self.grounded_hold_pose = None;
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;
        tracing::info!(counts = total, "SitDown started");
        self.transition_task = Some(TransitionTask::SitDown {
            start,
            target,
            step: 0,
            total,
        });
    }

    pub fn sit_down(&mut self) -> Result<()> {
        if self.fsm == FsmState::Transitioning {
            if matches!(
                self.transition_task,
                Some(TransitionTask::StandUp {
                    pending_sit_down: true,
                    ..
                }) | Some(TransitionTask::HeightRiseThenSit { .. })
                    | Some(TransitionTask::SitDown { .. })
                    | Some(TransitionTask::StanceFlip {
                        pending_sit_down: true,
                        ..
                    })
            ) {
                // Already recovering/sitting down; ignore duplicate L2/SitDown.
                return Ok(());
            }
            if let Some(TransitionTask::StanceFlip {
                pending_sit_down, ..
            }) = &mut self.transition_task
            {
                *pending_sit_down = true;
                tracing::info!("SitDown queued after active StanceFlip completes");
                return Ok(());
            }
        }
        let is_gesture = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)));
        let is_stand_up = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::StandUp { .. }));
        if self.fsm != FsmState::Standing
            && self.fsm != FsmState::Walking
            && !is_stand_up
            && !is_gesture
        {
            bail!("SitDown requires Standing, Walking, or active StandUp/Gesture transition");
        }
        if self.fsm == FsmState::Walking
            && (self.handstand_cmd
                || self.is_broadjump_active()
                || (self.has_proprio && (-self.latest_proprio.imu.projected_gravity[2]) < 0.85))
        {
            // Never snap into fixed Kp=200 StandUp/SitDown while inverted/tilted/airborne:
            self.handstand_cmd = false;
            self.walk_cmd = WalkCommand::default();
            tracing::warn!(
                upright_cos = format_args!("{:.3}", -self.latest_proprio.imu.projected_gravity[2]),
                broadjump_active = self.is_broadjump_active(),
                "SitDown deferred during handstand/broadjump: settle onto 4 wheels first (press L2 again once upright)"
            );
            return Ok(());
        }
        self.jump_armed_until_us = 0;
        let kinematics = {
            let Some(pkg) = self.policies.active() else {
                bail!("No active locomotion policy loaded");
            };
            pkg.graph.manifest().kinematics.clone()
        };
        let start = self.latest_proprio.positions().discard_wheels();
        if self.height.supported
            && (self.fsm == FsmState::Standing || self.fsm == FsmState::Walking)
        {
            // Body-height mode ALWAYS restores standard Standing (0.44m W5 upright pose) first,
            // then chains into SitDown — preventing direct fold-down from low crouch poses.
            self.walk_cmd = WalkCommand::default();
            self.pending_walk_stand_up = None;
            let dock_h = self.height.max_m;
            if self.height.current_m < dock_h - HEIGHT_DOCK_TOL_M {
                self.height.target_m = dock_h;
                self.fsm = FsmState::Transitioning;
                tracing::info!(
                    from_h = format_args!("{:.3}", self.height.current_m),
                    dock_h = format_args!("{:.3}", dock_h),
                    "SitDown from body-height crouch: rising smoothly to standard Standing first"
                );
                self.transition_task = Some(TransitionTask::HeightRiseThenSit {
                    dock_height_m: dock_h,
                    rise_ticks: 0,
                    settled_ticks: 0,
                });
            } else {
                let standing_target = JointVec16(kinematics.standing_pose).discard_wheels();
                self.begin_stand_up_from(
                    start,
                    standing_target,
                    HEIGHT_SIT_STAND_BLEND_COUNTS,
                    true,
                );
            }
        } else if self.fsm == FsmState::Walking || is_gesture {
            // Recover smoothly back to upright standing on the SAME rear-knee branch before sitting down.
            let standing_target = if is_all_elbow_pose(&start.0) {
                leg12_to_joint16(&E_POSE)
            } else if is_all_elbow_pose(&kinematics.standing_pose) {
                leg12_to_joint16(&X_POSE)
            } else {
                JointVec16(kinematics.standing_pose).discard_wheels()
            };
            self.begin_stand_up_from(start, standing_target, kinematics.stand_up_counts, true);
        } else if is_all_elbow_pose(&start.0) {
            // Safe All-Elbow SitDown: ALWAYS flip back to X (><) on all 4 wheels first,
            // then fold cleanly into canonical X-zero [0;12] (never folds to -6.18!).
            if self.has_proprio {
                let pg = self.latest_proprio.imu.projected_gravity;
                if pg[0].abs() > 0.085 || pg[1].abs() > 0.085 {
                    bail!(
                        "All-Elbow SitDown refused on steep slope (|pitch|,|roll| > 4.8 deg; move to level ground or use Damp)"
                    );
                }
            }
            let (stand_kp, stand_kd) = self.active_stand_gains();
            let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
                self.last_commanded_kp
            } else {
                stand_kp
            };
            let entry_kd = if self.last_commanded_kd.0[0] > 0.0 {
                self.last_commanded_kd
            } else {
                stand_kd
            };
            let entry = if is_all_elbow_pose(&self.last_commanded_pose.0) {
                self.last_commanded_pose.discard_wheels()
            } else {
                start
            };
            let active_name = self.policies.active_name().to_string();
            self.begin_stance_flip(
                active_name,
                StanceDirection::ElbowToX,
                entry,
                entry_kp,
                entry_kd,
                true,
            );
        } else {
            let sitting_target = JointVec16(kinematics.sitting_pose).discard_wheels();
            self.begin_sit_down_from(start, sitting_target, kinematics.sit_down_counts);
        }
        Ok(())
    }

    pub fn damp(&mut self) -> Result<()> {
        if self.arbiter.owner() == ControlOwner::Yunzhuo {
            bail!("Damp rejected: YUNZHUO owns ControlArbiter");
        }
        self.enter_damp();
        Ok(())
    }

    /// Initiates graceful SitDown (or fallback Damp) on SIGTERM/SIGINT while the RT loop is
    /// still active. Returns `true` when motors are currently enabled and the caller should wait
    /// for `Grounded` before disabling motors and stopping the RT loop.
    pub fn begin_graceful_shutdown(&mut self) -> bool {
        let now_us = self.latest_proprio.monotonic_us;
        self.record_jump_abort(now_us, "graceful_shutdown");
        self.jump_armed_until_us = 0;
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.pending_walk_stand_up = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.force_wheel_stop = false;
        if !self.safety.motor_output_enabled() {
            return false;
        }
        if self.fsm == FsmState::Grounded {
            return true;
        }
        if self.fsm != FsmState::Damping && self.sit_down().is_err() {
            self.enter_damp();
        }
        true
    }

    fn enter_damp(&mut self) {
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.cancel_broadjump("damp");
        self.hal.set_vbus_high_rate(false);
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.pending_walk_stand_up = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        if self.fsm == FsmState::Damping
            || (self.fsm == FsmState::Grounded && !self.safety.motor_output_enabled())
        {
            return;
        }
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        // Never keep re-sending stale high-Kp Walking/Standing frames on intermediate 200Hz ticks.
        self.last_active_mit = None;
        self.fsm = FsmState::Damping;
        tracing::info!("Entered analytic Damping soft-stop");
        self.transition_task = Some(TransitionTask::Damp {
            entry: self.last_commanded_pose.discard_wheels(),
            entry_kp: self.last_commanded_kp.discard_wheels(),
            entry_kd: self.last_commanded_kd,
            tick: 0,
            ramp_counts: DAMP_RAMP_COUNTS,
            settled_ticks: 0,
            settle_counts: DAMP_SETTLE_COUNTS,
            post_ramp_ticks: 0,
        });
    }

    /// Enters Damping directly at `kp = 0` (passive damping) after `SafetyGate::trip_into_soft_damp`
    /// has already dispatched `passive_damping_frame`. Prevents the `kp=0 -> 100% entry_kp -> 0`
    /// torque rebound during a tilt/fall trip while still waiting for stationary settle before cut.
    fn enter_passive_damp_settle(&mut self, proprio: &ProprioFrame) {
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.cancel_broadjump("passive_damp");
        self.hal.set_vbus_high_rate(false);
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.pending_walk_stand_up = None;
        self.remote_loss_shutdown_ticks = None;
        self.remote_loss_settle_ticks = 0;
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.fsm = FsmState::Damping;
        let (stand_kp, stand_kd) = self.active_stand_gains();
        let _ = stand_kp;
        let damp_kd = Self::build_damp_kd(&stand_kd, self.safety.config().damp_kd_wheel);
        self.transition_task = Some(TransitionTask::Damp {
            entry: proprio.positions().discard_wheels(),
            entry_kp: JointVec16::zero(),
            entry_kd: damp_kd,
            tick: DAMP_RAMP_COUNTS,
            ramp_counts: DAMP_RAMP_COUNTS,
            settled_ticks: 0,
            settle_counts: DAMP_SETTLE_COUNTS,
            post_ramp_ticks: 0,
        });
        self.last_active_mit = Some((
            self.safety.passive_damping_frame(proprio),
            MitDispatchMode::ProtectiveDamp,
        ));
    }

    fn request_walk_stand_up_after_settle(&mut self, button: &'static str, stick_active: bool) {
        if self.handstand_cmd
            || (self.has_proprio && (-self.latest_proprio.imu.projected_gravity[2]) < 0.85)
        {
            self.handstand_cmd = false;
            self.walk_cmd = WalkCommand::default();
            tracing::warn!(
                button,
                "{button} during handstand -> landing onto 4 wheels first before fixed StandUp"
            );
            return;
        }
        if stick_active || !self.walk_cmd.is_zero() {
            tracing::warn!(
                button,
                "{button} ignored while controller/walk command is non-zero — release the stick first"
            );
            return;
        }
        if self.pending_walk_stand_up.is_some() {
            tracing::info!(
                button,
                "{button} standUp already waiting for robot to settle"
            );
            return;
        }
        tracing::info!(
            button,
            wheel_max = STAND_UP_SETTLE_WHEEL_MAX_RAD_S,
            gyro_max = STAND_UP_SETTLE_GYRO_MAX_RAD_S,
            "{button} -> waiting for zero-command settle before fixed StandUp"
        );
        self.pending_walk_stand_up = Some(PendingWalkStandUp {
            button,
            stable_ticks: 0,
            waited_ticks: 0,
        });
    }

    fn is_walk_settle_stationary(proprio: &ProprioFrame) -> bool {
        let wheels_ok = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .all(|j| j.dq.is_finite() && j.dq.abs() < STAND_UP_SETTLE_WHEEL_MAX_RAD_S);
        let gyro_ok = proprio
            .imu
            .gyro_rad_s
            .iter()
            .all(|&g| g.is_finite() && g.abs() < STAND_UP_SETTLE_GYRO_MAX_RAD_S);
        wheels_ok && gyro_ok
    }

    pub fn battery_alert(&self) -> BatteryAlertLevel {
        self.battery_alert
    }

    pub fn low_voltage_lockout(&self) -> bool {
        self.low_voltage_stand_lockout
    }

    pub fn set_low_voltage_config(&mut self, cfg: LowVoltageConfig) {
        self.low_voltage_cfg = cfg;
    }

    fn tick_low_voltage_protection(&mut self, proprio: &ProprioFrame) {
        let mut vbus_samples = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &proprio.joints {
            if j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0 {
                vbus_samples[n] = j.vbus_v;
                n += 1;
            }
        }
        vbus_samples[..n].sort_by(f32::total_cmp);
        let pack_vbus = if n == 0 {
            None
        } else if n >= 4 {
            Some(vbus_samples[n / 2])
        } else {
            Some(vbus_samples[0])
        };

        // Finish any active graceful low-voltage SitDown -> Grounded -> disable sequence first.
        if let Some(elapsed) = self.low_voltage_shutdown_ticks.as_mut() {
            if self.fsm == FsmState::Grounded || !self.safety.motor_output_enabled() {
                if self.safety.motor_output_enabled() {
                    tracing::error!("Low voltage: reached Grounded, disabling motors");
                    let _ = self.disable_motors(false);
                }
                self.low_voltage_shutdown_ticks = None;
                self.low_voltage_ticks = 0;
            } else if *elapsed >= self.low_voltage_cfg.sit_timeout_ticks {
                tracing::error!("Low voltage: Grounded timeout (13s), force disabling motors");
                let _ = self.disable_motors(false);
                self.low_voltage_shutdown_ticks = None;
                self.low_voltage_ticks = 0;
            } else {
                *elapsed += 1;
            }
            return;
        }

        let Some(v) = pack_vbus else {
            self.low_voltage_ticks = 0;
            self.low_voltage_warn_ticks = 0;
            self.low_voltage_clear_ticks = 0;
            return;
        };

        let cfg = self.low_voltage_cfg;

        // Tier 2: Critical low voltage -> graceful SitDown + motor disable + stand lockout.
        if v < cfg.critical_v {
            self.low_voltage_clear_ticks = 0;
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            self.low_voltage_ticks = self.low_voltage_ticks.saturating_add(1);
            if self.low_voltage_ticks >= cfg.critical_debounce_ticks {
                self.battery_alert = BatteryAlertLevel::Critical;
                self.low_voltage_stand_lockout = true;
                self.low_voltage_ticks = 0;
                if self.safety.motor_output_enabled() {
                    tracing::error!(
                        vbus_min_v = v,
                        threshold_v = cfg.critical_v,
                        fsm = ?self.fsm,
                        "CRITICAL LOW VOLTAGE: initiating graceful SitDown -> motor disable"
                    );
                    if self.fsm == FsmState::Grounded {
                        let _ = self.disable_motors(false);
                    } else {
                        self.recovery.force_abort();
                        self.external = ExternalSessionState::default();
                        self.pending_walk_stand_up = None;
                        if self.fsm != FsmState::Damping && self.sit_down().is_err() {
                            self.enter_damp();
                        }
                        self.low_voltage_shutdown_ticks = Some(0);
                    }
                }
            }
            return;
        }
        self.low_voltage_ticks = 0;

        // Tier 1: Early low-battery warning (sound / HUD alert without interrupting control).
        if v < cfg.warn_v {
            self.low_voltage_clear_ticks = 0;
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            if self.low_voltage_warn_ticks >= cfg.warn_debounce_ticks
                && self.battery_alert == BatteryAlertLevel::Normal
            {
                tracing::warn!(
                    vbus_min_v = v,
                    threshold_v = cfg.warn_v,
                    "LOW BATTERY WARNING: bus voltage below alert threshold"
                );
                self.battery_alert = BatteryAlertLevel::Low;
            }
            // Release stand lockout once recharged above `lockout_release_v` even if still below warn_v.
            if self.low_voltage_stand_lockout && v >= cfg.lockout_release_v {
                self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
                if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                    self.low_voltage_stand_lockout = false;
                    self.battery_alert = BatteryAlertLevel::Low;
                    self.low_voltage_clear_ticks = 0;
                }
            }
            return;
        }
        self.low_voltage_warn_ticks = 0;

        // Hysteresis recovery back to Normal once battery is charged/recovered.
        if v >= cfg.lockout_release_v && self.low_voltage_stand_lockout {
            self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
            if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                tracing::info!(
                    vbus_min_v = v,
                    release_v = cfg.lockout_release_v,
                    "Low battery stand lockout cleared after voltage recovery"
                );
                self.low_voltage_stand_lockout = false;
                if v >= cfg.warn_clear_v {
                    self.battery_alert = BatteryAlertLevel::Normal;
                } else {
                    self.battery_alert = BatteryAlertLevel::Low;
                }
                self.low_voltage_clear_ticks = 0;
            }
            return;
        }

        if self.battery_alert != BatteryAlertLevel::Normal && v >= cfg.warn_clear_v {
            self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
            if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                self.battery_alert = BatteryAlertLevel::Normal;
                self.low_voltage_clear_ticks = 0;
            }
        } else {
            self.low_voltage_clear_ticks = 0;
        }
    }

    fn tick_remote_loss_shutdown(&mut self, proprio: &ProprioFrame) {
        let Some(elapsed) = self.remote_loss_shutdown_ticks.as_mut() else {
            return;
        };
        if self.fsm == FsmState::Grounded || !self.safety.motor_output_enabled() {
            if self.safety.motor_output_enabled() {
                tracing::warn!("YunZhuo signal-loss shutdown reached Grounded; disabling motors");
                let _ = self.disable_motors(false);
            }
            self.remote_loss_shutdown_ticks = None;
            self.remote_loss_settle_ticks = 0;
            self.prev_yunzhuo_h = None;
            self.yunzhuo_h_saw_low = false;
            return;
        }
        if *elapsed >= REMOTE_LOSS_SIT_TIMEOUT_TICKS {
            tracing::error!("YunZhuo signal-loss SitDown timeout (13s); force disabling motors");
            let _ = self.disable_motors(false);
            self.remote_loss_shutdown_ticks = None;
            self.remote_loss_settle_ticks = 0;
            self.prev_yunzhuo_h = None;
            self.yunzhuo_h_saw_low = false;
            return;
        }
        *elapsed += 1;
        let elapsed_now = *elapsed;

        if self.fsm == FsmState::Walking {
            self.walk_cmd = WalkCommand::default();
            self.handstand_cmd = false;
            let has_handstand = self.active_handstand_spec().is_some();
            let waiting_handstand_land = has_handstand
                && (-proprio.imu.projected_gravity[2]) < REMOTE_LOSS_HANDSTAND_LAND_UPRIGHT_COS
                && elapsed_now < REMOTE_LOSS_HANDSTAND_LAND_TIMEOUT_TICKS;
            if waiting_handstand_land {
                self.remote_loss_settle_ticks = 0;
                return;
            }
            if Self::is_walk_settle_stationary(proprio) {
                self.remote_loss_settle_ticks = self.remote_loss_settle_ticks.saturating_add(1);
            } else {
                self.remote_loss_settle_ticks = 0;
            }
            let max_brake_ticks = if has_handstand {
                REMOTE_LOSS_HANDSTAND_LAND_TIMEOUT_TICKS + REMOTE_LOSS_MAX_BRAKE_TICKS
            } else {
                REMOTE_LOSS_MAX_BRAKE_TICKS
            };
            if (self.remote_loss_settle_ticks >= STAND_UP_SETTLE_REQUIRED_TICKS
                || elapsed_now >= max_brake_ticks)
                && self.sit_down().is_err()
            {
                self.enter_damp();
            }
        } else if self.fsm == FsmState::Standing && self.sit_down().is_err() {
            self.enter_damp();
        }
    }

    fn is_proprio_stationary(proprio: &ProprioFrame) -> bool {
        for j in &proprio.joints[..WHEEL_START_INDEX] {
            if !j.dq.is_finite() || j.dq.abs() > DAMP_LEG_VEL_THRESH_RAD_S {
                return false;
            }
        }
        for j in &proprio.joints[WHEEL_START_INDEX..NUM_JOINTS] {
            if !j.dq.is_finite() || j.dq.abs() > DAMP_WHEEL_VEL_THRESH_RAD_S {
                return false;
            }
        }
        proprio
            .imu
            .gyro_rad_s
            .iter()
            .all(|&g| g.is_finite() && g.abs() <= DAMP_GYRO_THRESH_RAD_S)
    }

    fn dispatch_mit_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        leg_bounds: Option<(&[f64; NUM_JOINTS], &[f64; NUM_JOINTS])>,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        // Software 200Hz dynamic-impedance + half-load torque + regen guard:
        // uses explicit JoystickJumpSpec for broadjump/runjump, or global voltage-derated walking regen cap.
        let effective_cmd = if self.fsm == FsmState::Walking {
            if let Some(spec) = self.active_joystick_jump_spec() {
                let bj_active = self.broadjump.active_step.is_some();
                let bj_phase = if let Some(step) = self.broadjump.active_step {
                    (step as f64 / self.broadjump.total_steps.max(1) as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                Self::apply_broadjump_hw_guard(cmd, proprio, spec, bj_active, bj_phase, leg_bounds)
            } else {
                Self::apply_walking_regen_guard(cmd, proprio, leg_bounds)
            }
        } else {
            *cmd
        };
        if self.is_broadjump_active() {
            let trace_step = self.broadjump.active_step.unwrap_or(0) as u16;
            let in_blend = self.broadjump.pending_delay_ticks > 0;
            let trace_q_des = std::array::from_fn(|i| {
                if i < WHEEL_START_INDEX {
                    effective_cmd.0[i].q
                } else {
                    effective_cmd.0[i].dq
                }
            });
            self.record_jump_trace_sample(now_us, proprio, trace_step, in_blend, trace_q_des);
        }
        let res = self.safety.filter_and_dispatch(
            self.hal.as_mut(),
            proprio,
            now_us,
            leg_bounds,
            &effective_cmd,
        );
        match res {
            Ok(()) => {
                // Store raw policy cmd so 200Hz sub-ticks re-evaluate regen limiter and bounds with fresh proprio.
                self.last_active_mit = Some((
                    *cmd,
                    MitDispatchMode::Normal {
                        leg_bounds: leg_bounds.map(|(lo, hi)| (*lo, *hi)),
                    },
                ));
            }
            Err(reason) => {
                self.arbiter.force_revoke();
                self.walk_cmd = WalkCommand::default();
                self.ramped_walk_cmd = WalkCommand::default();
                self.handstand_cmd = false;
                self.handstand_ramped_yaw = 0.0;
                self.force_wheel_stop = false;
                self.grounded_hold_pose = None;
                if !reason.requires_hard_disable()
                    && self.safety.motor_output_enabled()
                    && !matches!(
                        self.fsm,
                        FsmState::Grounded | FsmState::Damping | FsmState::External
                    )
                {
                    tracing::warn!(
                        ?reason,
                        prev_fsm = ?self.fsm,
                        "SafetyGate soft-tripped; holding passive damping until stationary before motor disable"
                    );
                    self.enter_passive_damp_settle(proprio);
                } else {
                    tracing::warn!(
                        ?reason,
                        prev_fsm = ?self.fsm,
                        "SafetyGate tripped in BrainEngine; resetting FSM to Grounded"
                    );
                    let _ = self.safety.disable_motors(self.hal.as_mut(), false);
                    self.transition_task = None;
                    self.last_active_mit = None;
                    if self.fsm == FsmState::External {
                        self.external = ExternalSessionState::default();
                    }
                    self.fsm = FsmState::Grounded;
                }
            }
        }
        res
    }

    fn dispatch_protective_damp_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        let effective_cmd = Self::apply_damp_regen_guard(cmd, proprio);
        let res = self.safety.dispatch_protective_damp(
            self.hal.as_mut(),
            proprio,
            now_us,
            &effective_cmd,
        );
        match res {
            Ok(()) => {
                self.last_active_mit = Some((*cmd, MitDispatchMode::ProtectiveDamp));
            }
            Err(reason) => {
                tracing::warn!(
                    ?reason,
                    "SafetyGate tripped during protective Damping; forcing Grounded"
                );
                self.arbiter.force_revoke();
                self.walk_cmd = WalkCommand::default();
                self.ramped_walk_cmd = WalkCommand::default();
                self.handstand_cmd = false;
                self.handstand_ramped_yaw = 0.0;
                self.force_wheel_stop = false;
                self.transition_task = None;
                self.grounded_hold_pose = None;
                self.last_active_mit = None;
                self.fsm = FsmState::Grounded;
            }
        }
        res
    }

    fn dispatch_gesture_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        let res = self
            .safety
            .dispatch_gesture_frame(self.hal.as_mut(), proprio, now_us, cmd);
        if res.is_ok() {
            self.last_active_mit = Some((*cmd, MitDispatchMode::Gesture));
        }
        res
    }

    pub fn play_gesture(&mut self, name: &str) -> Result<()> {
        if self.fsm != FsmState::Standing {
            bail!("PlayGesture requires Standing state");
        }
        if !self.safety.motor_output_enabled() {
            bail!("PlayGesture refused: motors are disabled");
        }
        if let Some(reason) = self.safety.latched_fault() {
            bail!("PlayGesture refused: latched safety fault {reason:?}");
        }
        if self.arbiter.owner() == ControlOwner::Yunzhuo {
            bail!("PlayGesture rejected: YUNZHUO owns ControlArbiter");
        }
        if self.policies.active().is_none() {
            bail!("PlayGesture refused: no active locomotion policy loaded");
        }
        self.jump_armed_until_us = 0;
        if GestureClip::is_library_stand_clip(name) {
            bail!("Gesture '{name}' cannot replace official StandUp");
        }
        let Some(clip) = self.gestures.get(name).cloned() else {
            bail!("Unknown gesture '{name}'");
        };
        if clip.start_pose != GesturePose::Standing {
            bail!(
                "Gesture '{name}' requires {:?} start pose, not Standing",
                clip.start_pose
            );
        }
        self.fsm = FsmState::Transitioning;
        if let Some((_, mode)) = &mut self.last_active_mit {
            *mode = MitDispatchMode::Gesture;
        }
        self.transition_task = Some(TransitionTask::Gesture(GesturePlayer::start(
            clip,
            self.last_commanded_pose.discard_wheels(),
        )));
        Ok(())
    }

    pub fn set_walk_velocity(&mut self, cmd: WalkCommand) -> Result<()> {
        if self.is_jump_active() {
            bail!("Walk velocity refused while MotionJump is active");
        }
        if !cmd.vx.is_finite() || !cmd.vy.is_finite() || !cmd.yaw.is_finite() {
            bail!("WalkCommand contains non-finite component");
        }
        let cmd = self.clamp_walk_for_mode(cmd, self.speed_mode);
        if !cmd.is_zero() {
            self.jump_armed_until_us = 0;
        }
        let is_gesture = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)));
        if (self.fsm == FsmState::Standing || is_gesture) && !cmd.is_zero() {
            let seamless_height = self.fsm == FsmState::Standing && self.height.supported;
            self.transition_task = None;
            if !seamless_height {
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                }
                self.walk_entry_pose = self.last_commanded_pose.discard_wheels();
                self.walk_entry_frame = 0;
                self.ramped_walk_cmd = WalkCommand::default();
                self.handstand_ramped_yaw = 0.0;
            } else {
                // Body-height policy is already running continuously in Standing: keep raw action
                // history intact and skip redundant 25-frame walk-entry re-blend.
                self.walk_entry_pose = self.last_commanded_pose;
                self.walk_entry_frame = 25;
            }
            self.force_wheel_stop = false;
            self.fsm = FsmState::Walking;
        } else if self.fsm == FsmState::Walking && cmd.is_zero() {
            self.force_wheel_stop = false;
            self.walk_cmd = WalkCommand::default();
            return Ok(());
        } else if !cmd.is_zero() {
            self.force_wheel_stop = false;
        }
        self.walk_cmd = cmd;
        Ok(())
    }

    pub fn external_enter(&mut self, session_id: &str, now_us: u64) -> Result<()> {
        if self.fsm != FsmState::Grounded || self.safety.motor_output_enabled() {
            bail!("ExternalControl.Enter requires Grounded state and disabled motors");
        }
        self.arbiter.force_revoke();
        self.last_active_mit = None;
        self.external = ExternalSessionState {
            active: true,
            session_id: session_id.to_string(),
            last_sequence: 0,
            expires_us: now_us + 500_000,
            latest_cmd: None,
        };
        self.fsm = FsmState::External;
        Ok(())
    }

    pub fn external_submit_frame(&mut self, seq: u64, cmd: MitCmd16, now_us: u64) -> Result<()> {
        if !self.external.active {
            bail!("No active ExternalControl session");
        }
        if seq <= self.external.last_sequence {
            bail!("Stale external frame sequence {seq}");
        }
        SafetyGate::validate_mit_frame(&cmd, None)
            .map_err(|r| anyhow::anyhow!("External SafetyGate rejected frame: {r:?}"))?;
        self.external.last_sequence = seq;
        self.external.expires_us = now_us + 500_000;
        self.external.latest_cmd = Some(cmd);
        Ok(())
    }

    pub fn external_exit(&mut self) -> Result<()> {
        let _ = self.safety.disable_motors(self.hal.as_mut(), false);
        self.last_active_mit = None;
        self.external = ExternalSessionState::default();
        self.fsm = FsmState::Grounded;
        Ok(())
    }

    /// Deterministic 200Hz main control tick (50Hz policy decimation every 4th tick).
    pub fn tick_200hz(&mut self, now_us: u64) {
        let proprio = if let Some(mut p) = self.sim_proprio_override.take() {
            p.monotonic_us = now_us;
            p.imu.timestamp_us = now_us;
            p.imu.online = true;
            for j in &mut p.joints {
                j.last_seen_us = now_us;
                j.online = true;
            }
            p
        } else {
            self.hal.sample_proprio(now_us)
        };
        let pad = self.hal.sample_remote(now_us);
        let is_policy_tick = self.tick_counter.is_multiple_of(4);
        self.step_with_inputs(proprio, pad, now_us, is_policy_tick);
    }

    pub fn remote_stick_delegated(&self, now_us: u64) -> bool {
        self.active_handstand_spec().is_none() && self.remote_stick_delegated_until_us > now_us
    }

    pub fn set_remote_stick_delegation(
        &mut self,
        enabled: bool,
        ttl_ms: u64,
        now_us: u64,
    ) -> RemoteStickSnapshot {
        let deadline_us = if enabled {
            let clamped_ms = ttl_ms.clamp(200, 5_000);
            now_us.saturating_add(clamped_ms.saturating_mul(1_000))
        } else {
            0
        };
        self.apply_remote_delegation_deadline(deadline_us, enabled, now_us);
        self.remote_stick_snapshot(now_us)
    }

    pub fn apply_remote_delegation_deadline(
        &mut self,
        deadline_us: u64,
        release_yunzhuo: bool,
        now_us: u64,
    ) {
        self.remote_stick_delegated_until_us = deadline_us;
        if deadline_us > now_us {
            if self.active_handstand_spec().is_none() {
                self.remote_stick_delegated_was_active = true;
                if release_yunzhuo && self.arbiter.owner() == ControlOwner::Yunzhuo {
                    self.arbiter.release_yunzhuo();
                    if self.fsm == FsmState::Walking {
                        self.walk_cmd = WalkCommand::default();
                    }
                }
            }
        } else {
            self.remote_stick_delegated_was_active = false;
        }
    }

    pub fn remote_stick_snapshot(&self, now_us: u64) -> RemoteStickSnapshot {
        let mut snap = self.latest_remote_snapshot;
        snap.delegated = self.remote_stick_delegated(now_us);
        snap.remaining_ms = if snap.delegated {
            self.remote_stick_delegated_until_us.saturating_sub(now_us) / 1_000
        } else {
            0
        };
        snap.handstand_cmd = self.handstand_cmd;
        snap
    }

    fn step_with_inputs(
        &mut self,
        proprio: ProprioFrame,
        pad: RemotePadState,
        now_us: u64,
        is_policy_tick: bool,
    ) {
        self.record_proprio(proprio);

        if self.jump_armed_until_us > 0
            && (now_us >= self.jump_armed_until_us
                || !self.is_jump_eligible_fsm()
                || !self.safety.motor_output_enabled())
        {
            self.jump_armed_until_us = 0;
        }

        let jump_active = self.is_jump_active();
        let jump_available = self.jump_policy_name().is_some();

        let sticks_delegated = self.remote_stick_delegated(now_us);
        if !sticks_delegated && self.remote_stick_delegated_was_active {
            self.remote_stick_delegated_was_active = false;
            tracing::warn!(
                "Remote stick delegation TTL expired; reverting YunZhuo sticks to direct control"
            );
            if self.fsm == FsmState::Walking && self.arbiter.owner() != ControlOwner::Yunzhuo {
                self.walk_cmd = WalkCommand::default();
            }
        }

        let lim = self.active_command_limits();
        let hs_spec = self.active_handstand_spec();
        let bj_spec = self.active_joystick_jump_spec();
        let (vx_max, vy_max) = self.effective_xy_limits(lim, self.speed_mode);
        let yaw_max = self.effective_yaw_limit(lim, self.speed_mode, self.handstand_cmd);
        let pad_vx = if pad.active {
            shape_signed_command(pad.ly, 0.10, lim.forward_min, vx_max)
        } else {
            0.0
        };
        let pad_vy = if pad.active {
            shape_signed_command(-pad.lx, 0.10, lim.lateral_min, vy_max)
        } else {
            0.0
        };
        let mut pad_yaw = if pad.active {
            Self::shape_yunzhuo_yaw(pad.rx, lim, hs_spec, yaw_max)
        } else {
            0.0
        };
        let stick_active = pad.active
            && (pad.lx.abs() > 0.10
                || pad.ly.abs() > 0.10
                || pad.rx.abs() > 0.10
                || pad.ry.abs() > 0.10
                || pad_yaw.abs() > 0.0);
        self.latest_remote_snapshot = RemoteStickSnapshot {
            active: pad.active,
            stick_active,
            delegated: sticks_delegated,
            remaining_ms: self.remote_stick_delegated_until_us.saturating_sub(now_us) / 1_000,
            h_enabled: pad.h_enabled,
            damp_btn: pad.damp_btn,
            lx: if pad.active { pad.lx } else { 0.0 },
            ly: if pad.active { pad.ly } else { 0.0 },
            rx: if pad.active { pad.rx } else { 0.0 },
            ry: if pad.active { pad.ry } else { 0.0 },
            vx_mps: pad_vx,
            vy_mps: pad_vy,
            yaw_rps: pad_yaw,
            handstand_cmd: self.handstand_cmd,
            sample_us: now_us,
        };

        // Physical remote preemption & rising-edge closed-loop actions (highest priority on real activity)
        if pad.active {
            if pad.h_enabled == Some(true)
                && self.remote_loss_shutdown_ticks.is_some()
                && self.safety.motor_output_enabled()
                && matches!(self.fsm, FsmState::Walking | FsmState::Standing)
            {
                self.remote_loss_shutdown_ticks = None;
                self.remote_loss_settle_ticks = 0;
                self.prev_yunzhuo_h = Some(true);
                tracing::info!(
                    fsm = ?self.fsm,
                    "YunZhuo signal recovered during safe brake; resuming control"
                );
            }
            if let Some(h) = pad.h_enabled {
                if !h {
                    self.yunzhuo_h_saw_low = true;
                    if self.prev_yunzhuo_h == Some(true)
                        || self.remote_loss_shutdown_ticks.is_some()
                    {
                        tracing::info!(
                            "YunZhuo H falling edge -> releasing control and disabling motors"
                        );
                        self.arbiter.release_yunzhuo();
                        if let Err(err) = self.disable_motors(false) {
                            tracing::warn!(error = %err, "YunZhuo H disable_motors failed");
                        }
                    }
                } else if self.prev_yunzhuo_h.is_none() {
                    tracing::warn!(
                        "YunZhuo connected with H already high; toggle H low then high to enable motors"
                    );
                } else if self.prev_yunzhuo_h == Some(false) && self.yunzhuo_h_saw_low {
                    if self.safety.motor_output_enabled() {
                        tracing::info!(
                            fsm = ?self.fsm,
                            "YunZhuo H rising edge (motors already enabled; staying in current state)"
                        );
                    } else {
                        tracing::info!(
                            delegated = sticks_delegated,
                            "YunZhuo H rising edge -> enabling motors"
                        );
                        if !sticks_delegated {
                            self.arbiter.preempt_yunzhuo(now_us);
                        }
                        if let Err(err) = self.enable_motors() {
                            tracing::warn!(error = %err, "YunZhuo H enable_motors refused");
                        }
                    }
                }
                self.prev_yunzhuo_h = Some(h);
            } else {
                self.prev_yunzhuo_h = None;
                self.yunzhuo_h_saw_low = false;
            }

            let rising_l1 = pad.l1 && !self.prev_pad_l1;
            let rising_l2 = pad.l2 && !self.prev_pad_l2;
            let rising_r1 = pad.r1 && !self.prev_pad_r1;
            let rising_r2 = pad.r2 && !self.prev_pad_r2;
            let rising_red = pad.damp_btn && !self.prev_pad_red;
            self.prev_pad_l1 = pad.l1;
            self.prev_pad_l2 = pad.l2;
            self.prev_pad_r1 = pad.r1;
            self.prev_pad_r2 = pad.r2;
            self.prev_pad_red = pad.damp_btn;

            let r1_jump_trigger = !jump_active && rising_r1 && jump_available;
            let r2_handstand_toggle =
                !jump_active && rising_r2 && (hs_spec.is_some() || bj_spec.is_some());
            let red_estop_active = pad.damp_btn
                && (rising_red
                    || self.safety.motor_output_enabled()
                    || self.safety.latched_fault().is_some()
                    || self.recovery.selected()
                    || self.external.active);
            let stand_up_button = if jump_active {
                None
            } else if rising_l1 {
                Some("L1")
            } else if rising_r1 && !jump_available {
                Some("R1")
            } else {
                None
            };
            let remote_action = red_estop_active
                || (!jump_active
                    && (rising_l1
                        || rising_l2
                        || stand_up_button.is_some()
                        || r1_jump_trigger
                        || r2_handstand_toggle
                        || stick_active));

            if stick_active && self.pending_walk_stand_up.take().is_some() {
                tracing::info!(
                    "Pending walk StandUp cancelled — controller command resumed before robot settled"
                );
            }

            if !sticks_delegated && remote_action && !red_estop_active {
                self.arbiter.preempt_yunzhuo(now_us);
            }
            if red_estop_active {
                // Match legacy Dart `real_control_dog.dart:487-496`:
                // Red button is an instant hardware E-stop: immediately disables motors with
                // `clear_errors = true`, clears latched safety faults, aborts Recovery/External,
                // and requires cycling H low -> high before re-enabling.
                tracing::warn!(
                    fsm = ?self.fsm,
                    "YunZhuo RED E-STOP -> immediate disable_motors(clear_errors=true) & fault clear"
                );
                if let Err(err) = self.clear_motor_fault() {
                    tracing::warn!(error = %err, "Red E-stop clear_motor_fault failed");
                }
                if pad.h_enabled.is_some() {
                    self.yunzhuo_h_saw_low = false;
                }
            } else if jump_active {
                // Ignore L1/L2/R1/R2/stick inputs while executing an active flip; E-stop and H remain active.
            } else if r1_jump_trigger {
                match self.trigger_jump(now_us, false) {
                    Ok(policy_name) => {
                        self.arbiter.preempt_yunzhuo(now_us);
                        tracing::info!(
                            policy = %policy_name,
                            "YunZhuo R1 -> jump triggered"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "YunZhuo R1 jump trigger refused");
                    }
                }
            } else if let Some(button) = stand_up_button {
                if self.fsm == FsmState::Walking {
                    self.request_walk_stand_up_after_settle(button, stick_active);
                } else if self.fsm == FsmState::Grounded
                    || (self.fsm == FsmState::Transitioning
                        && matches!(self.transition_task, Some(TransitionTask::Gesture(_))))
                {
                    if let Err(err) = self.stand_up() {
                        tracing::warn!(error = %err, fsm = ?self.fsm, button, "YunZhuo stand_up refused");
                    }
                }
            } else if rising_l2
                && (self.fsm == FsmState::Standing
                    || self.fsm == FsmState::Walking
                    || (self.fsm == FsmState::Transitioning
                        && matches!(
                            self.transition_task,
                            Some(TransitionTask::StandUp { .. } | TransitionTask::Gesture(_))
                        )))
            {
                if let Err(err) = self.sit_down() {
                    tracing::warn!(error = %err, "YunZhuo L2 sit_down refused");
                }
            } else {
                if rising_r2 {
                    if let Some(_bj) = bj_spec {
                        match self.trigger_broadjump(pad_vx, pad_vy, now_us) {
                            Ok(st) => {
                                self.arbiter.preempt_yunzhuo(now_us);
                                tracing::info!(
                                    dx = format_args!("{:.2}", st.cmd_dx),
                                    dy = format_args!("{:.2}", st.cmd_dy),
                                    settle_ticks = st.pending_settle_ticks,
                                    "YunZhuo R2 -> broadjump triggered"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "YunZhuo R2 broadjump trigger refused");
                            }
                        }
                    } else if hs_spec.is_none() {
                        tracing::info!(
                            profile = self.policies.active_name(),
                            "YunZhuo R2 ignored (active policy has no handstand/broadjump capability)"
                        );
                    } else if self.fsm == FsmState::Standing && self.safety.motor_output_enabled() {
                        if let Some(pkg) = self.policies.active_mut() {
                            pkg.reset();
                        }
                        self.walk_entry_pose = self.last_commanded_pose.discard_wheels();
                        self.walk_entry_frame = 0;
                        self.ramped_walk_cmd = WalkCommand::default();
                        self.handstand_ramped_yaw = 0.0;
                        self.force_wheel_stop = false;
                        self.handstand_cmd = true;
                        self.fsm = FsmState::Walking;
                        self.arbiter.preempt_yunzhuo(now_us);
                        let next_yaw_max =
                            self.effective_yaw_limit(lim, self.speed_mode, self.handstand_cmd);
                        pad_yaw = Self::shape_yunzhuo_yaw(pad.rx, lim, hs_spec, next_yaw_max);
                        self.latest_remote_snapshot.yaw_rps = pad_yaw;
                        self.latest_remote_snapshot.handstand_cmd = self.handstand_cmd;
                        tracing::info!(
                            delegated = sticks_delegated,
                            "YunZhuo R2 -> entered Walking with handstand=ON"
                        );
                    } else if self.fsm == FsmState::Walking {
                        self.handstand_cmd = !self.handstand_cmd;
                        self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, self.speed_mode);
                        self.arbiter.preempt_yunzhuo(now_us);
                        let next_yaw_max =
                            self.effective_yaw_limit(lim, self.speed_mode, self.handstand_cmd);
                        pad_yaw = Self::shape_yunzhuo_yaw(pad.rx, lim, hs_spec, next_yaw_max);
                        self.latest_remote_snapshot.yaw_rps = pad_yaw;
                        self.latest_remote_snapshot.handstand_cmd = self.handstand_cmd;
                        tracing::info!(
                            handstand = self.handstand_cmd,
                            delegated = sticks_delegated,
                            "YunZhuo R2 -> handstand toggled"
                        );
                    } else {
                        tracing::info!(
                            fsm = ?self.fsm,
                            motor_output_enabled = self.safety.motor_output_enabled(),
                            "YunZhuo R2 ignored (stand up first before toggling handstand)"
                        );
                    }
                }
                if !sticks_delegated
                    && (self.fsm == FsmState::Standing
                        || self.fsm == FsmState::Walking
                        || (self.fsm == FsmState::Transitioning
                            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)))
                            && stick_active))
                    && (stick_active || self.arbiter.owner() == ControlOwner::Yunzhuo)
                {
                    let _ = self.set_walk_velocity(WalkCommand {
                        vx: pad_vx,
                        vy: pad_vy,
                        yaw: pad_yaw,
                    });
                }
            }
        } else {
            // Losing an active YunZhuo link (>500ms watchdog or disconnect) while H was high:
            // actively brake wheels and gracefully SitDown before disabling motors instead of dropping mid-walk.
            // Never disrupt an active gRPC session when an idle (H=false) receiver disconnects.
            if self.prev_yunzhuo_h == Some(true) {
                self.arbiter.release_yunzhuo();
                self.cancel_broadjump("remote_lost");
                self.walk_cmd = WalkCommand::default();
                self.handstand_cmd = false;
                self.handstand_ramped_yaw = 0.0;
                self.prev_yunzhuo_h = None;
                self.yunzhuo_h_saw_low = false;
                if self.fsm == FsmState::Grounded || !self.safety.motor_output_enabled() {
                    tracing::warn!(
                        fsm = ?self.fsm,
                        "YunZhuo signal lost (>500ms) while Grounded/disabled; ensuring motors disabled"
                    );
                    if let Err(err) = self.disable_motors(false) {
                        tracing::warn!(error = %err, "YunZhuo loss disable_motors failed");
                    }
                } else {
                    tracing::warn!(
                        fsm = ?self.fsm,
                        "YunZhuo signal lost (>500ms) while H was active; braking to graceful SitDown before disabling motors"
                    );
                    self.remote_loss_shutdown_ticks = Some(0);
                    self.remote_loss_settle_ticks = 0;
                }
            } else if self.arbiter.owner() == ControlOwner::Yunzhuo {
                tracing::warn!(
                    fsm = ?self.fsm,
                    "Remote input lost (>500ms) while owning ControlArbiter; hard-stopping"
                );
                if self.fsm == FsmState::Walking {
                    self.walk_cmd = WalkCommand::default();
                    self.force_wheel_stop = true;
                }
                self.cancel_broadjump("remote_lost");
                self.arbiter.release_yunzhuo();
            }
            self.prev_pad_l1 = false;
            self.prev_pad_l2 = false;
            self.prev_pad_r1 = false;
            self.prev_pad_r2 = false;
            self.prev_pad_red = false;
            self.handstand_cmd = false;
            self.handstand_ramped_yaw = 0.0;
            self.prev_yunzhuo_h = None;
            self.yunzhuo_h_saw_low = false;
            self.pending_walk_stand_up = None;
            self.jump_armed_until_us = 0;
        }
        // Match legacy Dart `ControlArbiter`: ownership expiry only releases owner and
        // zeroes stale velocity commands; it never sets `force_wheel_stop` (reserved for
        // real hardware link-loss `hardStopDog`), so zero-command wheel balance follows
        // the active profile's `forceZeroWheelOnStop` policy (e.g. `flat_w5` = false).
        if self.arbiter.expire_if_needed(now_us) && self.fsm == FsmState::Walking {
            self.walk_cmd = WalkCommand::default();
        }

        self.tick_counter = self.tick_counter.wrapping_add(1);
        let prev_action = self.last_commanded_pose;

        // 1. External 200Hz MIT mode
        if self.fsm == FsmState::External {
            if now_us >= self.external.expires_us {
                let _ = self.external_exit();
                if is_policy_tick {
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        JointVec16::zero(),
                        JointVec16::zero(),
                        Vec::new(),
                    );
                }
                return;
            }
            if let Some(cmd) = self.external.latest_cmd {
                let (pose, kp, kd) = Self::extract_cmd_vectors(&cmd);
                let _ = self.dispatch_mit_checked(&proprio, now_us, None, &cmd);
                if is_policy_tick {
                    self.last_commanded_pose = pose;
                    self.record_history(now_us, &proprio, prev_action, pose, kp, kd, Vec::new());
                } else {
                    self.last_commanded_kp = kp;
                    self.last_commanded_kd = kd;
                }
            } else if is_policy_tick {
                self.record_history(
                    now_us,
                    &proprio,
                    prev_action,
                    self.last_commanded_pose,
                    JointVec16::zero(),
                    JointVec16::zero(),
                    Vec::new(),
                );
            }
            return;
        }

        // 2. Recovery 50Hz mode
        if self.recovery.selected() {
            self.fsm = FsmState::Recovery;
            if is_policy_tick {
                let mut rec_recorded = false;
                if let Some(rec_name) = self.recovery.policy_name().map(str::to_owned) {
                    if let Some(pkg) = self.policies.get_mut(&rec_name) {
                        match self.recovery.tick(&proprio, pkg, now_us) {
                            Ok(Some(cmd)) => {
                                let (pose, kp, kd) = Self::extract_cmd_vectors(&cmd);
                                self.last_commanded_pose = pose;
                                let _ = self.dispatch_mit_checked(&proprio, now_us, None, &cmd);
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    pose,
                                    kp,
                                    kd,
                                    Vec::new(),
                                );
                                rec_recorded = true;
                            }
                            Ok(None) => {}
                            Err(_) => {
                                let _ = self.safety.disable_motors(self.hal.as_mut(), false);
                            }
                        }
                    }
                }
                if !rec_recorded {
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        JointVec16::zero(),
                        JointVec16::zero(),
                        Vec::new(),
                    );
                }
            }
            return;
        } else if self.fsm == FsmState::Recovery {
            self.fsm = FsmState::Grounded;
        }

        // 2.5. 200Hz MotionJump & StanceFlip trapezoidal wheel integration & peak telemetry tracking
        if let Some(TransitionTask::StanceFlip {
            wheel_q_rel,
            prev_wheel_dq,
            last_tick_us,
            ..
        }) = &mut self.transition_task
        {
            let dt_s = if *last_tick_us > 0 {
                ((now_us.saturating_sub(*last_tick_us)) as f64 * 1e-6).clamp(0.0, 0.02)
            } else {
                0.0
            };
            *last_tick_us = now_us;
            if dt_s > 0.0 {
                for w in 0..4 {
                    let dq_raw = proprio.joints[WHEEL_START_INDEX + w].dq;
                    let dq = if dq_raw.is_finite() { dq_raw } else { 0.0 };
                    wheel_q_rel[w] += 0.5 * (prev_wheel_dq[w] + dq) * dt_s;
                    prev_wheel_dq[w] = dq;
                }
            }
        }
        if let Some(TransitionTask::MotionJump {
            wheel_q_rel,
            prev_wheel_dq,
            last_tick_us,
            gyro_gravity,
            prev_gyro_rad_s,
            gyro_low_rate_hold_s,
            peak_leg_tau_nm,
            peak_wheel_tau_nm,
            min_upright_cos,
            ..
        }) = &mut self.transition_task
        {
            let dt_s = if *last_tick_us > 0 {
                ((now_us.saturating_sub(*last_tick_us)) as f64 * 1e-6).clamp(0.0, 0.02)
            } else {
                0.0
            };
            *last_tick_us = now_us;
            if dt_s > 0.0 {
                for w in 0..4 {
                    let dq_raw = proprio.joints[WHEEL_START_INDEX + w].dq;
                    let dq = if dq_raw.is_finite() { dq_raw } else { 0.0 };
                    wheel_q_rel[w] += 0.5 * (prev_wheel_dq[w] + dq) * dt_s;
                    prev_wheel_dq[w] = dq;
                }
                let g_now: [f64; 3] = std::array::from_fn(|k| {
                    let v = proprio.imu.gyro_rad_s[k];
                    if v.is_finite() {
                        v
                    } else {
                        0.0
                    }
                });
                *gyro_gravity = doso_policy::step_gyro_gravity(
                    *gyro_gravity,
                    *prev_gyro_rad_s,
                    g_now,
                    proprio.imu.projected_gravity,
                    dt_s,
                    gyro_low_rate_hold_s,
                );
                *prev_gyro_rad_s = g_now;
            }
            for j in &proprio.joints[..WHEEL_START_INDEX] {
                if j.tau.is_finite() {
                    *peak_leg_tau_nm = peak_leg_tau_nm.max(j.tau.abs());
                }
            }
            for j in &proprio.joints[WHEEL_START_INDEX..NUM_JOINTS] {
                if j.tau.is_finite() {
                    *peak_wheel_tau_nm = peak_wheel_tau_nm.max(j.tau.abs());
                }
            }
            let uc = -proprio.imu.projected_gravity[2];
            if uc.is_finite() {
                *min_upright_cos = min_upright_cos.min(uc);
            }
        }

        if !is_policy_tick {
            if self.safety.motor_output_enabled() {
                if let Some(TransitionTask::StanceFlip {
                    controller,
                    wheel_q_rel,
                    started: true,
                    ..
                }) = &self.transition_task
                {
                    let cmd = controller.build_mit_cmd(wheel_q_rel);
                    let _ = self.dispatch_mit_checked(&proprio, now_us, None, &cmd);
                    return;
                }
                if let Some(TransitionTask::MotionJump {
                    step,
                    in_blend: false,
                    wheel_q_rel,
                    wheel_q_des,
                    wheel_virtual_kp,
                    wheel_kd,
                    peak_leg_tau_nm,
                    peak_wheel_tau_nm,
                    min_upright_cos,
                    ..
                }) = &self.transition_task
                {
                    if *step > 0 {
                        if let Some((mut cmd, _)) = self.last_active_mit {
                            let trace_step = *step as u16;
                            let wheel_q_rel = *wheel_q_rel;
                            let wheel_q_des = *wheel_q_des;
                            let wheel_virtual_kp = *wheel_virtual_kp;
                            let wheel_kd = *wheel_kd;
                            let metrics = (*peak_leg_tau_nm, *peak_wheel_tau_nm, *min_upright_cos);
                            for w in 0..4 {
                                let kd_w = wheel_kd[w].max(1e-3);
                                let dq_cmd = (wheel_virtual_kp * (wheel_q_des[w] - wheel_q_rel[w])
                                    / kd_w)
                                    .clamp(-44.0, 44.0);
                                cmd.0[WHEEL_START_INDEX + w] =
                                    MitTarget::wheel_vel(dq_cmd, wheel_kd[w]);
                            }
                            let mut trace_q_des = std::array::from_fn(|i| cmd.0[i].q);
                            trace_q_des[WHEEL_START_INDEX..NUM_JOINTS]
                                .copy_from_slice(&wheel_q_des);
                            self.record_jump_trace_sample(
                                now_us,
                                &proprio,
                                trace_step,
                                false,
                                trace_q_des,
                            );
                            if let Err(reason) =
                                self.dispatch_mit_checked(&proprio, now_us, None, &cmd)
                            {
                                self.set_last_jump_summary(
                                    now_us,
                                    metrics,
                                    &format!("safety_trip:{reason:?}"),
                                );
                            }
                        }
                        return;
                    }
                }
                if let Some((cmd, mode)) = self.last_active_mit {
                    match mode {
                        MitDispatchMode::ProtectiveDamp => {
                            let _ = self.dispatch_protective_damp_checked(&proprio, now_us, &cmd);
                        }
                        MitDispatchMode::Normal { leg_bounds } => {
                            let b_ref = leg_bounds.as_ref().map(|(lo, hi)| (lo, hi));
                            let _ = self.dispatch_mit_checked(&proprio, now_us, b_ref, &cmd);
                        }
                        MitDispatchMode::Gesture => {
                            let _ = self.dispatch_gesture_checked(&proprio, now_us, &cmd);
                        }
                    }
                }
            }
            return;
        }

        // 3. 50Hz Built-in FSM transitions & Locomotion
        self.tick_low_voltage_protection(&proprio);
        self.tick_remote_loss_shutdown(&proprio);
        self.update_jump_stable_ticks(&proprio);
        let rising_fast = matches!(
            self.transition_task,
            Some(TransitionTask::HeightRiseThenSit { .. })
                | Some(TransitionTask::ProfileSwitch {
                    rising_to_dock: true,
                    ..
                })
        );
        let bh_cmd = if rising_fast {
            self.height
                .tick_height_with_rate(0.02, HEIGHT_DOCK_RISE_RATE_MPS)
        } else {
            self.height.tick_height(0.02)
        };
        let (stand_kp, stand_kd) = self.active_stand_gains();
        let (infer_kp, infer_kd) = self.active_infer_gains();

        match self.fsm {
            FsmState::Grounded => {
                if self.safety.motor_output_enabled() {
                    if self.grounded_hold_pose.is_none()
                        && proprio.online_mask() == 0xFFFF
                        && proprio.imu.online
                    {
                        let hold = proprio.positions().discard_wheels();
                        self.grounded_hold_pose = Some(hold);
                        tracing::info!(
                            thigh = format_args!(
                                "[{:.3},{:.3},{:.3},{:.3}]",
                                hold.0[1], hold.0[4], hold.0[7], hold.0[10]
                            ),
                            "Grounded hold latched: 12 leg joints fixed, wheel targets zero"
                        );
                    }
                    if let Some(hold) = self.grounded_hold_pose {
                        self.last_commanded_pose = hold;
                        let cmd = MitCmd16::from_action_and_gains(&hold, &stand_kp, &stand_kd);
                        let _ = self.dispatch_mit_checked(&proprio, now_us, None, &cmd);
                        self.record_history(
                            now_us,
                            &proprio,
                            prev_action,
                            hold,
                            stand_kp,
                            stand_kd,
                            Vec::new(),
                        );
                    } else {
                        self.record_history(
                            now_us,
                            &proprio,
                            prev_action,
                            self.last_commanded_pose,
                            JointVec16::zero(),
                            JointVec16::zero(),
                            Vec::new(),
                        );
                    }
                } else {
                    self.last_active_mit = None;
                    if self.grounded_hold_pose.take().is_some() {
                        tracing::info!("Grounded hold released: motor output disabled");
                    }
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        JointVec16::zero(),
                        JointVec16::zero(),
                        Vec::new(),
                    );
                }
            }
            FsmState::Transitioning | FsmState::Damping => {
                if let Some(mut task) = self.transition_task.take() {
                    match &mut task {
                        TransitionTask::StandUp {
                            start,
                            target,
                            step,
                            total,
                            pending_sit_down,
                            pending_stance_flip_to,
                        } => {
                            let t = if *total == 0 {
                                1.0
                            } else {
                                (*step as f64 / *total as f64).clamp(0.0, 1.0)
                            };
                            let pose = JointVec16::lerp(start, target, t).discard_wheels();
                            self.last_commanded_pose = pose;
                            let cmd = MitCmd16::from_action_and_gains(&pose, &stand_kp, &stand_kd);
                            if self
                                .dispatch_mit_checked(&proprio, now_us, None, &cmd)
                                .is_ok()
                            {
                                self.maybe_log_trace10(&proprio, &pose, &stand_kp, &stand_kd);
                                if *step >= *total {
                                    if *pending_sit_down {
                                        let sit_start = proprio.positions().discard_wheels();
                                        if is_all_elbow_pose(&sit_start.0)
                                            || is_all_elbow_pose(&pose.0)
                                        {
                                            // Always flip All-Elbow -> X on 4 wheels BEFORE sitting down to [0;12]!
                                            let active_name =
                                                self.policies.active_name().to_string();
                                            self.begin_stance_flip(
                                                active_name,
                                                StanceDirection::ElbowToX,
                                                pose,
                                                stand_kp,
                                                stand_kd,
                                                true,
                                            );
                                        } else if let Some(kinematics) = self
                                            .policies
                                            .active()
                                            .map(|pkg| pkg.graph.manifest().kinematics.clone())
                                        {
                                            let sit_target = JointVec16(kinematics.sitting_pose)
                                                .discard_wheels();
                                            self.begin_sit_down_from(
                                                sit_start,
                                                sit_target,
                                                kinematics.sit_down_counts,
                                            );
                                        } else {
                                            self.fsm = FsmState::Standing;
                                        }
                                    } else if let Some(flip_target) = pending_stance_flip_to.take()
                                    {
                                        let dir = self
                                            .policies
                                            .get(&flip_target)
                                            .map(|p| {
                                                if is_all_elbow_pose(
                                                    &p.graph.manifest().kinematics.standing_pose,
                                                ) {
                                                    StanceDirection::XToElbow
                                                } else {
                                                    StanceDirection::ElbowToX
                                                }
                                            })
                                            .unwrap_or(StanceDirection::XToElbow);
                                        self.begin_stance_flip(
                                            flip_target,
                                            dir,
                                            pose,
                                            stand_kp,
                                            stand_kd,
                                            false,
                                        );
                                    } else {
                                        self.fsm = FsmState::Standing;
                                        tracing::info!("StandUp completed; FSM entered Standing");
                                        if self.height.supported {
                                            self.height.anchor_height(self.height.max_m);
                                            self.height.start_handover(pose, stand_kp, stand_kd);
                                        }
                                    }
                                } else {
                                    *step += 1;
                                    self.transition_task = Some(task);
                                }
                            }
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                pose,
                                stand_kp,
                                stand_kd,
                                Vec::new(),
                            );
                        }
                        TransitionTask::StanceFlip {
                            target_profile,
                            controller,
                            wheel_q_rel,
                            started,
                            pending_sit_down,
                            ..
                        } => {
                            let q12_meas: [f64; 12] = std::array::from_fn(|k| proprio.joints[k].q);
                            let pitch = pitch_from_projected_gravity(proprio.imu.projected_gravity);
                            let cmd = controller.step_50hz(0.02, &q12_meas, wheel_q_rel, pitch);
                            *started = true;
                            let (pose_vec, kp_vec, kd_vec) = Self::extract_cmd_vectors(&cmd);
                            self.last_commanded_pose = pose_vec;
                            if self
                                .dispatch_mit_checked(&proprio, now_us, None, &cmd)
                                .is_ok()
                            {
                                self.maybe_log_trace10(&proprio, &pose_vec, &kp_vec, &kd_vec);
                                if controller.is_done() {
                                    let final_pose = controller.target_standing_pose();
                                    let dir_label = controller.direction.label();
                                    let done_profile = target_profile.clone();
                                    let want_sit = *pending_sit_down;
                                    self.last_commanded_pose = final_pose;
                                    if want_sit {
                                        if is_all_elbow_pose(&final_pose.0) {
                                            // SitDown was queued during X->Elbow: immediately flip back Elbow->X then sit!
                                            self.begin_stance_flip(
                                                done_profile,
                                                StanceDirection::ElbowToX,
                                                final_pose,
                                                stand_kp,
                                                stand_kd,
                                                true,
                                            );
                                        } else {
                                            let sit_counts = self
                                                .policies
                                                .active()
                                                .map(|pkg| {
                                                    pkg.graph.manifest().kinematics.sit_down_counts
                                                })
                                                .unwrap_or(150);
                                            self.begin_sit_down_from(
                                                final_pose,
                                                leg12_to_joint16(&X_SIT_POSE),
                                                sit_counts,
                                            );
                                        }
                                    } else {
                                        self.fsm = FsmState::Standing;
                                        if self.height.supported {
                                            self.height.anchor_height(self.height.max_m);
                                            self.height
                                                .start_handover(final_pose, stand_kp, stand_kd);
                                        }
                                        tracing::info!(
                                            profile = %done_profile,
                                            direction = dir_label,
                                            "4-wheel StanceFlip completed; FSM entered Standing"
                                        );
                                    }
                                } else {
                                    self.transition_task = Some(task);
                                }
                            }
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                pose_vec,
                                kp_vec,
                                kd_vec,
                                Vec::new(),
                            );
                        }
                        TransitionTask::SitDown {
                            start,
                            target,
                            step,
                            total,
                        } => {
                            let t = if *total == 0 {
                                1.0
                            } else {
                                (*step as f64 / *total as f64).clamp(0.0, 1.0)
                            };
                            let pose = JointVec16::lerp(start, target, t).discard_wheels();
                            self.last_commanded_pose = pose;
                            let cmd = MitCmd16::from_action_and_gains(&pose, &stand_kp, &stand_kd);
                            if self
                                .dispatch_mit_checked(&proprio, now_us, None, &cmd)
                                .is_ok()
                            {
                                self.maybe_log_trace10(&proprio, &pose, &stand_kp, &stand_kd);
                                if *step >= *total {
                                    self.fsm = FsmState::Grounded;
                                    self.grounded_hold_pose = Some(pose);
                                    tracing::info!("SitDown completed; FSM entered Grounded (motors remain enabled, holding sitting pose)");
                                } else {
                                    *step += 1;
                                    self.transition_task = Some(task);
                                }
                            }
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                pose,
                                stand_kp,
                                stand_kd,
                                Vec::new(),
                            );
                        }
                        TransitionTask::Damp {
                            entry,
                            entry_kp,
                            entry_kd,
                            tick,
                            ramp_counts,
                            settled_ticks,
                            settle_counts,
                            post_ramp_ticks,
                        } => {
                            // Match legacy Dart `GainManager.advanceDampRamp`: increment `tick`
                            // before computing `t` so tick 1 immediately steps down to 80% Kp
                            // (0.8 -> 0.6 -> 0.4 -> 0.2 -> 0.0) and settle counting only begins
                            // once Kp == 0.0.
                            *tick = tick.saturating_add(1);
                            let t = if *ramp_counts == 0 {
                                1.0
                            } else {
                                (*tick as f64 / *ramp_counts as f64).clamp(0.0, 1.0)
                            };
                            let scale = 1.0 - t;
                            let pose = if *tick < *ramp_counts {
                                *entry
                            } else {
                                proprio.positions().discard_wheels()
                            };
                            let damp_target_kd =
                                Self::build_damp_kd(&stand_kd, self.safety.config().damp_kd_wheel);
                            let kp = JointVec16(std::array::from_fn(|i| entry_kp.0[i] * scale));
                            let kd = JointVec16::lerp(entry_kd, &damp_target_kd, t);
                            self.last_commanded_pose = pose;
                            let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                            if self
                                .dispatch_protective_damp_checked(&proprio, now_us, &cmd)
                                .is_ok()
                            {
                                let mut finished = false;
                                if *tick >= *ramp_counts {
                                    *post_ramp_ticks += 1;
                                    if Self::is_proprio_stationary(&proprio) {
                                        *settled_ticks += 1;
                                    } else {
                                        *settled_ticks = 0;
                                    }
                                    let settled = *settled_ticks >= *settle_counts;
                                    let timed_out = *post_ramp_ticks >= DAMP_MAX_POST_RAMP_TICKS;
                                    if settled || timed_out {
                                        tracing::info!(
                                            settled,
                                            timed_out,
                                            settled_ticks = *settled_ticks,
                                            post_ramp_ticks = *post_ramp_ticks,
                                            "Damp finished; disabling motors and returning to Grounded"
                                        );
                                        self.fsm = FsmState::Grounded;
                                        self.last_active_mit = None;
                                        let _ =
                                            self.safety.disable_motors(self.hal.as_mut(), false);
                                        finished = true;
                                    }
                                }
                                if !finished {
                                    self.transition_task = Some(task);
                                }
                            }
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                pose,
                                kp,
                                kd,
                                Vec::new(),
                            );
                        }
                        TransitionTask::Gesture(player) => {
                            let (pose, done) = player.step();
                            let applied_pose = if done { pose.discard_wheels() } else { pose };
                            self.last_commanded_pose = applied_pose;
                            let cmd = MitCmd16::from_action_and_gains(
                                &applied_pose,
                                &stand_kp,
                                &stand_kd,
                            );
                            if self
                                .dispatch_gesture_checked(&proprio, now_us, &cmd)
                                .is_ok()
                            {
                                if done {
                                    match player.end_pose() {
                                        GesturePose::Standing => {
                                            self.fsm = FsmState::Standing;
                                            if self.height.supported {
                                                self.height.start_handover(
                                                    applied_pose,
                                                    stand_kp,
                                                    stand_kd,
                                                );
                                            }
                                        }
                                        GesturePose::Sitting | GesturePose::Lying => {
                                            self.fsm = FsmState::Grounded;
                                            self.grounded_hold_pose = Some(applied_pose);
                                        }
                                    }
                                } else {
                                    self.transition_task = Some(task);
                                }
                            } else {
                                self.fsm = FsmState::Standing;
                            }
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                applied_pose,
                                stand_kp,
                                stand_kd,
                                Vec::new(),
                            );
                        }
                        TransitionTask::ProfileSwitch {
                            target_profile,
                            settling_walk,
                            settle_ticks,
                            waited_settle_ticks,
                            rising_to_dock,
                            dock_height_m,
                            rise_ticks,
                            dock_settled_ticks,
                            entry_pose,
                            entry_kp,
                            entry_kd,
                            step,
                            total,
                        } => {
                            if *settling_walk || *rising_to_dock {
                                // Run the currently active policy at zero velocity while settling / rising smoothly.
                                let mut step_out: Option<PolicyStepTarget> = None;
                                if let Some(pkg) = self.policies.active_mut() {
                                    let manifest = pkg.graph.manifest();
                                    let bounds = (
                                        manifest.action_decode.lower_limits,
                                        manifest.action_decode.upper_limits,
                                    );
                                    let ctx = PolicyEvalContext::from_proprio(
                                        &proprio,
                                        WalkCommand::default(),
                                        bh_cmd,
                                        false,
                                    );
                                    match pkg.step(&ctx) {
                                        Ok(out) => step_out = Some((out.target_action, bounds)),
                                        Err(err) => {
                                            tracing::error!(
                                                profile = pkg.graph.manifest().name.as_str(),
                                                error = %err,
                                                "ProfileSwitch policy inference failed; entering Damping"
                                            );
                                        }
                                    }
                                }
                                if let Some((raw_target, bounds)) = step_out {
                                    let (mut pose, kp, kd) =
                                        self.height.apply_handover(raw_target, infer_kp, infer_kd);
                                    Self::clamp_pose_to_bounds(&mut pose, &bounds);
                                    self.last_commanded_pose = pose;
                                    let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                                    if self
                                        .dispatch_mit_checked(
                                            &proprio,
                                            now_us,
                                            Some((&bounds.0, &bounds.1)),
                                            &cmd,
                                        )
                                        .is_ok()
                                    {
                                        if *settling_walk {
                                            *waited_settle_ticks += 1;
                                            if Self::is_walk_settle_stationary(&proprio) {
                                                *settle_ticks += 1;
                                            } else {
                                                *settle_ticks = 0;
                                            }
                                            if *settle_ticks >= STAND_UP_SETTLE_REQUIRED_TICKS
                                                || *waited_settle_ticks
                                                    >= STAND_UP_SETTLE_TIMEOUT_TICKS
                                            {
                                                *settling_walk = false;
                                            }
                                        }
                                        if !*settling_walk && *rising_to_dock {
                                            *rise_ticks += 1;
                                            if (self.height.current_m - *dock_height_m).abs()
                                                <= 0.005
                                            {
                                                *dock_settled_ticks += 1;
                                            } else {
                                                *dock_settled_ticks = 0;
                                            }
                                            if *dock_settled_ticks >= HEIGHT_DOCK_SETTLE_TICKS
                                                || *rise_ticks >= HEIGHT_DOCK_MAX_RISE_TICKS
                                            {
                                                *rising_to_dock = false;
                                            }
                                        }
                                        if !*settling_walk && !*rising_to_dock {
                                            let next_entry_pose = pose.discard_wheels();
                                            let next_target = target_profile.clone();
                                            if self.policies.switch_active(&next_target).is_ok() {
                                                self.sync_height_spec();
                                                let new_target_stand = self
                                                    .policies
                                                    .active()
                                                    .map(|pkg| {
                                                        let sp = pkg
                                                            .graph
                                                            .manifest()
                                                            .kinematics
                                                            .standing_pose;
                                                        self.gestures.reanchor_builtins(&sp);
                                                        JointVec16(sp).discard_wheels()
                                                    })
                                                    .unwrap_or(next_entry_pose);
                                                let meas_pose =
                                                    proprio.positions().discard_wheels();
                                                if crosses_rear_knee_branch(
                                                    &meas_pose.0,
                                                    &new_target_stand.0,
                                                ) {
                                                    let dir =
                                                        if is_all_elbow_pose(&new_target_stand.0) {
                                                            StanceDirection::XToElbow
                                                        } else {
                                                            StanceDirection::ElbowToX
                                                        };
                                                    self.height.clear_handover();
                                                    self.begin_stance_flip(
                                                        next_target,
                                                        dir,
                                                        next_entry_pose,
                                                        kp,
                                                        kd,
                                                        false,
                                                    );
                                                } else if self.height.supported {
                                                    self.height.anchor_height(self.height.max_m);
                                                    self.height.start_handover(
                                                        next_entry_pose,
                                                        kp,
                                                        kd,
                                                    );
                                                    self.fsm = FsmState::Standing;
                                                    tracing::info!(
                                                        profile = %next_target,
                                                        "Online profile switch docked -> body-height handover in Standing"
                                                    );
                                                } else {
                                                    *entry_pose = next_entry_pose;
                                                    *entry_kp = kp;
                                                    *entry_kd = kd;
                                                    *step = 0;
                                                    self.transition_task = Some(task);
                                                }
                                            } else {
                                                self.fsm = FsmState::Standing;
                                            }
                                        } else {
                                            self.transition_task = Some(task);
                                        }
                                    }
                                    self.record_history(
                                        now_us,
                                        &proprio,
                                        prev_action,
                                        pose,
                                        kp,
                                        kd,
                                        Vec::new(),
                                    );
                                } else {
                                    self.enter_damp();
                                    self.record_history(
                                        now_us,
                                        &proprio,
                                        prev_action,
                                        self.last_commanded_pose,
                                        JointVec16::zero(),
                                        stand_kd,
                                        Vec::new(),
                                    );
                                }
                            } else {
                                // Phase 2: smoothstep `(entry_pose, entry_kp, entry_kd)` -> target standing `(pose, stand_kp, stand_kd)`.
                                let target_stand_pose = self
                                    .policies
                                    .active()
                                    .map(|p| {
                                        JointVec16(p.graph.manifest().kinematics.standing_pose)
                                            .discard_wheels()
                                    })
                                    .unwrap_or(*entry_pose);
                                let linear = if *total == 0 {
                                    1.0
                                } else {
                                    (*step as f64 / *total as f64).clamp(0.0, 1.0)
                                };
                                let smooth = linear * linear * (3.0 - 2.0 * linear);
                                let pose = JointVec16::lerp(entry_pose, &target_stand_pose, smooth)
                                    .discard_wheels();
                                let kp = JointVec16::lerp(entry_kp, &stand_kp, smooth);
                                let kd = JointVec16::lerp(entry_kd, &stand_kd, smooth);
                                self.last_commanded_pose = pose;
                                let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                                if self
                                    .dispatch_mit_checked(&proprio, now_us, None, &cmd)
                                    .is_ok()
                                {
                                    if *step >= *total {
                                        self.ramped_walk_cmd = WalkCommand::default();
                                        self.fsm = FsmState::Standing;
                                        tracing::info!(
                                            profile = %target_profile,
                                            "Online profile switch completed; FSM entered Standing"
                                        );
                                    } else {
                                        *step += 1;
                                        self.transition_task = Some(task);
                                    }
                                }
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    pose,
                                    kp,
                                    kd,
                                    Vec::new(),
                                );
                            }
                        }
                        TransitionTask::HeightRiseThenSit {
                            dock_height_m,
                            rise_ticks,
                            settled_ticks,
                        } => {
                            let mut step_out: Option<PolicyStepTarget> = None;
                            if let Some(pkg) = self.policies.active_mut() {
                                let manifest = pkg.graph.manifest();
                                let bounds = (
                                    manifest.action_decode.lower_limits,
                                    manifest.action_decode.upper_limits,
                                );
                                let ctx = PolicyEvalContext::from_proprio(
                                    &proprio,
                                    WalkCommand::default(),
                                    bh_cmd,
                                    false,
                                );
                                match pkg.step(&ctx) {
                                    Ok(out) => step_out = Some((out.target_action, bounds)),
                                    Err(err) => {
                                        tracing::error!(
                                            profile = pkg.graph.manifest().name.as_str(),
                                            error = %err,
                                            "HeightRiseThenSit policy inference failed; entering Damping"
                                        );
                                    }
                                }
                            }
                            if let Some((raw_target, bounds)) = step_out {
                                let (mut pose, kp, kd) =
                                    self.height.apply_handover(raw_target, infer_kp, infer_kd);
                                Self::clamp_pose_to_bounds(&mut pose, &bounds);
                                self.last_commanded_pose = pose;
                                let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                                if self
                                    .dispatch_mit_checked(
                                        &proprio,
                                        now_us,
                                        Some((&bounds.0, &bounds.1)),
                                        &cmd,
                                    )
                                    .is_ok()
                                {
                                    *rise_ticks += 1;
                                    if (self.height.current_m - *dock_height_m).abs() <= 0.005 {
                                        *settled_ticks += 1;
                                    } else {
                                        *settled_ticks = 0;
                                    }
                                    if *settled_ticks >= HEIGHT_DOCK_SETTLE_TICKS
                                        || *rise_ticks >= HEIGHT_DOCK_MAX_RISE_TICKS
                                    {
                                        if let Some(kinematics) = self
                                            .policies
                                            .active()
                                            .map(|p| p.graph.manifest().kinematics.clone())
                                        {
                                            let standing_target =
                                                JointVec16(kinematics.standing_pose)
                                                    .discard_wheels();
                                            let start = proprio.positions().discard_wheels();
                                            tracing::info!(
                                                dock_h = format_args!("{:.3}", self.height.current_m),
                                                "Body-height rise reached Standing height; anchoring Standing then SitDown"
                                            );
                                            self.begin_stand_up_from(
                                                start,
                                                standing_target,
                                                HEIGHT_SIT_STAND_BLEND_COUNTS,
                                                true,
                                            );
                                        } else {
                                            self.fsm = FsmState::Standing;
                                        }
                                    } else {
                                        self.transition_task = Some(task);
                                    }
                                }
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    pose,
                                    kp,
                                    kd,
                                    Vec::new(),
                                );
                            } else {
                                self.enter_damp();
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    self.last_commanded_pose,
                                    JointVec16::zero(),
                                    stand_kd,
                                    Vec::new(),
                                );
                            }
                        }
                        TransitionTask::MotionJump {
                            policy_name,
                            step,
                            total_policy_steps,
                            in_blend,
                            blend_step,
                            blend_total,
                            blend_entry_pose,
                            blend_entry_kp,
                            blend_entry_kd,
                            wheel_q_rel,
                            wheel_q_des,
                            wheel_virtual_kp,
                            wheel_kd,
                            landing_min_upright_cos,
                            gyro_gravity,
                            peak_leg_tau_nm,
                            peak_wheel_tau_nm,
                            min_upright_cos,
                            ..
                        } => {
                            let metrics = (*peak_leg_tau_nm, *peak_wheel_tau_nm, *min_upright_cos);
                            if !*in_blend {
                                type MotionStepData = Result<(
                                    JointVec16,
                                    JointVec16,
                                    JointVec16,
                                    JointBounds,
                                    Vec<f64>,
                                )>;
                                let mut step_data: Option<MotionStepData> = None;
                                let mut proprio_for_policy = proprio;
                                for (w, val) in wheel_q_rel.iter().enumerate() {
                                    proprio_for_policy.joints[WHEEL_START_INDEX + w].q = *val;
                                }
                                let ctx = PolicyEvalContext::from_proprio(
                                    &proprio_for_policy,
                                    WalkCommand::default(),
                                    0.0,
                                    false,
                                )
                                .with_gyro_gravity(*gyro_gravity)
                                .with_motion_frame(*step as u64);
                                if let Some(pkg) = self.policies.get_mut(policy_name.as_str()) {
                                    let manifest = pkg.graph.manifest();
                                    let jump_kp = JointVec16(manifest.gains.infer_kp);
                                    let jump_kd = JointVec16(manifest.gains.infer_kd);
                                    let bounds = (
                                        manifest.action_decode.lower_limits,
                                        manifest.action_decode.upper_limits,
                                    );
                                    step_data = Some(pkg.step(&ctx).map(|out| {
                                        let obs = pkg.graph.packed_input_f64(0).to_vec();
                                        (out.target_action, jump_kp, jump_kd, bounds, obs)
                                    }));
                                }
                                match step_data {
                                    Some(Ok((
                                        target_action,
                                        jump_kp,
                                        jump_kd,
                                        bounds,
                                        obs_vec,
                                    ))) => {
                                        let mut cmd = MitCmd16::default();
                                        for i in 0..WHEEL_START_INDEX {
                                            cmd.0[i] = MitTarget::leg_pd(
                                                target_action.0[i],
                                                jump_kp.0[i],
                                                jump_kd.0[i],
                                            );
                                        }
                                        for w in 0..4 {
                                            let q_des = target_action.0[WHEEL_START_INDEX + w];
                                            wheel_q_des[w] = q_des;
                                            let kd_w = wheel_kd[w].max(1e-3);
                                            let dq_cmd = ((*wheel_virtual_kp)
                                                * (q_des - wheel_q_rel[w])
                                                / kd_w)
                                                .clamp(-44.0, 44.0);
                                            cmd.0[WHEEL_START_INDEX + w] =
                                                MitTarget::wheel_vel(dq_cmd, wheel_kd[w]);
                                        }
                                        let (pose_vec, kp_vec, kd_vec) =
                                            Self::extract_cmd_vectors(&cmd);
                                        self.last_commanded_pose = pose_vec;
                                        self.record_jump_trace_sample(
                                            now_us,
                                            &proprio,
                                            *step as u16,
                                            false,
                                            target_action.0,
                                        );
                                        match self.dispatch_mit_checked(
                                            &proprio,
                                            now_us,
                                            Some((&bounds.0, &bounds.1)),
                                            &cmd,
                                        ) {
                                            Ok(()) => {
                                                self.maybe_log_trace10(
                                                    &proprio, &pose_vec, &kp_vec, &kd_vec,
                                                );
                                                *step += 1;
                                                if *step >= *total_policy_steps {
                                                    let upright_cos =
                                                        -proprio.imu.projected_gravity[2];
                                                    if upright_cos.is_finite()
                                                        && upright_cos >= *landing_min_upright_cos
                                                    {
                                                        *in_blend = true;
                                                        *blend_step = 0;
                                                        *blend_entry_pose =
                                                            pose_vec.discard_wheels();
                                                        *blend_entry_kp = kp_vec.discard_wheels();
                                                        *blend_entry_kd = kd_vec;
                                                        tracing::info!(
                                                            policy = %policy_name,
                                                            upright_cos = format_args!("{upright_cos:.3}"),
                                                            blend_steps = *blend_total,
                                                            "MotionJump finished upright; blending to Standing"
                                                        );
                                                        self.transition_task = Some(task);
                                                    } else {
                                                        self.set_last_jump_summary(
                                                            now_us,
                                                            metrics,
                                                            &format!(
                                                                "landed_not_upright:cos={upright_cos:.2}"
                                                            ),
                                                        );
                                                        tracing::warn!(
                                                            policy = %policy_name,
                                                            upright_cos = format_args!("{upright_cos:.3}"),
                                                            min_cos = *landing_min_upright_cos,
                                                            "MotionJump landed non-upright; entering Damping instead of Standing"
                                                        );
                                                        self.enter_damp();
                                                    }
                                                } else {
                                                    self.transition_task = Some(task);
                                                }
                                            }
                                            Err(reason) => {
                                                self.set_last_jump_summary(
                                                    now_us,
                                                    metrics,
                                                    &format!("safety_trip:{reason:?}"),
                                                );
                                            }
                                        }
                                        self.record_history(
                                            now_us,
                                            &proprio,
                                            prev_action,
                                            pose_vec,
                                            kp_vec,
                                            kd_vec,
                                            obs_vec,
                                        );
                                    }
                                    Some(Err(err)) => {
                                        self.set_last_jump_summary(
                                            now_us,
                                            metrics,
                                            &format!("inference_error:{err}"),
                                        );
                                        tracing::warn!(
                                            error = %err,
                                            "MotionJump inference failed; entering Damping"
                                        );
                                        self.enter_damp();
                                        self.record_history(
                                            now_us,
                                            &proprio,
                                            prev_action,
                                            self.last_commanded_pose,
                                            JointVec16::zero(),
                                            stand_kd,
                                            Vec::new(),
                                        );
                                    }
                                    None => {
                                        self.set_last_jump_summary(
                                            now_us,
                                            metrics,
                                            "jump_policy_missing",
                                        );
                                        tracing::warn!(
                                            policy = %policy_name,
                                            "MotionJump policy unavailable; entering Damping"
                                        );
                                        self.enter_damp();
                                        self.record_history(
                                            now_us,
                                            &proprio,
                                            prev_action,
                                            self.last_commanded_pose,
                                            JointVec16::zero(),
                                            stand_kd,
                                            Vec::new(),
                                        );
                                    }
                                }
                            } else {
                                let linear = if *blend_total == 0 {
                                    1.0
                                } else {
                                    (*blend_step as f64 / *blend_total as f64).clamp(0.0, 1.0)
                                };
                                let smooth = linear * linear * (3.0 - 2.0 * linear);
                                let target_stand_pose = self
                                    .policies
                                    .active()
                                    .map(|p| {
                                        JointVec16(p.graph.manifest().kinematics.standing_pose)
                                            .discard_wheels()
                                    })
                                    .unwrap_or(*blend_entry_pose);
                                let pose =
                                    JointVec16::lerp(blend_entry_pose, &target_stand_pose, smooth)
                                        .discard_wheels();
                                let kp = JointVec16::lerp(blend_entry_kp, &stand_kp, smooth)
                                    .discard_wheels();
                                let kd = JointVec16::lerp(blend_entry_kd, &stand_kd, smooth);
                                self.last_commanded_pose = pose;
                                let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                                self.record_jump_trace_sample(
                                    now_us,
                                    &proprio,
                                    *step as u16,
                                    true,
                                    pose.0,
                                );
                                match self.dispatch_mit_checked(&proprio, now_us, None, &cmd) {
                                    Ok(()) => {
                                        if *blend_step >= *blend_total {
                                            self.walk_cmd = WalkCommand::default();
                                            self.handstand_cmd = false;
                                            self.jump_stable_ticks = 0;
                                            self.fsm = FsmState::Standing;
                                            if self.height.supported {
                                                self.height.anchor_height(self.height.max_m);
                                                self.height
                                                    .start_handover(pose, stand_kp, stand_kd);
                                            }
                                            self.set_last_jump_summary(
                                                now_us,
                                                metrics,
                                                "completed",
                                            );
                                            tracing::info!(
                                                policy = %policy_name,
                                                peak_leg_tau_nm = format_args!("{:.1}", metrics.0),
                                                peak_wheel_tau_nm = format_args!("{:.2}", metrics.1),
                                                min_upright_cos = format_args!("{:.3}", metrics.2),
                                                "MotionJump completed and returned smoothly to Standing"
                                            );
                                        } else {
                                            *blend_step += 1;
                                            self.transition_task = Some(task);
                                        }
                                    }
                                    Err(reason) => {
                                        self.set_last_jump_summary(
                                            now_us,
                                            metrics,
                                            &format!("blend_safety_trip:{reason:?}"),
                                        );
                                    }
                                }
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    pose,
                                    kp,
                                    kd,
                                    Vec::new(),
                                );
                            }
                        }
                    }
                } else {
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        JointVec16::zero(),
                        JointVec16::zero(),
                        Vec::new(),
                    );
                }
            }
            FsmState::Standing => {
                // Keep policy history warm while holding standing pose (or running height policy if active!)
                if self.height.supported {
                    let mut height_step: Option<PolicyStepTarget> = None;
                    if let Some(pkg) = self.policies.active_mut() {
                        let manifest = pkg.graph.manifest();
                        let bounds = (
                            manifest.action_decode.lower_limits,
                            manifest.action_decode.upper_limits,
                        );
                        let ctx = PolicyEvalContext::from_proprio(
                            &proprio,
                            WalkCommand::default(),
                            bh_cmd,
                            false,
                        );
                        match pkg.step(&ctx) {
                            Ok(out) => height_step = Some((out.target_action, bounds)),
                            Err(err) => {
                                tracing::error!(
                                    profile = pkg.graph.manifest().name.as_str(),
                                    error = %err,
                                    "Body-height policy inference failed in Standing; holding last pose"
                                );
                            }
                        }
                    }
                    if let Some((raw_target, bounds)) = height_step {
                        let (mut pose, kp, kd) =
                            self.height.apply_handover(raw_target, infer_kp, infer_kd);
                        Self::clamp_pose_to_bounds(&mut pose, &bounds);
                        self.last_commanded_pose = pose;
                        let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                        let _ = self.dispatch_mit_checked(
                            &proprio,
                            now_us,
                            Some((&bounds.0, &bounds.1)),
                            &cmd,
                        );
                        self.record_history(
                            now_us,
                            &proprio,
                            prev_action,
                            pose,
                            kp,
                            kd,
                            Vec::new(),
                        );
                        return;
                    }
                }
                let pose = self.last_commanded_pose;
                let cmd = MitCmd16::from_action_and_gains(&pose, &stand_kp, &stand_kd);
                let _ = self.dispatch_mit_checked(&proprio, now_us, None, &cmd);
                self.record_history(
                    now_us,
                    &proprio,
                    prev_action,
                    pose,
                    stand_kp,
                    stand_kd,
                    Vec::new(),
                );
            }
            FsmState::Walking => {
                // Evaluate pending L1/R1 Walking -> StandUp settle guard (matching Dart
                // `real_control_dog.dart:657-729`: 300ms with wheel < 0.5 rad/s and gyro < 0.15 rad/s).
                if let Some(mut pending) = self.pending_walk_stand_up.take() {
                    if !self.walk_cmd.is_zero() {
                        tracing::info!(
                            button = pending.button,
                            "Pending walk StandUp cancelled — walk command non-zero"
                        );
                    } else {
                        pending.waited_ticks += 1;
                        if Self::is_walk_settle_stationary(&proprio) {
                            pending.stable_ticks += 1;
                        } else {
                            pending.stable_ticks = 0;
                        }
                        if pending.stable_ticks >= STAND_UP_SETTLE_REQUIRED_TICKS {
                            tracing::info!(
                                button = pending.button,
                                "{} settled -> starting fixed StandUp",
                                pending.button
                            );
                            if let Err(err) = self.stand_up() {
                                tracing::warn!(error = %err, button = pending.button, "Settled walk StandUp refused");
                            }
                        } else if pending.waited_ticks >= STAND_UP_SETTLE_TIMEOUT_TICKS {
                            tracing::warn!(
                                button = pending.button,
                                "{} standUp settle timeout (2s) — keeping ONNX zero-command balance",
                                pending.button
                            );
                        } else {
                            self.pending_walk_stand_up = Some(pending);
                        }
                    }
                }
                if self.fsm != FsmState::Walking {
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        stand_kp,
                        stand_kd,
                        Vec::new(),
                    );
                    return;
                }

                let step_dt = self
                    .policies
                    .active()
                    .map(|p| p.graph.manifest().model.step_dt_s)
                    .unwrap_or(0.02);
                let mut walk_cmd = self.walk_cmd;
                let hs_spec = self.active_handstand_spec();
                if let Some(hs) = hs_spec {
                    let lim = self.active_command_limits();
                    let cap = self.effective_yaw_limit(lim, self.speed_mode, self.handstand_cmd);
                    walk_cmd.yaw = walk_cmd.yaw.clamp(-cap, cap);
                    if hs.yaw_ramp_s > 0.0 {
                        let max_step = (cap / hs.yaw_ramp_s) * step_dt;
                        self.handstand_ramped_yaw +=
                            (walk_cmd.yaw - self.handstand_ramped_yaw).clamp(-max_step, max_step);
                        if self.handstand_ramped_yaw.abs() < 1e-9 && walk_cmd.yaw == 0.0 {
                            self.handstand_ramped_yaw = 0.0;
                        }
                        walk_cmd.yaw = self.handstand_ramped_yaw;
                    } else {
                        self.handstand_ramped_yaw = walk_cmd.yaw;
                    }
                } else {
                    self.handstand_ramped_yaw = 0.0;
                }
                if self.force_wheel_stop {
                    self.ramped_walk_cmd = WalkCommand::default();
                } else {
                    self.ramped_walk_cmd.vx = Self::slew_limit_decel(
                        self.ramped_walk_cmd.vx,
                        walk_cmd.vx,
                        WALK_CMD_MAX_DECEL_VX_MPS2 * step_dt,
                    );
                    self.ramped_walk_cmd.vy = Self::slew_limit_decel(
                        self.ramped_walk_cmd.vy,
                        walk_cmd.vy,
                        WALK_CMD_MAX_DECEL_VY_MPS2 * step_dt,
                    );
                    self.ramped_walk_cmd.yaw = if hs_spec.is_some() {
                        walk_cmd.yaw
                    } else {
                        Self::slew_limit_decel(
                            self.ramped_walk_cmd.yaw,
                            walk_cmd.yaw,
                            WALK_CMD_MAX_DECEL_YAW_RPS2 * step_dt,
                        )
                    };
                }
                let policy_walk_cmd = self.ramped_walk_cmd;
                let handstand_val = if self.handstand_cmd { 1.0 } else { 0.0 };
                let bj_cmd_vec = self.advance_broadjump_tick(now_us);
                let entry_pose = self.walk_entry_pose;
                let entry_frame = self.walk_entry_frame;
                let force_wheel_stop = self.force_wheel_stop;
                let mut bounds_opt: Option<([f64; NUM_JOINTS], [f64; NUM_JOINTS])> = None;
                let mut target_opt: Option<JointVec16> = None;
                let mut obs_vec: Vec<f64> = Vec::new();

                if let Some(pkg) = self.policies.active_mut() {
                    let manifest = pkg.graph.manifest();
                    let lower = manifest.action_decode.lower_limits;
                    let upper = manifest.action_decode.upper_limits;
                    let max_leg_delta = manifest
                        .action_decode
                        .leg_rate_limit_rad_s
                        .map(|rate| rate * manifest.model.step_dt_s);
                    bounds_opt = Some((lower, upper));
                    let ctx = PolicyEvalContext::from_proprio(
                        &proprio,
                        policy_walk_cmd,
                        bh_cmd,
                        force_wheel_stop,
                    )
                    .with_handstand_cmd(handstand_val)
                    .with_joystick_jump_cmd(bj_cmd_vec);
                    match pkg.step(&ctx) {
                        Ok(out) => {
                            obs_vec = pkg.graph.packed_input_f64(0).to_vec();
                            let mut blended =
                                blend_walk_entry(&entry_pose, &out.target_action, entry_frame, 25);
                            if let Some(max_delta) = max_leg_delta {
                                for i in 0..WHEEL_START_INDEX {
                                    let prev = self.last_commanded_pose.0[i];
                                    blended.0[i] =
                                        prev + (blended.0[i] - prev).clamp(-max_delta, max_delta);
                                }
                            }
                            for i in 0..NUM_JOINTS {
                                blended.0[i] = blended.0[i].clamp(lower[i], upper[i]);
                            }
                            if force_wheel_stop {
                                blended = blended.discard_wheels();
                            }
                            target_opt = Some(blended);
                            self.walk_entry_frame = self.walk_entry_frame.saturating_add(1);
                        }
                        Err(err) => {
                            tracing::error!(
                                profile = pkg.graph.manifest().name.as_str(),
                                error = %err,
                                "Walking policy inference failed; entering Damping"
                            );
                        }
                    }
                }

                if let Some(blended) = target_opt {
                    let (mut pose, kp, kd) =
                        self.height.apply_handover(blended, infer_kp, infer_kd);
                    if let Some(ref b) = bounds_opt {
                        Self::clamp_pose_to_bounds(&mut pose, b);
                    }
                    if force_wheel_stop {
                        pose = pose.discard_wheels();
                    }
                    self.last_commanded_pose = pose;
                    let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                    let b_ref = bounds_opt.as_ref().map(|(l, u)| (l, u));
                    if self
                        .dispatch_mit_checked(&proprio, now_us, b_ref, &cmd)
                        .is_ok()
                    {
                        self.maybe_log_trace10(&proprio, &pose, &kp, &kd);
                    }
                    self.record_history(now_us, &proprio, prev_action, pose, kp, kd, obs_vec);
                } else {
                    self.enter_damp();
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        JointVec16::zero(),
                        stand_kd,
                        Vec::new(),
                    );
                }
            }
            FsmState::External | FsmState::Recovery => {}
        }
    }

    fn maybe_log_trace10(
        &mut self,
        proprio: &ProprioFrame,
        target: &JointVec16,
        kp: &JointVec16,
        kd: &JointVec16,
    ) {
        if !self.safety.motor_output_enabled() {
            return;
        }
        let tick = self.trace_tick_counter;
        self.trace_tick_counter = self.trace_tick_counter.wrapping_add(1);
        if !tick.is_multiple_of(5) {
            return;
        }
        let j = &proprio.joints;
        let pg = proprio.imu.projected_gravity;
        tracing::info!(
            fsm = ?self.fsm,
            cmd = format_args!("{:.2},{:.2},{:.2}", self.walk_cmd.vx, self.walk_cmd.vy, self.walk_cmd.yaw),
            hs = self.handstand_cmd as u8,
            hipP = format_args!("{:.3},{:.3},{:.3},{:.3}", j[0].q, j[3].q, j[6].q, j[9].q),
            thighT = format_args!("{:.3},{:.3},{:.3},{:.3}", target.0[1], target.0[4], target.0[7], target.0[10]),
            thighP = format_args!("{:.3},{:.3},{:.3},{:.3}", j[1].q, j[4].q, j[7].q, j[10].q),
            thighTau = format_args!("{:.1},{:.1},{:.1},{:.1}", j[1].tau, j[4].tau, j[7].tau, j[10].tau),
            calfT = format_args!("{:.3},{:.3},{:.3},{:.3}", target.0[2], target.0[5], target.0[8], target.0[11]),
            calfP = format_args!("{:.3},{:.3},{:.3},{:.3}", j[2].q, j[5].q, j[8].q, j[11].q),
            wheelV = format_args!("{:.2},{:.2},{:.2},{:.2}", j[12].dq, j[13].dq, j[14].dq, j[15].dq),
            pg = format_args!("{:.3},{:.3},{:.3}", pg[0], pg[1], pg[2]),
            kp0 = format_args!("{:.1}", kp.0[0]),
            kd0 = format_args!("{:.2}", kd.0[0]),
            wkd = format_args!("{:.1}", kd.0[12]),
            "TRACE10"
        );
    }

    fn record_proprio(&mut self, proprio: ProprioFrame) {
        self.latest_proprio = proprio;
        self.has_proprio = true;
        if self.recent_proprio_ring.len() >= 500 {
            self.recent_proprio_ring.pop_front();
        }
        self.recent_proprio_ring.push_back(proprio);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_history(
        &mut self,
        now_us: u64,
        proprio: &ProprioFrame,
        action: JointVec16,
        next_action: JointVec16,
        kp: JointVec16,
        kd: JointVec16,
        observation: Vec<f64>,
    ) {
        self.last_commanded_kp = kp;
        self.last_commanded_kd = kd;
        self.latest_history = Some(HistoryFrameSnapshot {
            monotonic_us: now_us,
            gyro_rad_s: proprio.imu.gyro_rad_s,
            projected_gravity: proprio.imu.projected_gravity,
            walk_cmd: self.walk_cmd,
            joint_pos: proprio.positions(),
            joint_vel: proprio.velocities(),
            action,
            next_action,
            kp,
            kd,
            observation,
        });
        self.history_seq = self.history_seq.wrapping_add(1);
    }

    fn clamp_pose_to_bounds(pose: &mut JointVec16, bounds: &JointBounds) {
        for ((p, &lo), &hi) in pose.0.iter_mut().zip(bounds.0.iter()).zip(bounds.1.iter()) {
            *p = p.clamp(lo, hi);
        }
    }

    fn extract_cmd_vectors(cmd: &MitCmd16) -> (JointVec16, JointVec16, JointVec16) {
        let pose = JointVec16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                cmd.0[i].q
            } else {
                cmd.0[i].dq
            }
        }));
        let kp = JointVec16(std::array::from_fn(|i| cmd.0[i].kp));
        let kd = JointVec16(std::array::from_fn(|i| cmd.0[i].kd));
        (pose, kp, kd)
    }

    pub fn active_handstand_spec(&self) -> Option<doso_policy::HandstandSpec> {
        self.policies
            .active()
            .and_then(|p| p.graph.manifest().capabilities.handstand)
    }

    pub fn active_climb_spec(&self) -> Option<doso_policy::ClimbSpec> {
        self.policies
            .active()
            .and_then(|p| p.graph.manifest().capabilities.climb)
    }

    pub fn active_joystick_jump_spec(&self) -> Option<JoystickJumpSpec> {
        self.policies
            .active()
            .and_then(|p| p.graph.manifest().capabilities.joystick_jump)
    }

    pub fn is_broadjump_active(&self) -> bool {
        self.broadjump.active_step.is_some() || self.broadjump.pending_delay_ticks > 0
    }

    fn broadjump_soft_factor(active: bool, phase: f64, window: [f64; 4]) -> f64 {
        let [p0, p1, p2, p3] = window;
        if !(active
            && phase.is_finite()
            && p0 < p1
            && p1 <= p2
            && p2 < p3
            && (p0..p3).contains(&phase))
        {
            return 0.0;
        }
        if phase < p1 {
            let u = ((phase - p0) / (p1 - p0)).clamp(0.0, 1.0);
            return 0.5 * (1.0 - (std::f64::consts::PI * u).cos());
        }
        if phase <= p2 {
            return 1.0;
        }
        let u = ((phase - p2) / (p3 - p2)).clamp(0.0, 1.0);
        0.5 * (1.0 + (std::f64::consts::PI * u).cos())
    }

    fn slew_limit_decel(prev: f64, target: f64, max_step: f64) -> f64 {
        if prev.abs() > 1e-6 && (target * prev < 0.0 || target.abs() < prev.abs()) {
            let next = prev + (target - prev).clamp(-max_step, max_step);
            if target == 0.0 && next.abs() < 1e-9 {
                0.0
            } else {
                next
            }
        } else {
            target
        }
    }

    fn vbus_regen_scale(proprio: &ProprioFrame) -> f64 {
        let mut vbus_peak = 0.0_f64;
        for j in &proprio.joints {
            if j.online && j.vbus_v.is_finite() {
                let v = f64::from(j.vbus_v);
                if (20.0..=70.0).contains(&v) {
                    vbus_peak = vbus_peak.max(v);
                }
            }
        }
        if vbus_peak <= REGEN_VBUS_DERATE_START_V {
            return 1.0;
        }
        let span = (REGEN_VBUS_DERATE_END_V - REGEN_VBUS_DERATE_START_V).max(1e-3);
        let u = ((vbus_peak - REGEN_VBUS_DERATE_START_V) / span).clamp(0.0, 1.0);
        (1.0 - u * (1.0 - REGEN_VBUS_DERATE_MIN_SCALE)).clamp(REGEN_VBUS_DERATE_MIN_SCALE, 1.0)
    }

    fn apply_walking_regen_guard(
        cmd: &MitCmd16,
        proprio: &ProprioFrame,
        leg_bounds: Option<(&[f64; NUM_JOINTS], &[f64; NUM_JOINTS])>,
    ) -> MitCmd16 {
        let spec = JoystickJumpSpec {
            dynamic_landing_impedance: false,
            axis_torque_caps_nm: None,
            motor_power_cap_w: None,
            regen_power_cap_w: DEFAULT_WALK_REGEN_POWER_CAP_W,
            regen_joint_cap_w: DEFAULT_WALK_REGEN_JOINT_CAP_W,
            ..JoystickJumpSpec::default()
        };
        Self::apply_broadjump_hw_guard(cmd, proprio, spec, false, 0.0, leg_bounds)
    }

    fn apply_damp_regen_guard(cmd: &MitCmd16, proprio: &ProprioFrame) -> MitCmd16 {
        let mut out = *cmd;
        let vbus_scale = Self::vbus_regen_scale(proprio);
        let p_cap_w = DAMP_REGEN_POWER_CAP_W * vbus_scale;
        let p_jnt_cap_w = DAMP_REGEN_JOINT_CAP_W * vbus_scale;
        let mut tau = [0.0_f64; NUM_JOINTS];
        let mut p_neg = [0.0_f64; NUM_JOINTS];
        let mut p_tot = 0.0_f64;
        let mut p_max = 0.0_f64;
        for i in 0..NUM_JOINTS {
            let j = &proprio.joints[i];
            let q = if j.q.is_finite() { j.q } else { 0.0 };
            let dq = if j.dq.is_finite() { j.dq } else { 0.0 };
            let t = &out.0[i];
            let tau_i = if i < WHEEL_START_INDEX {
                t.kp * (t.q - q) - t.kd * dq
            } else {
                (t.kd * (t.dq - dq)).clamp(-17.0, 17.0)
            };
            let pn = (-tau_i * dq).max(0.0);
            tau[i] = tau_i;
            p_neg[i] = pn;
            p_tot += pn;
            if pn > p_max {
                p_max = pn;
            }
        }
        if p_tot <= p_cap_w && p_max <= p_jnt_cap_w {
            return out;
        }
        let mut scale = [1.0_f64; NUM_JOINTS];
        let mut p_after_j = 0.0_f64;
        for i in 0..NUM_JOINTS {
            if p_neg[i] > p_jnt_cap_w {
                scale[i] = (p_jnt_cap_w / p_neg[i]).clamp(0.0, 1.0);
            }
            p_after_j += p_neg[i] * scale[i];
        }
        if p_after_j > p_cap_w && p_after_j > 1e-6 {
            let g = (p_cap_w / p_after_j).clamp(0.0, 1.0);
            for i in 0..NUM_JOINTS {
                if p_neg[i] > 0.0 {
                    scale[i] *= g;
                }
            }
        }
        for i in 0..NUM_JOINTS {
            if p_neg[i] <= 0.0 || scale[i] >= 1.0 - 1e-9 {
                continue;
            }
            let j = &proprio.joints[i];
            let q = if j.q.is_finite() { j.q } else { 0.0 };
            let dq = if j.dq.is_finite() { j.dq } else { 0.0 };
            let tau_safe = tau[i] * scale[i];
            if out.0[i].kp <= 1e-3 && out.0[i].dq.abs() < 1e-6 {
                if dq.abs() > 1e-3 {
                    let kd_safe = (tau_safe.abs() / dq.abs()).clamp(0.0, out.0[i].kd);
                    if kd_safe.is_finite() {
                        out.0[i].kd = kd_safe;
                    }
                }
            } else if i < WHEEL_START_INDEX && out.0[i].kp > 1e-3 {
                out.0[i].q = (q + (tau_safe + out.0[i].kd * dq) / out.0[i].kp).clamp(-12.57, 12.57);
            } else if i >= WHEEL_START_INDEX && out.0[i].kd > 1e-3 {
                out.0[i].dq = (dq + tau_safe / out.0[i].kd).clamp(-44.0, 44.0);
            }
        }
        out
    }

    fn apply_broadjump_hw_guard(
        cmd: &MitCmd16,
        proprio: &ProprioFrame,
        spec: JoystickJumpSpec,
        bj_active: bool,
        bj_phase: f64,
        leg_bounds: Option<(&[f64; NUM_JOINTS], &[f64; NUM_JOINTS])>,
    ) -> MitCmd16 {
        let mut out = *cmd;
        if spec.dynamic_landing_impedance {
            let soft = Self::broadjump_soft_factor(bj_active, bj_phase, spec.landing_phase_window);
            if soft > 1e-6 {
                for i in 0..WHEEL_START_INDEX {
                    let axis = i % 3;
                    let base_kp = out.0[i].kp;
                    let base_kd = out.0[i].kd;
                    let target_kp = spec.landing_kp[axis];
                    let target_kd = spec.landing_kd[axis];
                    out.0[i].kp = (base_kp + soft * (target_kp - base_kp)).clamp(10.0, 200.0);
                    out.0[i].kd = (base_kd + soft * (target_kd - base_kd)).clamp(1.0, 20.0);
                }
            }
        }
        let has_axis_caps = spec.axis_torque_caps_nm.is_some();
        let axis_caps = spec.axis_torque_caps_nm.unwrap_or([120.0, 120.0, 120.0]);
        let vbus_scale = Self::vbus_regen_scale(proprio);
        let p_cap_w = spec.regen_power_cap_w * vbus_scale;
        let p_jnt_cap_w = spec.regen_joint_cap_w * vbus_scale;
        let mut tau = [0.0_f64; NUM_JOINTS];
        let mut torque_clipped = [false; NUM_JOINTS];
        let mut any_torque_clipped = false;
        let mut p_neg = [0.0_f64; NUM_JOINTS];
        let mut p_pos = [0.0_f64; NUM_JOINTS];
        let mut p_tot = 0.0_f64;
        let mut p_max = 0.0_f64;
        let mut p_pos_tot = 0.0_f64;
        for i in 0..NUM_JOINTS {
            let j = &proprio.joints[i];
            let q = if j.q.is_finite() { j.q } else { 0.0 };
            let dq = if j.dq.is_finite() { j.dq } else { 0.0 };
            let t = &out.0[i];
            let tau_i = if i < WHEEL_START_INDEX {
                let cap_i = axis_caps[i % 3];
                let raw = t.kp * (t.q - q) - t.kd * dq;
                if has_axis_caps && raw.abs() > cap_i + 1e-9 {
                    torque_clipped[i] = true;
                    any_torque_clipped = true;
                }
                raw.clamp(-cap_i, cap_i)
            } else {
                (t.kd * (t.dq - dq)).clamp(-17.0, 17.0)
            };
            let pn = (-tau_i * dq).max(0.0);
            let pp = (tau_i * dq).max(0.0);
            tau[i] = tau_i;
            p_neg[i] = pn;
            p_pos[i] = pp;
            p_tot += pn;
            p_pos_tot += pp;
            if pn > p_max {
                p_max = pn;
            }
        }
        let motor_over = spec.motor_power_cap_w.is_some_and(|cap| p_pos_tot > cap);
        if !any_torque_clipped && !motor_over && p_tot <= p_cap_w && p_max <= p_jnt_cap_w {
            return out;
        }
        let mut scale = [1.0_f64; NUM_JOINTS];
        let mut p_after_j = 0.0_f64;
        for i in 0..NUM_JOINTS {
            if p_neg[i] > p_jnt_cap_w {
                scale[i] = (p_jnt_cap_w / p_neg[i]).clamp(0.0, 1.0);
            }
            p_after_j += p_neg[i] * scale[i];
        }
        if p_after_j > p_cap_w && p_after_j > 1e-6 {
            let g = (p_cap_w / p_after_j).clamp(0.0, 1.0);
            for i in 0..NUM_JOINTS {
                if p_neg[i] > 0.0 {
                    scale[i] *= g;
                }
            }
        }
        if let Some(p_mot_cap) = spec.motor_power_cap_w {
            if p_pos_tot > p_mot_cap && p_pos_tot > 1e-6 {
                let g_mot = (p_mot_cap / p_pos_tot).clamp(0.0, 1.0);
                for i in 0..NUM_JOINTS {
                    if p_pos[i] > 0.0 {
                        scale[i] *= g_mot;
                    }
                }
            }
        }
        for i in 0..NUM_JOINTS {
            let power_scaled = (p_neg[i] > 0.0 || p_pos[i] > 0.0) && scale[i] < 1.0 - 1e-9;
            if !torque_clipped[i] && !power_scaled {
                continue;
            }
            let j = &proprio.joints[i];
            let q = if j.q.is_finite() { j.q } else { 0.0 };
            let dq = if j.dq.is_finite() { j.dq } else { 0.0 };
            let tau_safe = tau[i] * scale[i];
            if i < WHEEL_START_INDEX {
                if out.0[i].kp > 1e-3 {
                    let mut q_new = q + (tau_safe + out.0[i].kd * dq) / out.0[i].kp;
                    if let Some((low, high)) = leg_bounds {
                        let q_clamped = q_new.clamp(low[i], high[i]);
                        if p_neg[i] > 0.0 && (q_clamped - q_new).abs() > 1e-9 && dq.abs() > 1e-3 {
                            // Exact MIT torque recovery on regen joints when q_des saturates against leg_bounds:
                            // solve kp*(q_clamped - q) - kd_new*dq = tau_safe -> kd_new = (tau_spring - tau_safe) / dq.
                            let tau_spring = out.0[i].kp * (q_clamped - q);
                            let kd_exact = (tau_spring - tau_safe) / dq;
                            if kd_exact.is_finite() {
                                out.0[i].kd = kd_exact.clamp(0.0, out.0[i].kd);
                            }
                        }
                        q_new = q_clamped;
                    } else {
                        q_new = q_new.clamp(-12.57, 12.57);
                    }
                    out.0[i].q = q_new;
                }
            } else if out.0[i].kd > 1e-3 {
                let (dq_lo, dq_hi) = leg_bounds
                    .map(|(low, high)| (low[i].max(-44.0), high[i].min(44.0)))
                    .unwrap_or((-44.0, 44.0));
                let dq_new = dq + tau_safe / out.0[i].kd;
                let dq_clamped = if dq_lo <= dq_hi {
                    dq_new.clamp(dq_lo, dq_hi)
                } else {
                    dq_new.clamp(-44.0, 44.0)
                };
                if p_neg[i] > 0.0
                    && (dq_clamped - dq_new).abs() > 1e-9
                    && (dq_clamped - dq).abs() > 1e-3
                {
                    let kd_exact = tau_safe / (dq_clamped - dq);
                    if kd_exact.is_finite() {
                        out.0[i].kd = kd_exact.clamp(0.0, out.0[i].kd);
                    }
                }
                out.0[i].dq = dq_clamped;
            }
        }
        out
    }

    #[cfg(test)]
    fn apply_broadjump_regen_limiter(
        cmd: &MitCmd16,
        proprio: &ProprioFrame,
        p_cap_w: f64,
        p_jnt_cap_w: f64,
    ) -> MitCmd16 {
        let spec = JoystickJumpSpec {
            regen_power_cap_w: p_cap_w,
            regen_joint_cap_w: p_jnt_cap_w,
            ..JoystickJumpSpec::default()
        };
        Self::apply_broadjump_hw_guard(cmd, proprio, spec, false, 0.0, None)
    }

    fn finalize_broadjump_trace(&mut self, outcome: &str) {
        self.hal.set_vbus_high_rate(false);
        if self.jump_trace.is_empty() {
            return;
        }
        let trace_samples = self.jump_trace.len();
        let vbus_max_v = self
            .jump_trace
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.vbus_max));
        let peak_regen_w = self
            .jump_trace
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.p_regen_w));
        tracing::info!(
            outcome = %outcome,
            trace_samples,
            vbus_max_v = format_args!("{vbus_max_v:.2}"),
            peak_regen_w = format_args!("{peak_regen_w:.1}"),
            "Broadjump 200Hz vbus/regen blackbox finalized"
        );
        #[cfg(not(test))]
        {
            let samples = std::mem::replace(
                &mut self.jump_trace,
                Vec::with_capacity(JUMP_TRACE_CAPACITY),
            );
            std::thread::spawn(move || write_jump_trace_csv(samples));
        }
    }

    fn cancel_broadjump(&mut self, reason: &str) {
        if self.broadjump.active_step.is_some() || self.broadjump.pending_delay_ticks > 0 {
            self.broadjump.active_step = None;
            self.broadjump.pending_delay_ticks = 0;
            self.broadjump.last_outcome = format!("cancelled:{reason}");
            self.finalize_broadjump_trace(&format!("broadjump_cancelled:{reason}"));
        }
    }

    fn clamp_broadjump_xy(spec: JoystickJumpSpec, dx: f64, dy: f64) -> (f64, f64) {
        let mut x = if dx.is_finite() { dx } else { 0.0 };
        let mut y = if dy.is_finite() { dy } else { 0.0 };
        let mx = spec.max_dx_m.max(0.0);
        let my = spec.max_dy_m.max(0.0);
        // Rolling-cruise mid-run leap policies (`runjump`):
        // x is forward cruise speed [0, mx] (no reverse leap), y is lateral lane shift [-min(my,0.20), +min(my,0.20)].
        if spec.is_rolling_cruise() {
            let ym = my.min(0.20);
            return (x.clamp(0.0, mx), y.clamp(-ym, ym));
        }
        if mx <= 1e-6 {
            x = 0.0;
        }
        if my <= 1e-6 {
            y = 0.0;
        }
        if mx > 1e-6 && my > 1e-6 {
            let norm2 = (x / mx).powi(2) + (y / my).powi(2);
            if norm2 > 1.0 {
                let inv = 1.0 / norm2.sqrt();
                x *= inv;
                y *= inv;
            }
        } else {
            x = x.clamp(-mx, mx);
            y = y.clamp(-my, my);
        }
        (x, y)
    }

    fn evaluate_broadjump_preconditions(&self, now_us: u64) -> Vec<String> {
        let mut reasons = Vec::new();
        let Some(spec) = self.active_joystick_jump_spec() else {
            reasons.push("profile_has_no_joystick_jump".to_string());
            return reasons;
        };
        if !self.safety.motor_output_enabled() {
            reasons.push("motors_disabled".to_string());
        }
        if self.safety.latched_fault().is_some() {
            reasons.push("latched_safety_fault".to_string());
        }
        if self.low_voltage_stand_lockout {
            reasons.push("low_battery_lockout".to_string());
        }
        if self.recovery.selected() || self.external.active || self.is_jump_active() {
            reasons.push("other_mode_active".to_string());
        }
        if self.fsm != FsmState::Standing && self.fsm != FsmState::Walking {
            reasons.push("fsm_not_standing_or_walking".to_string());
        }
        if self.is_broadjump_active() {
            reasons.push("broadjump_already_active".to_string());
        }
        let cooldown_us = (spec.cooldown_s * 1_000_000.0).round().max(0.0) as u64;
        if self
            .broadjump
            .last_completed_us
            .is_some_and(|t| now_us.saturating_sub(t) < cooldown_us)
        {
            reasons.push("cooldown_active".to_string());
        }
        if self.has_proprio || self.hal.name().starts_with("socketcan") {
            let p = &self.latest_proprio;
            let pg = p.imu.projected_gravity;
            if p.online_mask() != 0xFFFF {
                reasons.push("motors_offline".to_string());
            }
            if !p.imu.online {
                reasons.push("imu_offline".to_string());
            }
            if !pg.iter().all(|v| v.is_finite())
                || (-pg[2]) < spec.min_upright_cos
                || pg[1].abs() > spec.max_abs_roll_gy
            {
                reasons.push("not_level_upright".to_string());
            }
        }
        reasons
    }

    pub fn broadjump_status(&self, now_us: u64) -> BroadjumpStatusSnapshot {
        let spec_opt = self.active_joystick_jump_spec();
        let cooldown_us = spec_opt
            .map(|s| (s.cooldown_s * 1_000_000.0).round().max(0.0) as u64)
            .unwrap_or(0);
        let cooldown_remaining_ms = self
            .broadjump
            .last_completed_us
            .map(|t| cooldown_us.saturating_sub(now_us.saturating_sub(t)) / 1_000)
            .unwrap_or(0);
        let block_reasons = self.evaluate_broadjump_preconditions(now_us);
        let step = self.broadjump.active_step.unwrap_or(0);
        let total = self.broadjump.total_steps.max(1);
        let phase = if self.broadjump.active_step.is_some() {
            (step as f64 / total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        BroadjumpStatusSnapshot {
            supported: spec_opt.is_some(),
            policy_name: self.policies.active_name().to_string(),
            active: self.broadjump.active_step.is_some(),
            pending_settle_ticks: self.broadjump.pending_delay_ticks,
            step,
            total_steps: self.broadjump.total_steps,
            phase,
            cmd_dx: self.broadjump.cmd_dx,
            cmd_dy: self.broadjump.cmd_dy,
            cooldown_remaining_ms,
            ready: block_reasons.is_empty(),
            block_reasons,
            last_outcome: self.broadjump.last_outcome.clone(),
        }
    }

    pub fn trigger_broadjump(
        &mut self,
        dx: f64,
        dy: f64,
        now_us: u64,
    ) -> Result<BroadjumpStatusSnapshot> {
        let reasons = self.evaluate_broadjump_preconditions(now_us);
        if !reasons.is_empty() {
            bail!("Broadjump refused: {}", reasons.join(", "));
        }
        let spec = self
            .active_joystick_jump_spec()
            .expect("preconditions require joystick_jump capability");
        let step_dt = self
            .policies
            .active()
            .map(|p| p.graph.manifest().model.step_dt_s)
            .unwrap_or(0.02)
            .max(1e-3);
        let total_steps = (spec.duration_s / step_dt).round().max(1.0) as usize;
        let effective_dx = if spec.is_rolling_cruise()
            && dx.is_finite()
            && dx.abs() <= 1e-6
            && self.walk_cmd.vx > 0.0
        {
            self.walk_cmd.vx
        } else {
            dx
        };
        let (clamped_dx, clamped_dy) = Self::clamp_broadjump_xy(spec, effective_dx, dy);

        let delay_ticks = if self.fsm == FsmState::Standing {
            if let Some(pkg) = self.policies.active_mut() {
                pkg.reset();
            }
            self.walk_entry_pose = self.last_commanded_pose.discard_wheels();
            self.walk_entry_frame = 0;
            self.ramped_walk_cmd = WalkCommand::default();
            self.force_wheel_stop = false;
            self.fsm = FsmState::Walking;
            spec.entry_settle_ticks
        } else {
            spec.entry_settle_ticks
                .saturating_sub(self.walk_entry_frame)
        };

        self.jump_trace.clear();
        self.jump_trace_start_us = now_us;
        self.hal.set_vbus_high_rate(true);
        self.jump_armed_until_us = 0;
        self.pending_walk_stand_up = None;
        self.broadjump.cmd_dx = clamped_dx;
        self.broadjump.cmd_dy = clamped_dy;
        self.broadjump.total_steps = total_steps;
        self.broadjump.pending_delay_ticks = delay_ticks;
        if delay_ticks == 0 {
            self.broadjump.active_step = Some(0);
            self.broadjump.last_outcome = "running".to_string();
        } else {
            self.broadjump.active_step = None;
            self.broadjump.last_outcome = "settling".to_string();
        }
        tracing::info!(
            policy = self.policies.active_name(),
            dx = format_args!("{clamped_dx:.3}"),
            dy = format_args!("{clamped_dy:.3}"),
            total_steps,
            delay_ticks,
            "Joystick broadjump armed/triggered"
        );
        Ok(self.broadjump_status(now_us))
    }

    fn advance_broadjump_tick(&mut self, now_us: u64) -> [f64; 5] {
        let Some(spec) = self.active_joystick_jump_spec() else {
            return [0.0; 5];
        };
        let idle_cmd = if spec.is_rolling_cruise() {
            [
                self.walk_cmd.vx.clamp(0.0, spec.max_dx_m),
                0.0,
                0.0,
                0.0,
                0.0,
            ]
        } else {
            [0.0; 5]
        };
        if self.broadjump.pending_delay_ticks > 0 {
            self.broadjump.pending_delay_ticks -= 1;
            if self.broadjump.pending_delay_ticks == 0 {
                self.broadjump.active_step = Some(0);
                self.broadjump.last_outcome = "running".to_string();
            }
            return idle_cmd;
        }
        let Some(step) = self.broadjump.active_step else {
            return idle_cmd;
        };
        let total = self.broadjump.total_steps.max(1);
        if step >= total {
            self.broadjump.active_step = None;
            self.broadjump.last_completed_us = Some(now_us);
            self.broadjump.last_outcome = "completed".to_string();
            tracing::info!(
                dx = format_args!("{:.3}", self.broadjump.cmd_dx),
                dy = format_args!("{:.3}", self.broadjump.cmd_dy),
                "Joystick broadjump completed; returned to idle stand"
            );
            return idle_cmd;
        }
        let phase = (step as f64 / total as f64).clamp(0.0, 1.0);
        let cmd = [
            self.broadjump.cmd_dx,
            self.broadjump.cmd_dy,
            1.0,
            phase,
            (std::f64::consts::PI * phase).sin(),
        ];
        let next_step = step + 1;
        if next_step >= total {
            self.broadjump.active_step = None;
            self.broadjump.last_completed_us = Some(now_us);
            self.broadjump.last_outcome = "completed".to_string();
            self.finalize_broadjump_trace("broadjump_completed");
            tracing::info!(
                dx = format_args!("{:.3}", self.broadjump.cmd_dx),
                dy = format_args!("{:.3}", self.broadjump.cmd_dy),
                "Joystick broadjump completed; returned to idle stand"
            );
        } else {
            self.broadjump.active_step = Some(next_step);
        }
        cmd
    }

    pub fn handstand_enabled(&self) -> bool {
        self.handstand_cmd
    }

    pub fn set_handstand_cmd(&mut self, enabled: bool) -> Result<()> {
        if self.is_jump_active() {
            bail!("Handstand command refused while MotionJump is active");
        }
        if enabled && self.active_handstand_spec().is_none() {
            bail!("Active profile does not support handstand capability");
        }
        if enabled {
            self.jump_armed_until_us = 0;
            if !self.safety.motor_output_enabled() {
                bail!("Handstand requires motors to be enabled");
            }
            if self.fsm == FsmState::Standing {
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                }
                self.walk_entry_pose = self.last_commanded_pose.discard_wheels();
                self.walk_entry_frame = 0;
                self.handstand_ramped_yaw = 0.0;
                self.force_wheel_stop = false;
                self.handstand_cmd = true;
                self.fsm = FsmState::Walking;
                tracing::info!("HTTP/API -> entered Walking with handstand=ON");
                return Ok(());
            }
            if self.fsm != FsmState::Walking {
                bail!(
                    "Handstand requires Standing or Walking state (currently {:?})",
                    self.fsm
                );
            }
        }
        self.handstand_cmd = enabled;
        self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, self.speed_mode);
        tracing::info!(handstand = enabled, "HTTP/API -> handstand updated");
        Ok(())
    }

    fn jump_policy_entry(&self) -> Option<(String, &MotionJumpSpec, [f64; NUM_JOINTS])> {
        for slot in ["backflip", "jump"] {
            if let Some(name) = self.policies.slots().get(slot) {
                if let Some(pkg) = self.policies.get(name) {
                    let manifest = pkg.graph.manifest();
                    if let Some(mj) = &manifest.capabilities.motion_jump {
                        return Some((name.clone(), mj, manifest.kinematics.standing_pose));
                    }
                }
            }
        }
        let mut fallback: Option<(String, &MotionJumpSpec, [f64; NUM_JOINTS])> = None;
        for r in self.policies.reports() {
            if let Some(pkg) = self.policies.get(&r.name) {
                let manifest = pkg.graph.manifest();
                if let Some(mj) = &manifest.capabilities.motion_jump {
                    fallback = Some((r.name, mj, manifest.kinematics.standing_pose));
                    break;
                }
            }
        }
        fallback
    }

    pub fn jump_policy_name(&self) -> Option<String> {
        self.jump_policy_entry().map(|(name, _, _)| name)
    }

    pub fn is_jump_active(&self) -> bool {
        matches!(
            self.transition_task,
            Some(TransitionTask::MotionJump { .. })
        )
    }

    fn is_jump_eligible_fsm(&self) -> bool {
        self.fsm == FsmState::Standing
            || (self.fsm == FsmState::Walking && self.walk_cmd.is_zero() && !self.handstand_cmd)
    }

    fn set_last_jump_summary(&mut self, now_us: u64, metrics: (f64, f64, f64), outcome: &str) {
        self.last_jump_peak_leg_tau = metrics.0;
        self.last_jump_peak_wheel_tau = metrics.1;
        self.last_jump_min_upright_cos = metrics.2;
        self.last_jump_outcome = outcome.to_string();
        self.last_jump_completed_us = Some(now_us);
        self.hal.set_vbus_high_rate(false);
        let trace_samples = self.jump_trace.len();
        let vbus_max_v = self
            .jump_trace
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.vbus_max));
        let peak_regen_w = self
            .jump_trace
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.p_regen_w));
        tracing::info!(
            outcome = %outcome,
            trace_samples,
            vbus_max_v = format_args!("{vbus_max_v:.2}"),
            peak_regen_w = format_args!("{peak_regen_w:.1}"),
            "MotionJump summary finalized"
        );
        #[cfg(not(test))]
        if !self.jump_trace.is_empty() {
            let samples = std::mem::replace(
                &mut self.jump_trace,
                Vec::with_capacity(JUMP_TRACE_CAPACITY),
            );
            std::thread::spawn(move || write_jump_trace_csv(samples));
        }
    }

    fn record_jump_trace_sample(
        &mut self,
        now_us: u64,
        proprio: &ProprioFrame,
        step: u16,
        in_blend: bool,
        q_des: [f64; NUM_JOINTS],
    ) {
        if self.jump_trace.len() >= JUMP_TRACE_CAPACITY {
            return;
        }
        let mut vbus_min = f32::INFINITY;
        let mut vbus_max = 0.0_f32;
        let mut p_net_w = 0.0_f32;
        let mut p_regen_w = 0.0_f32;
        let mut fault_mask = 0_u16;
        let mut q = [0.0_f32; NUM_JOINTS];
        let mut dq = [0.0_f32; NUM_JOINTS];
        let mut tau = [0.0_f32; NUM_JOINTS];
        let mut q_des_f = [0.0_f32; NUM_JOINTS];
        for (i, j) in proprio.joints.iter().enumerate() {
            if j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0 {
                vbus_min = vbus_min.min(j.vbus_v);
                vbus_max = vbus_max.max(j.vbus_v);
            }
            if j.error_bits != 0 || j.fault_bits != 0 {
                fault_mask |= 1_u16 << i;
            }
            let qi = if j.q.is_finite() { j.q as f32 } else { 0.0 };
            let dqi = if j.dq.is_finite() { j.dq as f32 } else { 0.0 };
            let taui = if j.tau.is_finite() { j.tau as f32 } else { 0.0 };
            let p_i = taui * dqi;
            p_net_w += p_i;
            p_regen_w += (-p_i).max(0.0);
            q[i] = qi;
            dq[i] = dqi;
            tau[i] = taui;
            q_des_f[i] = if q_des[i].is_finite() {
                q_des[i] as f32
            } else {
                0.0
            };
        }
        if !vbus_min.is_finite() {
            vbus_min = 0.0;
        }
        self.jump_trace.push(JumpTraceSample {
            t_ms: (now_us.saturating_sub(self.jump_trace_start_us) as f64 * 1e-3) as f32,
            step,
            in_blend: u8::from(in_blend),
            vbus_min,
            vbus_max,
            p_net_w,
            p_regen_w,
            pg: [
                proprio.imu.projected_gravity[0] as f32,
                proprio.imu.projected_gravity[1] as f32,
                proprio.imu.projected_gravity[2] as f32,
            ],
            gyro: [
                proprio.imu.gyro_rad_s[0] as f32,
                proprio.imu.gyro_rad_s[1] as f32,
                proprio.imu.gyro_rad_s[2] as f32,
            ],
            q,
            dq,
            tau,
            q_des: q_des_f,
            fault_mask,
        });
    }

    fn record_jump_abort(&mut self, now_us: u64, outcome: &str) {
        if let Some(TransitionTask::MotionJump {
            peak_leg_tau_nm,
            peak_wheel_tau_nm,
            min_upright_cos,
            ..
        }) = &self.transition_task
        {
            self.set_last_jump_summary(
                now_us,
                (*peak_leg_tau_nm, *peak_wheel_tau_nm, *min_upright_cos),
                outcome,
            );
        }
    }

    fn compute_jump_preflight_metrics(
        &self,
        proprio: &ProprioFrame,
    ) -> (f64, f64, f64, f64, f64, Option<f32>, f32) {
        let stand_pose = self
            .jump_policy_entry()
            .map(|(_, _, pose)| pose)
            .or_else(|| {
                self.policies
                    .active()
                    .map(|p| p.graph.manifest().kinematics.standing_pose)
            })
            .unwrap_or([0.0; NUM_JOINTS]);
        let upright_cos = -proprio.imu.projected_gravity[2];
        let max_leg_pose_err =
            proprio.joints[..WHEEL_START_INDEX]
                .iter()
                .enumerate()
                .fold(0.0_f64, |acc, (i, j)| {
                    let err = (j.q - stand_pose[i]).abs();
                    if err.is_finite() {
                        acc.max(err)
                    } else {
                        f64::INFINITY
                    }
                });
        let max_leg_dq = proprio.joints[..WHEEL_START_INDEX]
            .iter()
            .fold(0.0_f64, |acc, j| {
                if j.dq.is_finite() {
                    acc.max(j.dq.abs())
                } else {
                    f64::INFINITY
                }
            });
        let max_wheel_dq =
            proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
                .iter()
                .fold(0.0_f64, |acc, j| {
                    if j.dq.is_finite() {
                        acc.max(j.dq.abs())
                    } else {
                        f64::INFINITY
                    }
                });
        let max_gyro = proprio.imu.gyro_rad_s.iter().fold(0.0_f64, |acc, &g| {
            if g.is_finite() {
                acc.max(g.abs())
            } else {
                f64::INFINITY
            }
        });
        let min_vbus = proprio
            .joints
            .iter()
            .filter(|j| j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0)
            .map(|j| j.vbus_v)
            .fold(None::<f32>, |acc, v| Some(acc.map_or(v, |c| c.min(v))));
        let max_temp = proprio.joints.iter().fold(0.0_f32, |acc, j| {
            if j.temp_c.is_finite() {
                acc.max(j.temp_c)
            } else {
                f32::INFINITY
            }
        });
        (
            upright_cos,
            max_leg_pose_err,
            max_leg_dq,
            max_wheel_dq,
            max_gyro,
            min_vbus,
            max_temp,
        )
    }

    fn evaluate_jump_preconditions(&self, now_us: u64) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.jump_policy_name().is_none() {
            reasons.push("no_jump_policy".to_string());
        }
        if !self.safety.motor_output_enabled() {
            reasons.push("motors_disabled".to_string());
        }
        if self.safety.latched_fault().is_some() {
            reasons.push("latched_safety_fault".to_string());
        }
        if self.low_voltage_stand_lockout {
            reasons.push("low_battery_lockout".to_string());
        }
        if self.recovery.selected() || self.external.active {
            reasons.push("recovery_or_external_active".to_string());
        }
        if self.is_jump_active() {
            reasons.push("jump_already_active".to_string());
        } else if !self.is_jump_eligible_fsm() {
            reasons.push("fsm_not_standing".to_string());
        }
        if self.handstand_cmd {
            reasons.push("handstand_active".to_string());
        }
        if self.is_broadjump_active() {
            reasons.push("broadjump_active".to_string());
        }
        if !self.walk_cmd.is_zero() {
            reasons.push("walk_cmd_nonzero".to_string());
        }
        if self.height.supported && self.height.current_m < self.height.max_m - 0.02 {
            reasons.push("height_crouched".to_string());
        }
        if self.latest_remote_snapshot.stick_active {
            reasons.push("remote_stick_active".to_string());
        }
        if self.latest_remote_snapshot.active
            && self.latest_remote_snapshot.h_enabled == Some(false)
        {
            reasons.push("remote_h_disabled".to_string());
        }
        if self
            .last_jump_completed_us
            .is_some_and(|t| now_us.saturating_sub(t) < JUMP_COOLDOWN_US)
        {
            reasons.push("cooldown_active".to_string());
        }

        if self.has_proprio || self.hal.name().starts_with("socketcan") {
            let p = &self.latest_proprio;
            let (
                upright_cos,
                max_leg_pose_err,
                max_leg_dq,
                max_wheel_dq,
                max_gyro,
                min_vbus,
                max_temp,
            ) = self.compute_jump_preflight_metrics(p);
            let max_age = self.safety.config().max_proprio_age_us;
            if p.online_mask() != 0xFFFF {
                reasons.push("motors_offline".to_string());
            }
            if !p.imu.online || now_us.saturating_sub(p.imu.timestamp_us) > max_age {
                reasons.push("imu_offline_or_stale".to_string());
            }
            if p.joints
                .iter()
                .any(|j| now_us.saturating_sub(j.last_seen_us) > max_age)
            {
                reasons.push("joint_stale".to_string());
            }
            if p.joints.iter().any(|j| {
                j.error_bits != 0 || j.fault_bits != 0 || j.status_code == 1 || j.status_code == 3
            }) {
                reasons.push("motor_error_or_status".to_string());
            }
            if !max_temp.is_finite() || max_temp > JUMP_MAX_TEMP_C {
                reasons.push("motor_overtemp_70c".to_string());
            }
            if min_vbus.is_some_and(|v| v < JUMP_MIN_VBUS_V) {
                reasons.push("low_battery_below_46_5v".to_string());
            } else if min_vbus.is_none() && self.hal.name().starts_with("socketcan") {
                reasons.push("missing_battery_voltage".to_string());
            }
            let pg = p.imu.projected_gravity;
            if !pg.iter().all(|v| v.is_finite())
                || upright_cos < JUMP_MIN_UPRIGHT_COS
                || pg[1].abs() > JUMP_MAX_ABS_ROLL_GY
            {
                reasons.push("not_level_upright".to_string());
            }
            if !max_gyro.is_finite() || max_gyro > JUMP_MAX_GYRO_RAD_S {
                reasons.push("imu_moving".to_string());
            }
            if !max_leg_dq.is_finite() || max_leg_dq > JUMP_MAX_LEG_DQ_RAD_S {
                reasons.push("legs_moving".to_string());
            }
            if !max_wheel_dq.is_finite() || max_wheel_dq > JUMP_MAX_WHEEL_DQ_RAD_S {
                reasons.push("wheels_moving".to_string());
            }
            if !max_leg_pose_err.is_finite() || max_leg_pose_err > JUMP_MAX_POSE_ERR_RAD {
                reasons.push("leg_pose_not_standing".to_string());
            }
        }
        if self.jump_stable_ticks < JUMP_REQUIRED_STABLE_TICKS {
            reasons.push("not_settled_0_5s".to_string());
        }
        reasons
    }

    fn update_jump_stable_ticks(&mut self, proprio: &ProprioFrame) {
        let can_be_ready = self.is_jump_eligible_fsm()
            && self.safety.motor_output_enabled()
            && self.safety.latched_fault().is_none()
            && !self.low_voltage_stand_lockout
            && !self.handstand_cmd
            && self.walk_cmd.is_zero()
            && !self.latest_remote_snapshot.stick_active
            && !(self.height.supported && self.height.current_m < self.height.max_m - 0.02);
        if !can_be_ready {
            self.jump_stable_ticks = 0;
            return;
        }
        if self.has_proprio || self.hal.name().starts_with("socketcan") {
            let (
                upright_cos,
                max_leg_pose_err,
                max_leg_dq,
                max_wheel_dq,
                max_gyro,
                min_vbus,
                max_temp,
            ) = self.compute_jump_preflight_metrics(proprio);
            let pg = proprio.imu.projected_gravity;
            let online_ok = proprio.online_mask() == 0xFFFF && proprio.imu.online;
            let temp_ok = max_temp.is_finite() && max_temp <= JUMP_MAX_TEMP_C;
            let vbus_ok = match min_vbus {
                Some(v) => v >= JUMP_MIN_VBUS_V,
                None => !self.hal.name().starts_with("socketcan"),
            };
            let tilt_ok = pg.iter().all(|v| v.is_finite())
                && upright_cos >= JUMP_MIN_UPRIGHT_COS
                && pg[1].abs() <= JUMP_MAX_ABS_ROLL_GY;
            let vel_ok = max_gyro.is_finite()
                && max_gyro <= JUMP_MAX_GYRO_RAD_S
                && max_leg_dq.is_finite()
                && max_leg_dq <= JUMP_MAX_LEG_DQ_RAD_S
                && max_wheel_dq.is_finite()
                && max_wheel_dq <= JUMP_MAX_WHEEL_DQ_RAD_S;
            let pose_ok = max_leg_pose_err.is_finite() && max_leg_pose_err <= JUMP_MAX_POSE_ERR_RAD;
            if online_ok && temp_ok && vbus_ok && tilt_ok && vel_ok && pose_ok {
                self.jump_stable_ticks =
                    (self.jump_stable_ticks + 1).min(JUMP_REQUIRED_STABLE_TICKS);
            } else {
                self.jump_stable_ticks = 0;
                self.jump_armed_until_us = 0;
            }
        } else {
            self.jump_stable_ticks = (self.jump_stable_ticks + 1).min(JUMP_REQUIRED_STABLE_TICKS);
        }
    }

    pub fn jump_status(&self, now_us: u64) -> JumpStatusSnapshot {
        let policy_name = self.jump_policy_name();
        let armed = self.jump_armed_until_us > now_us;
        let arm_remaining_ms = if armed {
            self.jump_armed_until_us.saturating_sub(now_us) / 1_000
        } else {
            0
        };
        let block_reasons = self.evaluate_jump_preconditions(now_us);
        let ready_for_jump = block_reasons.is_empty();
        let (
            upright_cos,
            max_leg_pose_err_rad,
            max_leg_dq,
            max_wheel_dq,
            max_gyro,
            min_vbus_v,
            max_temp_c,
        ) = self.compute_jump_preflight_metrics(&self.latest_proprio);

        let (
            active,
            step,
            total_steps,
            in_blend,
            peak_leg_tau_nm,
            peak_wheel_tau_nm,
            min_upright_cos,
        ) = match &self.transition_task {
            Some(TransitionTask::MotionJump {
                step,
                total_policy_steps,
                in_blend,
                peak_leg_tau_nm,
                peak_wheel_tau_nm,
                min_upright_cos,
                ..
            }) => (
                true,
                *step,
                *total_policy_steps,
                *in_blend,
                *peak_leg_tau_nm,
                *peak_wheel_tau_nm,
                *min_upright_cos,
            ),
            _ => (
                false,
                0,
                0,
                false,
                self.last_jump_peak_leg_tau,
                self.last_jump_peak_wheel_tau,
                self.last_jump_min_upright_cos,
            ),
        };

        JumpStatusSnapshot {
            policy_name,
            active,
            armed,
            arm_remaining_ms,
            ready_for_jump,
            block_reasons,
            stable_ticks: self.jump_stable_ticks,
            required_stable_ticks: JUMP_REQUIRED_STABLE_TICKS,
            step,
            total_steps,
            in_blend,
            upright_cos,
            max_leg_pose_err_rad,
            max_leg_dq,
            max_wheel_dq,
            max_gyro,
            min_vbus_v,
            max_temp_c,
            peak_leg_tau_nm,
            peak_wheel_tau_nm,
            min_upright_cos,
            last_outcome: self.last_jump_outcome.clone(),
        }
    }

    pub fn set_jump_armed(&mut self, armed: bool, now_us: u64) -> Result<JumpStatusSnapshot> {
        if !armed {
            self.jump_armed_until_us = 0;
            return Ok(self.jump_status(now_us));
        }
        let reasons = self.evaluate_jump_preconditions(now_us);
        if !reasons.is_empty() {
            self.jump_armed_until_us = 0;
            bail!("Jump arm refused: {}", reasons.join(", "));
        }
        self.jump_armed_until_us = now_us.saturating_add(JUMP_ARM_TTL_US);
        tracing::info!(
            ttl_ms = JUMP_ARM_TTL_US / 1_000,
            policy = self.jump_policy_name().as_deref().unwrap_or(""),
            "MotionJump ARMED after pre-jump safety verification"
        );
        Ok(self.jump_status(now_us))
    }

    pub fn trigger_jump(&mut self, now_us: u64, require_armed: bool) -> Result<String> {
        let armed = self.jump_armed_until_us > now_us;
        self.jump_armed_until_us = 0;
        if require_armed && !armed {
            bail!("Jump refused: not_armed (call POST /v1/jump/arm within 15s before triggering)");
        }
        let reasons = self.evaluate_jump_preconditions(now_us);
        if !reasons.is_empty() {
            bail!("Jump refused: {}", reasons.join(", "));
        }
        let Some((policy_name, mj_spec, _)) = self.jump_policy_entry() else {
            bail!("Jump refused: no_jump_policy");
        };
        let mj = mj_spec.clone();
        let pkg = self
            .policies
            .get_mut(&policy_name)
            .expect("jump_policy_entry guarantees policy exists");
        pkg.reset();
        let infer_kd = pkg.graph.manifest().gains.infer_kd;
        let wheel_kd = std::array::from_fn(|w| infer_kd[WHEEL_START_INDEX + w]);
        let prev_wheel_dq = std::array::from_fn(|w| {
            let dq = self.latest_proprio.joints[WHEEL_START_INDEX + w].dq;
            if dq.is_finite() {
                dq
            } else {
                0.0
            }
        });

        self.walk_cmd = WalkCommand::default();
        self.handstand_cmd = false;
        self.force_wheel_stop = false;
        self.pending_walk_stand_up = None;
        self.grounded_hold_pose = None;
        self.jump_stable_ticks = 0;
        self.last_jump_outcome = "running".to_string();
        self.jump_trace_start_us = now_us;
        self.jump_trace.clear();
        self.hal.set_vbus_high_rate(true);
        let init_pg = self.latest_proprio.imu.projected_gravity;
        let init_gyro_gravity = if init_pg.iter().all(|v| v.is_finite()) {
            let n2 = init_pg[0] * init_pg[0] + init_pg[1] * init_pg[1] + init_pg[2] * init_pg[2];
            if n2 > 1e-12 {
                let inv = 1.0 / n2.sqrt();
                [init_pg[0] * inv, init_pg[1] * inv, init_pg[2] * inv]
            } else {
                [0.0, 0.0, -1.0]
            }
        } else {
            [0.0, 0.0, -1.0]
        };
        let init_gyro_rad_s: [f64; 3] = std::array::from_fn(|k| {
            let v = self.latest_proprio.imu.gyro_rad_s[k];
            if v.is_finite() {
                v
            } else {
                0.0
            }
        });

        self.fsm = FsmState::Transitioning;
        self.transition_task = Some(TransitionTask::MotionJump {
            policy_name: policy_name.clone(),
            step: 0,
            total_policy_steps: mj.total_policy_steps,
            in_blend: false,
            blend_step: 0,
            blend_total: mj.blend_steps,
            blend_entry_pose: self.last_commanded_pose.discard_wheels(),
            blend_entry_kp: JointVec16::zero(),
            blend_entry_kd: JointVec16::zero(),
            wheel_q_rel: [0.0; 4],
            prev_wheel_dq,
            wheel_q_des: [0.0; 4],
            wheel_virtual_kp: mj.wheel_virtual_kp,
            wheel_kd,
            landing_min_upright_cos: mj.landing_min_upright_cos,
            last_tick_us: now_us,
            gyro_gravity: init_gyro_gravity,
            prev_gyro_rad_s: init_gyro_rad_s,
            gyro_low_rate_hold_s: 0.25,
            peak_leg_tau_nm: 0.0,
            peak_wheel_tau_nm: 0.0,
            min_upright_cos: -self.latest_proprio.imu.projected_gravity[2],
        });
        tracing::info!(
            policy = %policy_name,
            total_steps = mj.total_policy_steps,
            blend_steps = mj.blend_steps,
            wheel_virtual_kp = mj.wheel_virtual_kp,
            "MotionJump triggered after all pre-jump safety interlocks passed"
        );
        Ok(policy_name)
    }

    fn active_command_limits(&self) -> CommandLimitsSpec {
        self.policies
            .active()
            .map(|p| p.graph.manifest().command_limits)
            .unwrap_or_default()
    }

    fn effective_xy_limits(&self, lim: CommandLimitsSpec, mode: SpeedMode) -> (f64, f64) {
        // Body-height and JoystickJump policies are bound to their own trained velocity envelope;
        // never inflate their command_limits above policy bounds under global SpeedMode::High.
        if self.height.supported || self.active_joystick_jump_spec().is_some() {
            return (lim.vx_max, lim.vy_max);
        }
        match mode {
            SpeedMode::Normal => (lim.vx_max, lim.vy_max),
            SpeedMode::High => (lim.vx_max.max(2.5), lim.vy_max.max(2.5)),
        }
    }

    fn effective_yaw_limit(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
        handstand_active: bool,
    ) -> f64 {
        if self.height.supported || self.active_joystick_jump_spec().is_some() {
            return lim.yaw_max;
        }
        let base = match mode {
            SpeedMode::Normal => lim.yaw_max,
            SpeedMode::High => lim.yaw_max.max(2.5),
        };
        if !handstand_active {
            return base;
        }
        let Some(hs) = self.active_handstand_spec() else {
            return base;
        };
        if let Some(explicit) = hs.handstand_yaw_max {
            return explicit.max(base);
        }
        // Published v3.0 ExactSym manifest declares `yaw_max: 9.5` (T2 4-wheel spin) and
        // `right_stick_yaw_gain: 1.25` targeting Pose D' ±11.875 rad/s (`9.5 * 1.25`).
        if lim.yaw_max >= 9.0 && hs.right_stick_yaw_gain > 1.0 && hs.right_stick_yaw_gain <= 1.5 {
            (lim.yaw_max * hs.right_stick_yaw_gain).min(12.0)
        } else {
            base
        }
    }

    fn shape_yunzhuo_yaw(
        pad_rx: f64,
        lim: CommandLimitsSpec,
        hs_spec: Option<doso_policy::HandstandSpec>,
        yaw_max: f64,
    ) -> f64 {
        let use_proportional_v3 = hs_spec.is_some_and(|h| {
            h.handstand_yaw_max.is_some() || (lim.yaw_max >= 9.0 && h.right_stick_yaw_gain <= 1.5)
        });
        let yaw_raw = if use_proportional_v3 {
            (-pad_rx).clamp(-1.0, 1.0)
        } else {
            let gain = hs_spec.map_or(1.0, |h| h.right_stick_yaw_gain);
            (-pad_rx * gain).clamp(-1.0, 1.0)
        };
        shape_signed_command(yaw_raw, 0.10, lim.yaw_min, yaw_max)
    }

    fn clamp_walk_for_mode(&self, cmd: WalkCommand, mode: SpeedMode) -> WalkCommand {
        let lim = self.active_command_limits();
        let (vx_lim, vy_lim) = self.effective_xy_limits(lim, mode);
        let yaw_lim = self.effective_yaw_limit(lim, mode, self.handstand_cmd);
        let clean = |v: f64| {
            if v == 0.0 {
                0.0
            } else {
                v
            }
        };
        WalkCommand {
            vx: clean(cmd.vx.clamp(-vx_lim, vx_lim)),
            vy: clean(cmd.vy.clamp(-vy_lim, vy_lim)),
            yaw: clean(cmd.yaw.clamp(-yaw_lim, yaw_lim)),
        }
    }

    fn build_damp_kd(reference_kd: &JointVec16, wheel_kd: f64) -> JointVec16 {
        const MIN_LEG_KD: f64 = 3.0;
        JointVec16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                let v = reference_kd.0[i];
                if !v.is_finite() || v < MIN_LEG_KD {
                    MIN_LEG_KD
                } else {
                    v
                }
            } else {
                wheel_kd
            }
        }))
    }

    fn sync_height_spec(&mut self) {
        if self.active_handstand_spec().is_none() {
            self.handstand_cmd = false;
        }
        self.handstand_ramped_yaw = 0.0;
        let spec = self
            .policies
            .active()
            .and_then(|p| p.graph.manifest().capabilities.body_height.clone());
        self.height.configure_from_spec(spec.as_ref());
    }

    fn active_infer_gains(&self) -> (JointVec16, JointVec16) {
        if let Some(pkg) = self.policies.active() {
            let g = &pkg.graph.manifest().gains;
            (JointVec16(g.infer_kp), JointVec16(g.infer_kd))
        } else {
            (JointVec16::zero(), JointVec16::zero())
        }
    }

    fn active_stand_gains(&self) -> (JointVec16, JointVec16) {
        if let Some(pkg) = self.policies.active() {
            let g = &pkg.graph.manifest().gains;
            (JointVec16(g.stand_kp), JointVec16(g.stand_kd))
        } else {
            (JointVec16::zero(), JointVec16::zero())
        }
    }
}

fn format_jump_trace_csv(samples: &[JumpTraceSample]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(512 + samples.len() * 520);
    out.push_str(
        "t_ms,step,in_blend,vbus_min,vbus_max,p_net_w,p_regen_w,pg0,pg1,pg2,gx,gy,gz,fault_mask",
    );
    for prefix in ["q", "dq", "tau", "qdes"] {
        for i in 0..NUM_JOINTS {
            let _ = write!(out, ",{prefix}{i}");
        }
    }
    out.push('\n');
    for s in samples {
        let _ = write!(
            out,
            "{:.2},{},{},{:.3},{:.3},{:.2},{:.2},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:#06x}",
            s.t_ms,
            s.step,
            s.in_blend,
            s.vbus_min,
            s.vbus_max,
            s.p_net_w,
            s.p_regen_w,
            s.pg[0],
            s.pg[1],
            s.pg[2],
            s.gyro[0],
            s.gyro[1],
            s.gyro[2],
            s.fault_mask
        );
        for arr in [&s.q, &s.dq, &s.tau, &s.q_des] {
            for v in arr {
                let _ = write!(out, ",{v:.4}");
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(not(test))]
fn write_jump_trace_csv(samples: Vec<JumpTraceSample>) {
    let csv = format_jump_trace_csv(&samples);
    let count = samples.len();
    for path in [
        "/opt/doso/data/last_jump_trace.csv",
        "/tmp/last_jump_trace.csv",
    ] {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(path, &csv) {
            Ok(()) => {
                tracing::info!(path, samples = count, "Saved MotionJump blackbox trace CSV");
                return;
            }
            Err(err) => {
                tracing::warn!(path, error = %err, "Failed to save MotionJump trace CSV; trying fallback");
            }
        }
    }
}

#[cfg(test)]
mod gesture_tests {
    use std::path::PathBuf;

    use doso_core::{FsmState, JointVec16, NUM_JOINTS, WHEEL_START_INDEX};
    use doso_hal::BenchNullHal;
    use doso_policy::LoadedPolicyPackage;
    use doso_safety::SafetyConfig;

    use super::{BatteryAlertLevel, BrainEngine, LowVoltageConfig};
    use crate::gestures::{GestureClip, GestureKeyframe, GesturePose};

    const STANDING: [f64; NUM_JOINTS] = [
        -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0,
        0.0, 0.0,
    ];

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn standing_engine(policy_dir: &str) -> BrainEngine {
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models").join("packages").join(policy_dir),
        )
        .expect("baseline package must load");
        engine.register_policy(pkg, Some("active")).unwrap();
        engine.switch_profile("active").unwrap();
        engine
            .gestures
            .load_from_dir(&repo_root().join("data").join("gestures"))
            .expect("bundled 35 gestures must load");
        engine.enable_motors().unwrap();
        engine.tick_200hz(10_000);
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);
        engine
    }

    fn drive_to_completion(engine: &mut BrainEngine, start_us: u64, max_50hz_ticks: usize) -> u64 {
        let mut now_us = start_us;
        for _ in 0..(max_50hz_ticks * 4) {
            now_us += 5_000;
            engine.tick_200hz(now_us);
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        now_us
    }

    #[test]
    fn play_bow_returns_to_standing() {
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("play_bow").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        drive_to_completion(&mut engine, 20_000, 300);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.last_commanded_pose.0[WHEEL_START_INDEX..]
            .iter()
            .all(|v| v.abs() < 1e-12));
    }

    #[test]
    fn sit_and_lie_down_end_grounded() {
        for clip_name in ["sit", "lie_down"] {
            let mut engine = standing_engine("flat_w5");
            engine.play_gesture(clip_name).unwrap();
            assert_eq!(engine.fsm, FsmState::Transitioning);

            drive_to_completion(&mut engine, 20_000, 300);
            assert_eq!(
                engine.fsm,
                FsmState::Grounded,
                "{clip_name} must settle in Grounded"
            );
            let hold = engine
                .grounded_hold_pose
                .expect("grounded_hold_pose must be latched");
            assert!(
                hold.0[WHEEL_START_INDEX..].iter().all(|v| v.abs() < 1e-12),
                "{clip_name} grounded hold must brake all wheels to 0"
            );
        }
    }

    #[test]
    fn step_back_rolls_then_stops() {
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("step_back").unwrap();

        let mut saw_nonzero_wheel = false;
        let mut now_us = 20_000u64;
        for _ in 0..1200 {
            now_us += 5_000;
            engine.tick_200hz(now_us);
            if engine.fsm == FsmState::Transitioning
                && engine.last_commanded_pose.0[WHEEL_START_INDEX..]
                    .iter()
                    .any(|v| v.abs() > 0.5)
            {
                saw_nonzero_wheel = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_nonzero_wheel, "step_back must drive wheel velocity");
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            engine.last_commanded_pose.0[WHEEL_START_INDEX..]
                .iter()
                .all(|v| v.abs() < 1e-12),
            "step_back completion must zero wheels"
        );
    }

    #[test]
    fn refuses_stand_up_clips() {
        let mut engine = standing_engine("flat_w5");
        for forbidden in ["stand_up", "wake_stand"] {
            engine
                .gestures
                .upsert(GestureClip {
                    name: forbidden.into(),
                    description: "forbidden".into(),
                    keeps_wheels: false,
                    start_pose: GesturePose::Standing,
                    end_pose: GesturePose::Standing,
                    duration_ms: None,
                    keyframes: vec![GestureKeyframe {
                        target_pose: STANDING,
                        counts: 5,
                    }],
                })
                .unwrap();
            let err = engine.play_gesture(forbidden).unwrap_err();
            assert!(err.to_string().contains("StandUp"));
        }
    }

    #[test]
    fn play_gesture_enforces_safety_guards() {
        // 1. Disabled motors refused even if FSM is Standing.
        let mut engine = standing_engine("flat_w5");
        engine
            .safety
            .disable_motors(engine.hal.as_mut(), false)
            .unwrap();
        let err = engine.play_gesture("play_bow").unwrap_err();
        assert!(err.to_string().contains("motors are disabled"));

        // 2. Yunzhuo remote ownership blocks gRPC gesture trigger.
        let mut engine = standing_engine("flat_w5");
        engine.arbiter.preempt_yunzhuo(10_000);
        let err = engine.play_gesture("play_bow").unwrap_err();
        assert!(err.to_string().contains("YUNZHUO"));

        // 3. No active policy loaded is refused.
        let mut bare = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        bare.enable_motors().unwrap();
        bare.fsm = FsmState::Standing;
        let err = bare.play_gesture("bow").unwrap_err();
        assert!(err.to_string().contains("no active locomotion policy"));
    }

    #[test]
    fn height_mode_starts_handover_after_gesture() {
        let mut engine = standing_engine("height_th3f11");
        assert!(engine.height.supported);
        engine.height.clear_handover();
        assert!(!engine.height.is_handover_active());

        engine.play_gesture("play_bow").unwrap();
        drive_to_completion(&mut engine, 20_000, 300);

        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(
            engine.height.is_handover_active(),
            "height profile must smooth-handover after gesture finishes"
        );
    }

    #[test]
    fn sit_down_interrupts_running_gesture() {
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        // Advance a few ticks mid-dance, then interrupt with SitDown.
        for i in 1..=20u64 {
            engine.tick_200hz(20_000 + i * 5_000);
        }
        assert_eq!(engine.fsm, FsmState::Transitioning);
        engine.sit_down().unwrap();
        // Must first recover to Standing (StandUp with pending_sit_down=true) before sitting!
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: true,
                ..
            })
        ));
        // Duplicate L2 during recovery must NOT abort standing recovery.
        engine.sit_down().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: true,
                ..
            })
        ));

        drive_to_completion(&mut engine, 200_000, 450);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.grounded_hold_pose.is_some());
    }

    #[test]
    fn stand_up_interrupts_running_gesture() {
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("sit_greet").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);

        for i in 1..=20u64 {
            engine.tick_200hz(20_000 + i * 5_000);
        }
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::StandUp {
                pending_sit_down: false,
                ..
            })
        ));

        drive_to_completion(&mut engine, 200_000, 250);
        assert_eq!(engine.fsm, FsmState::Standing);
    }

    #[test]
    fn joystick_interrupts_running_gesture() {
        // 1. App / gRPC non-zero walk velocity immediately interrupts gesture into Walking.
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.transition_task.is_none());

        // 2. Yunzhuo physical joystick push also immediately interrupts gesture into Walking.
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("dance").unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        let proprio = engine.hal.sample_proprio(25_000);
        let pad = doso_core::RemotePadState {
            active: true,
            ly: 0.6,
            ..Default::default()
        };
        engine.step_with_inputs(proprio, pad, 25_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.transition_task.is_none());
    }

    #[test]
    fn gesture_skips_tilt_and_hard_disable_lock() {
        let mut engine = standing_engine("flat_w5");
        engine.play_gesture("play_bow").unwrap();

        // Inject extreme tilt AND a >3.14 rad joint reading across 8 consecutive 200Hz ticks
        // (covering both intermediate 200Hz ticks and 50Hz gesture policy ticks).
        let mut now_us = 20_000u64;
        for _ in 0..8 {
            now_us += 5_000;
            let mut tilted = doso_core::ProprioFrame::default();
            tilted.imu.online = true;
            tilted.imu.projected_gravity = [0.98, 0.0, -0.10];
            for j in &mut tilted.joints {
                j.online = true;
                j.vbus_v = 50.0;
            }
            tilted.joints[2].q = 3.25;
            engine.inject_sim_state(tilted);
            engine.tick_200hz(now_us);

            // Gesture playback must NOT soft-damp on tilt and must NOT hard-disable/latch fault!
            assert!(engine.safety.motor_output_enabled());
            assert!(engine.safety.latched_fault().is_none());
            assert_eq!(engine.fsm, FsmState::Transitioning);
        }
    }

    #[test]
    fn two_tier_low_voltage_warns_at_44_5v_and_gracefully_sits_and_locks_at_43_0v() {
        let mut engine = standing_engine("flat_w5");
        engine.set_low_voltage_config(LowVoltageConfig {
            warn_v: 44.5,
            warn_clear_v: 45.2,
            critical_v: 43.0,
            lockout_release_v: 44.2,
            warn_debounce_ticks: 4,
            clear_debounce_ticks: 3,
            critical_debounce_ticks: 3,
            sit_timeout_ticks: 400,
        });

        let make_frame = |vbus: f32, now_us: u64| {
            let mut p = doso_core::ProprioFrame::default();
            p.imu.online = true;
            p.imu.timestamp_us = now_us;
            p.imu.projected_gravity = [0.0, 0.0, -1.0];
            for j in &mut p.joints {
                j.online = true;
                j.last_seen_us = now_us;
                j.vbus_v = vbus;
            }
            p
        };

        let mut now_us = 20_000u64;
        // 1) Tier 1 warning (< 44.5V): triggers BatteryAlertLevel::Low without interrupting Standing.
        for _ in 0..4 {
            now_us += 20_000;
            let p = make_frame(44.2, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());

        // Hysteresis: 44.8V (< 45.2V) keeps Low alert latched.
        for _ in 0..5 {
            now_us += 20_000;
            let p = make_frame(44.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);

        // 2) Tier 2 critical (< 43.0V): initiates graceful SitDown -> Grounded -> disables motors + stand lockout.
        for _ in 0..3 {
            now_us += 20_000;
            let p = make_frame(42.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Critical);
        assert!(engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Transitioning);

        // Step until SitDown finishes cleanly to Grounded and disables motors.
        for _ in 0..250 {
            now_us += 20_000;
            let p = make_frame(42.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // Attempting StandUp while locked out fails with low_battery_lockout.
        engine.enable_motors().unwrap();
        let err = engine.stand_up().unwrap_err().to_string();
        assert!(err.contains("low_battery_lockout"), "unexpected err: {err}");
        engine.disable_motors(false).unwrap();

        // Charging back above 45.5V clears lockout and restores Normal alert.
        for _ in 0..4 {
            now_us += 20_000;
            let p = make_frame(45.5, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Normal);
    }

    #[test]
    fn handstand_policy_r2_toggle_envelope_and_sitdown_interlock() {
        let yaml = r#"
schema_version: 2
name: handstand_mock_v1
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: "mock.onnx"
  step_dt_s: 0.02
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    clip: [-100.0, 100.0]
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  lower_limits: [-0.39, -3.00, 0.02, -0.39, -0.60, -3.00, -0.39, -0.70, -3.00, -0.39, -3.00, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.60, 3.00, 0.39, 3.00, -0.02, 0.39, 3.00, -0.02, 0.39, 0.70, 3.00, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 1.0
  vy_max: 0.6
  yaw_max: 7.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 2.0
    yaw_ramp_s: 0.0
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("flat")).unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(!engine.handstand_enabled());

        // 0. Even when external nav/lingtu continuously renews remote stick delegation,
        // a handstand policy must NOT block YunZhuo R2 or clamp sticks through external delegation.
        let deleg = engine.set_remote_stick_delegation(true, 1_500, 4_990_000);
        assert!(!deleg.delegated);

        // 1. Pressing R2 in Standing enters Walking with handstand=ON
        let mut p = engine.hal.sample_proprio(5_000_000);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let mut pad = doso_core::RemotePadState {
            active: true,
            r2: true,
            rx: -0.5, // full right-stick left -> with gain 2.0 reaches full +7.5 yaw
            ..Default::default()
        };
        engine.step_with_inputs(p, pad, 5_000_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 7.5).abs() < 1e-6);

        // Verify obs[6..10] has vx=0, vy=0, yaw*0.25=1.875, handstand_cmd=1.0
        let obs = &engine.latest_history().unwrap().observation;
        assert_eq!(obs.len(), 540);
        assert!((obs[540 - 54 + 8] - 1.875).abs() < 1e-6);
        assert!((obs[540 - 54 + 9] - 1.0).abs() < 1e-6);

        // 2. Vertical 89-deg handstand gravity must NOT trip SafetyGate (50Hz + 200Hz ticks!)
        pad.r2 = false;
        pad.rx = 0.0;
        let mut hs_p = engine.hal.sample_proprio(5_005_000);
        hs_p.imu.projected_gravity = [0.999, 0.05, 0.02];
        engine.step_with_inputs(hs_p, pad, 5_005_000, false); // 200Hz intermediate tick
        engine.step_with_inputs(hs_p, pad, 5_020_000, true); // 50Hz policy tick
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.latched_fault().is_none());

        // 3. Pressing L2 while inverted must defer SitDown and command handstand=OFF landing first
        pad.l2 = true;
        engine.step_with_inputs(hs_p, pad, 5_040_000, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.handstand_enabled());

        // 4. Once back upright on 4 wheels, L2 initiates SitDown normally
        pad.l2 = false;
        let mut up_p = engine.hal.sample_proprio(5_060_000);
        up_p.imu.projected_gravity = [0.0, 0.0, -1.0];
        engine.step_with_inputs(up_p, pad, 5_060_000, true);
        pad.l2 = true;
        engine.step_with_inputs(up_p, pad, 5_080_000, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn handstand_v3_0_supports_t2_9_5_pose_d_11_875_and_smooth_wz_power_ramp() {
        let yaml = r#"
schema_version: 2
name: thunder_handstand_v3_0_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  leg_rate_limit_rad_s: 12.0
  lower_limits: [-0.39, -3.0, 0.02, -0.39, -0.6, -3.0, -0.39, -0.7, -3.0, -0.39, -3.0, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.6, 3.0, 0.39, 3.0, -0.02, 0.39, 3.0, -0.02, 0.39, 0.7, 3.0, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.6 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }
command_limits:
  vx_max: 1.2
  vy_max: 0.5
  yaw_max: 9.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("handstand")).unwrap();
        engine.switch_profile("handstand").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. T2 four-wheel small gyro (handstand=0): full right-stick commands +9.5 rad/s,
        // and default 0.35s wz ramp shaves the step spike (1st tick ~0.543 rad/s -> converges in ~18 ticks).
        let mut now_us = 5_000_000u64;
        let mut p = engine.hal.sample_proprio(now_us);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let mut pad = doso_core::RemotePadState {
            active: true,
            rx: -1.0,
            ..Default::default()
        };
        engine.step_with_inputs(p, pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(!engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 9.5).abs() < 1e-6);
        let first_obs_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            first_obs_yaw > 0.4 && first_obs_yaw < 0.7,
            "first tick wz must ramp gently (~0.54 rad/s), got {first_obs_yaw}"
        );
        for _ in 0..20 {
            now_us += 20_000;
            let mut step_p = engine.hal.sample_proprio(now_us);
            step_p.imu.projected_gravity = [0.0, 0.0, -1.0];
            engine.step_with_inputs(step_p, pad, now_us, true);
        }
        let steady_t2_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            (steady_t2_yaw - 9.5).abs() < 1e-6,
            "T2 spin must converge to 9.5 rad/s, got {steady_t2_yaw}"
        );

        // 2. R2 toggle -> Pose D' vertical gyro (handstand=1): full right-stick unlocks 9.5 * 1.25 = 11.875 rad/s.
        pad.r2 = true;
        now_us += 20_000;
        let mut hs_p = engine.hal.sample_proprio(now_us);
        hs_p.imu.projected_gravity = [0.99, 0.02, 0.02];
        engine.step_with_inputs(hs_p, pad, now_us, true);
        assert!(engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "Pose D' full stick must reach 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );
        pad.r2 = false;
        for _ in 0..10 {
            now_us += 20_000;
            let mut step_p = engine.hal.sample_proprio(now_us);
            step_p.imu.projected_gravity = [0.99, 0.02, 0.02];
            engine.step_with_inputs(step_p, pad, now_us, true);
        }
        let steady_pose_d_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            (steady_pose_d_yaw - 11.875).abs() < 1e-6,
            "Pose D' spin must ramp cleanly to 11.875 rad/s, got {steady_pose_d_yaw}"
        );

        // 3. R2 landing (handstand=0): target immediately re-clamps to 9.5 rad/s while ramp eases down smoothly.
        pad.r2 = true;
        now_us += 20_000;
        let mut land_p = engine.hal.sample_proprio(now_us);
        land_p.imu.projected_gravity = [0.0, 0.0, -1.0];
        engine.step_with_inputs(land_p, pad, now_us, true);
        assert!(!engine.handstand_enabled());
        assert!((engine.walk_command().yaw - 9.5).abs() < 1e-6);

        // 4. Damp resets ramped yaw immediately to 0.
        engine.enter_damp();
        assert_eq!(engine.handstand_ramped_yaw, 0.0);
    }

    #[test]
    fn handstand_v3_0_yunzhuo_full_right_stick_reaches_full_t2_and_pose_d_yaw() {
        let yaml = r#"
schema_version: 2
name: thunder_handstand_v3_0_yz_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model:
  file: mock.onnx
  step_dt_s: 0.02
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  leg_rate_limit_rad_s: 12.0
  lower_limits: [-0.39, -3.0, 0.02, -0.39, -0.6, -3.0, -0.39, -0.7, -3.0, -0.39, -3.0, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.6, 3.0, 0.39, 3.0, -0.02, 0.39, 3.0, -0.02, 0.39, 0.7, 3.0, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.6 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }
command_limits:
  vx_max: 1.2
  vy_max: 0.5
  yaw_max: 9.5
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let hal = Box::new(BenchNullHal::new(true));
        let mut engine = BrainEngine::new(
            hal,
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("handstand")).unwrap();
        engine.switch_profile("handstand").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut now_us = 5_000_000u64;
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };

        // Arm direction with centered sticks and centered knob.
        let mut p = engine.hal.sample_proprio(now_us);
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap0 = machine.update(&yz, now_us);
        assert!(snap0.direction_armed);
        assert_eq!(snap0.pad.h_enabled, Some(true));
        engine.step_with_inputs(p, snap0.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Physical stick within 10% deadzone (|rx_raw| = 0.08 -> pad.rx = -0.08) stays Standing at 0 yaw.
        now_us += 20_000;
        yz.right_stick = [-0.08, 0.0];
        let mut p1 = engine.hal.sample_proprio(now_us);
        p1.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap1 = machine.update(&yz, now_us);
        assert!((snap1.pad.rx + 0.08).abs() < 1e-6);
        engine.step_with_inputs(p1, snap1.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.walk_command().yaw, 0.0);

        // 2. Physical 15% stick deflection (pad.rx = -0.15) wakes Walking proportionally.
        now_us += 20_000;
        yz.right_stick = [-0.15, 0.0];
        let mut p2 = engine.hal.sample_proprio(now_us);
        p2.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap2 = machine.update(&yz, now_us);
        assert!((snap2.pad.rx + 0.15).abs() < 1e-6);
        engine.step_with_inputs(p2, snap2.pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        let expected_15pct = 9.5 * (0.15 - 0.10) / 0.90;
        assert!(
            (engine.walk_command().yaw - expected_15pct).abs() < 1e-6,
            "15% physical stick should command {expected_15pct}, got {}",
            engine.walk_command().yaw
        );

        // 3. Full right stick with centered knob (pad.rx = -1.0) hits full T2 9.5 rad/s and keeps 0.35s ramp.
        now_us += 20_000;
        yz.right_stick = [-1.0, 0.0];
        let mut p3 = engine.hal.sample_proprio(now_us);
        p3.imu.projected_gravity = [0.0, 0.0, -1.0];
        let snap3 = machine.update(&yz, now_us);
        assert!((snap3.pad.rx + 1.0).abs() < 1e-6);
        engine.step_with_inputs(p3, snap3.pad, now_us, true);
        assert!(!engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 9.5).abs() < 1e-6,
            "YunZhuo full right stick with centered knob must reach T2 9.5 rad/s, got {}",
            engine.walk_command().yaw
        );
        let ramped_obs_yaw = engine.latest_history().unwrap().observation[540 - 54 + 8] / 0.25;
        assert!(
            ramped_obs_yaw > 0.5 && ramped_obs_yaw < 2.0,
            "0.35s wz power ramp should stay active during ramp-up, got {ramped_obs_yaw}"
        );

        // 4. R2 toggle -> Pose D' (handstand=1) with full right stick alone (pad.rx = -1.0) hits full 11.875 rad/s.
        now_us += 20_000;
        yz.r2 = true;
        let mut p4 = engine.hal.sample_proprio(now_us);
        p4.imu.projected_gravity = [0.99, 0.02, 0.02];
        let snap4 = machine.update(&yz, now_us);
        assert!(snap4.pad.r2);
        engine.step_with_inputs(p4, snap4.pad, now_us, true);
        assert!(engine.handstand_enabled());
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "YunZhuo full right stick with centered knob must reach Pose D' 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );

        // 5. Adding knob on top (still clamped to -1.0) remains safely clamped to 11.875 rad/s.
        now_us += 20_000;
        yz.r2 = false;
        yz.knob = -1.0;
        let mut p5 = engine.hal.sample_proprio(now_us);
        p5.imu.projected_gravity = [0.99, 0.02, 0.02];
        let snap5 = machine.update(&yz, now_us);
        assert!((snap5.pad.rx + 1.0).abs() < 1e-6);
        engine.step_with_inputs(p5, snap5.pad, now_us, true);
        assert!(
            (engine.walk_command().yaw - 11.875).abs() < 1e-6,
            "Right stick + knob must stay clamped at 11.875 rad/s, got {}",
            engine.walk_command().yaw
        );
    }

    fn jump_test_yaml() -> &'static str {
        r#"
schema_version: 2
name: motion_jump_mock_v2
kind: custom
robot: thunder_v4
joint_order:
  - fr_hip_joint
  - fr_thigh_joint
  - fr_calf_joint
  - fr_foot_joint
  - fl_hip_joint
  - fl_thigh_joint
  - fl_calf_joint
  - fl_foot_joint
  - rr_hip_joint
  - rr_thigh_joint
  - rr_calf_joint
  - rr_foot_joint
  - rl_hip_joint
  - rl_thigh_joint
  - rl_calf_joint
  - rl_foot_joint
model:
  file: "mock.onnx"
  step_dt_s: 0.02
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: all16, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - motion_goal_window
      - motion_anchor_ori_b
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
  lower_limits: [-1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -12.5, -12.5, -12.5, -12.5]
  upper_limits: [1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 12.5, 12.5, 12.5, 12.5]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
  stand_kp: { hip: 200.0, thigh: 200.0, calf: 200.0 }
  stand_kd: { hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 4
    blend_steps: 3
    wheel_virtual_kp: 17.0
    max_abs_gravity_y: 0.75
    landing_min_upright_cos: 0.70
    ref_joint_pos:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
      - [1.0, 0.0, 0.0, 0.0]
"#
    }

    fn settle_standing_with_jump(engine: &mut BrainEngine, start_us: u64) -> u64 {
        let mut now_us = start_us;
        for _ in 0..super::JUMP_REQUIRED_STABLE_TICKS {
            now_us += 20_000;
            let p = standing_proprio(now_us, 50.4, 30.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        now_us
    }

    fn standing_proprio(now_us: u64, vbus_v: f32, temp_c: f32) -> doso_core::ProprioFrame {
        let mut p = doso_core::ProprioFrame {
            monotonic_us: now_us,
            ..doso_core::ProprioFrame::default()
        };
        p.imu.online = true;
        p.imu.timestamp_us = now_us;
        p.imu.projected_gravity = [0.0, 0.0, -1.0];
        for (i, j) in p.joints.iter_mut().enumerate() {
            j.online = true;
            j.last_seen_us = now_us;
            j.vbus_v = vbus_v;
            j.temp_c = temp_c;
            j.q = STANDING[i];
        }
        p
    }

    fn register_mock_jump(engine: &mut BrainEngine) {
        let pkg = LoadedPolicyPackage::load_and_verify(
            jump_test_yaml(),
            b"mock-jump",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        // Also tests auto-binding "backflip" slot when slot == None
        engine.register_policy(pkg, None).unwrap();
    }

    #[test]
    fn motion_jump_preconditions_block_every_unsafe_state() {
        let mut engine = standing_engine("flat_w5");
        let active_before = engine.policies.active_name().to_string();
        register_mock_jump(&mut engine);
        assert_eq!(
            engine.jump_policy_name().as_deref(),
            Some("motion_jump_mock_v2")
        );
        // Registering `kind: custom` jump policy must NOT change active locomotion profile!
        assert_eq!(engine.policies.active_name(), active_before);

        // 1. Before 25 settled ticks, not_settled_0_5s blocks trigger & arm
        let err = engine
            .set_jump_armed(true, 100_000)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not_settled_0_5s"), "unexpected err: {err}");

        // Settle 25 50Hz standing ticks -> becomes ready_for_jump
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        let st = engine.jump_status(now_us);
        assert!(
            st.ready_for_jump,
            "blockers remained: {:?}",
            st.block_reasons
        );

        // 2. Unarmed HTTP trigger refused even when ready
        let err = engine.trigger_jump(now_us, true).unwrap_err().to_string();
        assert!(err.contains("not_armed"), "unexpected err: {err}");

        // 3. Arm succeeds, then TTL (> 15s) expires arm cleanly
        engine.set_jump_armed(true, now_us).unwrap();
        assert!(engine.jump_status(now_us).armed);
        let expired_us = now_us + super::JUMP_ARM_TTL_US + 5_000;
        let mut p_exp = standing_proprio(expired_us, 50.4, 30.0);
        p_exp.imu.timestamp_us = expired_us;
        engine.step_with_inputs(
            p_exp,
            doso_core::RemotePadState::default(),
            expired_us,
            true,
        );
        assert!(!engine.jump_status(expired_us).armed);
        now_us = expired_us;

        // 4. Low battery (< 46.5V), overtemp (> 70C), tilted, moving wheels, crouched pose all block!
        let mut low_bat = standing_proprio(now_us + 20_000, 45.0, 30.0);
        low_bat.monotonic_us = now_us + 20_000;
        engine.record_proprio(low_bat);
        let blockers = engine.jump_status(now_us + 20_000).block_reasons;
        assert!(blockers.contains(&"low_battery_below_46_5v".to_string()));

        let mut hot = standing_proprio(now_us + 40_000, 50.4, 72.0);
        hot.monotonic_us = now_us + 40_000;
        engine.record_proprio(hot);
        assert!(engine
            .jump_status(now_us + 40_000)
            .block_reasons
            .contains(&"motor_overtemp_70c".to_string()));

        let mut moving_wheel = standing_proprio(now_us + 60_000, 50.4, 30.0);
        moving_wheel.joints[12].dq = 0.6;
        engine.record_proprio(moving_wheel);
        assert!(engine
            .jump_status(now_us + 60_000)
            .block_reasons
            .contains(&"wheels_moving".to_string()));

        let mut crouched = standing_proprio(now_us + 80_000, 50.4, 30.0);
        crouched.joints[1].q -= 0.45;
        engine.record_proprio(crouched);
        assert!(engine
            .jump_status(now_us + 80_000)
            .block_reasons
            .contains(&"leg_pose_not_standing".to_string()));

        let mut tilted = standing_proprio(now_us + 100_000, 50.4, 30.0);
        tilted.imu.projected_gravity = [0.40, 0.0, -0.91];
        engine.record_proprio(tilted);
        assert!(engine
            .jump_status(now_us + 100_000)
            .block_reasons
            .contains(&"not_level_upright".to_string()));

        // 5. Zero-command Walking (after exiting handstand) settles cleanly and allows R1 trigger,
        //    whereas active handstand blocks R1 and lets R2 (even with LT high!) toggle handstand=OFF.
        let mut hs_eng = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let hs_pkg = LoadedPolicyPackage::load_and_verify(
            r#"
schema_version: 2
name: hs_test_walk
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, cmd_handstand, dof_pos_12, dof_vel_16, last_action]
action_decode: { scale_per_group: [0.25, 0.5, 0.5, 8.0] }
gains: { kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }, kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 } }
capabilities:
  handstand: { max_abs_gravity_y: 0.65, min_gravity_x: -0.55, max_gravity_z: 0.45 }
"#,
            b"mock-hs",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        hs_eng.register_policy(hs_pkg, Some("flat")).unwrap();
        register_mock_jump(&mut hs_eng);
        hs_eng.enable_motors().unwrap();
        hs_eng.stand_up().unwrap();
        drive_to_completion(&mut hs_eng, 20_000, 200);
        let mut t = settle_standing_with_jump(&mut hs_eng, 200_000);

        // Press R2 -> enters Walking with handstand=true
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r2: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert!(hs_eng.handstand_enabled());
        assert!(!hs_eng.jump_status(t).ready_for_jump);

        // Press R1 while handstand active -> refused (stays Walking handstand)
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r1: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Walking);
        assert!(hs_eng.handstand_enabled());

        // Press R2 (even with lt=true!) -> NEVER hijacked by jump, exits handstand cleanly!
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                lt: true,
                r2: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Walking);
        assert!(!hs_eng.handstand_enabled());

        // Settle 0.5s in zero-command upright Walking -> ready_for_jump becomes true & single R1 triggers jump!
        let mut t = settle_standing_with_jump(&mut hs_eng, t);
        assert!(
            hs_eng.jump_status(t).ready_for_jump,
            "zero-cmd walking must become jump-ready: {:?}",
            hs_eng.jump_status(t).block_reasons
        );
        t += 20_000;
        hs_eng.step_with_inputs(
            standing_proprio(t, 50.4, 30.0),
            doso_core::RemotePadState {
                active: true,
                r1: true,
                ..Default::default()
            },
            t,
            true,
        );
        assert_eq!(hs_eng.fsm, FsmState::Transitioning);
        assert!(hs_eng.jump_status(t).active);
    }

    #[test]
    fn motion_jump_200hz_wheel_integration_survives_inverted_and_blends_to_standing() {
        let mut engine = standing_engine("flat_w5");
        let active_before = engine.policies.active_name().to_string();
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);

        // Step 0 armed trigger succeeds and clears armed flag (single-shot)
        engine.set_jump_armed(true, now_us).unwrap();
        let launched = engine.trigger_jump(now_us, true).unwrap();
        assert_eq!(launched, "motion_jump_mock_v2");
        assert!(!engine.jump_status(now_us).armed);
        assert_eq!(engine.fsm, FsmState::Transitioning);

        // Execute 4 policy steps (x 4 200Hz ticks = 16 ticks), including fully inverted upside-down pg=[0, 0, +1]!
        // Give wheel 12 constant velocity dq = 2.0 rad/s on 200Hz ticks so trapezoidal integration accumulates wheel_q_rel
        // and drives intermediate 200Hz wheel dq_cmd changes.
        let mut wheel12_dq_200hz = Vec::new();
        for tick in 0..16u64 {
            now_us += 5_000;
            let is_pol = tick % 4 == 0;
            let mut p = standing_proprio(now_us, 50.4, 32.0);
            p.imu.projected_gravity = if (4..12).contains(&tick) {
                [0.0, 0.0, 1.0] // completely inverted mid-flip!
            } else {
                [0.0, 0.0, -1.0]
            };
            p.imu.gyro_rad_s = [0.0, -8.0, 0.0];
            p.joints[12].dq = 2.0;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_pol);
            assert!(
                engine.safety.latched_fault().is_none(),
                "backflip pitch must never trip SafetyGate"
            );
            assert_eq!(engine.fsm, FsmState::Transitioning);
            let st = engine.jump_status(now_us);
            assert!(st.active);
            if !is_pol && !st.in_blend {
                wheel12_dq_200hz.push(engine.last_active_mit.unwrap().0 .0[12].dq);
            }
        }
        // Verify 200Hz non-policy ticks actively update wheel dq_cmd as wheel_q_rel integrates (-17 * q_rel)
        assert!(wheel12_dq_200hz.len() >= 6);
        assert!(
            wheel12_dq_200hz[1] < wheel12_dq_200hz[0] && wheel12_dq_200hz[2] < wheel12_dq_200hz[1],
            "200Hz ticks must refresh wheel dq_cmd monotonically: {:?}",
            wheel12_dq_200hz
        );
        // After step 4 finished upright, `in_blend` should be active
        assert!(engine.jump_status(now_us).in_blend);
        assert!((engine.jump_status(now_us).min_upright_cos + 1.0).abs() < 1e-6);

        // Finish 4 blend ticks @ 50Hz -> smoothly returns to Standing with active profile preserved!
        for _ in 0..4 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 50.4, 32.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.policies.active_name(), active_before);
        let done = engine.jump_status(now_us);
        assert!(!done.active);
        assert_eq!(done.last_outcome, "completed");

        // Post-jump cooldown (< 2.0s) must refuse immediate re-jump even after resetting settle ticks
        let now_us = settle_standing_with_jump(&mut engine, now_us);
        let reasons = engine.jump_status(now_us).block_reasons;
        assert!(reasons.contains(&"cooldown_active".to_string()));

        // Wait past 2.0s cooldown and test single-button YunZhuo R1 triggers jump cleanly!
        let t_r1_start = now_us + super::JUMP_COOLDOWN_US + 20_000;
        let mut t_r1 = settle_standing_with_jump(&mut engine, t_r1_start);
        t_r1 += 20_000;
        let r1_pad = doso_core::RemotePadState {
            active: true,
            r1: true,
            ..Default::default()
        };
        let r1_p = standing_proprio(t_r1, 50.4, 32.0);
        engine.step_with_inputs(r1_p, r1_pad, t_r1, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.jump_status(t_r1).active);
    }

    #[test]
    fn motion_jump_lateral_roll_and_non_upright_landing_fail_safe_to_damp() {
        // 1. Mid-flip lateral roll does NOT trip SafetyGate (keeps Transitioning until post-landing check)
        let mut engine = standing_engine("flat_w5");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        engine.trigger_jump(now_us, true).unwrap();

        now_us += 20_000;
        let mut rolled = standing_proprio(now_us, 50.4, 30.0);
        rolled.imu.projected_gravity = [0.0, 0.85, 0.0];
        engine.step_with_inputs(rolled, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.safety.latched_fault().is_none());

        // 2. Finishing all policy steps non-upright enters Damping instead of snapping to Standing
        let mut engine2 = standing_engine("flat_w5");
        register_mock_jump(&mut engine2);
        let mut t2 = settle_standing_with_jump(&mut engine2, 100_000);
        engine2.set_jump_armed(true, t2).unwrap();
        engine2.trigger_jump(t2, true).unwrap();
        for step in 0..4 {
            t2 += 20_000;
            let mut p = standing_proprio(t2, 50.4, 30.0);
            if step == 3 {
                p.imu.projected_gravity = [0.85, 0.0, -0.52]; // upright cos 0.52 < 0.70
            }
            engine2.step_with_inputs(p, doso_core::RemotePadState::default(), t2, true);
        }
        assert_eq!(engine2.fsm, FsmState::Damping);
        assert!(engine2
            .jump_status(t2)
            .last_outcome
            .starts_with("landed_not_upright"));
    }

    #[test]
    fn motion_jump_records_blackbox_trace_across_200hz_and_blend() {
        let mut engine = standing_engine("flat_w5");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        engine.trigger_jump(now_us, true).unwrap();
        assert!(engine.jump_trace.is_empty());

        for tick in 0..13u64 {
            now_us += 5_000;
            let mut p = standing_proprio(now_us, 52.3, 31.0);
            p.joints[1].dq = -4.0;
            p.joints[1].tau = 40.0; // -160 W regenerative braking on FR thigh
            engine.step_with_inputs(
                p,
                doso_core::RemotePadState::default(),
                now_us,
                tick % 4 == 0,
            );
        }
        assert_eq!(engine.jump_trace.len(), 13);
        assert!(engine.jump_trace.iter().all(|s| s.in_blend == 0));
        assert!((engine.jump_trace[0].p_net_w + 160.0).abs() < 1e-2);
        assert!((engine.jump_trace[0].p_regen_w - 160.0).abs() < 1e-2);
        assert!((engine.jump_trace[0].vbus_max - 52.3).abs() < 1e-2);

        let csv = super::format_jump_trace_csv(&engine.jump_trace);
        assert!(csv.starts_with("t_ms,step,in_blend,vbus_min,vbus_max,p_net_w,p_regen_w"));
        assert!(csv.contains(",qdes15\n"));

        // Finish blend ticks and confirm trace stays capped and clears cleanly on re-trigger
        for _ in 0..4 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.3, 31.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.jump_trace.len(), 17);
        assert_eq!(engine.jump_trace.last().unwrap().in_blend, 1);

        let t_next =
            settle_standing_with_jump(&mut engine, now_us + super::JUMP_COOLDOWN_US + 20_000);
        engine.set_jump_armed(true, t_next).unwrap();
        engine.trigger_jump(t_next, true).unwrap();
        assert!(engine.jump_trace.is_empty());
    }

    #[test]
    fn joystick_broadjump_settle_phase_ellipse_and_cooldown() {
        let yaml = r#"
schema_version: 2
name: thunder_jump_v0_0_9_unit
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - cmd_joystick_jump
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.60
    max_dx_m: 0.70
    max_dy_m: 0.45
    cooldown_s: 1.50
    entry_settle_ticks: 5
"#;
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        assert_eq!(pkg.graph.manifest().inputs[0].total_dim(), 255);
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();

        let mut now_us = 1_000_000;
        let p0 = standing_proprio(now_us, 52.0, 35.0);
        engine.step_with_inputs(p0, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Trigger with out-of-ellipse command (1.4, 0.9) -> must clamp onto (0.70, 0.45) ellipse!
        let st = engine.trigger_broadjump(1.4, 0.9, now_us).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        assert_eq!(st.pending_settle_ticks, 5);
        let ellipse = (st.cmd_dx / 0.70).powi(2) + (st.cmd_dy / 0.45).powi(2);
        assert!((ellipse - 1.0).abs() < 1e-6);

        // 5 settle ticks feed [0,0,0,0,0]
        for _ in 0..5 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.0, 35.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            let obs = &engine.latest_history().unwrap().observation;
            assert_eq!(obs.len(), 255);
            assert_eq!(&obs[250..255], &[0.0, 0.0, 0.0, 0.0, 0.0]);
        }
        // Next 80 ticks feed active phase 0 -> 1
        for k in 0..80 {
            now_us += 20_000;
            let p = standing_proprio(now_us, 52.0, 35.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            let obs = &engine.latest_history().unwrap().observation;
            let ph = k as f64 / 80.0;
            assert!((obs[252] - 1.0).abs() < 1e-9);
            assert!((obs[253] - ph).abs() < 1e-9);
            assert!((obs[254] - (std::f64::consts::PI * ph).sin()).abs() < 1e-9);
        }
        // Completed -> back to idle & cooldown active!
        assert!(!engine.is_broadjump_active());
        assert!(engine.trigger_broadjump(0.0, 0.0, now_us + 20_000).is_err());
        // After cooldown -> ready again with 0 settle delay since already in Walking!
        let st2 = engine
            .trigger_broadjump(0.0, 0.0, now_us + 1_600_000)
            .unwrap();
        assert_eq!(st2.pending_settle_ticks, 0);
        assert!(st2.active);
    }

    fn make_mock_locomotion_pkg(name: &str, stand_pose12: &[f64; 12]) -> LoadedPolicyPackage {
        let pose_str = format!(
            "[{}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, 0.0, 0.0, 0.0, 0.0]",
            stand_pose12[0],
            stand_pose12[1],
            stand_pose12[2],
            stand_pose12[3],
            stand_pose12[4],
            stand_pose12[5],
            stand_pose12[6],
            stand_pose12[7],
            stand_pose12[8],
            stand_pose12[9],
            stand_pose12[10],
            stand_pose12[11],
        );
        let yaml = format!(
            r#"
schema_version: 2
name: {name}
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {pose_str}
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: {{ hip: 90.0, thigh: 90.0, calf: 90.0 }}
  kd: {{ hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }}
  stand_kd: {{ hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }}
"#
        );
        LoadedPolicyPackage::load_and_verify(
            &yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap()
    }

    fn pose_proprio(now_us: u64, q12: &[f64; 12]) -> doso_core::ProprioFrame {
        let mut p = standing_proprio(now_us, 50.0, 32.0);
        for (k, &q) in q12.iter().enumerate() {
            p.joints[k].q = q;
        }
        p
    }

    #[test]
    fn safe_elbow_full_lifecycle_never_exceeds_5_5_and_parks_at_zero() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE, X_SIT_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        engine.switch_profile("elbow").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_SIT_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();

        // 1. Grounded [0;12] + elbow active -> stand_up() chains X StandUp -> XToElbow StanceFlip -> Standing(E_POSE)
        engine.stand_up().unwrap();
        let mut saw_x2e = false;
        let mut max_abs_rear_calf = 0.0_f64;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            max_abs_rear_calf = max_abs_rear_calf
                .max(q_track[8].abs())
                .max(q_track[11].abs());
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_x_to_elbow" {
                saw_x2e = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_x2e);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // 2. Standing in All-Elbow -> sit_down() MUST chain ElbowToX StanceFlip -> X SitDown -> Grounded [0;12]!
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "stance_elbow_to_x"
        );
        let mut saw_e2x = false;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            max_abs_rear_calf = max_abs_rear_calf
                .max(q_track[8].abs())
                .max(q_track[11].abs());
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_elbow_to_x" {
                saw_e2x = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_e2x);
        assert_eq!(engine.fsm, FsmState::Grounded);
        let hold = engine.grounded_hold_pose.expect("parked at X zero");
        assert!(
            hold.0[..12].iter().all(|v| v.abs() < 1e-3),
            "All-Elbow SitDown must ALWAYS park at [0;12] (got {:?})",
            &hold.0[..12]
        );
        assert!(
            max_abs_rear_calf < 4.90,
            "Rear calves must never approach -6.18 (peak={max_abs_rear_calf:.3})"
        );
    }

    #[test]
    fn stance_flip_enforces_level_ground_interlock_and_refuses_slumped_elbow_standup() {
        use crate::stance_transition::{is_all_elbow_pose, E_POSE, X_POSE};

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_mock_locomotion_pkg("mock_x", &X_POSE), Some("stairs"))
            .unwrap();
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        // 1. Refuse Standing switch on +5 deg slope (sin(5 deg) = 0.087 > 0.075)
        let mut tilted = pose_proprio(now_us, &X_POSE);
        tilted.imu.projected_gravity = [-0.09, 0.0, -0.996];
        engine.step_with_inputs(tilted, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = crate::stance_transition::leg12_to_joint16(&X_POSE);
        let err = engine.switch_profile("elbow").unwrap_err();
        assert!(err.to_string().contains("level ground"), "err={err}");
        assert_eq!(engine.policies.active_name(), "mock_x");

        // 2. On level ground, stationary Walking X -> elbow settles and runs StanceFlip -> E_POSE
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.fsm = FsmState::Walking;
        engine.walk_cmd = doso_core::WalkCommand::default();
        engine.switch_profile("elbow").unwrap();
        let mut saw_x2e = false;
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            engine.step_with_inputs(
                pose_proprio(now_us, &q_track),
                doso_core::RemotePadState::default(),
                now_us,
                is_50,
            );
            assert!(engine.safety.latched_fault().is_none());
            if engine.status_snapshot(now_us).gesture_name == "stance_x_to_elbow" {
                saw_x2e = true;
            }
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert!(saw_x2e);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // 3. If slumped on belly in Grounded with rear calves still on All-Elbow branch, refuse StandUp!
        engine.disable_motors(false).unwrap();
        now_us += 20_000;
        let slumped = [
            0.0, -0.5, 1.0, 0.0, 0.5, -1.0, 0.0, 2.2, -4.8, 0.0, -2.2, 4.8,
        ];
        engine.step_with_inputs(
            pose_proprio(now_us, &slumped),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        let err = engine.stand_up().unwrap_err();
        assert!(err.to_string().contains("X-zero"), "err={err}");
    }

    #[test]
    fn broadjump_200hz_regen_limiter_caps_total_and_single_motor_power() {
        use doso_core::{MitCmd16, MitTarget};
        let mut p = standing_proprio(1_000_000, 52.8, 35.0);
        // Simulate harsh 4-calf landing velocity dq = +15 rad/s against braking q_des
        let mut cmd = MitCmd16::default();
        for i in 0..12 {
            cmd.0[i] = MitTarget::leg_pd(0.0, 90.0, 6.93);
            p.joints[i].q = 0.0;
            p.joints[i].dq = 0.0;
        }
        for c in [2, 5, 8, 11] {
            p.joints[c].q = 1.8;
            p.joints[c].dq = 14.0;
            cmd.0[c] = MitTarget::leg_pd(1.2, 90.0, 6.93); // raw tau = -120 Nm -> 1680 W/calf = 6720 W total!
        }
        let safe = BrainEngine::apply_broadjump_regen_limiter(&cmd, &p, 1_050.0, 350.0);
        let mut p_tot = 0.0_f64;
        let mut p_max = 0.0_f64;
        for i in 0..12 {
            let tau = (safe.0[i].kp * (safe.0[i].q - p.joints[i].q)
                - safe.0[i].kd * p.joints[i].dq)
                .clamp(-120.0, 120.0);
            let pn = (-tau * p.joints[i].dq).max(0.0);
            p_tot += pn;
            p_max = p_max.max(pn);
        }
        assert!(p_tot <= 1_050.1, "total regen exceeded cap: {p_tot}");
        assert!(p_max <= 350.1, "single-motor regen exceeded cap: {p_max}");
        assert!(
            p_tot > 1_000.0,
            "limiter should preserve full 1050W budget: {p_tot}"
        );
    }

    #[test]
    fn motion_jump_590d_feeds_200hz_gyro_gravity_even_if_imu_pg_frozen() {
        let yaml_590 = r#"
schema_version: 2
name: motion_jump_gyro_590_mock
kind: custom
robot: thunder_v4
joint_order:
  - fr_hip_joint
  - fr_thigh_joint
  - fr_calf_joint
  - fr_foot_joint
  - fl_hip_joint
  - fl_thigh_joint
  - fl_calf_joint
  - fl_foot_joint
  - rr_hip_joint
  - rr_thigh_joint
  - rr_calf_joint
  - rr_foot_joint
  - rl_hip_joint
  - rl_thigh_joint
  - rl_calf_joint
  - rl_foot_joint
model:
  file: "mock.onnx"
  step_dt_s: 0.02
inputs:
  - tensor: obs
    history:
      length: 5
      layout: term_major
      order: oldest_first
      padding: repeat_first
    obs:
      - gyro_gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: all16, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs:
      - motion_goal_window
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.5, 0.5, 0.5, 2.0]
  lower_limits: [-1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -1.8, -4.0, -4.5, -12.5, -12.5, -12.5, -12.5]
  upper_limits: [1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 1.8, 4.0, 4.5, 12.5, 12.5, 12.5, 12.5]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  motion_jump:
    num_goal_frames: 10
    goal_frame_stride: 5
    total_policy_steps: 20
    blend_steps: 5
    ref_joint_pos:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_joint_vel:
      - [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
    ref_root_quat_w:
      - [1.0, 0.0, 0.0, 0.0]
"#;
        let mut engine = standing_engine("flat_w5");
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_590,
            b"mock-jump-590",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, None).unwrap();

        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        engine.set_jump_armed(true, now_us).unwrap();
        let launched = engine.trigger_jump(now_us, true).unwrap();
        assert_eq!(launched, "motion_jump_gyro_590_mock");

        // Feed ~90 deg nose-up rotation (~pi/2 over 0.16s at -9.817 rad/s) while imu.projected_gravity stays frozen!
        for tick in 0..33u64 {
            now_us += 5_000;
            let is_pol = tick % 4 == 0;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = [0.0, 0.0, -1.0]; // intentionally frozen!
            p.imu.gyro_rad_s = [0.0, -9.817_477_042, 0.0];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_pol);
        }
        let packed = engine
            .policies
            .get("motion_jump_gyro_590_mock")
            .unwrap()
            .graph
            .packed_input_f64(0);
        assert_eq!(packed.len(), 590);
        // Latest frame (k=4) gyro_gravity term indices in term_major layout: [4*3..4*3+3] -> [12, 13, 14]
        let gx = packed[12];
        let gz = packed[14];
        assert!(
            gx < -0.90 && gz.abs() < 0.25,
            "expected rotated gyro_gravity near [-1,0,0] even when imu_pg is frozen, got [{gx}, {}, {gz}]",
            packed[13]
        );
    }

    #[test]
    fn broadjump_hw_guard_dynamic_impedance_half_load_and_bounds() {
        let mut p = standing_proprio(1_000_000, 52.0, 35.0);
        let mut cmd = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd.0[i] = doso_core::MitTarget {
                q: p.joints[i].q + 1.2,
                dq: 0.0,
                kp: 90.0,
                kd: 6.93,
                tau: 0.0,
            };
            p.joints[i].dq = -10.0;
        }
        let spec = doso_policy::JoystickJumpSpec {
            dynamic_landing_impedance: true,
            axis_torque_caps_nm: Some([45.0, 65.0, 65.0]),
            regen_power_cap_w: 1_550.0,
            regen_joint_cap_w: 480.0,
            ..doso_policy::JoystickJumpSpec::default()
        };
        let low = [
            -0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0,
            -35.0, -35.0, -35.0,
        ];
        let high = [
            0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0,
            35.0,
        ];

        // 1a. Normal soft-landing window (phase = 0.48, mild dq=-1.5): exact dynamic Kp/Kd targets
        let mut p_mild = standing_proprio(1_000_000, 52.0, 35.0);
        let mut cmd_mild = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd_mild.0[i] = doso_core::MitTarget {
                q: p_mild.joints[i].q + 0.10,
                dq: 0.0,
                kp: 90.0,
                kd: 6.93,
                tau: 0.0,
            };
            p_mild.joints[i].dq = -1.5;
        }
        let mild_land = BrainEngine::apply_broadjump_hw_guard(
            &cmd_mild,
            &p_mild,
            spec,
            true,
            0.48,
            Some((&low, &high)),
        );
        assert!((mild_land.0[0].kp - 68.0).abs() < 1e-6);
        assert!((mild_land.0[0].kd - 8.5).abs() < 1e-6);
        assert!((mild_land.0[1].kp - 44.0).abs() < 1e-6);
        assert!((mild_land.0[1].kd - 9.8).abs() < 1e-6);

        // 1b. Harsh landing window (phase = 0.48, dq=-10.0 saturating leg_bounds):
        //     kd_exact recovery guarantees <=1550W total, <=480W/joint, <=[45,65,65] Nm, and inside leg_bounds
        let safe_land =
            BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.48, Some((&low, &high)));
        assert!((safe_land.0[0].kp - 68.0).abs() < 1e-6);
        assert!((safe_land.0[1].kp - 44.0).abs() < 1e-6);
        assert!(safe_land.0[0].kd >= 0.0 && safe_land.0[0].kd <= 8.5 + 1e-6);
        assert!(safe_land.0[1].kd >= 0.0 && safe_land.0[1].kd <= 9.8 + 1e-6);
        let mut p_tot = 0.0;
        let mut p_max = 0.0_f64;
        for i in 0..WHEEL_START_INDEX {
            assert!(
                safe_land.0[i].q >= low[i] - 1e-9 && safe_land.0[i].q <= high[i] + 1e-9,
                "joint {i} q={} out of leg bounds [{}, {}]",
                safe_land.0[i].q,
                low[i],
                high[i]
            );
            let tau_i = safe_land.0[i].kp * (safe_land.0[i].q - p.joints[i].q)
                - safe_land.0[i].kd * p.joints[i].dq;
            let cap_i = [45.0, 65.0, 65.0][i % 3];
            assert!(
                tau_i.abs() <= cap_i + 1e-3,
                "joint {i} tau {tau_i} > {cap_i}"
            );
            let pn = (-tau_i * p.joints[i].dq).max(0.0);
            p_tot += pn;
            p_max = p_max.max(pn);
        }
        assert!(p_tot <= 1_550.5, "total regen exceeded 1550W: {p_tot}");
        assert!(p_max <= 480.5, "per-joint regen exceeded 480W: {p_max}");

        // 2. Motoring takeoff (phase = 0.20): full Kp=90 + per-axis [45,65,65] Nm cap
        let mut p_takeoff = standing_proprio(1_000_000, 52.0, 35.0);
        for i in 0..WHEEL_START_INDEX {
            p_takeoff.joints[i].dq = 4.0;
        }
        let safe_to = BrainEngine::apply_broadjump_hw_guard(
            &cmd,
            &p_takeoff,
            spec,
            true,
            0.20,
            Some((&low, &high)),
        );
        assert!((safe_to.0[1].kp - 90.0).abs() < 1e-6);
        let tau_hip = safe_to.0[0].kp * (safe_to.0[0].q - p_takeoff.joints[0].q)
            - safe_to.0[0].kd * p_takeoff.joints[0].dq;
        let tau_calf = safe_to.0[2].kp * (safe_to.0[2].q - p_takeoff.joints[2].q)
            - safe_to.0[2].kd * p_takeoff.joints[2].dq;
        assert!(
            (tau_hip - 45.0).abs() < 1e-2,
            "expected hip 45Nm cap, got {tau_hip}"
        );
        assert!(
            (tau_calf - 65.0).abs() < 1e-2,
            "expected calf 65Nm cap, got {tau_calf}"
        );

        // 3. Motoring takeoff with battery current hard-lock (motor_power_cap_w = 1,400 W ≈ 35 A):
        //    8 thigh/calf + 4 hip joints pushing at dq=4.0 -> raw P_pos = 2,800 W, must cap <= 1,400 W!
        let spec_mot = doso_policy::JoystickJumpSpec {
            motor_power_cap_w: Some(1_400.0),
            ..spec
        };
        let safe_mot = BrainEngine::apply_broadjump_hw_guard(
            &cmd,
            &p_takeoff,
            spec_mot,
            true,
            0.20,
            Some((&low, &high)),
        );
        let mut p_pos_after = 0.0;
        for i in 0..WHEEL_START_INDEX {
            let tau_i = safe_mot.0[i].kp * (safe_mot.0[i].q - p_takeoff.joints[i].q)
                - safe_mot.0[i].kd * p_takeoff.joints[i].dq;
            p_pos_after += (tau_i * p_takeoff.joints[i].dq).max(0.0);
        }
        assert!(
            p_pos_after <= 1_400.5,
            "motoring power exceeded 1400W hard-lock: {p_pos_after}"
        );
        assert!(
            p_pos_after >= 1_250.0,
            "motoring hard-lock overly conservative: {p_pos_after}"
        );

        // 4. Custom configurable landing_kp / landing_kd / landing_phase_window in policy.yaml
        //    with non-90 nominal gains (kp=80, kd=5.0) must smoothly blend to exact custom targets.
        let mut cmd_custom = doso_core::MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd_custom.0[i] = doso_core::MitTarget {
                q: p_mild.joints[i].q + 0.05,
                dq: 0.0,
                kp: 80.0,
                kd: 5.0,
                tau: 0.0,
            };
        }
        let spec_custom = doso_policy::JoystickJumpSpec {
            dynamic_landing_impedance: true,
            landing_kp: [60.0, 36.0, 38.0],
            landing_kd: [9.0, 11.2, 10.5],
            landing_phase_window: [0.20, 0.30, 0.50, 0.65],
            ..spec
        };
        let custom_hold = BrainEngine::apply_broadjump_hw_guard(
            &cmd_custom,
            &p_mild,
            spec_custom,
            true,
            0.40,
            Some((&low, &high)),
        );
        assert!((custom_hold.0[0].kp - 60.0).abs() < 1e-6);
        assert!((custom_hold.0[1].kp - 36.0).abs() < 1e-6);
        assert!((custom_hold.0[2].kp - 38.0).abs() < 1e-6);
        assert!((custom_hold.0[0].kd - 9.0).abs() < 1e-6);
        assert!((custom_hold.0[1].kd - 11.2).abs() < 1e-6);
        assert!((custom_hold.0[2].kd - 10.5).abs() < 1e-6);
        let custom_outside = BrainEngine::apply_broadjump_hw_guard(
            &cmd_custom,
            &p_mild,
            spec_custom,
            true,
            0.70,
            Some((&low, &high)),
        );
        assert!((custom_outside.0[1].kp - 80.0).abs() < 1e-6);
        assert!((custom_outside.0[1].kd - 5.0).abs() < 1e-6);
    }

    #[test]
    fn runjump_slot_cruises_live_vx_leaps_instantly_and_coexists_with_broadjump() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_v0_0_17_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  stand_up_counts: 10
  sit_down_counts: 10
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.40
    cooldown_s: 1.5
    entry_settle_ticks: 5
    dynamic_landing_impedance: true
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let yaml_rj = r#"
schema_version: 2
name: thunder_runjump_v0_0_18_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  stand_up_counts: 10
  sit_down_counts: 10
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  raw_clip: [-6.0, 6.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 2.0
  vy_max: 0.4
  yaw_max: 1.0
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 2.0
    max_dy_m: 0.20
    cooldown_s: 1.2
    entry_settle_ticks: 5
    rolling_cruise: true
    dynamic_landing_impedance: true
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::default()),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let pkg_rj = LoadedPolicyPackage::load_and_verify(
            yaml_rj,
            b"mock-rj",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.register_policy(pkg_rj, Some("runjump")).unwrap();
        assert_eq!(
            engine.policies.slots().get("broadjump").map(String::as_str),
            Some("thunder_jump_v0_0_17_mock")
        );
        assert_eq!(
            engine.policies.slots().get("runjump").map(String::as_str),
            Some("thunder_runjump_v0_0_18_mock")
        );

        engine.switch_profile("runjump").unwrap();
        let mut now_us = 1_000_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 100);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Push forward walk velocity -> enters Walking and feeds live vx=1.60 into obs[250] while active=0
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 1.6,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        for _ in 0..8 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        let obs_cruise = &engine.latest_history().unwrap().observation;
        assert!((obs_cruise[250] - 1.6).abs() < 1e-9);
        assert_eq!(&obs_cruise[251..255], &[0.0, 0.0, 0.0, 0.0]);

        // Trigger leap mid-run with dx=0.0 -> inherits live walk_cmd.vx=1.60 and fires with 0 settle ticks!
        let st = engine.trigger_broadjump(0.0, 0.35, now_us).unwrap();
        assert_eq!(st.pending_settle_ticks, 0);
        assert!(st.active);
        assert!((st.cmd_dx - 1.6).abs() < 1e-9);
        assert!((st.cmd_dy - 0.20).abs() < 1e-9);

        // Complete all 80 leap ticks, then verify next idle tick seamlessly resumes cruising at vx=1.60
        for _ in 0..80 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(!engine.is_broadjump_active());
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs_post = &engine.latest_history().unwrap().observation;
        assert!((obs_post[250] - 1.6).abs() < 1e-9);
        assert_eq!(obs_post[252], 0.0);

        // Negative forward speed must clamp to 0.0 (no reverse leap)
        let st_neg = engine
            .trigger_broadjump(-1.2, -0.5, now_us + 1_500_000)
            .unwrap();
        assert_eq!(st_neg.cmd_dx, 0.0);
        assert!((st_neg.cmd_dy + 0.20).abs() < 1e-9);
    }

    #[test]
    fn locomotion_v0_0_8b_full_speed_and_yunzhuo_full_right_stick_yaw() {
        let yaml_v8b = r#"
schema_version: 2
name: thunder_locomotion_v0_0_8b_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, dof_pos_12, dof_vel_16, last_action]
outputs: { action_tensor: actions }
action_decode: { scale_per_group: [0.125, 0.25, 0.25, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 3.8
  vy_max: 1.0
  yaw_max: 1.7
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
"#;
        let yaml_bj = r#"
schema_version: 2
name: thunder_bj_speed_guard_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode: { scale_per_group: [0.15, 0.5, 0.5, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 0.66
  vy_max: 0.4
  yaw_max: 1.0
  forward_min: 0.0
  lateral_min: 0.0
  yaw_min: 0.0
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg_v8b = LoadedPolicyPackage::load_and_verify(
            yaml_v8b,
            b"mock-v8b",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj-guard",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_v8b, Some("flat")).unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.switch_profile("flat").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };
        now_us += 20_000;
        let snap0 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap0.pad,
            now_us,
            true,
        );

        // Full left & right sticks under Normal mode reach full 3.8 m/s & 1.7 rad/s directly
        now_us += 20_000;
        yz.left_stick = [0.0, 1.0];
        yz.right_stick = [-1.0, 0.0];
        let snap1 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap1.pad,
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.7).abs() < 1e-6);

        // SpeedMode::High preserves vx_max 3.8 m/s instead of capping down to 2.5 m/s
        engine.set_speed_mode(super::SpeedMode::High);
        now_us += 20_000;
        let snap2 = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap2.pad,
            now_us,
            true,
        );
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 4.2,
                vy: 0.5,
                yaw: 1.5,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);

        // Stop and switch to broadjump while YunZhuo stays healthy and SpeedMode::High remains active:
        // joystick_jump xy limits MUST NOT inflate to 2.5!
        yz.left_stick = [0.0, 0.0];
        yz.right_stick = [0.0, 0.0];
        now_us += 20_000;
        let snap_stop = machine.update(&yz, now_us);
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            snap_stop.pad,
            now_us,
            true,
        );
        assert!(engine.walk_command().is_zero());
        engine.switch_profile("broadjump").unwrap();
        for _ in 0..80 {
            now_us += 20_000;
            let snap_wait = machine.update(&yz, now_us);
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                snap_wait.pad,
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: -1.5,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 0.66).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.4).abs() < 1e-6);
    }

    #[test]
    fn climb_allows_steep_pitch_roll_and_inversion_without_tilt_trip() {
        let yaml_climb = r#"
schema_version: 2
name: thunder_climb_v2_7c_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 10, layout: frame_major, order: oldest_first, padding: repeat_first }
    obs: [ang_vel, gravity, cmd_vel, dof_pos_12, dof_vel_16, last_action]
outputs: { action_tensor: actions }
action_decode: { scale_per_group: [0.125, 0.25, 0.25, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  climb:
    max_abs_gravity_y: 0.55
    max_gravity_z: 0.35
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_climb,
            b"mock-climb",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("climb")).unwrap();
        engine.switch_profile("climb").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();

        for pg in [
            [-0.996, 0.05, -0.087], // ~85 deg nose-up platform climb
            [-0.985, 0.05, 0.174],  // ~100 deg steep nose-up pitch
            [0.996, -0.05, -0.087], // ~85 deg nose-down descent
            [0.0, 0.62, -0.78],     // lateral roll past legacy envelope
            [0.0, 0.0, 0.85],       // upside-down gravity projection
        ] {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = pg;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Walking);
            assert!(engine.safety.latched_fault().is_none());
            assert!(engine.safety.motor_output_enabled());
        }
    }

    #[test]
    fn backflip_auto_slot_does_not_collide_with_locomotion_jump_slot() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_loco_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode: { scale_per_group: [0.15, 0.5, 0.5, 5.0] }
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump: { duration_s: 1.6, max_dx_m: 0.66, max_dy_m: 0.4 }
"#;
        let mut engine = standing_engine("flat_w5");
        let pkg_bj = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-loco-jump",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg_bj, Some("jump")).unwrap();
        register_mock_jump(&mut engine);

        assert_eq!(
            engine.policies.slots().get("jump").map(String::as_str),
            Some("thunder_jump_loco_mock")
        );
        assert_eq!(
            engine.policies.slots().get("backflip").map(String::as_str),
            Some("motion_jump_mock_v2")
        );
        assert_eq!(
            engine.jump_policy_name().as_deref(),
            Some("motion_jump_mock_v2")
        );
    }

    #[test]
    fn broadjump_200hz_subtick_preserves_leg_bounds_clamping() {
        let lower = [
            -0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0,
            -35.0, -35.0, -35.0,
        ];
        let upper = [
            0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0,
            35.0,
        ];
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_200hz_bounds_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: { file: mock.onnx, step_dt_s: 0.02 }
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
inputs:
  - tensor: obs
    history: { length: 5, layout: term_major, order: oldest_first, padding: repeat_first }
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
    tail_obs: [cmd_joystick_jump]
action_decode:
  scale_per_group: [0.15, 0.5, 0.5, 5.0]
  lower_limits: [-0.95, -4.0, -0.4, -0.95, -0.4, -3.85, -0.95, -0.4, -3.85, -0.95, -4.0, -0.4, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.95, 0.4, 3.85, 0.95, 4.0, 0.4, 0.95, 4.0, 0.4, 0.95, 0.4, 3.85, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
    entry_settle_ticks: 0
    axis_torque_caps_nm: [45.0, 65.0, 65.0]
    regen_power_cap_w: 1550.0
    regen_joint_cap_w: 480.0
"#;
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml_bj,
            b"mock-bj-200hz",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();

        // 50Hz tick records Normal { leg_bounds: Some((lower, upper)), .. }
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(matches!(
            engine.last_active_mit,
            Some((
                _,
                super::MitDispatchMode::Normal {
                    leg_bounds: Some(_),
                    ..
                }
            ))
        ));

        // 200Hz sub-tick with high joint speed near upper hip bound must clamp within [lower, upper]
        let trace_before = engine.jump_trace.len();
        now_us += 5_000;
        let mut p_fast = standing_proprio(now_us, 52.0, 35.0);
        p_fast.joints[0].q = 0.94;
        p_fast.joints[0].dq = -12.0;
        engine.step_with_inputs(p_fast, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.latched_fault().is_none());
        assert_eq!(engine.jump_trace.len(), trace_before + 1);
        let last_sample = engine.jump_trace.last().unwrap();
        for i in 0..WHEEL_START_INDEX {
            assert!(
                last_sample.q_des[i] >= lower[i] - 1e-9 && last_sample.q_des[i] <= upper[i] + 1e-9,
                "200Hz sub-tick leg {i} target {} out of bounds [{}, {}]",
                last_sample.q_des[i],
                lower[i],
                upper[i]
            );
        }
    }

    #[test]
    fn height_mode_speed_limits_are_independent_of_global_speed_mode() {
        let pkg_dir = repo_root().join("models").join("packages");
        let pkg_v8b =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_locomotion_v0_0_10b_m1500"))
                .unwrap();
        let pkg_height = LoadedPolicyPackage::load_from_dir(pkg_dir.join("height_th3f11")).unwrap();
        let pkg_bj =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_jump_v0_0_19")).unwrap();
        let pkg_rj =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_runjump_v0_0_19")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg_v8b, Some("stairs")).unwrap();
        engine.register_policy(pkg_height, Some("height")).unwrap();
        engine.register_policy(pkg_bj, Some("broadjump")).unwrap();
        engine.register_policy(pkg_rj, Some("runjump")).unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Enable global SpeedMode::High and verify stairs reaches 3.8 m/s
        engine.set_speed_mode(super::SpeedMode::High);
        assert_eq!(engine.speed_mode(), super::SpeedMode::High);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 4.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);

        // Stop motion cleanly before switching to height_th3f11 while SpeedMode::High stays active
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        engine.switch_profile("height").unwrap();
        for _ in 0..50 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.speed_mode(), super::SpeedMode::High);

        // gRPC / direct velocity command must clamp strictly to height_th3f11 bounds (1.5, 0.6, 1.0)
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.5,
                vy: -2.0,
                yaw: 2.0,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 1.5).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.6).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.0).abs() < 1e-6);

        // YunZhuo full stick under global SpeedMode::High must also clamp strictly to (1.5, -0.6, 1.0)
        let mut machine = doso_hal::YunZhuoModeStateMachine::new();
        let mut yz = doso_hal::YunZhuoState {
            healthy: true,
            h: true,
            ..Default::default()
        };
        now_us += 20_000;
        let s0 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s0.pad, now_us, true);
        now_us += 20_000;
        yz.left_stick = [1.0, 1.0];
        yz.right_stick = [-1.0, 0.0];
        let s1 = machine.update(&yz, now_us);
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), s1.pad, now_us, true);
        assert!((engine.walk_command().vx - 1.5).abs() < 1e-6);
        assert!((engine.walk_command().vy + 0.6).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.0).abs() < 1e-6);

        // Zero sticks and step stationary frames before switching to broadjump / runjump
        yz.left_stick = [0.0, 0.0];
        yz.right_stick = [0.0, 0.0];
        for _ in 0..20 {
            now_us += 20_000;
            let sw = machine.update(&yz, now_us);
            engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), sw.pad, now_us, true);
        }

        for (slot, exp_vx) in [("broadjump", 0.66_f64), ("runjump", 2.2_f64)] {
            engine.switch_profile(slot).unwrap();
            for _ in 0..100 {
                now_us += 20_000;
                let sw = machine.update(&yz, now_us);
                engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), sw.pad, now_us, true);
                if engine.fsm == FsmState::Standing {
                    break;
                }
            }
            engine
                .set_walk_velocity(doso_core::WalkCommand {
                    vx: 3.0,
                    vy: -2.0,
                    yaw: 2.5,
                })
                .unwrap();
            assert!(
                (engine.walk_command().vx - exp_vx).abs() < 1e-6,
                "{slot} vx expected {exp_vx}, got {}",
                engine.walk_command().vx
            );
            assert!(
                (engine.walk_command().vy + 0.4).abs() < 1e-6,
                "{slot} vy expected -0.4, got {}",
                engine.walk_command().vy
            );
            assert!(
                (engine.walk_command().yaw - 1.0).abs() < 1e-6,
                "{slot} yaw must remain capped at 1.0 under SpeedMode::High, got {}",
                engine.walk_command().yaw
            );
            engine
                .set_walk_velocity(doso_core::WalkCommand::default())
                .unwrap();
        }
    }

    #[test]
    fn recovery_v0_0_2_seeds_rate_limit_from_fallen_pose_and_enables_wheel_assist() {
        let pkg_dir = repo_root().join("models").join("packages");
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("recovery_v0_0_2_m2501")).unwrap();
        let flat_pkg = LoadedPolicyPackage::load_from_dir(pkg_dir.join("flat_w5")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();

        let fallen_q: [f64; NUM_JOINTS] = [
            -0.05, -1.35, 2.65, 0.05, 1.35, -2.65, 0.05, 1.35, -2.65, -0.05, -1.35, 2.65, 0.0, 0.0,
            0.0, 0.0,
        ];
        let make_fallen_proprio = |ts_us: u64| {
            let mut p = standing_proprio(ts_us, 50.4, 30.0);
            p.imu.projected_gravity = [0.0, 0.0, 1.0];
            for (i, &q) in fallen_q.iter().enumerate() {
                p.joints[i].q = q;
            }
            p
        };
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            make_fallen_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );

        let tok = engine
            .recovery
            .enter("test_rec_v002", true, now_us)
            .unwrap();
        engine.enable_motors().unwrap();
        engine
            .recovery
            .enable(&tok, JointVec16(fallen_q), now_us)
            .unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "test_rec_v002", pkg, now_us)
                .unwrap();
        }

        // Tick 0 @ 50Hz: leg targets must slew from fallen_q (max delta <= 11.0 * 0.02 = 0.22 rad)
        // and wheel targets must enable L2R assist in +-6.0 rad/s (not forced to zero).
        now_us += 20_000;
        engine.step_with_inputs(
            make_fallen_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let cmd_pose = engine.last_commanded_pose;
        let max_leg_step = 11.0 * 0.02 + 1e-6;
        for (i, (&cmd_q, &fq)) in cmd_pose
            .0
            .iter()
            .zip(fallen_q.iter())
            .take(WHEEL_START_INDEX)
            .enumerate()
        {
            assert!(
                (cmd_q - fq).abs() <= max_leg_step,
                "tick-0 recovery leg {i} jumped from {fq} to {cmd_q} (delta {} > {max_leg_step})",
                (cmd_q - fq).abs()
            );
        }
        let max_wheel = cmd_pose.0[WHEEL_START_INDEX..]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            max_wheel > 1e-3 && max_wheel <= 6.0 + 1e-6,
            "expected non-zero L2R wheel assist within +-6.0 rad/s, got {:?}",
            &cmd_pose.0[WHEEL_START_INDEX..]
        );
    }

    #[test]
    fn single_motor_stale_vbus_sag_ignored_by_pack_median() {
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // One motor reporting 10.0V sag/stale packet must be ignored by pack median (other 15 at 50.4V).
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.joints[0].vbus_v = 10.0;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(engine.safety.motor_output_enabled());
        assert!(!engine.low_voltage_stand_lockout);
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Normal);
        assert_eq!(engine.fsm, FsmState::Standing);

        // True pack-wide drop below 43.0V for 155 ticks (> 3.0s debounce) must trip graceful SitDown.
        for _ in 0..155 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 41.5, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.low_voltage_stand_lockout);
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Critical);
        assert_ne!(engine.fsm, FsmState::Standing);
    }

    #[test]
    fn broadjump_hw_guard_clamps_wheel_dq_within_rs02_44_rad_s() {
        let now_us = 1_000_000u64;
        let mut p = standing_proprio(now_us, 50.4, 30.0);
        p.joints[12].dq = 43.5;

        let mut cmd = doso_core::MitCmd16::default();
        for (dst, &q) in cmd.0[..WHEEL_START_INDEX].iter_mut().zip(STANDING.iter()) {
            dst.q = q;
            dst.kp = 90.0;
            dst.kd = 6.93;
        }
        cmd.0[12].dq = 50.0;
        cmd.0[12].kd = 1.0;

        let spec = super::JoystickJumpSpec {
            motor_power_cap_w: Some(200.0),
            ..super::JoystickJumpSpec::default()
        };

        let out_none = BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.5, None);
        assert!(
            out_none.0[12].dq.abs() <= 44.0 + 1e-9,
            "unbounded fallback must clamp wheel dq within RS02 ±44.0 rad/s, got {}",
            out_none.0[12].dq
        );
        assert!((out_none.0[12].dq - 44.0).abs() < 1e-9);

        let low = [
            -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -0.41, -3.0, -6.0, -37.69,
            -37.69, -37.69, -37.69,
        ];
        let high = [
            0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 0.41, 3.0, 6.0, 37.69, 37.69, 37.69,
            37.69,
        ];
        let out_bounded =
            BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.5, Some((&low, &high)));
        assert!((out_bounded.0[12].dq - 37.69).abs() < 1e-9);

        // Both outputs must pass SafetyGate MIT range validation without HardwareLimitExceeded.
        let mut hal = BenchNullHal::new(true);
        let mut gate = doso_safety::SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        gate.filter_and_dispatch(&mut hal, &p, now_us, None, &out_none)
            .unwrap();
        gate.filter_and_dispatch(&mut hal, &p, now_us, Some((&low, &high)), &out_bounded)
            .unwrap();
    }

    #[test]
    fn height_handover_clamps_out_of_bound_entry_pose_without_profile_bound_trip() {
        let make_pkg = |name: &str, hip_lim: f64, stand12: &[f64; 12]| {
            let pose_str = format!(
                "[{}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, 0.0, 0.0, 0.0, 0.0]",
                stand12[0],
                stand12[1],
                stand12[2],
                stand12[3],
                stand12[4],
                stand12[5],
                stand12[6],
                stand12[7],
                stand12[8],
                stand12[9],
                stand12[10],
                stand12[11],
            );
            let yaml = format!(
                r#"
schema_version: 2
name: {name}
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {pose_str}
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -{hip_lim}, -3.14, -6.28, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [{hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, {hip_lim}, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: {{ hip: 90.0, thigh: 90.0, calf: 90.0 }}
  kd: {{ hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }}
  stand_kd: {{ hip: 8.0, thigh: 8.0, calf: 8.0, wheel: 5.0 }}
"#
            );
            LoadedPolicyPackage::load_and_verify(
                &yaml,
                b"mock",
                None,
                Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
            )
            .unwrap()
        };

        let wide_pose: [f64; 12] = [
            0.405, -0.55, 1.1, -0.405, -0.55, 1.1, 0.405, -0.55, 1.1, -0.405, -0.55, 1.1,
        ];
        let tight_pose: [f64; 12] = [
            0.0, -0.55, 1.1, 0.0, -0.55, 1.1, 0.0, -0.55, 1.1, 0.0, -0.55, 1.1,
        ];
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(make_pkg("wide_walk", 0.41, &wide_pose), Some("stairs"))
            .unwrap();
        engine
            .register_policy(make_pkg("tight_walk", 0.39, &tight_pose), Some("tight"))
            .unwrap();
        engine.switch_profile("stairs").unwrap();

        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &wide_pose),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        for _ in 0..100 {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &wide_pose),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        // Online switch from 0.405 hip pose into +/-0.39 tight bounds must clamp entry pose cleanly.
        engine.switch_profile("tight").unwrap();
        for _ in 0..(super::PROFILE_SWITCH_BLEND_FRAMES + 15) {
            now_us += 20_000;
            engine.step_with_inputs(
                pose_proprio(now_us, &wide_pose),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.fsm, FsmState::Standing);
    }

    #[test]
    fn standing_extreme_angle_and_tilt_keep_running_while_stale_proprio_soft_damps() {
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        let make_standing = || -> (BrainEngine, u64) {
            let mut engine = BrainEngine::new(
                Box::new(BenchNullHal::new(true)),
                SafetyConfig {
                    allow_motor_enable: true,
                    ..SafetyConfig::default()
                },
            );
            engine
                .register_policy(
                    make_mock_locomotion_pkg("mock_walk", &stand12),
                    Some("stairs"),
                )
                .unwrap();
            engine.switch_profile("stairs").unwrap();
            let mut now_us = 1_000_000u64;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            engine.enable_motors().unwrap();
            engine.stand_up().unwrap();
            now_us = drive_to_completion(&mut engine, now_us, 200);
            assert_eq!(engine.fsm, FsmState::Standing);
            (engine, now_us)
        };

        // Case A: Standing extreme leg angles and arbitrary tilt do NOT trip or drop control.
        {
            let (mut engine, mut now_us) = make_standing();
            for (q_leg, pg) in [(-4.50, [1.0, 0.0, 0.0]), (-6.00, [0.0, 0.0, 1.0])] {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[1].q = q_leg;
                p.imu.projected_gravity = pg;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                assert_eq!(engine.fsm, FsmState::Standing);
                assert!(engine.safety.motor_output_enabled());
                assert_eq!(engine.safety.latched_fault(), None);
            }
        }

        // Case B: Standing single-joint StaleProprioception triggers Kp=0 passive damping and holds cushion.
        {
            let (mut engine, mut now_us) = make_standing();
            for _ in 0..5 {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[3].online = false;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                assert_eq!(engine.fsm, FsmState::Damping);
                assert!(engine.safety.motor_output_enabled());
                assert_eq!(
                    engine.safety.latched_fault(),
                    Some(doso_safety::SafetyTripReason::StaleProprioception)
                );
            }
            for _ in 0..200 {
                now_us += 20_000;
                engine.step_with_inputs(
                    standing_proprio(now_us, 50.4, 30.0),
                    doso_core::RemotePadState::default(),
                    now_us,
                    true,
                );
                if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                    break;
                }
            }
            assert_eq!(engine.fsm, FsmState::Grounded);
            assert!(!engine.safety.motor_output_enabled());
        }
    }

    struct CaptureHal {
        inner: BenchNullHal,
        last_cmd: std::sync::Arc<std::sync::Mutex<doso_core::MitCmd16>>,
    }

    impl CaptureHal {
        fn new(last_cmd: std::sync::Arc<std::sync::Mutex<doso_core::MitCmd16>>) -> Self {
            Self {
                inner: BenchNullHal::new(true),
                last_cmd,
            }
        }
    }

    impl doso_hal::HalBackend for CaptureHal {
        fn name(&self) -> &'static str {
            self.inner.name()
        }

        fn sample_proprio(&mut self, now_us: u64) -> doso_core::ProprioFrame {
            self.inner.sample_proprio(now_us)
        }

        fn sample_remote(&mut self, now_us: u64) -> doso_core::RemotePadState {
            self.inner.sample_remote(now_us)
        }

        fn set_tx_enabled(&mut self, enabled: bool) {
            self.inner.set_tx_enabled(enabled);
        }

        fn tx_enabled(&self) -> bool {
            self.inner.tx_enabled()
        }

        fn enable_motors(&mut self) -> anyhow::Result<()> {
            self.inner.enable_motors()
        }

        fn disable_motors(&mut self, clear_errors: bool) -> anyhow::Result<()> {
            self.inner.disable_motors(clear_errors)
        }

        fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
            *self.last_cmd.lock().unwrap() = *cmd;
            self.inner.send_mit_verified(cmd)
        }

        fn diagnostics(&self) -> doso_hal::HalDiagnostics {
            self.inner.diagnostics()
        }
    }

    fn total_and_max_regen_w(cmd: &doso_core::MitCmd16, p: &doso_core::ProprioFrame) -> (f64, f64) {
        let mut p_tot = 0.0_f64;
        let mut p_max = 0.0_f64;
        for i in 0..NUM_JOINTS {
            let tau = if i < WHEEL_START_INDEX {
                (cmd.0[i].kp * (cmd.0[i].q - p.joints[i].q) - cmd.0[i].kd * p.joints[i].dq)
                    .clamp(-120.0, 120.0)
            } else {
                (cmd.0[i].kd * (cmd.0[i].dq - p.joints[i].dq)).clamp(-17.0, 17.0)
            };
            let pn = (-tau * p.joints[i].dq).max(0.0);
            p_tot += pn;
            p_max = p_max.max(pn);
        }
        (p_tot, p_max)
    }

    #[test]
    fn walking_regen_limiter_caps_nominal_and_derates_at_high_vbus() {
        use std::sync::{Arc, Mutex};

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        engine.enable_motors().unwrap();
        engine.tick_200hz(10_000);
        engine.fsm = FsmState::Walking;
        engine.last_commanded_pose = JointVec16(STANDING);

        let mut raw_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            raw_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 90.0, 6.93);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            raw_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 5.0);
        }

        // At 50.4V with wheels braking from 38 rad/s (~2584W raw), limiter caps to <= 900W / <= 300W per joint.
        let mut p_low = standing_proprio(20_000, 50.4, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_low.joints[w].dq = 38.0;
        }
        engine
            .dispatch_mit_checked(&p_low, 20_000, None, &raw_cmd)
            .unwrap();
        let sent_low = *captured.lock().unwrap();
        let (tot_low, max_low) = total_and_max_regen_w(&sent_low, &p_low);
        assert!(tot_low <= 900.1, "expected <= 900W total, got {tot_low}");
        assert!(max_low <= 300.1, "expected <= 300W joint, got {max_low}");
        assert!(tot_low > 850.0, "budget under-utilized: {tot_low}");
        assert_eq!(
            engine.last_active_mit.unwrap().0,
            raw_cmd,
            "last_active_mit must preserve raw command without compounding attenuation"
        );

        // At 58.0V+, 200Hz non-policy tick re-evaluates raw last_active_mit down to 0.25x (<= 225W / <= 75W).
        let mut p_high = standing_proprio(25_000, 58.0, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_high.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_high, doso_core::RemotePadState::default(), 25_000, false);
        let sent_high = *captured.lock().unwrap();
        let (tot_high, max_high) = total_and_max_regen_w(&sent_high, &p_high);
        assert!(
            tot_high <= 225.1,
            "expected <= 225W total at 58V, got {tot_high}"
        );
        assert!(
            max_high <= 75.1,
            "expected <= 75W joint at 58V, got {max_high}"
        );
        assert!(
            tot_high > 200.0,
            "high-vbus budget under-utilized: {tot_high}"
        );
    }

    #[test]
    fn protective_damp_regen_guard_scales_kd_purely_at_high_wheel_speed() {
        use std::sync::{Arc, Mutex};

        // Direct guard verification at low vs high wheel velocity.
        let mut damp_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            damp_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 0.0, 8.0);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            damp_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 3.0);
        }
        let mut p_slow = standing_proprio(10_000, 50.4, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_slow.joints[w].dq = 3.0;
        }
        let slow_out = BrainEngine::apply_damp_regen_guard(&damp_cmd, &p_slow);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert!((slow_out.0[w].kd - 3.0).abs() < 1e-9);
            assert_eq!(slow_out.0[w].dq, 0.0);
            assert_eq!(slow_out.0[w].kp, 0.0);
        }

        // End-to-end ProtectiveDamp via CaptureHal after StaleProprioception soft-trip.
        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let mut engine = BrainEngine::new(
            Box::new(CaptureHal::new(captured.clone())),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let stand12: [f64; 12] = std::array::from_fn(|i| STANDING[i]);
        engine
            .register_policy(
                make_mock_locomotion_pkg("mock_walk", &stand12),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("stairs").unwrap();
        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        let mut p_trip = standing_proprio(now_us, 50.4, 30.0);
        p_trip.joints[3].online = false;
        engine.step_with_inputs(p_trip, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Damping);

        now_us += 5_000;
        let mut p_spin = standing_proprio(now_us, 50.4, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_spin.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), now_us, false);
        let sent = *captured.lock().unwrap();
        let (tot, max_j) = total_and_max_regen_w(&sent, &p_spin);
        assert!(tot <= 600.1, "expected <= 600W damp regen, got {tot}");
        assert!(
            max_j <= 200.1,
            "expected <= 200W per-joint damp regen, got {max_j}"
        );
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert_eq!(sent.0[w].kp, 0.0);
            assert_eq!(sent.0[w].dq, 0.0, "pure kd scaling must keep wheel dq=0");
            assert!(sent.0[w].kd > 0.0 && sent.0[w].kd < 3.0);
        }
    }

    #[test]
    fn walk_cmd_decel_slew_ramp_smooths_braking_without_delaying_startup() {
        let yaml = r#"
schema_version: 2
name: walk_ramp_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 1
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - cmd_vel
      - dof_pos_12
      - dof_vel_16
      - last_action
action_decode:
  scale_per_group: [0.125, 0.25, 0.25, 5.0]
  raw_clip: [-100.0, 100.0]
  lower_limits: [-0.41, -3.14, 0.0, -0.41, -3.14, -3.14, -0.41, -3.14, -6.28, -0.41, -3.14, 0.0, -37.69, -37.69, -37.69, -37.69]
  upper_limits: [0.41, 3.14, 3.14, 0.41, 3.14, 0.0, 0.41, 3.14, 0.0, 0.41, 3.14, 6.28, 37.69, 37.69, 37.69, 37.69]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 3.8
  vy_max: 1.0
  yaw_max: 2.0
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("stairs")).unwrap();
        engine.switch_profile("stairs").unwrap();
        let mut now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 100);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Immediate acceleration: tick 1 feeds full (3.8, 1.0, 2.0) to policy.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 3.8,
                vy: 1.0,
                yaw: 2.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs1 = &engine.latest_history().unwrap().observation;
        assert!((obs1[6] - 3.8).abs() < 1e-6);
        assert!((obs1[7] - 1.0).abs() < 1e-6);
        assert!((obs1[8] - 2.0).abs() < 1e-6);

        // 2. Smooth deceleration to zero: first tick steps down by 0.07 vx / 0.05 vy / 0.10 yaw.
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        assert_eq!(engine.walk_command(), doso_core::WalkCommand::default());
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs2 = &engine.latest_history().unwrap().observation;
        assert!((obs2[6] - 3.73).abs() < 1e-6, "got vx={}", obs2[6]);
        assert!((obs2[7] - 0.95).abs() < 1e-6, "got vy={}", obs2[7]);
        assert!((obs2[8] - 1.90).abs() < 1e-6, "got yaw={}", obs2[8]);

        let mut prev_vx = obs2[6];
        for _ in 0..55 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            let cur_vx = engine.latest_history().unwrap().observation[6];
            assert!(cur_vx <= prev_vx + 1e-9 && cur_vx >= -1e-9);
            prev_vx = cur_vx;
        }
        assert!(
            prev_vx.abs() < 1e-6,
            "expected 0 after 1.1s decel, got {prev_vx}"
        );

        // 3. Sign reversal (+1.4 -> -0.7) ramps continuously rather than snapping negative in 1 tick.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 1.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!((engine.latest_history().unwrap().observation[6] - 1.4).abs() < 1e-6);

        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -0.7,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!((engine.latest_history().unwrap().observation[6] - 1.33).abs() < 1e-6);
    }

    #[test]
    fn yunzhuo_remote_loss_in_handstand_lands_upright_before_sitting_down() {
        let yaml = r#"
schema_version: 2
name: handstand_remote_loss_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: [-0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0, 0.0, 0.0]
  stand_up_counts: 20
  sit_down_counts: 20
inputs:
  - tensor: obs
    history:
      length: 10
      layout: frame_major
      order: oldest_first
      padding: repeat_first
    obs:
      - ang_vel
      - gravity
      - { source: velocity_cmd, scale_per_axis: [1.0, 1.0, 0.25] }
      - cmd_handstand
      - dof_pos_12
      - dof_vel_16
      - last_action
outputs:
  action_tensor: actions
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 8.0]
  lower_limits: [-0.39, -3.00, 0.02, -0.39, -0.60, -3.00, -0.39, -0.70, -3.00, -0.39, -3.00, 0.02, -35.0, -35.0, -35.0, -35.0]
  upper_limits: [0.39, 0.60, 3.00, 0.39, 3.00, -0.02, 0.39, 3.00, -0.02, 0.39, 0.70, 3.00, 35.0, 35.0, 35.0, 35.0]
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
command_limits:
  vx_max: 1.0
  vy_max: 0.6
  yaw_max: 7.5
capabilities:
  handstand:
    max_abs_gravity_y: 0.65
    min_gravity_x: -0.55
    max_gravity_z: 0.45
    right_stick_yaw_gain: 1.25
"#;
        let pkg = LoadedPolicyPackage::load_and_verify(
            yaml,
            b"mock",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(pkg, Some("flat")).unwrap();

        let mut now_us = 100_000u64;
        // Connect YunZhuo with H low -> high to arm signal-loss tracker, L1 stand up, R2 handstand=ON.
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), h_low, now_us, true);
        now_us += 20_000;
        let mut pad = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            l1: true,
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
        assert!(engine.safety.motor_output_enabled());

        pad.l1 = false;
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
            if engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        pad.r2 = true;
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad, now_us, true);
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.handstand_enabled());

        // Lose YunZhuo link while vertically inverted in Handstand (pg = [0.998, 0.0, -0.06]).
        for _ in 0..60 {
            now_us += 20_000;
            let mut inv = standing_proprio(now_us, 52.0, 30.0);
            inv.imu.projected_gravity = [0.998, 0.0, -0.06];
            engine.step_with_inputs(inv, doso_core::RemotePadState::default(), now_us, true);
            assert!(!engine.handstand_enabled());
            assert_eq!(engine.walk_command(), doso_core::WalkCommand::default());
            assert_eq!(
                engine.fsm,
                FsmState::Walking,
                "must stay in Walking policy until robot lands on 4 wheels"
            );
            assert!(engine.safety.motor_output_enabled());
        }

        // Robot lowers back onto 4 wheels: settles cleanly, runs SitDown, and disables motors.
        let mut saw_transition = false;
        for _ in 0..250 {
            now_us += 20_000;
            let up = standing_proprio(now_us, 52.0, 30.0);
            engine.step_with_inputs(up, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Transitioning {
                saw_transition = true;
            }
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert!(
            saw_transition,
            "expected graceful SitDown transition after 4-wheel landing"
        );
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
    }
}
