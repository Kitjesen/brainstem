use doso_core::{
    BodyTransitionKind, ControlOwner, FsmState, JointVec16, MitCmd16, WalkCommand, NUM_JOINTS,
};
use serde::{Deserialize, Serialize};

use crate::gestures::GesturePlayer;
use crate::stance_transition::StanceTransitionController;

pub(super) type JointBounds = ([f64; NUM_JOINTS], [f64; NUM_JOINTS]);
pub(super) type PolicyStepTarget = (JointVec16, JointBounds);

pub(super) const DAMP_RAMP_COUNTS: usize = 25; // 0.50s @ 50Hz gentle progressive ramp-down
pub(super) const DAMP_SETTLE_COUNTS: usize = 50;
pub(super) const DAMP_MAX_POST_RAMP_TICKS: usize = 250;
pub(super) const DAMP_LEG_VEL_THRESH_RAD_S: f64 = 0.15;
pub(super) const DAMP_WHEEL_VEL_THRESH_RAD_S: f64 = 0.25;
pub(super) const DAMP_GYRO_THRESH_RAD_S: f64 = 0.15;

/// Smooth SitDown anti-slam guards.
pub(super) const SIT_GAIN_BLEND_TICKS: usize = 15; // 0.30s @ 50Hz gain blend into stand_kp/stand_kd
pub(super) const SMOOTH_SIT_MIN_UPRIGHT_COS: f64 = 0.55; // upright enough (~56 deg) for controlled SitDown
pub(super) const WALKING_INFER_ERR_STREAK_LIMIT: u8 = 3; // tolerate 2 transient single-tick ONNX glitches
pub(super) const PENDING_DISABLE_DEFER_WARN_US: u64 = 3_000_000; // warn once if handstand/broadjump landing deferral exceeds 3s (never drops kp)
pub(super) const PENDING_DISABLE_MAX_DEFER_US: u64 = 5_000_000; // bounded escape to progressive Damp if non-handstand posture never becomes sittable
pub(super) const PENDING_DISABLE_SLOPE_SETTLE_US: u64 = 500_000; // allow settled 25-35 deg ramp/stair sit-down after 0.5s stationary

/// Walking -> StandUp settle thresholds (crisp response without sluggish over-waiting).
pub(super) const STAND_UP_SETTLE_WHEEL_MAX_RAD_S: f64 = 1.5;
pub(super) const STAND_UP_SETTLE_LEG_MAX_RAD_S: f64 = 1.2;
pub(super) const STAND_UP_SETTLE_GYRO_MAX_RAD_S: f64 = 0.35;
pub(super) const STAND_UP_SETTLE_REQUIRED_TICKS: usize = 5; // 100ms @ 50Hz
pub(super) const STAND_UP_SETTLE_TIMEOUT_TICKS: usize = 50; // 1.0s @ 50Hz

/// Grace window after final `MotionJump` step when landed tilted (`upright_cos < landing_min_upright_cos`),
/// holding the landing frame up to 1.0s before handing over to RL balance recovery or stiff hold (never Damping).
pub(super) const MOTION_JUMP_LANDING_GRACE_TICKS: usize = 50;
pub(super) const MOTION_JUMP_WALK_RECOVERY_MIN_COS: f64 = 0.0;

/// Two-tier 14S battery alert thresholds:
/// - Tier 1 (`44.5V` default, hysteresis release `45.2V`): early low-battery alert for audio/HUD.
/// - Tier 2 (`43.0V` default, 3.0s debounce, step-down release `44.2V`): critical low-battery telemetry alert (never interrupts control).
pub const DEFAULT_LOW_VOLTAGE_WARN_V: f32 = 44.5;
pub const DEFAULT_LOW_VOLTAGE_WARN_CLEAR_V: f32 = 45.2;
pub const DEFAULT_LOW_VOLTAGE_CRITICAL_V: f32 = 43.0;
pub const DEFAULT_LOW_VOLTAGE_LOCKOUT_RELEASE_V: f32 = 44.2;
pub(super) const LOW_VOLTAGE_WARN_DEBOUNCE_TICKS: usize = 100; // 2.0s continuous @ 50Hz
pub(super) const LOW_VOLTAGE_CLEAR_DEBOUNCE_TICKS: usize = 75; // 1.5s continuous @ 50Hz
pub(super) const LOW_VOLTAGE_DEBOUNCE_TICKS: usize = 150; // 3.0s continuous @ 50Hz
pub(super) const LOW_VOLTAGE_SIT_TIMEOUT_TICKS: usize = 650; // Retained in LowVoltageConfig schema compatibility.

/// Bounded single-joint online `overVoltage` self-recovery & deferred post-stabilization reporting.
pub(super) const OV_ONLINE_PER_JOINT_COOLDOWN_US: u64 = 10_000;
pub(super) const OV_ONLINE_RECOVERING_WINDOW_US: u64 = 10_000;
pub(super) const OV_ONLINE_STORM_WINDOW_US: u64 = 5_000_000;
pub(super) const OV_ONLINE_MAX_PER_JOINT_IN_WINDOW: usize = 6;
pub(super) const OV_ONLINE_MAX_GLOBAL_IN_WINDOW: usize = NUM_JOINTS * OV_ONLINE_MAX_PER_JOINT_IN_WINDOW;
pub(super) const OV_ONLINE_MAX_SIMULTANEOUS_JOINTS: usize = NUM_JOINTS;
pub(super) const SILENT_DISABLE_DEBOUNCE_TICKS: u8 = 2; // 10ms @ 200Hz
pub(super) const SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW: usize = 4;
pub(super) const SILENT_DISABLE_MAX_SIMULTANEOUS_JOINTS: usize = NUM_JOINTS;
pub(super) const OV_ONLINE_SUSTAINED_VBUS_ABORT_V: f32 = doso_hal::OV_REENABLE_VBUS_GATE_V;
pub(super) const OV_SUSTAINED_HIGH_VBUS_ABORT_US: u64 = doso_hal::OV_SUSTAINED_HIGH_VBUS_ABORT_US;
pub(super) const OV_GROUNDED_CLEAR_RETRY_US: u64 = 200_000;
pub(super) const OV_GROUNDED_CLEAR_MAX_ATTEMPTS: u8 = 10;
pub(super) const OV_ONLINE_REGEN_RELIEF_US: u64 = 400_000;
pub(super) const OV_ONLINE_VBUS_HIGH_RATE_US: u64 = 600_000;
pub(super) const OV_REGEN_RELIEF_TOTAL_W: f64 = 350.0;
pub(super) const OV_REGEN_RELIEF_PER_WHEEL_W: f64 = 120.0;
/// Continuous Vbus-gated DC-bus regenerative braking guard for Walking & BodyHeight paths.
/// Preserves 100% full braking authority at normal 14S battery voltages (<= 58.8 V), then
/// proactively sheds excess wheel regen as Vbus climbs past 59.5 V toward the 63 V OV trip.
pub(super) const WALK_REGEN_VBUS_TRIGGER_V: f32 = 59.5;
pub(super) const WALK_REGEN_VBUS_HIGH_RATE_V: f32 = 60.0;
pub(super) const WALK_REGEN_VBUS_FULL_V: f32 = 61.5;
pub(super) const WALK_REGEN_TRIGGER_TOTAL_CAP_W: f64 = 600.0;
pub(super) const WALK_REGEN_TRIGGER_WHEEL_CAP_W: f64 = 200.0;
pub(super) const WALK_REGEN_HIGH_VBUS_TOTAL_CAP_W: f64 = 220.0;
pub(super) const WALK_REGEN_HIGH_VBUS_WHEEL_CAP_W: f64 = 80.0;
pub(super) const WALK_REGEN_LEG_JOINT_TRIGGER_W: f64 = 60.0;
pub(super) const WALK_REGEN_LEG_KD_FLOOR_SCALE: f64 = 0.55;
pub(super) const OV_DEFERRED_STABLE_TICKS_REQUIRED: u32 = 25; // 0.5s @ 50Hz
pub(super) const OV_DEFERRED_STABLE_UPRIGHT_COS: f64 = 0.92;
pub(super) const OV_DEFERRED_STABLE_WHEEL_MAX_RAD_S: f64 = 0.60;
pub(super) const OV_DEFERRED_STABLE_GYRO_MAX_RAD_S: f64 = 0.25;

/// Hard firmware Normal-mode speed ceiling for stairs policies (defense-in-depth against
/// legacy/external OTA `policy.yaml` packages that omit `high_vx_max` and advertise `vx_max: 3.8`).
pub(super) const STAIRS_NORMAL_VX_HARD_CAP_MPS: f64 = 1.0;
pub(super) const STAIRS_NORMAL_VX_REV_HARD_CAP_MPS: f64 = 0.75;

/// Wrap-safe virtual position brake for wheels during `FsmState::Standing` (`t.kp == 0.0`,
/// pure `MitTarget::wheel_vel` restoring velocity proportional to integrated wheel displacement)
/// so standing is strictly zero-drift (`0.000 rad/s`) without triggering continuous-rotation wrap.
pub(super) const STANDING_WHEEL_LOCK_IDLE_TICKS: u16 = 8; // 160ms @ 50Hz
pub(super) const STANDING_WHEEL_LOCK_MAX_DQ_RAD_S: f64 = 0.35;
pub(super) const STANDING_WHEEL_LOCK_VIRTUAL_KP: f64 = 12.0; // N*m/rad equivalent restoring stiffness
pub(super) const STANDING_WHEEL_LOCK_MAX_DQ_CMD: f64 = 4.0;
pub(super) const STANDING_WHEEL_LOCK_RELATCH_RAD: f64 = 0.35;

/// Constant Walking deceleration & reversal slew bounds.
pub(super) const WALK_VX_DECEL_MAX_MPS2: f64 = 4.0;
pub(super) const WALK_ELBOW_BWD_DECEL_MAX_MPS2: f64 = 2.0;
pub(super) const WALK_VX_ACCEL_MAX_MPS2: f64 = 5.0;
pub(super) const WALK_VX_LOW_SPEED_INSTANT_MPS: f64 = 0.50;
pub(super) const WALK_VX_REVERSAL_SCALE: f64 = 0.85;
pub(super) const WALK_VX_REVERSAL_PAUSE_ENTRY_MPS: f64 = 1.2;
pub(super) const WALK_VX_REVERSAL_PAUSE_TICKS: u8 = 4; // 80ms @ 50Hz
pub(super) const WALK_VY_DECEL_MAX_MPS2: f64 = 5.0;
pub(super) const WALK_VY_ACCEL_MAX_MPS2: f64 = 4.0;
pub(super) const WALK_VY_LOW_SPEED_INSTANT_MPS: f64 = 0.25;
pub(super) const WALK_YAW_DECEL_MAX_RPS2: f64 = 8.0;
pub(super) const WALK_YAW_ACCEL_MAX_RPS2: f64 = 7.0;
pub(super) const WALK_YAW_LOW_SPEED_INSTANT_RPS: f64 = 0.40;
pub(super) const WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S: f64 = 4.0;
pub(super) const WALK_BRAKE_BEFORE_OPENLOOP_CMD_MPS: f64 = 0.50;
pub(super) const WALK_BRAKE_BEFORE_OPENLOOP_YAW_CMD_RPS: f64 = 0.45;
pub(super) const WALK_BRAKE_BEFORE_OPENLOOP_GYRO_Z_RAD_S: f64 = 0.45;
pub(super) const WALK_BRAKE_BEFORE_OPENLOOP_LEG_MAX_RAD_S: f64 = 2.50;
pub(super) const WALK_BRAKE_MAX_TICKS: usize = 75; // 1.5s @ 50Hz
pub(super) const WALK_HIGH_SPEED_VBUS_WHEEL_RAD_S: f64 = 18.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DeferredOvervoltageSnapshot {
    pub pending_joint_mask: u16,
    pub reported_joint_mask: u16,
    pub total_events: u32,
    pub recovered_count: u32,
    pub peak_vbus_v: f32,
    pub regen_relief_active: bool,
}

#[derive(Debug, Clone)]
pub(super) struct OvervoltageRecoveryState {
    pub(super) per_joint_recent_us: [[u64; OV_ONLINE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
    pub(super) global_recent_us: [u64; OV_ONLINE_MAX_GLOBAL_IN_WINDOW],
    pub(super) last_attempt_us: [u64; NUM_JOINTS],
    pub(super) recovering_until_us: [u64; NUM_JOINTS],
    pub(super) silent_disable_streak: [u8; NUM_JOINTS],
    pub(super) silent_disable_recent_us: [[u64; SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
    pub(super) silent_recovering_mask: u16,
    pub(super) regen_relief_until_us: u64,
    pub(super) vbus_high_rate_until_us: u64,
    pub(super) high_vbus_since_us: u64,
    pub(super) pending_grounded_clear: bool,
    pub(super) grounded_clear_last_tx_us: u64,
    pub(super) grounded_clear_attempts: u8,
    pub(super) grounded_clear_exhausted: bool,
    pub(super) pending_joint_mask: u16,
    pub(super) reported_joint_mask: u16,
    pub(super) total_events: u32,
    pub(super) recovered_count: u32,
    pub(super) peak_vbus_v: f32,
    pub(super) last_event_us: u64,
    pub(super) stable_ticks: u32,
}

impl Default for OvervoltageRecoveryState {
    fn default() -> Self {
        Self {
            per_joint_recent_us: [[0; OV_ONLINE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
            global_recent_us: [0; OV_ONLINE_MAX_GLOBAL_IN_WINDOW],
            last_attempt_us: [0; NUM_JOINTS],
            recovering_until_us: [0; NUM_JOINTS],
            silent_disable_streak: [0; NUM_JOINTS],
            silent_disable_recent_us: [[0; SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
            silent_recovering_mask: 0,
            regen_relief_until_us: 0,
            vbus_high_rate_until_us: 0,
            high_vbus_since_us: 0,
            pending_grounded_clear: false,
            grounded_clear_last_tx_us: 0,
            grounded_clear_attempts: 0,
            grounded_clear_exhausted: false,
            pending_joint_mask: 0,
            reported_joint_mask: 0,
            total_events: 0,
            recovered_count: 0,
            peak_vbus_v: 0.0,
            last_event_us: 0,
            stable_ticks: 0,
        }
    }
}

impl OvervoltageRecoveryState {
    pub(super) fn clear_all(&mut self) {
        *self = Self::default();
    }

    pub(super) fn cancel_active_windows(&mut self) {
        self.recovering_until_us = [0; NUM_JOINTS];
        self.silent_disable_streak = [0; NUM_JOINTS];
        self.silent_recovering_mask = 0;
        self.regen_relief_until_us = 0;
        self.vbus_high_rate_until_us = 0;
        self.high_vbus_since_us = 0;
        self.stable_ticks = 0;
    }

    pub(super) fn flush_pending_to_reported(&mut self) -> u16 {
        let newly_reported = self.pending_joint_mask;
        if newly_reported != 0 {
            self.reported_joint_mask |= newly_reported;
            self.pending_joint_mask = 0;
            self.stable_ticks = 0;
        }
        newly_reported
    }

    pub(super) fn count_in_window(ring: &[u64], now_us: u64) -> usize {
        ring.iter()
            .filter(|&&ts| ts > 0 && now_us.saturating_sub(ts) <= OV_ONLINE_STORM_WINDOW_US)
            .count()
    }

    pub(super) fn record_attempt(ring: &mut [u64], now_us: u64) {
        if let Some(slot) = ring.iter_mut().min() {
            *slot = now_us.max(1);
        }
    }
}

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
pub(super) const PROFILE_SWITCH_BLEND_FRAMES: usize = 12; // 0.24s smoothstep (pose, kp, kd) handover
pub(super) const WALK_ENTRY_BLEND_FRAMES: usize = 5; // 0.10s smoothstep walk-entry blend
pub(super) const HEIGHT_DOCK_RISE_RATE_MPS: f64 = 0.15; // Smooth rise to standard standing height
pub(super) const HEIGHT_DOCK_TOL_M: f64 = 0.015; // Within 1.5 cm of standard height counts as docked
pub(super) const HEIGHT_DOCK_ACTUAL_TOL_M: f64 = 0.065; // Real FK arrival tolerance before open-loop dock/SitDown
pub(super) const HEIGHT_DOCK_SETTLE_TICKS: usize = 8; // 160ms settle at dock height before gain blend
pub(super) const HEIGHT_DOCK_MAX_RISE_TICKS: usize = 250; // 5.0s cap for height rise phase
pub(super) const HEIGHT_SIT_STAND_BLEND_COUNTS: usize = 35; // 0.7s blend into standard Standing before SitDown

pub(super) const JUMP_ARM_TTL_US: u64 = 15_000_000;
pub(super) const JUMP_REQUIRED_STABLE_TICKS: usize = 25;

/// Post-stand static energy-saving hold (`FsmState::Standing`, non-height mode @ 50Hz):
/// After 0.5s stationary upright, smoothly engages sagittal gravity FF + hip lateral-squeeze
/// relaxation + softened leg Kp (locking physical height while cutting copper heat & whine).
/// Any disturbance or motion command snaps back to full `stand_kp` in 1 tick.
pub(super) const STANDING_ECO_IDLE_TICKS: usize = 25; // 0.50s @ 50Hz
pub(super) const STANDING_ECO_RAMP_TICKS: usize = 35; // 0.70s @ 50Hz
pub(super) const STANDING_ECO_KP_SCALE: f64 = 0.58;
pub(super) const STANDING_ECO_KD_SCALE: f64 = 0.80;
pub(super) const STANDING_ECO_KP_MIN_X: f64 = 115.0;
pub(super) const STANDING_ECO_KP_MIN_ELBOW: f64 = 145.0;
pub(super) const STANDING_ECO_HIP_RELAX_MAX_RAD: f64 = 0.05;
pub(super) const STANDING_ECO_IDLE_LEG_DQ_MAX: f64 = 0.15;
pub(super) const STANDING_ECO_IDLE_GYRO_MAX: f64 = 0.20;
pub(super) const STANDING_ECO_IDLE_UPRIGHT_COS: f64 = 0.99;
pub(super) const STANDING_ECO_WAKE_GYRO_MAX: f64 = 0.35;
pub(super) const STANDING_ECO_WAKE_UPRIGHT_COS: f64 = 0.985;
pub(super) const STANDING_ECO_WAKE_Q_ERR_RAD: f64 = 0.06;

/// Grounded belly-rest auto-unload (`FsmState::Grounded`, motors enabled @ 50Hz):
/// After 0.5s stationary on belly, smoothly ramps leg gains down to low-heat idle park
/// (`kp=15, kd=3`, `< 0.5 W` copper heat) while keeping motors armed for instant `StandUp`.
pub(super) const GROUNDED_IDLE_UNLOAD_DELAY_TICKS: usize = 25; // 0.50s @ 50Hz
pub(super) const GROUNDED_IDLE_UNLOAD_RAMP_TICKS: usize = 25; // 0.50s @ 50Hz
pub(super) const GROUNDED_IDLE_LEG_KP: f64 = 15.0;
pub(super) const GROUNDED_IDLE_LEG_KD: f64 = 3.0;
pub(super) const GROUNDED_IDLE_WHEEL_KD: f64 = 2.0;
pub(super) const GROUNDED_IDLE_DRIFT_CLAMP_RAD: f64 = 0.08;
pub(super) const GROUNDED_IDLE_WAKE_LEG_DQ_MAX: f64 = 0.40;
pub(super) const GROUNDED_IDLE_WAKE_GYRO_MAX: f64 = 0.35;

/// Full-RL continuous eco-standing (`FsmState::Standing` & `(0,0,0)` stationary `FsmState::Walking` @ 50Hz):
/// Runs `09_stand_x_eco` / `10_stand_elbow_eco` closed-loop at 50Hz (+ 200Hz wheel virtual-kp inner loop),
/// ramping 0..25 (0.50s) from nominal stance into minimal-copper-heat eco stance and pinning frame 25 forever.
pub(super) const RL_STANDING_HOLD_FRAME: usize = 25;
pub(super) const RL_STANDING_MIN_UPRIGHT_COS: f64 = 0.65;
pub(super) const WALKING_ECO_IDLE_TICKS: usize = 75; // 1.50s @ 50Hz stopped at (0,0,0)
pub(super) const WALKING_ECO_IDLE_WHEEL_MAX_RAD_S: f64 = 0.50;
pub(super) const WALKING_ECO_IDLE_GYRO_MAX_RAD_S: f64 = 0.25;
pub(super) const WALKING_ECO_IDLE_UPRIGHT_COS: f64 = 0.94;
pub(super) const WALKING_ECO_WAKE_UPRIGHT_COS: f64 = 0.85;

pub const MIN_SPEED_SCALE: f64 = 0.10;
pub const MAX_SPEED_SCALE: f64 = 1.00;
pub const DEFAULT_SPEED_SCALE: f64 = 1.00;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum SpeedMode {
    #[default]
    Normal = 0,
    High = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpeedLimitSnapshot {
    pub mode: SpeedMode,
    pub scale: f64,
    pub normal_vx_max: f64,
    pub high_vx_max: f64,
    pub effective_vx_max: f64,
    pub effective_vy_max: f64,
    pub effective_yaw_max: f64,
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
    pub dock_height_m: f64,
    pub estimated_height_m: Option<f64>,
    pub rate_mps: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ExternalSessionState {
    pub active: bool,
    pub session_id: String,
    pub session_token: String,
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
    pub grpc_lease_expires_us: u64,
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
pub(super) struct BroadjumpState {
    pub(super) active_step: Option<usize>,
    pub(super) pending_delay_ticks: usize,
    pub(super) cmd_dx: f64,
    pub(super) cmd_dy: f64,
    pub(super) total_steps: usize,
    pub(super) last_completed_us: Option<u64>,
    pub(super) last_outcome: String,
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
pub(super) enum MitDispatchMode {
    Normal {
        leg_bounds: Option<([f64; NUM_JOINTS], [f64; NUM_JOINTS])>,
    },
    ProtectiveDamp,
    ControlledFaultSit,
    Gesture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WalkBrakeTarget {
    StandUp,
    SitDown,
}

#[allow(clippy::large_enum_variant)]
pub(super) enum TransitionTask {
    WalkBrakeThen {
        target_after: WalkBrakeTarget,
        settled_ticks: usize,
        waited_ticks: usize,
        infer_err_streak: u8,
    },
    StandUp {
        start: JointVec16,
        target: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
        step: usize,
        total: usize,
        pending_sit_down: bool,
        pending_stance_flip_to: Option<String>,
    },
    SitDown {
        start: JointVec16,
        target: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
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
        infer_err_streak: u8,
    },
    HeightRiseThenSit {
        dock_height_m: f64,
        rise_ticks: usize,
        settled_ticks: usize,
        infer_err_streak: u8,
    },
    MotionJump {
        policy_name: String,
        step: usize,
        total_policy_steps: usize,
        in_blend: bool,
        blend_hold_entry_pose: bool,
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
        landing_grace_ticks: usize,
        infer_err_streak: u8,
        last_tick_us: u64,
        last_imu_ts_us: u64,
        gyro_gravity: [f64; 3],
        prev_gyro_rad_s: [f64; 3],
        gyro_low_rate_hold_s: f64,
        peak_leg_tau_nm: f64,
        peak_wheel_tau_nm: f64,
        min_upright_cos: f64,
    },
    RlPosture {
        policy_name: String,
        clip_name: String,
        clip_idx: usize,
        step: usize,
        total_policy_steps: usize,
        target_is_sit: bool,
        target_is_elbow: bool,
        target_profile: String,
        pending_chain_clip: Option<String>,
        pending_sit_down: bool,
        in_blend: bool,
        blend_step: usize,
        blend_total: usize,
        blend_entry_pose: JointVec16,
        blend_entry_kp: JointVec16,
        blend_entry_kd: JointVec16,
        blend_target_pose: JointVec16,
        wheel_q_rel: [f64; 4],
        prev_wheel_dq: [f64; 4],
        wheel_q_des: [f64; 4],
        wheel_virtual_kp: f64,
        wheel_kd: [f64; 4],
        infer_err_streak: u8,
        last_tick_us: u64,
        last_imu_ts_us: u64,
        gyro_gravity: [f64; 3],
        prev_gyro_rad_s: [f64; 3],
        gyro_low_rate_hold_s: f64,
    },
}

/// Active continuous closed-loop RL eco-standing session (`09_stand_x_eco` / `10_stand_elbow_eco`).
#[derive(Debug, Clone)]
pub(super) struct RlStandingState {
    pub(super) policy_name: String,
    pub(super) clip_name: String,
    pub(super) clip_idx: usize,
    pub(super) step: usize,
    pub(super) hold_frame: usize,
    pub(super) wheel_q_rel: [f64; 4],
    pub(super) prev_wheel_dq: [f64; 4],
    pub(super) wheel_q_des: [f64; 4],
    pub(super) wheel_virtual_kp: f64,
    pub(super) wheel_kd: [f64; 4],
    pub(super) infer_err_streak: u8,
    pub(super) last_tick_us: u64,
    pub(super) last_imu_ts_us: u64,
    pub(super) gyro_gravity: [f64; 3],
    pub(super) prev_gyro_rad_s: [f64; 3],
    pub(super) gyro_low_rate_hold_s: f64,
}

pub(super) const JUMP_TRACE_CAPACITY: usize = 1200;

#[derive(Debug, Clone, Copy)]
pub(super) struct JumpTraceSample {
    pub(super) t_ms: f32,
    pub(super) step: u16,
    pub(super) in_blend: u8,
    pub(super) vbus_min: f32,
    pub(super) vbus_max: f32,
    pub(super) p_net_w: f32,
    pub(super) p_regen_w: f32,
    pub(super) pg: [f32; 3],
    pub(super) gyro: [f32; 3],
    pub(super) q: [f32; NUM_JOINTS],
    pub(super) dq: [f32; NUM_JOINTS],
    pub(super) tau: [f32; NUM_JOINTS],
    pub(super) q_des: [f32; NUM_JOINTS],
    pub(super) fault_mask: u16,
}
