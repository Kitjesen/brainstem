use std::collections::VecDeque;

use anyhow::{bail, Result};
use doso_core::{
    flat_index_to_leg_can, BodyTransitionKind, ControlArbiter, ControlOwner, FsmState, JointVec16,
    MitCmd16, MitTarget, ProprioFrame, RemotePadState, WalkCommand, NUM_JOINTS,
    ROBSTRIDE_FAULT_OVERVOLTAGE, WHEEL_START_INDEX,
};
use doso_hal::{shape_signed_command, HalBackend};
use doso_policy::{
    CommandLimitsSpec, JoystickJumpSpec, LoadedPolicyPackage, MotionJumpSpec, PolicyEvalContext,
    PolicyLoadReport, PolicyRegistry, ShadowEvalReport, ShadowEvaluator,
};
use doso_safety::{SafetyConfig, SafetyGate, COMPRESSED_OVERVOLTAGE_BIT};
use serde::{Deserialize, Serialize};

use crate::gestures::{GestureCatalog, GestureClip, GesturePlayer, GesturePose};
use crate::handover::{blend_walk_entry, BodyHeightController};
use crate::recovery::{generate_session_token, RecoveryPhase, RecoveryRuntime, RecoverySnapshot};
use crate::stance_transition::{
    crosses_rear_knee_branch, has_any_elbow_rear_calf, is_all_elbow_pose,
    is_asymmetric_rear_knee_branch, leg12_to_joint16, pitch_from_projected_gravity,
    StanceDirection, StanceTransitionController, E_POSE, X_POSE, X_SIT_POSE,
};

type JointBounds = ([f64; NUM_JOINTS], [f64; NUM_JOINTS]);
type PolicyStepTarget = (JointVec16, JointBounds);

const DAMP_RAMP_COUNTS: usize = 25; // 0.50s @ 50Hz gentle progressive ramp-down
const DAMP_SETTLE_COUNTS: usize = 50;
const DAMP_MAX_POST_RAMP_TICKS: usize = 250;
const DAMP_LEG_VEL_THRESH_RAD_S: f64 = 0.15;
const DAMP_WHEEL_VEL_THRESH_RAD_S: f64 = 0.25;
const DAMP_GYRO_THRESH_RAD_S: f64 = 0.15;

/// Smooth SitDown anti-slam guards.
const SIT_GAIN_BLEND_TICKS: usize = 15; // 0.30s @ 50Hz gain blend into stand_kp/stand_kd
const SMOOTH_SIT_MIN_UPRIGHT_COS: f64 = 0.55; // upright enough (~56 deg) for controlled SitDown
const WALKING_INFER_ERR_STREAK_LIMIT: u8 = 3; // tolerate 2 transient single-tick ONNX glitches
const PENDING_DISABLE_DEFER_WARN_US: u64 = 3_000_000; // warn once if handstand/broadjump landing deferral exceeds 3s (never drops kp)
const PENDING_DISABLE_MAX_DEFER_US: u64 = 5_000_000; // bounded escape to progressive Damp if non-handstand posture never becomes sittable
const PENDING_DISABLE_SLOPE_SETTLE_US: u64 = 500_000; // allow settled 25-35 deg ramp/stair sit-down after 0.5s stationary

/// Walking -> StandUp settle thresholds (crisp response without sluggish over-waiting).
const STAND_UP_SETTLE_WHEEL_MAX_RAD_S: f64 = 1.5;
const STAND_UP_SETTLE_GYRO_MAX_RAD_S: f64 = 0.35;
const STAND_UP_SETTLE_REQUIRED_TICKS: usize = 5; // 100ms @ 50Hz
const STAND_UP_SETTLE_TIMEOUT_TICKS: usize = 50; // 1.0s @ 50Hz

/// Grace window after final `MotionJump` step when landed tilted (`upright_cos < landing_min_upright_cos`),
/// holding the landing frame up to 1.0s before handing over to RL balance recovery or stiff hold (never Damping).
const MOTION_JUMP_LANDING_GRACE_TICKS: usize = 50;
const MOTION_JUMP_WALK_RECOVERY_MIN_COS: f64 = 0.0;

/// Two-tier 14S battery alert thresholds:
/// - Tier 1 (`44.5V` default, hysteresis release `45.2V`): early low-battery alert for audio/HUD.
/// - Tier 2 (`43.0V` default, 3.0s debounce, step-down release `44.2V`): critical low-battery telemetry alert (never interrupts control).
pub const DEFAULT_LOW_VOLTAGE_WARN_V: f32 = 44.5;
pub const DEFAULT_LOW_VOLTAGE_WARN_CLEAR_V: f32 = 45.2;
pub const DEFAULT_LOW_VOLTAGE_CRITICAL_V: f32 = 43.0;
pub const DEFAULT_LOW_VOLTAGE_LOCKOUT_RELEASE_V: f32 = 44.2;
const LOW_VOLTAGE_WARN_DEBOUNCE_TICKS: usize = 100; // 2.0s continuous @ 50Hz
const LOW_VOLTAGE_CLEAR_DEBOUNCE_TICKS: usize = 75; // 1.5s continuous @ 50Hz
const LOW_VOLTAGE_DEBOUNCE_TICKS: usize = 150; // 3.0s continuous @ 50Hz
const LOW_VOLTAGE_SIT_TIMEOUT_TICKS: usize = 650; // Retained in LowVoltageConfig schema compatibility.

/// Bounded single-joint online `overVoltage` self-recovery & deferred post-stabilization reporting.
const OV_ONLINE_PER_JOINT_COOLDOWN_US: u64 = 25_000;
const OV_ONLINE_RECOVERING_WINDOW_US: u64 = 25_000;
const OV_ONLINE_STORM_WINDOW_US: u64 = 5_000_000;
const OV_ONLINE_MAX_PER_JOINT_IN_WINDOW: usize = 4;
const OV_ONLINE_MAX_GLOBAL_IN_WINDOW: usize = 16;
const OV_ONLINE_MAX_SIMULTANEOUS_JOINTS: usize = 8;
const SILENT_DISABLE_DEBOUNCE_TICKS: u8 = 2; // 10ms @ 200Hz
const SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW: usize = 2;
const SILENT_DISABLE_MAX_SIMULTANEOUS_JOINTS: usize = 4;
const OV_ONLINE_SUSTAINED_VBUS_ABORT_V: f32 = doso_hal::OV_REENABLE_VBUS_GATE_V;
const OV_SUSTAINED_HIGH_VBUS_ABORT_US: u64 = 30_000;
const OV_GROUNDED_CLEAR_RETRY_US: u64 = 200_000;
const OV_GROUNDED_CLEAR_MAX_ATTEMPTS: u8 = 10;
const OV_ONLINE_REGEN_RELIEF_US: u64 = 400_000;
const OV_ONLINE_VBUS_HIGH_RATE_US: u64 = 600_000;
const OV_REGEN_RELIEF_TOTAL_W: f64 = 350.0;
const OV_REGEN_RELIEF_PER_WHEEL_W: f64 = 120.0;
const OV_DEFERRED_STABLE_TICKS_REQUIRED: u32 = 25; // 0.5s @ 50Hz
const OV_DEFERRED_STABLE_UPRIGHT_COS: f64 = 0.92;
const OV_DEFERRED_STABLE_WHEEL_MAX_RAD_S: f64 = 0.60;
const OV_DEFERRED_STABLE_GYRO_MAX_RAD_S: f64 = 0.25;

/// Constant Walking deceleration & reversal slew bounds.
const WALK_VX_DECEL_MAX_MPS2: f64 = 4.0;
const WALK_VX_ACCEL_MAX_MPS2: f64 = 5.0;
const WALK_VX_LOW_SPEED_INSTANT_MPS: f64 = 0.50;
const WALK_VX_REVERSAL_SCALE: f64 = 0.85;
const WALK_VX_REVERSAL_PAUSE_ENTRY_MPS: f64 = 1.2;
const WALK_VX_REVERSAL_PAUSE_TICKS: u8 = 4; // 80ms @ 50Hz
const WALK_VY_DECEL_MAX_MPS2: f64 = 5.0;
const WALK_VY_ACCEL_MAX_MPS2: f64 = 4.0;
const WALK_VY_LOW_SPEED_INSTANT_MPS: f64 = 0.25;
const WALK_YAW_DECEL_MAX_RPS2: f64 = 8.0;
const WALK_YAW_ACCEL_MAX_RPS2: f64 = 7.0;
const WALK_YAW_LOW_SPEED_INSTANT_RPS: f64 = 0.40;
const WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S: f64 = 4.0;
const WALK_BRAKE_BEFORE_OPENLOOP_CMD_MPS: f64 = 0.50;
const WALK_BRAKE_MAX_TICKS: usize = 75; // 1.5s @ 50Hz
const WALK_HIGH_SPEED_VBUS_WHEEL_RAD_S: f64 = 18.0;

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
struct OvervoltageRecoveryState {
    per_joint_recent_us: [[u64; OV_ONLINE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
    global_recent_us: [u64; OV_ONLINE_MAX_GLOBAL_IN_WINDOW],
    last_attempt_us: [u64; NUM_JOINTS],
    recovering_until_us: [u64; NUM_JOINTS],
    silent_disable_streak: [u8; NUM_JOINTS],
    silent_disable_recent_us: [[u64; SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW]; NUM_JOINTS],
    silent_recovering_mask: u16,
    regen_relief_until_us: u64,
    vbus_high_rate_until_us: u64,
    high_vbus_since_us: u64,
    pending_grounded_clear: bool,
    grounded_clear_last_tx_us: u64,
    grounded_clear_attempts: u8,
    grounded_clear_exhausted: bool,
    pending_joint_mask: u16,
    reported_joint_mask: u16,
    total_events: u32,
    recovered_count: u32,
    peak_vbus_v: f32,
    last_event_us: u64,
    stable_ticks: u32,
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
    fn clear_all(&mut self) {
        *self = Self::default();
    }

    fn cancel_active_windows(&mut self) {
        self.recovering_until_us = [0; NUM_JOINTS];
        self.silent_disable_streak = [0; NUM_JOINTS];
        self.silent_recovering_mask = 0;
        self.regen_relief_until_us = 0;
        self.vbus_high_rate_until_us = 0;
        self.high_vbus_since_us = 0;
        self.stable_ticks = 0;
    }

    fn flush_pending_to_reported(&mut self) -> u16 {
        let newly_reported = self.pending_joint_mask;
        if newly_reported != 0 {
            self.reported_joint_mask |= newly_reported;
            self.pending_joint_mask = 0;
            self.stable_ticks = 0;
        }
        newly_reported
    }

    fn count_in_window(ring: &[u64], now_us: u64) -> usize {
        ring.iter()
            .filter(|&&ts| ts > 0 && now_us.saturating_sub(ts) <= OV_ONLINE_STORM_WINDOW_US)
            .count()
    }

    fn record_attempt(ring: &mut [u64], now_us: u64) {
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
const PROFILE_SWITCH_BLEND_FRAMES: usize = 12; // 0.24s smoothstep (pose, kp, kd) handover
const WALK_ENTRY_BLEND_FRAMES: usize = 5; // 0.10s smoothstep walk-entry blend
const HEIGHT_DOCK_RISE_RATE_MPS: f64 = 0.15; // Smooth rise to standard standing height
const HEIGHT_DOCK_TOL_M: f64 = 0.015; // Within 1.5 cm of standard height counts as docked
const HEIGHT_DOCK_SETTLE_TICKS: usize = 8; // 160ms settle at dock height before gain blend
const HEIGHT_DOCK_MAX_RISE_TICKS: usize = 250; // 5.0s cap for height rise phase
const HEIGHT_SIT_STAND_BLEND_COUNTS: usize = 35; // 0.7s blend into standard Standing before SitDown

const JUMP_ARM_TTL_US: u64 = 15_000_000;
const JUMP_REQUIRED_STABLE_TICKS: usize = 25;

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
    ControlledFaultSit,
    Gesture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkBrakeTarget {
    StandUp,
    SitDown,
}

#[allow(clippy::large_enum_variant)]
enum TransitionTask {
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
    in_motion_jump_tick: bool,
    walk_cmd: WalkCommand,
    ramped_walk_cmd: WalkCommand,
    walk_vx_zero_pause_ticks: u8,
    walk_vx_entered_high_reversal: bool,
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
    low_voltage_cfg: LowVoltageConfig,
    battery_alert: BatteryAlertLevel,
    low_voltage_warn_ticks: usize,
    low_voltage_clear_ticks: usize,
    low_voltage_ticks: usize,
    ov_recovery: OvervoltageRecoveryState,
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
    shutting_down: bool,
    shutdown_started_us: Option<u64>,
    pending_disable_after_sit: bool,
    pending_disable_started_us: Option<u64>,
    pending_disable_defer_warned: bool,
    controlled_fault_sit: bool,
    walking_infer_err_streak: u8,
    standing_height_infer_err_streak: u8,
    tick_counter: u64,
}

impl BrainEngine {
    pub fn new(hal: Box<dyn HalBackend>, safety_cfg: SafetyConfig) -> Self {
        let nominal_stand = [
            -0.12, -0.93, 1.96, 0.12, 0.93, -1.96, 0.12, 0.93, -1.96, -0.12, -0.93, 1.96, 0.0, 0.0,
            0.0, 0.0,
        ];
        #[cfg(not(test))]
        init_jump_trace_worker();
        Self {
            hal,
            safety: SafetyGate::new(safety_cfg),
            arbiter: ControlArbiter::new_with_timeouts(1_000, 350),
            policies: PolicyRegistry::default(),
            gestures: GestureCatalog::with_builtins(&nominal_stand),
            height: BodyHeightController::default(),
            recovery: RecoveryRuntime::default(),
            external: ExternalSessionState::default(),
            fsm: FsmState::Grounded,
            speed_mode: SpeedMode::Normal,
            transition_task: None,
            in_motion_jump_tick: false,
            walk_cmd: WalkCommand::default(),
            ramped_walk_cmd: WalkCommand::default(),
            walk_vx_zero_pause_ticks: 0,
            walk_vx_entered_high_reversal: false,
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
            low_voltage_cfg: LowVoltageConfig::from_env(),
            battery_alert: BatteryAlertLevel::Normal,
            low_voltage_warn_ticks: 0,
            low_voltage_clear_ticks: 0,
            low_voltage_ticks: 0,
            ov_recovery: OvervoltageRecoveryState::default(),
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
            shutting_down: false,
            shutdown_started_us: None,
            pending_disable_after_sit: false,
            pending_disable_started_us: None,
            pending_disable_defer_warned: false,
            controlled_fault_sit: false,
            walking_infer_err_streak: 0,
            standing_height_infer_err_streak: 0,
            tick_counter: 0,
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    pub fn pending_disable_after_sit(&self) -> bool {
        self.pending_disable_after_sit
    }

    pub fn controlled_fault_sit(&self) -> bool {
        self.controlled_fault_sit
    }

    pub fn rt_shm_flags(&self) -> (FsmState, ControlOwner, bool, bool) {
        (
            self.fsm,
            self.arbiter.owner(),
            self.safety.motor_output_enabled(),
            self.safety.latched_fault().is_some(),
        )
    }

    pub fn register_policy(
        &mut self,
        pkg: LoadedPolicyPackage,
        slot: Option<&str>,
    ) -> Result<PolicyLoadReport> {
        let (report, prev) = self.register_policy_returning_prev(pkg, slot)?;
        drop(prev);
        Ok(report)
    }

    /// Registers a policy package without binding or overriding the `"backflip"` slot.
    pub fn register_package_only(
        &mut self,
        pkg: LoadedPolicyPackage,
    ) -> (PolicyLoadReport, Option<LoadedPolicyPackage>) {
        let kind = pkg.graph.manifest().kind;
        let (report, prev) = self.policies.register_returning_prev(pkg);
        if kind == doso_policy::PolicyKind::Recovery {
            self.recovery.set_policy(report.name.clone(), true);
        }
        self.sync_height_spec();
        (report, prev)
    }

    pub fn register_policy_returning_prev(
        &mut self,
        pkg: LoadedPolicyPackage,
        slot: Option<&str>,
    ) -> Result<(PolicyLoadReport, Option<LoadedPolicyPackage>)> {
        let kind = pkg.graph.manifest().kind;
        let has_jump = pkg.graph.manifest().capabilities.motion_jump.is_some();
        let (report, prev) = self.policies.register_returning_prev(pkg);
        if kind == doso_policy::PolicyKind::Recovery {
            self.recovery.set_policy(report.name.clone(), true);
        }
        if let Some(s) = slot {
            self.policies.bind_slot(s, &report.name)?;
        } else if has_jump {
            self.policies.bind_slot("backflip", &report.name)?;
        }
        self.sync_height_spec();
        Ok((report, prev))
    }

    /// Captures a lightweight snapshot of the recent proprioception ring and command context
    /// so callers can drop any `BrainEngine` lock before running Shadow Mode ONNX inference.
    pub fn shadow_snapshot(&self, max_frames: usize) -> (Vec<ProprioFrame>, WalkCommand, f64) {
        let capped = max_frames.clamp(1, 500);
        let frames: Vec<ProprioFrame> = if self.recent_proprio_ring.is_empty() {
            vec![self.latest_proprio; capped.max(10)]
        } else {
            self.recent_proprio_ring
                .iter()
                .rev()
                .take(capped)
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
        if self.shutting_down {
            bail!("Profile switch refused during shutdown");
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            bail!("Profile switch refused while smooth SitDown-to-disable is in progress");
        }
        if self.recovery.selected() || self.external.active {
            bail!("Profile switch refused while Recovery or External control session is active");
        }
        if self.is_broadjump_active() {
            bail!("Profile switch refused while Broadjump is active");
        }
        if self.handstand_cmd {
            bail!("Profile switch refused while Handstand is active");
        }
        if let Some(reason) = self.safety.latched_fault() {
            bail!("Profile switch refused: latched safety fault {reason:?}");
        }
        let resolved = self.policies.resolve_locomotion(name_or_slot)?;
        if self.policies.active_name() == resolved {
            return Ok(resolved);
        }
        if self.fsm != FsmState::Grounded
            && self.has_proprio
            && (!self.latest_proprio.imu.online
                || !self.latest_proprio.imu.projected_gravity[2].is_finite()
                || (-self.latest_proprio.imu.projected_gravity[2]) < 0.75)
        {
            bail!(
                "Profile switch refused: robot not upright/online (upright_cos={:.2})",
                -self.latest_proprio.imu.projected_gravity[2]
            );
        }

        match self.fsm {
            FsmState::Grounded => {
                self.cancel_broadjump("profile_switch");
                self.jump_armed_until_us = 0;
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
                self.cancel_broadjump("profile_switch");
                self.jump_armed_until_us = 0;
                let (stand_kp, stand_kd) = self.active_stand_gains();
                self.execute_online_profile_switch(resolved, stand_kp, stand_kd, false)
            }
            FsmState::Walking => {
                if !self.walk_cmd.is_zero()
                    || self.is_walking_high_speed_for_openloop(&self.latest_proprio)
                {
                    bail!("Profile switch refused while moving or braking: stop walking first");
                }
                self.cancel_broadjump("profile_switch");
                self.jump_armed_until_us = 0;
                self.ramped_walk_cmd = WalkCommand::default();
                self.walk_vx_zero_pause_ticks = 0;
                self.walk_vx_entered_high_reversal = false;
                let (infer_kp, infer_kd) = self.active_infer_gains();
                self.execute_online_profile_switch(resolved, infer_kp, infer_kd, true)
            }
            other => {
                bail!(
                    "Profile switch requires Grounded, Standing, or stationary Walking state (current={other:?})"
                );
            }
        }
    }

    fn execute_online_profile_switch(
        &mut self,
        resolved: String,
        fallback_kp: JointVec16,
        fallback_kd: JointVec16,
        from_walking: bool,
    ) -> Result<String> {
        if self.policies.active_name() == resolved {
            return Ok(resolved);
        }
        let target_has_height = self
            .policies
            .get(&resolved)
            .and_then(|p| p.graph.manifest().capabilities.body_height.as_ref())
            .is_some();
        let entry_pose = self.last_commanded_pose.discard_wheels();
        let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
            self.last_commanded_kp
        } else {
            fallback_kp
        };
        let entry_kd = if self.last_commanded_kd.0[0] > 0.0 {
            self.last_commanded_kd
        } else {
            fallback_kd
        };
        let target_stand_pose = self
            .policies
            .get(&resolved)
            .map(|p| JointVec16(p.graph.manifest().kinematics.standing_pose).discard_wheels())
            .unwrap_or(entry_pose);
        let current_pose = if self.has_proprio {
            self.latest_proprio.positions().discard_wheels()
        } else {
            entry_pose
        };
        if is_asymmetric_rear_knee_branch(&current_pose.0) {
            bail!(
                "Profile switch refused: asymmetric rear-knee branch (RR_calf={:.2}, RL_calf={:.2})",
                current_pose.0[8],
                current_pose.0[11]
            );
        }
        let need_stance_flip = crosses_rear_knee_branch(&current_pose.0, &target_stand_pose.0);
        let need_settle = from_walking
            && self.has_proprio
            && !Self::is_walk_settle_stationary(&self.latest_proprio);

        // Fast path: non-height or height (same rear-knee branch) -> body-height policy (0.8s bumpless handover in Standing).
        if target_has_height && !need_stance_flip && !need_settle {
            let prev_height_supported = self.height.supported;
            let prev_h = self.height.current_m;
            let active = self.policies.switch_active(&resolved)?;
            self.sync_height_spec();
            let anchor = if prev_height_supported {
                prev_h.clamp(self.height.min_m, self.height.max_m)
            } else {
                self.height.max_m
            };
            self.height.anchor_height(anchor);
            self.height.start_handover(entry_pose, entry_kp, entry_kd);
            if let Some(pkg) = self.policies.active() {
                self.gestures
                    .reanchor_builtins(&pkg.graph.manifest().kinematics.standing_pose);
            }
            self.walk_cmd = WalkCommand::default();
            self.fsm = FsmState::Standing;
            tracing::info!(
                target = %active,
                anchor_height_m = format_args!("{anchor:.3}"),
                "Online profile switch -> body-height bumpless handover"
            );
            return Ok(active);
        }

        // Settling walk or height -> non-height: settle and/or rise to dock height first if needed,
        // then either 4W StanceFlip or 0.8s blend (or height handover if height->height after settling).
        let need_rise = !target_has_height
            && self.height.supported
            && self.height.current_m < self.height.max_m - HEIGHT_DOCK_TOL_M;
        let dock_height_m = self.height.max_m;
        self.walk_cmd = WalkCommand::default();
        if need_settle || need_rise {
            self.fsm = FsmState::Transitioning;
            if need_rise {
                self.height.target_m = dock_height_m;
            }
            tracing::info!(
                target = %resolved,
                need_settle,
                need_rise,
                from_h = format_args!("{:.3}", self.height.current_m),
                dock_h = format_args!("{:.3}", dock_height_m),
                need_stance_flip,
                "Online profile switch: settling/docking cleanly first"
            );
            self.transition_task = Some(TransitionTask::ProfileSwitch {
                target_profile: resolved.clone(),
                settling_walk: need_settle,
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
                infer_err_streak: 0,
            });
        } else {
            self.fsm = FsmState::Transitioning;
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
                    "Online profile switch -> smooth gain/pose blend"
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
                    infer_err_streak: 0,
                });
            }
        }
        Ok(resolved)
    }

    pub fn rollback_slot(&mut self, slot: &str) -> Result<String> {
        if self.shutting_down
            || self.recovery.selected()
            || self.external.active
            || self.is_jump_active()
        {
            bail!(
                "Policy rollback refused during shutdown, Recovery, ExternalControl, or MotionJump"
            );
        }
        let affects_active = slot == "recovery"
            || self
                .policies
                .slots()
                .get(slot)
                .is_some_and(|cur| cur == self.policies.active_name());
        if affects_active && (self.fsm != FsmState::Grounded || self.safety.motor_output_enabled())
        {
            bail!("Active policy rollback requires Grounded state and disabled motors");
        }
        let prev = self.policies.rollback_slot(slot)?;
        if slot == "recovery" {
            self.recovery.set_policy(prev.clone(), true);
        }
        if affects_active {
            if let Some(pkg) = self.policies.active() {
                self.gestures
                    .reanchor_builtins(&pkg.graph.manifest().kinematics.standing_pose);
            }
            self.height.clear_handover();
            self.sync_height_spec();
        }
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
        if self.shutting_down {
            bail!("Body height update refused during shutdown");
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            bail!("Body height update refused while smooth SitDown-to-disable is in progress");
        }
        if matches!(
            self.transition_task,
            Some(TransitionTask::HeightRiseThenSit { .. })
                | Some(TransitionTask::ProfileSwitch {
                    rising_to_dock: true,
                    ..
                })
        ) {
            bail!("Body height update refused during height dock / SitDown transition");
        }
        self.height
            .set_target(height_m, self.fsm == FsmState::Grounded)?;
        Ok(self.body_height_status())
    }

    pub fn recovery_status(&self) -> RecoverySnapshot {
        let grounded_free = !self.shutting_down
            && self.fsm == FsmState::Grounded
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
            grpc_lease_expires_us: self.arbiter.lease_expires_us(),
            last_accepted_sequence: self.arbiter.last_sequence(),
            accepted_count: acc,
            rejected_count: rej,
            active_profile: self.policies.active_name().to_string(),
        }
    }

    pub fn latest_proprio(&self) -> &ProprioFrame {
        &self.latest_proprio
    }

    fn validate_enable_proprio_at(&self, now_us: Option<u64>) -> Result<()> {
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
        if let Some(t_now) = now_us {
            if self.has_proprio
                && t_now.saturating_sub(self.latest_proprio.monotonic_us)
                    > self.safety.config().max_proprio_age_us
            {
                bail!(
                    "EnableMotors refused: stale proprioception (age={}us > timeout={}us)",
                    t_now.saturating_sub(self.latest_proprio.monotonic_us),
                    self.safety.config().max_proprio_age_us
                );
            }
        }
        for (i, j) in self.latest_proprio.joints.iter().enumerate() {
            if j.status_code == 1 || j.status_code == 3 {
                bail!(
                    "EnableMotors refused: joint {i} unsafe status_code={}",
                    j.status_code
                );
            }
            if (j.error_bits != 0 || j.fault_bits != 0)
                && !SafetyGate::is_bus_voltage_only_fault(j, self.safety.config().max_temp_c)
            {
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

    fn enable_motors_internal(&mut self, now_us: Option<u64>) -> Result<()> {
        if self.shutting_down {
            bail!("EnableMotors refused during shutdown");
        }
        if self.fsm != FsmState::Grounded {
            bail!(
                "EnableMotors requires Grounded state (current={:?})",
                self.fsm
            );
        }
        if self.ov_recovery.pending_grounded_clear {
            bail!("EnableMotors refused: waiting for grounded overVoltage cleanup (< 59.5V)");
        }
        self.validate_enable_proprio_at(now_us)?;
        self.safety.enable_motors(self.hal.as_mut())?;
        self.grounded_hold_pose = None;
        self.ov_recovery.clear_all();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.pending_disable_after_sit = false;
        self.pending_disable_started_us = None;
        self.pending_disable_defer_warned = false;
        self.controlled_fault_sit = false;
        self.walking_infer_err_streak = 0;
        self.standing_height_infer_err_streak = 0;
        tracing::info!(
            online_mask = format_args!("0x{:04x}", self.latest_proprio.online_mask()),
            "Motors enabled in Grounded state"
        );
        Ok(())
    }

    pub fn enable_motors(&mut self) -> Result<()> {
        self.enable_motors_internal(None)
    }

    pub fn enable_motors_at(&mut self, now_us: u64) -> Result<()> {
        self.enable_motors_internal(Some(now_us))
    }

    pub fn recovery_enter(&mut self, op_id: &str, now_us: u64) -> Result<String> {
        if self.shutting_down {
            bail!("Recovery refused during shutdown");
        }
        if self.recovery.selected()
            && self.recovery.phase() == RecoveryPhase::Failed
            && !self.safety.motor_output_enabled()
            && self.hal.motor_disable_confirmed()
        {
            self.recovery.force_abort();
            if self.fsm == FsmState::Recovery {
                self.fsm = FsmState::Grounded;
            }
        }
        let grounded_free = self.recovery_status().availability == 2 && !self.recovery.selected();
        self.recovery.enter(op_id, grounded_free, now_us)
    }

    pub fn recovery_enable_motors(&mut self, token: &str, now_us: u64) -> Result<()> {
        if !self.recovery.selected() {
            bail!("Recovery.Enable requires active Recovery session");
        }
        self.recovery.authorize_for_enable(token, now_us)?;
        self.validate_enable_proprio_at(Some(now_us))?;
        let pos = self.latest_proprio.positions();
        if has_any_elbow_rear_calf(&pos.0) {
            bail!(
                "Recovery.Enable refused: rear calves are on All-Elbow branch (RR_calf={:.2}, RL_calf={:.2}); disable motors and return rear legs to X-zero before recovery",
                pos.0[8],
                pos.0[11]
            );
        }
        self.safety.enable_motors(self.hal.as_mut())?;
        if let Err(err) = self.recovery.enable(token, pos, now_us) {
            let _ = self.safety.disable_motors(self.hal.as_mut(), false);
            return Err(err);
        }
        self.grounded_hold_pose = None;
        self.ov_recovery.clear_all();
        self.fsm = FsmState::Recovery;
        tracing::info!(
            online_mask = format_args!("0x{:04x}", self.latest_proprio.online_mask()),
            "Motors enabled for RobotRecovery"
        );
        Ok(())
    }

    pub fn recovery_exit(&mut self, token: &str) -> Result<()> {
        self.recovery.verify_token(token)?;
        let phase = self.recovery.phase();
        let enabled = self.safety.motor_output_enabled();
        if phase == RecoveryPhase::Standing && enabled {
            let hold_pose = self.recovery.hold_pose().discard_wheels();
            self.recovery.exit(token)?;
            let (stand_kp, stand_kd) = self.active_stand_gains();
            self.last_commanded_pose = hold_pose;
            self.last_commanded_kp = stand_kp;
            self.last_commanded_kd = stand_kd;
            self.last_active_mit = Some((
                MitCmd16::from_action_and_gains(&hold_pose, &stand_kp, &stand_kd),
                MitDispatchMode::Normal { leg_bounds: None },
            ));
            if let Some(pkg) = self.policies.active_mut() {
                pkg.reset();
            }
            let target_elbow = self
                .policies
                .active()
                .is_some_and(|p| is_all_elbow_pose(&p.graph.manifest().kinematics.standing_pose));
            if target_elbow {
                let active_name = self.policies.active_name().to_string();
                self.begin_stance_flip(
                    active_name,
                    StanceDirection::XToElbow,
                    hold_pose,
                    stand_kp,
                    stand_kd,
                    false,
                );
                tracing::info!(
                    "Recovery exited cleanly from Standing -> chaining XToElbow StanceFlip for active All-Elbow profile"
                );
            } else {
                if self.height.supported {
                    self.height.anchor_height(self.height.max_m);
                    self.height.start_handover(hold_pose, stand_kp, stand_kd);
                }
                self.fsm = FsmState::Standing;
                tracing::info!("Recovery exited cleanly from Standing -> handed over to Standing");
            }
        } else if matches!(
            phase,
            RecoveryPhase::Recovering
                | RecoveryPhase::Balanced
                | RecoveryPhase::Lowering
                | RecoveryPhase::ProneHold
                | RecoveryPhase::StandUp
                | RecoveryPhase::SitDown
        ) && enabled
        {
            self.recovery.exit(token)?;
            let can_sit = matches!(
                phase,
                RecoveryPhase::Balanced | RecoveryPhase::StandUp | RecoveryPhase::SitDown
            ) && self.can_smooth_sit_now(&self.latest_proprio);
            if can_sit {
                self.prepare_upright_recovery_or_external_for_sit();
                self.fsm = FsmState::Standing;
                let _ = self.safe_sit_and_disable("recovery_exit");
                tracing::info!(
                    ?phase,
                    "Recovery exited while upright -> smooth SitDown before disable"
                );
            } else {
                self.enter_damp();
                tracing::info!(
                    ?phase,
                    "Recovery exited during non-upright motion -> slow progressive Damping"
                );
            }
        } else {
            let _ = self.disable_motors(false);
            self.recovery.exit(token)?;
            if self.fsm == FsmState::Recovery {
                self.fsm = FsmState::Grounded;
            }
        }
        Ok(())
    }

    pub fn recovery_cancel(&mut self, token: &str) -> Result<()> {
        self.recovery.verify_token(token)?;
        let phase = self.recovery.phase();
        let active_motion = matches!(
            phase,
            RecoveryPhase::Recovering
                | RecoveryPhase::Balanced
                | RecoveryPhase::Lowering
                | RecoveryPhase::ProneHold
                | RecoveryPhase::StandUp
                | RecoveryPhase::SitDown
                | RecoveryPhase::Standing
        );
        self.recovery.cancel(token)?;
        if active_motion && self.safety.motor_output_enabled() {
            let can_sit = matches!(
                phase,
                RecoveryPhase::Standing
                    | RecoveryPhase::Balanced
                    | RecoveryPhase::StandUp
                    | RecoveryPhase::SitDown
            ) && self.can_smooth_sit_now(&self.latest_proprio);
            self.recovery.abort_to_failed(false);
            if can_sit {
                self.prepare_upright_recovery_or_external_for_sit();
                self.fsm = FsmState::Standing;
                let _ = self.safe_sit_and_disable("recovery_cancel");
            } else {
                self.enter_damp_internal(false);
            }
        } else {
            let _ = self.disable_motors(false);
            self.recovery
                .abort_to_failed(self.hal.motor_disable_confirmed());
            if self.fsm == FsmState::Recovery {
                self.fsm = FsmState::Grounded;
            }
        }
        Ok(())
    }

    pub fn verify_external_token(&self, token: &str) -> Result<()> {
        if !self.external.active || self.fsm != FsmState::External {
            bail!("No active ExternalControl session (current={:?})", self.fsm);
        }
        if token.is_empty() || token != self.external.session_token {
            bail!("ExternalControl session_token mismatch");
        }
        Ok(())
    }

    pub fn verify_external_token_at(&self, token: &str, now_us: u64) -> Result<()> {
        self.verify_external_token(token)?;
        if now_us >= self.external.expires_us {
            bail!("ExternalControl lease already expired");
        }
        Ok(())
    }

    pub fn external_enable_motors(&mut self) -> Result<()> {
        self.external_enable_motors_internal(None)
    }

    pub fn external_enable_motors_at(&mut self, now_us: u64) -> Result<()> {
        if now_us >= self.external.expires_us {
            bail!("ExternalControl.Enable refused: lease already expired");
        }
        self.external_enable_motors_internal(Some(now_us))
    }

    fn external_enable_motors_internal(&mut self, now_us: Option<u64>) -> Result<()> {
        if self.shutting_down {
            bail!("ExternalControl.Enable refused during shutdown");
        }
        if self.fsm != FsmState::External || !self.external.active {
            bail!(
                "ExternalControl.Enable requires active External session (current={:?})",
                self.fsm
            );
        }
        if self.ov_recovery.pending_grounded_clear {
            bail!("ExternalControl.Enable refused: waiting for grounded overVoltage cleanup (< 59.5V)");
        }
        self.validate_enable_proprio_at(now_us)?;
        self.external.latest_cmd = None;
        self.external.last_sequence = 0;
        self.safety.enable_motors(self.hal.as_mut())?;
        self.grounded_hold_pose = None;
        self.ov_recovery.clear_all();
        self.pending_disable_after_sit = false;
        self.pending_disable_started_us = None;
        self.pending_disable_defer_warned = false;
        self.controlled_fault_sit = false;
        self.walking_infer_err_streak = 0;
        self.standing_height_infer_err_streak = 0;
        Ok(())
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
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.transition_task = None;
        self.pending_disable_after_sit = false;
        self.pending_disable_started_us = None;
        self.pending_disable_defer_warned = false;
        self.controlled_fault_sit = false;
        self.walking_infer_err_streak = 0;
        self.standing_height_infer_err_streak = 0;
        self.low_voltage_ticks = 0;
        self.ov_recovery.cancel_active_windows();
        if clear_errors {
            self.ov_recovery.clear_all();
        } else {
            let flushed = self.ov_recovery.flush_pending_to_reported();
            if flushed != 0 {
                tracing::warn!(
                    joint_mask = format_args!("0x{flushed:04x}"),
                    total_events = self.ov_recovery.total_events,
                    recovered = self.ov_recovery.recovered_count,
                    "Reporting deferred online-cleared overVoltage fault(s) on motor disable"
                );
            }
        }
        self.grounded_hold_pose = None;
        self.last_active_mit = None;
        self.external.latest_cmd = None;
        self.external.last_sequence = 0;
        if self.fsm != FsmState::External && self.fsm != FsmState::Recovery {
            self.fsm = FsmState::Grounded;
        }
        tracing::info!(clear_errors, fsm = ?self.fsm, "Motors disabled");
        let res = self.safety.disable_motors(self.hal.as_mut(), clear_errors);
        if self.recovery.selected() {
            if matches!(
                self.recovery.phase(),
                RecoveryPhase::Waiting
                    | RecoveryPhase::Recovering
                    | RecoveryPhase::Balanced
                    | RecoveryPhase::Lowering
                    | RecoveryPhase::ProneHold
                    | RecoveryPhase::StandUp
                    | RecoveryPhase::Standing
                    | RecoveryPhase::SitDown
            ) {
                self.recovery
                    .abort_to_failed(self.hal.motor_disable_confirmed());
            } else if self.recovery.phase() == RecoveryPhase::Failed {
                self.recovery
                    .set_motor_disable_confirmed(self.hal.motor_disable_confirmed());
            }
        }
        res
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
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.transition_task = None;
        self.pending_disable_after_sit = false;
        self.pending_disable_started_us = None;
        self.pending_disable_defer_warned = false;
        self.controlled_fault_sit = false;
        self.walking_infer_err_streak = 0;
        self.standing_height_infer_err_streak = 0;
        self.low_voltage_ticks = 0;
        self.ov_recovery.clear_all();
        self.grounded_hold_pose = None;
        self.last_active_mit = None;
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.fsm = FsmState::Grounded;
        tracing::info!("Motor fault latch cleared; FSM reset to Grounded");
        self.safety.clear_fault(self.hal.as_mut())
    }

    fn is_walking_high_speed_for_openloop(&self, proprio: &ProprioFrame) -> bool {
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .filter(|j| j.online && j.dq.is_finite())
            .map(|j| j.dq.abs())
            .fold(0.0_f64, f64::max);
        self.ramped_walk_cmd.vx.abs() > WALK_BRAKE_BEFORE_OPENLOOP_CMD_MPS
            || self.ramped_walk_cmd.vy.abs() > 0.30
            || max_wheel_dq > WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S
    }

    pub fn stand_up(&mut self) -> Result<()> {
        self.stand_up_internal(None)
    }

    pub fn stand_up_at(&mut self, now_us: u64) -> Result<()> {
        self.stand_up_internal(Some(now_us))
    }

    fn stand_up_internal(&mut self, now_us: Option<u64>) -> Result<()> {
        if self.shutting_down {
            bail!("StandUp refused during shutdown");
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            bail!("StandUp refused while smooth SitDown-to-disable is in progress");
        }
        self.cancel_pending_broadjump("stand_up");
        if self.is_broadjump_active() {
            bail!("StandUp refused while Broadjump is active");
        }
        let is_gesture = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)));
        if self.fsm != FsmState::Grounded && self.fsm != FsmState::Walking && !is_gesture {
            bail!(
                "StandUp requires Grounded, Walking, or active Gesture state (current={:?})",
                self.fsm
            );
        }
        if self.fsm == FsmState::Walking
            && (self.handstand_cmd
                || (self.has_proprio && (-self.latest_proprio.imu.projected_gravity[2]) < 0.85))
        {
            self.handstand_cmd = false;
            self.walk_cmd = WalkCommand::default();
            tracing::warn!(
                upright_cos = format_args!("{:.3}", -self.latest_proprio.imu.projected_gravity[2]),
                "StandUp deferred during Walking handstand/tilt: landing onto 4 wheels first"
            );
            return Ok(());
        }
        self.jump_armed_until_us = 0;
        if !self.safety.motor_output_enabled() {
            bail!("StandUp requires motors to be enabled first");
        }
        if let Some(reason) = self.safety.latched_fault() {
            bail!("StandUp refused: latched safety fault {reason:?}");
        }
        if self.has_proprio || self.hal.name().starts_with("socketcan") {
            let mask = self.latest_proprio.online_mask();
            if mask != 0xFFFF || !self.latest_proprio.imu.online {
                bail!(
                    "StandUp refused: incomplete proprioception (online_mask=0x{mask:04x}, imu_online={})",
                    self.latest_proprio.imu.online
                );
            }
            if let Some(t_now) = now_us {
                if self.has_proprio
                    && t_now.saturating_sub(self.latest_proprio.monotonic_us)
                        > self.safety.config().max_proprio_age_us
                {
                    bail!(
                        "StandUp refused: stale proprioception (age={}us > timeout={}us)",
                        t_now.saturating_sub(self.latest_proprio.monotonic_us),
                        self.safety.config().max_proprio_age_us
                    );
                }
            }
        }
        if self.fsm == FsmState::Walking
            && self.is_walking_high_speed_for_openloop(&self.latest_proprio)
        {
            self.walk_cmd = WalkCommand::default();
            self.fsm = FsmState::Transitioning;
            self.transition_task = Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::StandUp,
                settled_ticks: 0,
                waited_ticks: 0,
                infer_err_streak: 0,
            });
            tracing::info!(
                ramped_vx = format_args!("{:.2}", self.ramped_walk_cmd.vx),
                "StandUp during high-speed Walking: braking along constant-power curve before open-loop StandUp"
            );
            return Ok(());
        }
        let Some(pkg) = self.policies.active() else {
            bail!("No active locomotion policy loaded");
        };
        let active_name = self.policies.active_name().to_string();
        let target = JointVec16(pkg.graph.manifest().kinematics.standing_pose).discard_wheels();
        let counts = pkg.graph.manifest().kinematics.stand_up_counts;
        let start = self.latest_proprio.positions().discard_wheels();
        let from_grounded = self.fsm == FsmState::Grounded;
        if is_asymmetric_rear_knee_branch(&start.0) {
            bail!(
                "StandUp refused: asymmetric rear-knee branch (RR_calf={:.2}, RL_calf={:.2})",
                start.0[8],
                start.0[11]
            );
        }
        let target_elbow = is_all_elbow_pose(&target.0);

        if from_grounded && has_any_elbow_rear_calf(&start.0) {
            bail!(
                "StandUp refused: rear calves are on All-Elbow branch while Grounded (RR_calf={:.2}, RL_calf={:.2}); disable motors and return rear legs to X-zero before standing",
                start.0[8],
                start.0[11]
            );
        } else if from_grounded && target_elbow {
            self.begin_stand_up_chained(
                start,
                leg12_to_joint16(&X_POSE),
                counts,
                false,
                Some(active_name),
            );
        } else if crosses_rear_knee_branch(&start.0, &target.0) {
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
        let (stand_kp, stand_kd) = self.active_stand_gains();
        let entry_kp = if self.fsm == FsmState::Grounded {
            stand_kp
        } else if self.last_commanded_kp.0[0] > 0.0 {
            self.last_commanded_kp
        } else {
            stand_kp
        };
        let entry_kd = if self.fsm == FsmState::Grounded {
            stand_kd
        } else if self.last_commanded_kd.0[0] > 0.0 {
            self.last_commanded_kd
        } else {
            stand_kd
        };
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("stand_up");
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.last_active_mit = None;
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
            entry_kp,
            entry_kd,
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
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("stance_flip");
        self.force_wheel_stop = false;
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

    fn can_smooth_sit_now(&self, proprio: &ProprioFrame) -> bool {
        if proprio.online_mask() == 0
            && (self.has_proprio || self.hal.name().starts_with("socketcan"))
        {
            return false;
        }
        if self.policies.active().is_none() {
            return false;
        }
        let pos = proprio.positions();
        if is_asymmetric_rear_knee_branch(&pos.0) {
            return false;
        }
        if self.has_proprio || proprio.imu.online {
            let uc = -proprio.imu.projected_gravity[2];
            if !uc.is_finite() || uc < SMOOTH_SIT_MIN_UPRIGHT_COS {
                return false;
            }
        }
        true
    }

    fn begin_sit_down_from(&mut self, start: JointVec16, target: JointVec16, total: usize) {
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("sit_down");
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        let (stand_kp, stand_kd) = self.active_stand_gains();
        let entry_kp = if self.last_commanded_kp.0[..WHEEL_START_INDEX]
            .iter()
            .any(|&k| k > 0.0)
        {
            self.last_commanded_kp.discard_wheels()
        } else {
            stand_kp
        };
        let entry_kd = if self.last_commanded_kd.0[..WHEEL_START_INDEX]
            .iter()
            .any(|&k| k > 0.0)
        {
            self.last_commanded_kd
        } else {
            stand_kd
        };
        let seed_cmd = MitCmd16::from_action_and_gains(&start, &entry_kp, &entry_kd);
        if self.controlled_fault_sit {
            self.last_active_mit = Some((
                self.safety.soft_hold_frame(&self.latest_proprio, &seed_cmd),
                MitDispatchMode::ControlledFaultSit,
            ));
        } else {
            self.last_active_mit = Some((seed_cmd, MitDispatchMode::Normal { leg_bounds: None }));
        }
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;
        tracing::info!(
            counts = total,
            controlled_fault_sit = self.controlled_fault_sit,
            pending_disable_after_sit = self.pending_disable_after_sit,
            "SitDown started"
        );
        self.transition_task = Some(TransitionTask::SitDown {
            start,
            target,
            entry_kp,
            entry_kd,
            step: 0,
            total,
        });
    }

    pub fn sit_down(&mut self) -> Result<()> {
        self.sit_down_with_walking_min_cos(0.85)
    }

    fn sit_down_with_walking_min_cos(&mut self, walking_min_upright_cos: f64) -> Result<()> {
        if self.fsm == FsmState::Transitioning {
            if matches!(
                self.transition_task,
                Some(TransitionTask::StandUp {
                    pending_sit_down: true,
                    ..
                }) | Some(TransitionTask::HeightRiseThenSit { .. })
                    | Some(TransitionTask::SitDown { .. })
                    | Some(TransitionTask::WalkBrakeThen {
                        target_after: WalkBrakeTarget::SitDown,
                        ..
                    })
                    | Some(TransitionTask::StanceFlip {
                        pending_sit_down: true,
                        ..
                    })
            ) {
                // Already recovering/sitting down; ignore duplicate L2/SitDown.
                return Ok(());
            }
            if let Some(TransitionTask::WalkBrakeThen { target_after, .. }) =
                &mut self.transition_task
            {
                *target_after = WalkBrakeTarget::SitDown;
                tracing::info!("SitDown queued after active WalkBrakeThen settles");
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
        self.cancel_pending_broadjump("sit_down");
        if self.fsm == FsmState::Walking
            && !self.controlled_fault_sit
            && (self.handstand_cmd
                || self.is_broadjump_active()
                || (self.has_proprio
                    && (-self.latest_proprio.imu.projected_gravity[2]) < walking_min_upright_cos))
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
        if self.fsm != FsmState::Walking
            && !self.controlled_fault_sit
            && !self.can_smooth_sit_now(&self.latest_proprio)
        {
            bail!(
                "SitDown refused: robot is not upright/safe for smooth SitDown (fsm={:?}, upright_cos={:.3})",
                self.fsm,
                -self.latest_proprio.imu.projected_gravity[2]
            );
        }
        self.jump_armed_until_us = 0;
        let kinematics = {
            let Some(pkg) = self.policies.active() else {
                bail!("No active locomotion policy loaded");
            };
            pkg.graph.manifest().kinematics.clone()
        };
        let start =
            Self::sanitize_joint_vec16(self.latest_proprio.positions(), self.last_commanded_pose)
                .discard_wheels();
        if is_asymmetric_rear_knee_branch(&start.0) {
            bail!(
                "SitDown refused: asymmetric rear-knee branch (RR_calf={:.2}, RL_calf={:.2})",
                start.0[8],
                start.0[11]
            );
        }
        if !self.controlled_fault_sit
            && self.fsm == FsmState::Walking
            && self.is_walking_high_speed_for_openloop(&self.latest_proprio)
        {
            self.walk_cmd = WalkCommand::default();
            self.fsm = FsmState::Transitioning;
            self.transition_task = Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::SitDown,
                settled_ticks: 0,
                waited_ticks: 0,
                infer_err_streak: 0,
            });
            tracing::info!(
                ramped_vx = format_args!("{:.2}", self.ramped_walk_cmd.vx),
                "SitDown during high-speed Walking: braking along constant-power curve before StandUp->SitDown"
            );
            return Ok(());
        }
        if self.height.supported
            && (self.fsm == FsmState::Standing || self.fsm == FsmState::Walking)
        {
            // Body-height mode ALWAYS restores standard Standing (0.44m W5 upright pose) first,
            // then chains into SitDown — preventing direct fold-down from low crouch poses.
            self.walk_cmd = WalkCommand::default();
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
                    infer_err_streak: 0,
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
            self.begin_stand_up_from(
                start,
                standing_target,
                kinematics.stand_up_counts.min(50),
                true,
            );
        } else if has_any_elbow_rear_calf(&start.0) {
            // Safe All-Elbow SitDown: ALWAYS flip back to X (><) on all 4 wheels first,
            // then fold cleanly into canonical X-zero [0;12] (never folds to -6.18!).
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

    /// Analytic smooth `SitDown -> Grounded -> disable_motors(false)` used when an ONNX policy
    /// fails repeatedly (`>= WALKING_INFER_ERR_STREAK_LIMIT`). Never calls `HeightRiseThenSit` so it
    /// never re-enters a broken neural network policy, falling back to `enter_damp()` only when
    /// smooth analytic sitting is physically impossible.
    fn analytic_smooth_sit_and_disable(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        reason: &str,
    ) {
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        if !self.safety.motor_output_enabled() || self.fsm == FsmState::Grounded {
            let _ = self.disable_motors(false);
            return;
        }
        if self.fsm == FsmState::Damping {
            return;
        }
        if self.can_smooth_sit_now(proprio) {
            let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
                .iter()
                .filter(|j| j.online && j.dq.is_finite())
                .map(|j| j.dq.abs())
                .fold(0.0_f64, f64::max);
            if max_wheel_dq > WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S {
                tracing::warn!(
                    reason,
                    max_wheel_dq = format_args!("{max_wheel_dq:.2}"),
                    "Analytic smooth SitDown skipped while wheels still moving fast; falling back to slow progressive Damping"
                );
                self.enter_damp();
                return;
            }
            if let Some((active_name, kinematics)) = self.policies.active().map(|p| {
                (
                    self.policies.active_name().to_string(),
                    p.graph.manifest().kinematics.clone(),
                )
            }) {
                let start =
                    Self::sanitize_joint_vec16(proprio.positions(), self.last_commanded_pose)
                        .discard_wheels();
                if !is_asymmetric_rear_knee_branch(&start.0) {
                    self.pending_disable_after_sit = true;
                    self.pending_disable_started_us = Some(now_us);
                    self.pending_disable_defer_warned = false;
                    if has_any_elbow_rear_calf(&start.0) {
                        let (stand_kp, stand_kd) = self.active_stand_gains();
                        let entry_kp = if self.last_commanded_kp.0[0] > 0.0 {
                            self.last_commanded_kp.discard_wheels()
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
                    tracing::warn!(
                        reason,
                        "Sustained policy inference failure; executing analytic smooth SitDown before disabling motors"
                    );
                    return;
                }
            }
        }
        tracing::warn!(
            reason,
            upright_cos = format_args!("{:.3}", -proprio.imu.projected_gravity[2]),
            "Sustained policy inference failure while non-upright/unseated; entering slow progressive Damping"
        );
        self.enter_damp();
    }

    /// Hands over directly from `MotionJump` into the active `Walking` RL balance controller
    /// at zero velocity so mild-to-large non-inverted landing tilts recover actively instead of collapsing.
    fn handover_motion_jump_to_walking(
        &mut self,
        entry_pose: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
    ) {
        let entry_pose = entry_pose.discard_wheels();
        if let Some(pkg) = self.policies.active_mut() {
            pkg.reset();
            pkg.seed_previous_target(entry_pose);
        }
        if self.height.supported {
            self.height.anchor_height(self.height.max_m);
            self.height.start_handover(entry_pose, entry_kp, entry_kd);
        }
        self.walk_entry_pose = entry_pose;
        self.walk_entry_frame = 0;
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.jump_stable_ticks = 0;
        self.transition_task = None;
        self.fsm = FsmState::Walking;
    }

    fn prepare_upright_recovery_or_external_for_sit(&mut self) {
        if let Some(pkg) = self.policies.active_mut() {
            pkg.reset();
        }
        if self.height.supported {
            self.height.clear_handover();
            self.height.anchor_height(self.height.max_m);
        }
    }

    /// Smoothly transitions an upright robot into `SitDown -> Grounded -> disable_motors(false)`
    /// so stopping/disabling never slams the robot to the ground.
    ///
    /// - If already `Grounded` or motors are already disabled: disables immediately.
    /// - If upright and controllable: executes smooth `SitDown` (deferring cleanly through
    ///   handstand/broadjump/MotionJump landing onto 4 wheels if needed) and disables motors upon reaching `Grounded`.
    /// - If already lying inverted or sitting is impossible: falls back to slow 0.50s
    ///   progressive ramp `enter_damp()`.
    pub fn safe_sit_and_disable(&mut self, reason: &str) -> Result<()> {
        let now_us = self.latest_proprio.monotonic_us;
        if !self.safety.motor_output_enabled() || self.fsm == FsmState::Grounded {
            return self.disable_motors(false);
        }
        if self.fsm == FsmState::Damping {
            return Ok(());
        }
        if self.controlled_fault_sit {
            self.pending_disable_after_sit = true;
            if self.pending_disable_started_us.is_none() {
                self.pending_disable_started_us = Some(now_us);
                self.pending_disable_defer_warned = false;
            }
            return Ok(());
        }
        if self.fsm == FsmState::Recovery {
            let phase = self.recovery.phase();
            if matches!(
                phase,
                RecoveryPhase::Disabled
                    | RecoveryPhase::Preparing
                    | RecoveryPhase::Waiting
                    | RecoveryPhase::Grounded
                    | RecoveryPhase::Failed
            ) {
                return self.disable_motors(false);
            }
            let can_sit = matches!(
                phase,
                RecoveryPhase::Standing
                    | RecoveryPhase::Balanced
                    | RecoveryPhase::StandUp
                    | RecoveryPhase::SitDown
            ) && self.can_smooth_sit_now(&self.latest_proprio);
            if can_sit {
                self.recovery.force_abort();
                self.prepare_upright_recovery_or_external_for_sit();
                self.fsm = FsmState::Standing;
            } else {
                tracing::info!(
                    reason,
                    ?phase,
                    "Non-upright Recovery safe_sit_and_disable -> slow progressive Damping"
                );
                self.enter_damp();
                return Ok(());
            }
        } else if self.fsm == FsmState::External {
            let had_active_cmd = self.external.latest_cmd.is_some();
            self.external = ExternalSessionState::default();
            if !had_active_cmd {
                return self.disable_motors(false);
            }
            if self.can_smooth_sit_now(&self.latest_proprio) {
                self.prepare_upright_recovery_or_external_for_sit();
                self.fsm = FsmState::Standing;
            } else {
                tracing::info!(
                    reason,
                    "Non-upright External safe_sit_and_disable -> slow progressive Damping"
                );
                self.enter_damp();
                return Ok(());
            }
        } else if self.fsm == FsmState::Transitioning {
            match &mut self.transition_task {
                Some(
                    TransitionTask::SitDown { .. }
                    | TransitionTask::StandUp {
                        pending_sit_down: true,
                        ..
                    }
                    | TransitionTask::HeightRiseThenSit { .. }
                    | TransitionTask::WalkBrakeThen {
                        target_after: WalkBrakeTarget::SitDown,
                        ..
                    }
                    | TransitionTask::StanceFlip {
                        pending_sit_down: true,
                        ..
                    },
                ) => {
                    self.arbiter.force_revoke();
                    self.pending_disable_after_sit = true;
                    if self.pending_disable_started_us.is_none() {
                        self.pending_disable_started_us = Some(now_us);
                        self.pending_disable_defer_warned = false;
                    }
                    tracing::info!(
                        reason,
                        "SitDown already active; queued automatic motor disable upon Grounded"
                    );
                    return Ok(());
                }
                Some(TransitionTask::WalkBrakeThen { target_after, .. }) => {
                    *target_after = WalkBrakeTarget::SitDown;
                    self.arbiter.force_revoke();
                    self.pending_disable_after_sit = true;
                    if self.pending_disable_started_us.is_none() {
                        self.pending_disable_started_us = Some(now_us);
                        self.pending_disable_defer_warned = false;
                    }
                    tracing::info!(
                        reason,
                        "WalkBrakeThen already active; chained SitDown and motor disable"
                    );
                    return Ok(());
                }
                Some(TransitionTask::ProfileSwitch { settling_walk, .. }) => {
                    if *settling_walk
                        || self.is_walking_high_speed_for_openloop(&self.latest_proprio)
                    {
                        self.arbiter.force_revoke();
                        self.walk_cmd = WalkCommand::default();
                        self.jump_armed_until_us = 0;
                        self.pending_disable_after_sit = true;
                        if self.pending_disable_started_us.is_none() {
                            self.pending_disable_started_us = Some(now_us);
                            self.pending_disable_defer_warned = false;
                        }
                        self.transition_task = Some(TransitionTask::WalkBrakeThen {
                            target_after: WalkBrakeTarget::SitDown,
                            settled_ticks: 0,
                            waited_ticks: 0,
                            infer_err_streak: 0,
                        });
                        tracing::info!(
                            reason,
                            "ProfileSwitch settling/moving; routing through WalkBrakeThen -> SitDown before motor disable"
                        );
                        return Ok(());
                    }
                    self.transition_task = None;
                    self.fsm = FsmState::Standing;
                }
                None => {
                    self.transition_task = None;
                    self.fsm = FsmState::Standing;
                }
                Some(TransitionTask::MotionJump { .. }) => {
                    self.arbiter.force_revoke();
                    self.pending_disable_after_sit = true;
                    if self.pending_disable_started_us.is_none() {
                        self.pending_disable_started_us = Some(now_us);
                        self.pending_disable_defer_warned = false;
                    }
                    tracing::info!(
                        reason,
                        "MotionJump active; deferring smooth SitDown and motor disable until landing completes"
                    );
                    return Ok(());
                }
                Some(
                    TransitionTask::StandUp {
                        pending_sit_down: false,
                        ..
                    }
                    | TransitionTask::Gesture(_)
                    | TransitionTask::StanceFlip {
                        pending_sit_down: false,
                        ..
                    },
                ) => {}
                Some(TransitionTask::Damp { .. }) => return Ok(()),
            }
        }

        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.jump_armed_until_us = 0;
        let deferrable_dynamic = self.fsm == FsmState::Walking
            && (self.handstand_cmd
                || self.is_broadjump_active()
                || !self.has_proprio
                || (-self.latest_proprio.imu.projected_gravity[2]) >= 0.0);
        if !deferrable_dynamic && !self.can_smooth_sit_now(&self.latest_proprio) {
            tracing::warn!(
                reason,
                upright_cos = format_args!("{:.3}", -self.latest_proprio.imu.projected_gravity[2]),
                "Robot not upright for smooth SitDown; falling back to slow progressive Damping"
            );
            self.enter_damp();
            return Ok(());
        }
        self.pending_disable_after_sit = true;
        self.pending_disable_started_us = Some(now_us);
        self.pending_disable_defer_warned = false;
        if let Err(err) = self.sit_down() {
            tracing::warn!(
                reason,
                error = %err,
                "Smooth SitDown refused; falling back to slow progressive Damping"
            );
            self.pending_disable_after_sit = false;
            self.pending_disable_started_us = None;
            self.pending_disable_defer_warned = false;
            self.enter_damp();
        } else {
            tracing::info!(
                reason,
                fsm = ?self.fsm,
                "Smooth SitDown initiated before motor disable"
            );
        }
        Ok(())
    }

    fn poll_pending_disable_sit_down(&mut self, now_us: u64) {
        if !self.pending_disable_after_sit || self.shutting_down {
            return;
        }
        if !self.safety.motor_output_enabled() {
            self.pending_disable_after_sit = false;
            self.pending_disable_started_us = None;
            self.pending_disable_defer_warned = false;
            self.controlled_fault_sit = false;
            return;
        }
        if self.fsm == FsmState::Grounded {
            let _ = self.disable_motors(false);
            return;
        }
        if self.fsm == FsmState::Damping {
            return;
        }
        if self.fsm == FsmState::Standing && !self.can_smooth_sit_now(&self.latest_proprio) {
            tracing::warn!(
                upright_cos = format_args!("{:.3}", -self.latest_proprio.imu.projected_gravity[2]),
                "Deferred smooth SitDown in non-upright Standing; escalating to progressive Damping"
            );
            self.enter_damp();
            return;
        }
        let mut sit_res: Option<Result<()>> = None;
        if (self.fsm == FsmState::Walking || self.fsm == FsmState::Standing)
            && self.transition_task.is_none()
        {
            sit_res = Some(self.sit_down());
            if matches!(sit_res, Some(Ok(())))
                && self.transition_task.is_none()
                && self.fsm == FsmState::Walking
                && !self.handstand_cmd
                && !self.is_broadjump_active()
                && self.can_smooth_sit_now(&self.latest_proprio)
                && Self::is_walk_settle_stationary(&self.latest_proprio)
                && self
                    .pending_disable_started_us
                    .is_some_and(|s| now_us.saturating_sub(s) >= PENDING_DISABLE_SLOPE_SETTLE_US)
            {
                sit_res = Some(self.sit_down_with_walking_min_cos(SMOOTH_SIT_MIN_UPRIGHT_COS));
            }
        }
        if self.transition_task.is_none() {
            if let Some(Err(err)) = sit_res {
                tracing::warn!(
                    error = %err,
                    fsm = ?self.fsm,
                    "Deferred smooth SitDown refused while standing; escalating to progressive Damping"
                );
                self.enter_damp();
            } else if let Some(started_us) = self.pending_disable_started_us {
                let elapsed_us = now_us.saturating_sub(started_us);
                let upright_cos = -self.latest_proprio.imu.projected_gravity[2];
                let inverted = self.has_proprio
                    && (!self.latest_proprio.imu.online
                        || !upright_cos.is_finite()
                        || upright_cos < -0.10);
                let side_fallen = self.has_proprio
                    && self.latest_proprio.imu.online
                    && self.latest_proprio.imu.projected_gravity[1].is_finite()
                    && self.latest_proprio.imu.projected_gravity[1].abs() > 0.70
                    && !self.can_smooth_sit_now(&self.latest_proprio);
                if (inverted && !self.handstand_cmd && !self.is_broadjump_active())
                    || (elapsed_us >= PENDING_DISABLE_MAX_DEFER_US
                        && !self.is_broadjump_active()
                        && side_fallen)
                {
                    tracing::warn!(
                        elapsed_ms = elapsed_us / 1_000,
                        upright_cos = format_args!("{upright_cos:.3}"),
                        inverted,
                        side_fallen,
                        "Deferred smooth SitDown cannot safely sit; escalating to progressive Damping"
                    );
                    self.enter_damp();
                } else if elapsed_us >= PENDING_DISABLE_MAX_DEFER_US
                    && self.active_handstand_spec().is_none()
                    && !self.is_broadjump_active()
                {
                    if self.can_smooth_sit_now(&self.latest_proprio) {
                        let max_wheel_dq = self.latest_proprio.joints
                            [WHEEL_START_INDEX..NUM_JOINTS]
                            .iter()
                            .filter(|j| j.online && j.dq.is_finite())
                            .map(|j| j.dq.abs())
                            .fold(0.0_f64, f64::max);
                        if max_wheel_dq <= WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S {
                            let res =
                                self.sit_down_with_walking_min_cos(SMOOTH_SIT_MIN_UPRIGHT_COS);
                            if res.is_err() || self.transition_task.is_none() {
                                self.enter_damp();
                            }
                        } else {
                            tracing::warn!(
                                elapsed_ms = elapsed_us / 1_000,
                                max_wheel_dq = format_args!("{max_wheel_dq:.2}"),
                                "Deferred smooth SitDown timed out while wheels still spinning; escalating to progressive Damping"
                            );
                            self.enter_damp();
                        }
                    } else {
                        tracing::warn!(
                            elapsed_ms = elapsed_us / 1_000,
                            upright_cos = format_args!("{upright_cos:.3}"),
                            "Deferred smooth SitDown stuck non-upright; escalating to progressive Damping"
                        );
                        self.enter_damp();
                    }
                } else if elapsed_us >= PENDING_DISABLE_DEFER_WARN_US
                    && !self.pending_disable_defer_warned
                {
                    self.pending_disable_defer_warned = true;
                    tracing::warn!(
                        elapsed_ms = elapsed_us / 1_000,
                        upright_cos = format_args!("{upright_cos:.3}"),
                        "Deferred smooth SitDown still waiting for 4-wheel upright landing (>3s); preserving active balance"
                    );
                }
            }
        }
    }

    fn enter_controlled_fault_sit(
        &mut self,
        proprio: &ProprioFrame,
        reason: doso_safety::SafetyTripReason,
    ) -> bool {
        if !self.can_smooth_sit_now(proprio) {
            return false;
        }
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .filter(|j| j.online && j.dq.is_finite())
            .map(|j| j.dq.abs())
            .fold(0.0_f64, f64::max);
        if max_wheel_dq > WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S {
            tracing::warn!(
                ?reason,
                max_wheel_dq = format_args!("{max_wheel_dq:.2}"),
                "Controlled fault SitDown skipped while wheels still moving fast; falling back to slow progressive Damping"
            );
            return false;
        }
        let Some((active_name, kinematics)) = self.policies.active().map(|p| {
            (
                self.policies.active_name().to_string(),
                p.graph.manifest().kinematics.clone(),
            )
        }) else {
            return false;
        };
        let start = Self::sanitize_joint_vec16(proprio.positions(), self.last_commanded_pose)
            .discard_wheels();
        if is_asymmetric_rear_knee_branch(&start.0) {
            return false;
        }
        if has_any_elbow_rear_calf(&start.0) {
            let max_temp_c = self.safety.config().max_temp_c;
            let any_leg_faulted = proprio.joints[..WHEEL_START_INDEX].iter().any(|j| {
                !j.online
                    || j.error_bits != 0
                    || j.fault_bits != 0
                    || j.status_code != 2
                    || !j.temp_c.is_finite()
                    || j.temp_c > max_temp_c
            });
            if any_leg_faulted {
                tracing::warn!(
                    ?reason,
                    "All-Elbow controlled fault SitDown skipped because a leg joint is faulted/offline; falling back to slow progressive Damping"
                );
                return false;
            }
        }
        self.record_jump_abort(
            proprio.monotonic_us,
            &format!("controlled_fault_sit:{reason:?}"),
        );
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.cancel_broadjump("controlled_fault_sit");
        self.hal.set_vbus_high_rate(false);
        self.external = ExternalSessionState::default();
        if self.recovery.selected() {
            self.recovery.abort_to_failed(false);
        }
        self.controlled_fault_sit = true;
        self.pending_disable_after_sit = true;
        self.pending_disable_started_us = Some(proprio.monotonic_us);
        self.pending_disable_defer_warned = false;
        self.safety.enter_cushioned_damp(proprio);

        if has_any_elbow_rear_calf(&start.0) {
            let (stand_kp, stand_kd) = self.active_stand_gains();
            let entry_kp = if self.last_commanded_kp.0[..WHEEL_START_INDEX]
                .iter()
                .any(|&k| k > 0.0)
            {
                self.last_commanded_kp.discard_wheels()
            } else {
                stand_kp
            };
            let entry_kd = if self.last_commanded_kd.0[..WHEEL_START_INDEX]
                .iter()
                .any(|&k| k > 0.0)
            {
                self.last_commanded_kd
            } else {
                stand_kd
            };
            self.begin_stance_flip(
                active_name,
                StanceDirection::ElbowToX,
                start,
                entry_kp,
                entry_kd,
                true,
            );
            let seed = MitCmd16::from_action_and_gains(&start, &entry_kp, &entry_kd);
            self.last_active_mit = Some((
                self.safety.soft_hold_frame(proprio, &seed),
                MitDispatchMode::ControlledFaultSit,
            ));
        } else {
            let sitting_target = JointVec16(kinematics.sitting_pose).discard_wheels();
            self.begin_sit_down_from(start, sitting_target, kinematics.sit_down_counts);
        }
        tracing::warn!(
            ?reason,
            online_mask = format_args!("0x{:04x}", proprio.online_mask()),
            upright_cos = format_args!("{:.3}", -proprio.imu.projected_gravity[2]),
            "SafetyGate soft-tripped while upright; executing smooth controlled SitDown before disabling motors"
        );
        true
    }

    pub fn damp(&mut self) -> Result<()> {
        if self.arbiter.owner() == ControlOwner::Yunzhuo {
            bail!("Damp rejected: YUNZHUO owns ControlArbiter");
        }
        if self.safety.motor_output_enabled()
            && (self.is_jump_active() || self.handstand_cmd || self.is_broadjump_active())
        {
            return self.safe_sit_and_disable("damp_defer_dynamic");
        }
        if matches!(
            self.fsm,
            FsmState::Standing | FsmState::Walking | FsmState::Transitioning
        ) && self.safety.motor_output_enabled()
            && self.can_smooth_sit_now(&self.latest_proprio)
        {
            return self.safe_sit_and_disable("damp_smooth_sit");
        }
        self.enter_damp();
        Ok(())
    }

    /// Initiates graceful SitDown (or fallback Damp) on SIGTERM/SIGINT while the RT loop is
    /// still active. Returns `true` when motors are currently enabled and the caller should wait
    /// for `Grounded` before disabling motors and stopping the RT loop.
    pub fn begin_graceful_shutdown(&mut self) -> bool {
        let now_us = self.latest_proprio.monotonic_us;
        self.shutting_down = true;
        self.shutdown_started_us = Some(now_us);
        if self.is_jump_active() {
            self.jump_armed_until_us = 0;
            self.arbiter.force_revoke();
            return self.safety.motor_output_enabled();
        }
        let recovery_standing =
            self.fsm == FsmState::Recovery && self.recovery.phase() == RecoveryPhase::Standing;
        self.record_jump_abort(now_us, "graceful_shutdown");
        self.cancel_pending_broadjump("graceful_shutdown");
        self.jump_armed_until_us = 0;
        self.recovery.force_abort();
        self.external = ExternalSessionState::default();
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        if !self.safety.motor_output_enabled() || self.fsm == FsmState::Grounded {
            self.ramped_walk_cmd = WalkCommand::default();
            self.walk_vx_zero_pause_ticks = 0;
            self.walk_vx_entered_high_reversal = false;
        }
        self.force_wheel_stop = false;
        if !self.safety.motor_output_enabled() {
            return false;
        }
        if recovery_standing {
            self.prepare_upright_recovery_or_external_for_sit();
            self.fsm = FsmState::Standing;
        }
        if self.fsm == FsmState::Grounded {
            return true;
        }
        if matches!(
            self.transition_task,
            Some(TransitionTask::ProfileSwitch { .. })
        ) {
            return true;
        }
        if self.fsm != FsmState::Damping && self.sit_down().is_err() {
            self.enter_damp();
        }
        true
    }

    /// Polled during shutdown to retry `sit_down()` once a deferred handstand/broadjump
    /// settles back onto 4 wheels. Returns `true` when already `Grounded` or disabled.
    pub fn poll_graceful_shutdown_sit_down(&mut self) -> bool {
        if self.fsm == FsmState::Grounded || !self.safety.motor_output_enabled() {
            return true;
        }
        if self.fsm == FsmState::Damping {
            return self.transition_task.is_none();
        }
        if self.fsm == FsmState::Recovery && self.recovery.phase() == RecoveryPhase::Standing {
            self.recovery.force_abort();
            self.prepare_upright_recovery_or_external_for_sit();
            self.fsm = FsmState::Standing;
        }
        if self.fsm == FsmState::Standing && !self.can_smooth_sit_now(&self.latest_proprio) {
            tracing::warn!(
                upright_cos = format_args!("{:.3}", -self.latest_proprio.imu.projected_gravity[2]),
                "Graceful shutdown in non-upright Standing; escalating immediately to Damping"
            );
            self.enter_damp();
            return false;
        }
        if (self.fsm == FsmState::Walking || self.fsm == FsmState::Standing)
            && self.transition_task.is_none()
        {
            if let Err(err) = self.sit_down() {
                if self.fsm == FsmState::Standing {
                    tracing::warn!(
                        error = %err,
                        "Graceful shutdown SitDown refused in Standing; escalating to Damping"
                    );
                    self.enter_damp();
                    return false;
                }
            }
        }
        if self.transition_task.is_none() {
            if let Some(started_us) = self.shutdown_started_us {
                if self.latest_proprio.monotonic_us.saturating_sub(started_us) >= 3_000_000 {
                    tracing::warn!(
                        elapsed_ms =
                            self.latest_proprio.monotonic_us.saturating_sub(started_us) / 1_000,
                        "Graceful shutdown SitDown timed out after 3s with no active transition; escalating to Damping"
                    );
                    self.enter_damp();
                    return false;
                }
            }
        }
        false
    }

    pub fn escalate_graceful_shutdown_to_damp(&mut self) -> bool {
        if self.fsm == FsmState::Grounded || !self.safety.motor_output_enabled() {
            return false;
        }
        if self.fsm == FsmState::Damping {
            return true;
        }
        self.enter_damp();
        true
    }

    fn enter_damp(&mut self) {
        self.enter_damp_internal(true);
    }

    fn enter_damp_internal(&mut self, abort_recovery: bool) {
        self.record_jump_abort(self.latest_proprio.monotonic_us, "damp");
        self.jump_armed_until_us = 0;
        self.jump_stable_ticks = 0;
        self.cancel_broadjump("damp");
        self.hal.set_vbus_high_rate(false);
        if abort_recovery {
            self.recovery.force_abort();
        }
        self.external = ExternalSessionState::default();
        if self.fsm == FsmState::Damping
            || (self.fsm == FsmState::Grounded && !self.safety.motor_output_enabled())
        {
            return;
        }
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.pending_disable_after_sit = false;
        self.pending_disable_started_us = None;
        self.pending_disable_defer_warned = false;
        self.controlled_fault_sit = false;
        let entry = self.last_commanded_pose.discard_wheels();
        let entry_kp = self.last_commanded_kp.discard_wheels();
        let entry_kd = self.last_commanded_kd;
        self.safety.enter_cushioned_damp(&self.latest_proprio);
        let initial_mit = if entry_kp.0[..WHEEL_START_INDEX].iter().any(|&k| k > 0.0) {
            MitCmd16::from_action_and_gains(&entry, &entry_kp, &entry_kd)
        } else {
            self.safety.passive_damping_frame(&self.latest_proprio)
        };
        self.last_active_mit = Some((initial_mit, MitDispatchMode::ProtectiveDamp));
        self.fsm = FsmState::Damping;
        tracing::info!("Entered analytic Damping soft-stop");
        self.transition_task = Some(TransitionTask::Damp {
            entry,
            entry_kp,
            entry_kd,
            tick: 0,
            ramp_counts: DAMP_RAMP_COUNTS,
            settled_ticks: 0,
            settle_counts: DAMP_SETTLE_COUNTS,
            post_ramp_ticks: 0,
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

    pub fn deferred_overvoltage_reported_mask(&self) -> u16 {
        self.ov_recovery.reported_joint_mask
    }

    pub fn deferred_overvoltage_snapshot(&self, now_us: u64) -> DeferredOvervoltageSnapshot {
        DeferredOvervoltageSnapshot {
            pending_joint_mask: self.ov_recovery.pending_joint_mask,
            reported_joint_mask: self.ov_recovery.reported_joint_mask,
            total_events: self.ov_recovery.total_events,
            recovered_count: self.ov_recovery.recovered_count,
            peak_vbus_v: self.ov_recovery.peak_vbus_v,
            regen_relief_active: now_us < self.ov_recovery.regen_relief_until_us,
        }
    }

    /// Temporarily limits ONLY wheel regenerative braking power after an online-cleared `overVoltage`
    /// spike so the shared DC bus drops back to safe margin while all 12 leg joints keep 100% stiffness.
    fn apply_post_ov_wheel_regen_relief(cmd: &MitCmd16, proprio: &ProprioFrame) -> MitCmd16 {
        let mut out = *cmd;
        let mut regen_w = [0.0_f64; 4];
        let mut total_regen = 0.0_f64;
        for (w, rw) in regen_w.iter_mut().enumerate() {
            let idx = WHEEL_START_INDEX + w;
            let t = cmd.0[idx];
            let dq_meas = proprio.joints[idx].dq;
            if !dq_meas.is_finite() || !t.dq.is_finite() || !t.kd.is_finite() || !t.tau.is_finite()
            {
                continue;
            }
            let tau_est = t.tau + t.kd * (t.dq - dq_meas);
            let p_regen = -(tau_est * dq_meas);
            if p_regen > 0.0 {
                *rw = p_regen;
                total_regen += p_regen;
            }
        }
        if total_regen <= 0.0 {
            return out;
        }
        let mut per_wheel_scale = [1.0_f64; 4];
        let mut capped_total = 0.0_f64;
        for (rw, scale) in regen_w.iter().zip(per_wheel_scale.iter_mut()) {
            if *rw > OV_REGEN_RELIEF_PER_WHEEL_W {
                *scale = OV_REGEN_RELIEF_PER_WHEEL_W / *rw;
            }
            capped_total += *rw * *scale;
        }
        let global_scale = if capped_total > OV_REGEN_RELIEF_TOTAL_W {
            OV_REGEN_RELIEF_TOTAL_W / capped_total
        } else {
            1.0
        };
        for (w, (&rw, &pw_scale)) in regen_w.iter().zip(per_wheel_scale.iter()).enumerate() {
            if rw > 0.0 {
                let s = (pw_scale * global_scale).clamp(0.0, 1.0);
                if s < 0.9999 {
                    let idx = WHEEL_START_INDEX + w;
                    let t = &mut out.0[idx];
                    let dq_meas = proprio.joints[idx].dq;
                    t.dq = (dq_meas + s * (t.dq - dq_meas)).clamp(-44.0, 44.0);
                    t.tau *= s;
                }
            }
        }
        out
    }

    pub fn fresh_max_vbus_v(proprio: &ProprioFrame, now_us: u64) -> Option<f32> {
        let mut max_v: Option<f32> = None;
        for j in &proprio.joints {
            if j.online
                && j.vbus_updated_us > 0
                && now_us.saturating_sub(j.vbus_updated_us) <= doso_hal::OV_FRESH_VBUS_MAX_AGE_US
                && j.vbus_v.is_finite()
                && j.vbus_v > 1.0
            {
                max_v = Some(max_v.map_or(j.vbus_v, |m| m.max(j.vbus_v)));
            }
        }
        max_v
    }

    pub fn fresh_bus_vbus_v(proprio: &ProprioFrame, now_us: u64) -> Option<f32> {
        let mut vals = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &proprio.joints {
            if j.online
                && j.vbus_updated_us > 0
                && now_us.saturating_sub(j.vbus_updated_us) <= doso_hal::OV_FRESH_VBUS_MAX_AGE_US
                && j.vbus_v.is_finite()
                && j.vbus_v > 1.0
            {
                vals[n] = j.vbus_v;
                n += 1;
            }
        }
        if n == 0 {
            return None;
        }
        vals[..n].sort_by(f32::total_cmp);
        if n <= 2 {
            Some(vals[n - 1])
        } else {
            Some(vals[n / 2])
        }
    }

    fn ov_joints_max_vbus_v(proprio: &ProprioFrame, ov_mask: u16) -> Option<f32> {
        let mut max_v: Option<f32> = None;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if (ov_mask & (1u16 << idx)) != 0 && j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0
            {
                max_v = Some(max_v.map_or(j.vbus_v, |m| m.max(j.vbus_v)));
            }
        }
        max_v
    }

    fn advance_ramped_walk_cmd(&mut self, target: WalkCommand, step_dt: f64) -> WalkCommand {
        let dt = if step_dt.is_finite() {
            step_dt.clamp(0.002, 0.1)
        } else {
            0.02
        };

        let cur_vx = self.ramped_walk_cmd.vx;
        let tgt_vx = if target.vx.is_finite() {
            target.vx
        } else {
            0.0
        };
        let next_vx = if self.walk_vx_zero_pause_ticks > 0 {
            self.walk_vx_entered_high_reversal = false;
            if tgt_vx.abs() <= WALK_VX_LOW_SPEED_INSTANT_MPS {
                self.walk_vx_zero_pause_ticks = 0;
                tgt_vx
            } else {
                self.walk_vx_zero_pause_ticks -= 1;
                0.0
            }
        } else if cur_vx.abs() <= WALK_VX_LOW_SPEED_INSTANT_MPS
            && tgt_vx.abs() <= WALK_VX_LOW_SPEED_INSTANT_MPS
            && (tgt_vx - cur_vx).abs() <= WALK_VX_LOW_SPEED_INSTANT_MPS
        {
            self.walk_vx_entered_high_reversal = false;
            tgt_vx
        } else if cur_vx * tgt_vx < -1e-6 {
            if cur_vx.abs() > WALK_VX_REVERSAL_PAUSE_ENTRY_MPS {
                self.walk_vx_entered_high_reversal = true;
            }
            let a_decel = WALK_VX_DECEL_MAX_MPS2 * WALK_VX_REVERSAL_SCALE;
            let step = a_decel * dt;
            if cur_vx.abs() <= step + 1e-9 {
                if self.walk_vx_entered_high_reversal {
                    self.walk_vx_zero_pause_ticks = WALK_VX_REVERSAL_PAUSE_TICKS;
                    self.walk_vx_entered_high_reversal = false;
                    0.0
                } else {
                    let rem_dt = (dt - cur_vx.abs() / a_decel.max(1e-6)).max(0.0);
                    let accel_step = WALK_VX_ACCEL_MAX_MPS2 * rem_dt;
                    if tgt_vx.abs() <= accel_step {
                        tgt_vx
                    } else {
                        tgt_vx.signum() * accel_step
                    }
                }
            } else {
                cur_vx - cur_vx.signum() * step
            }
        } else if tgt_vx.abs() < cur_vx.abs() {
            self.walk_vx_entered_high_reversal = false;
            let step = WALK_VX_DECEL_MAX_MPS2 * dt;
            if (cur_vx - tgt_vx).abs() <= step + 1e-9 {
                tgt_vx
            } else {
                cur_vx - cur_vx.signum() * step
            }
        } else {
            self.walk_vx_entered_high_reversal = false;
            let step = WALK_VX_ACCEL_MAX_MPS2 * dt;
            cur_vx + (tgt_vx - cur_vx).clamp(-step, step)
        };

        let ramp_simple_axis =
            |cur: f64, tgt: f64, low_instant: f64, decel_max: f64, accel_max: f64| -> f64 {
                if cur.abs() <= low_instant
                    && tgt.abs() <= low_instant
                    && (tgt - cur).abs() <= low_instant
                {
                    return tgt;
                }
                let max_rate = if cur * tgt < -1e-6 || tgt.abs() < cur.abs() {
                    decel_max
                } else {
                    accel_max
                };
                let step = max_rate * dt;
                if cur * tgt < -1e-6 {
                    if cur.abs() <= step + 1e-9 {
                        0.0
                    } else {
                        cur - cur.signum() * step
                    }
                } else {
                    cur + (tgt - cur).clamp(-step, step)
                }
            };

        let next_vy = ramp_simple_axis(
            self.ramped_walk_cmd.vy,
            if target.vy.is_finite() {
                target.vy
            } else {
                0.0
            },
            WALK_VY_LOW_SPEED_INSTANT_MPS,
            WALK_VY_DECEL_MAX_MPS2,
            WALK_VY_ACCEL_MAX_MPS2,
        );
        let next_yaw = ramp_simple_axis(
            self.ramped_walk_cmd.yaw,
            if target.yaw.is_finite() {
                target.yaw
            } else {
                0.0
            },
            WALK_YAW_LOW_SPEED_INSTANT_RPS,
            WALK_YAW_DECEL_MAX_RPS2,
            WALK_YAW_ACCEL_MAX_RPS2,
        );

        let next = WalkCommand {
            vx: if next_vx.abs() < 1e-9 && tgt_vx == 0.0 {
                0.0
            } else {
                next_vx
            },
            vy: if next_vy.abs() < 1e-9 && target.vy == 0.0 {
                0.0
            } else {
                next_vy
            },
            yaw: if next_yaw.abs() < 1e-9 && target.yaw == 0.0 {
                0.0
            } else {
                next_yaw
            },
        };
        self.ramped_walk_cmd = next;
        next
    }

    fn arm_grounded_overvoltage_clear_if_needed(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.shutting_down
            || self.recovery.selected()
            || !self.safety.latched_trip_is_pure_overvoltage()
        {
            return;
        }
        self.ov_recovery.pending_grounded_clear = true;
        self.ov_recovery.grounded_clear_attempts = 0;
        self.ov_recovery.grounded_clear_last_tx_us = 0;
        self.ov_recovery.grounded_clear_exhausted = false;
        let vbus = Self::fresh_bus_vbus_v(proprio, now_us).or_else(|| Self::pack_vbus_v(proprio));
        if vbus.is_none() || vbus.unwrap_or(0.0) >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V {
            self.hal.set_vbus_high_rate(true);
        }
    }

    fn maybe_auto_clear_grounded_overvoltage(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.fsm != FsmState::Grounded
            || self.safety.motor_output_enabled()
            || self.shutting_down
            || self.recovery.selected()
        {
            return;
        }
        let max_temp_c = self.safety.config().max_temp_c;
        let mut current_ov_mask = 0u16;
        let mut any_non_ov_fault = false;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if !j.online {
                continue;
            }
            if SafetyGate::is_overvoltage_only_fault(j, max_temp_c) {
                current_ov_mask |= 1u16 << idx;
            } else if j.fault_bits != 0
                || j.error_bits != 0
                || !j.temp_c.is_finite()
                || j.temp_c > max_temp_c
            {
                any_non_ov_fault = true;
            }
        }
        if any_non_ov_fault {
            if self.ov_recovery.pending_grounded_clear {
                tracing::warn!(
                    "Aborting grounded overVoltage auto-clear due to non-OV fault or overtemp"
                );
            }
            self.safety.clear_pure_ov_only_flag();
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_attempts = 0;
            self.ov_recovery.grounded_clear_exhausted = false;
            return;
        }
        if self.ov_recovery.grounded_clear_exhausted {
            return;
        }
        if self.safety.latched_trip_is_pure_overvoltage() {
            self.ov_recovery.pending_grounded_clear = true;
        }
        let need_cleanup = self.ov_recovery.pending_grounded_clear || current_ov_mask != 0;
        if !need_cleanup {
            return;
        }

        let fresh_vbus = Self::fresh_bus_vbus_v(proprio, now_us);
        let known_vbus = fresh_vbus
            .or_else(|| Self::ov_joints_max_vbus_v(proprio, current_ov_mask))
            .or_else(|| Self::pack_vbus_v(proprio));
        let vbus_unknown_on_can = self.hal.name().starts_with("socketcan") && fresh_vbus.is_none();
        if vbus_unknown_on_can || known_vbus.is_some_and(|v| v >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V)
        {
            if !self.ov_recovery.pending_grounded_clear {
                tracing::warn!(
                    vbus_v = known_vbus.unwrap_or(0.0),
                    unknown = vbus_unknown_on_can,
                    "Deferring grounded overVoltage clear while fresh bus voltage is missing or >= 59.5V"
                );
            }
            self.ov_recovery.pending_grounded_clear = true;
            self.hal.set_vbus_high_rate(true);
            return;
        }
        let vbus = known_vbus;

        let all_online_clean = proprio.online_mask() != 0
            && proprio
                .joints
                .iter()
                .filter(|j| j.online)
                .all(|j| j.fault_bits == 0 && j.error_bits == 0 && j.status_code == 0)
            && self.hal.motor_disable_confirmed();
        if self.ov_recovery.grounded_clear_attempts > 0 && all_online_clean {
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_attempts = 0;
            self.ov_recovery.grounded_clear_last_tx_us = 0;
            self.ov_recovery.grounded_clear_exhausted = false;
            if !self.is_jump_active()
                && !self.is_broadjump_active()
                && self.hal.ov_recovery_active_mask() == 0
                && now_us >= self.ov_recovery.vbus_high_rate_until_us
            {
                self.hal.set_vbus_high_rate(false);
            }
            let released = self.safety.release_pure_ov_latch_when_grounded();
            tracing::info!(
                reported_mask = format_args!("0x{:04x}", self.ov_recovery.reported_joint_mask),
                released_latch = released,
                "Grounded sustained overVoltage hardware faults cleared (<59.5V)"
            );
            return;
        }

        if self.ov_recovery.grounded_clear_attempts >= OV_GROUNDED_CLEAR_MAX_ATTEMPTS {
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_exhausted = true;
            tracing::warn!(
                attempts = self.ov_recovery.grounded_clear_attempts,
                current_ov_mask = format_args!("0x{current_ov_mask:04x}"),
                "Grounded overVoltage auto-clear exhausted retries; keeping SafetyGate latched"
            );
            return;
        }

        let due = self.ov_recovery.grounded_clear_last_tx_us == 0
            || now_us.saturating_sub(self.ov_recovery.grounded_clear_last_tx_us)
                >= OV_GROUNDED_CLEAR_RETRY_US;
        if due {
            if self.safety.latched_trip_is_pure_overvoltage() {
                self.ov_recovery.pending_grounded_clear = true;
            }
            self.ov_recovery.reported_joint_mask |= current_ov_mask;
            let _ = self.hal.disable_motors(true);
            self.ov_recovery.grounded_clear_last_tx_us = now_us.max(1);
            self.ov_recovery.grounded_clear_attempts =
                self.ov_recovery.grounded_clear_attempts.saturating_add(1);
            tracing::warn!(
                attempt = self.ov_recovery.grounded_clear_attempts,
                vbus_v = vbus.unwrap_or(0.0),
                ov_mask = format_args!("0x{current_ov_mask:04x}"),
                "Grounded sustained overVoltage auto-clear issued Type-4(clear=1)"
            );
        }
    }

    /// Detects pure `overVoltage` on 1..=4 energized joints and triggers non-blocking single-joint
    /// `Type-4(clear=1) -> Type-3(enable)` online recovery plus a 400ms wheel regen-relief window,
    /// suppressing immediate `SafetyGate` trips while deferring error reporting until stabilized.
    fn process_online_overvoltage_recovery(&mut self, proprio: &mut ProprioFrame, now_us: u64) {
        let mut hal_active = self.hal.ov_recovery_active_mask();
        let hal_failed = self.hal.take_ov_recovery_failed_mask();
        if self.ov_recovery.vbus_high_rate_until_us > 0
            && now_us >= self.ov_recovery.vbus_high_rate_until_us
        {
            self.ov_recovery.vbus_high_rate_until_us = 0;
        }
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .filter(|j| j.online && j.dq.is_finite())
            .map(|j| j.dq.abs())
            .fold(0.0_f64, f64::max);
        let high_speed_walking = (self.fsm == FsmState::Walking
            || matches!(
                self.transition_task,
                Some(TransitionTask::WalkBrakeThen { .. })
            ))
            && max_wheel_dq >= WALK_HIGH_SPEED_VBUS_WHEEL_RAD_S;
        self.hal.set_vbus_high_rate(
            self.is_jump_active()
                || self.is_broadjump_active()
                || hal_active != 0
                || self.ov_recovery.vbus_high_rate_until_us > now_us
                || self.ov_recovery.pending_grounded_clear
                || high_speed_walking,
        );

        for idx in 0..NUM_JOINTS {
            let bit = 1u16 << idx;
            let confirmed_online = proprio.joints[idx].online
                && proprio.joints[idx].status_code == 2
                && proprio.joints[idx].fault_bits == 0
                && proprio.joints[idx].error_bits == 0;
            if (hal_active & bit) == 0
                && (hal_failed & bit) == 0
                && (now_us >= self.ov_recovery.recovering_until_us[idx] || confirmed_online)
            {
                self.ov_recovery.silent_recovering_mask &= !bit;
            }
            if now_us < self.ov_recovery.recovering_until_us[idx]
                && (hal_active & bit) == 0
                && confirmed_online
            {
                self.ov_recovery.recovering_until_us[idx] = 0;
            }
        }

        if hal_failed != 0 {
            for idx in 0..NUM_JOINTS {
                if (hal_failed & (1u16 << idx)) != 0 {
                    self.ov_recovery.recovering_until_us[idx] = 0;
                }
            }
            let ov_failed = hal_failed & !self.ov_recovery.silent_recovering_mask;
            self.ov_recovery.silent_recovering_mask &= !hal_failed;
            if ov_failed != 0 {
                self.ov_recovery.pending_joint_mask |= ov_failed;
                self.ov_recovery.flush_pending_to_reported();
            }
            tracing::warn!(
                failed_mask = format_args!("0x{hal_failed:04x}"),
                "Online single-motor overVoltage recovery failed/timed out without confirming status_code=2; escalating to SafetyGate"
            );
            if self.safety.motor_output_enabled()
                && self.safety.latched_fault().is_none()
                && self.fsm != FsmState::Damping
            {
                self.safety.set_ov_recovering_mask(0);
                self.safety
                    .latch_soft_fault(proprio, doso_safety::SafetyTripReason::MotorFaultOrOvertemp);
                self.on_safety_dispatch_trip(
                    proprio,
                    doso_safety::SafetyTripReason::MotorFaultOrOvertemp,
                );
                return;
            }
        }

        if !self.safety.motor_output_enabled()
            || self.safety.latched_fault().is_some()
            || self.fsm == FsmState::Damping
        {
            self.safety.set_ov_recovering_mask(0);
            self.ov_recovery.high_vbus_since_us = 0;
            self.ov_recovery.silent_disable_streak = [0; NUM_JOINTS];
            self.ov_recovery.silent_recovering_mask = 0;
            return;
        }
        let max_temp_c = self.safety.config().max_temp_c;
        let past_enable_grace = self.safety.past_enable_status_grace(now_us);
        let mut ov_mask = 0u16;
        let mut ov_count = 0usize;
        let mut silent_ready_mask = 0u16;
        let mut silent_ready_count = 0usize;
        let mut any_non_ov_fault = false;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if !j.online {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                continue;
            }
            if SafetyGate::is_overvoltage_only_fault(j, max_temp_c) {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                ov_mask |= 1u16 << idx;
                ov_count += 1;
            } else if j.fault_bits != 0
                || j.error_bits != 0
                || !j.temp_c.is_finite()
                || j.temp_c > max_temp_c
            {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                any_non_ov_fault = true;
            } else if (hal_active & (1u16 << idx)) != 0
                || now_us < self.ov_recovery.recovering_until_us[idx]
            {
                self.ov_recovery.silent_disable_streak[idx] = 0;
            } else if past_enable_grace && j.status_code == 0 {
                self.ov_recovery.silent_disable_streak[idx] =
                    self.ov_recovery.silent_disable_streak[idx].saturating_add(1);
                if self.ov_recovery.silent_disable_streak[idx] >= SILENT_DISABLE_DEBOUNCE_TICKS {
                    silent_ready_mask |= 1u16 << idx;
                    silent_ready_count += 1;
                }
            } else {
                self.ov_recovery.silent_disable_streak[idx] = 0;
            }
        }
        if ov_count == 0 && silent_ready_count == 0 {
            let mut active_suppress = hal_active;
            for (idx, &until) in self.ov_recovery.recovering_until_us.iter().enumerate() {
                if now_us < until {
                    active_suppress |= 1u16 << idx;
                }
            }
            self.safety.set_ov_recovering_mask(active_suppress);
            if hal_active == 0 {
                self.ov_recovery.high_vbus_since_us = 0;
            }
            return;
        }
        let fresh_vbus = Self::fresh_bus_vbus_v(proprio, now_us)
            .or_else(|| {
                if ov_mask != 0 {
                    Self::ov_joints_max_vbus_v(proprio, ov_mask)
                } else {
                    None
                }
            })
            .or_else(|| Self::pack_vbus_v(proprio));
        if let Some(v) = fresh_vbus {
            if v.is_finite() && v > self.ov_recovery.peak_vbus_v {
                self.ov_recovery.peak_vbus_v = v;
            }
        }
        let vbus_high = fresh_vbus.unwrap_or(0.0) >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V;
        let sustained_high_vbus = if vbus_high {
            if !self.hal.name().starts_with("socketcan") {
                true
            } else {
                if self.ov_recovery.high_vbus_since_us == 0 {
                    self.ov_recovery.high_vbus_since_us = now_us.max(1);
                }
                now_us.saturating_sub(self.ov_recovery.high_vbus_since_us)
                    >= OV_SUSTAINED_HIGH_VBUS_ABORT_US
            }
        } else {
            self.ov_recovery.high_vbus_since_us = 0;
            false
        };
        if any_non_ov_fault || ov_count > OV_ONLINE_MAX_SIMULTANEOUS_JOINTS || sustained_high_vbus {
            tracing::warn!(
                ov_mask = format_args!("0x{ov_mask:04x}"),
                ov_count,
                any_non_ov_fault,
                fresh_vbus_v = fresh_vbus.unwrap_or(0.0),
                sustained_high_vbus,
                "Bypassing online overVoltage clear (storm/high-vbus/mixed-fault); letting SafetyGate handle"
            );
            self.ov_recovery.pending_joint_mask |= ov_mask;
            self.ov_recovery.flush_pending_to_reported();
            let suppress_mask =
                if ov_count > OV_ONLINE_MAX_SIMULTANEOUS_JOINTS || sustained_high_vbus {
                    0
                } else {
                    hal_active
                };
            self.safety.set_ov_recovering_mask(suppress_mask);
            return;
        }

        for idx in 0..NUM_JOINTS {
            if (ov_mask & (1u16 << idx)) == 0 {
                continue;
            }
            if (hal_active & (1u16 << idx)) != 0
                || now_us < self.ov_recovery.recovering_until_us[idx]
            {
                proprio.joints[idx].fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
                proprio.joints[idx].error_bits &= !COMPRESSED_OVERVOLTAGE_BIT;
                continue;
            }
            let cooldown_ok = self.ov_recovery.last_attempt_us[idx] == 0
                || now_us.saturating_sub(self.ov_recovery.last_attempt_us[idx])
                    >= OV_ONLINE_PER_JOINT_COOLDOWN_US;
            let joint_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.per_joint_recent_us[idx],
                now_us,
            );
            let global_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.global_recent_us,
                now_us,
            );
            if !cooldown_ok
                || joint_attempts >= OV_ONLINE_MAX_PER_JOINT_IN_WINDOW
                || global_attempts >= OV_ONLINE_MAX_GLOBAL_IN_WINDOW
            {
                tracing::warn!(
                    joint_idx = idx,
                    cooldown_ok,
                    joint_attempts,
                    global_attempts,
                    "Online overVoltage recovery budget exhausted; escalating to SafetyGate soft-damp"
                );
                self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                self.ov_recovery.flush_pending_to_reported();
                continue;
            }
            match self.hal.recover_overvoltage_joint(idx, now_us) {
                Ok(true) => {
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.per_joint_recent_us[idx],
                        now_us,
                    );
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.global_recent_us,
                        now_us,
                    );
                    self.ov_recovery.last_attempt_us[idx] = now_us.max(1);
                    self.ov_recovery.recovering_until_us[idx] =
                        now_us.saturating_add(OV_ONLINE_RECOVERING_WINDOW_US);
                    self.ov_recovery.regen_relief_until_us = self
                        .ov_recovery
                        .regen_relief_until_us
                        .max(now_us.saturating_add(OV_ONLINE_REGEN_RELIEF_US));
                    self.ov_recovery.vbus_high_rate_until_us = self
                        .ov_recovery
                        .vbus_high_rate_until_us
                        .max(now_us.saturating_add(OV_ONLINE_VBUS_HIGH_RATE_US));
                    self.hal.set_vbus_high_rate(true);
                    self.ov_recovery.silent_recovering_mask &= !(1u16 << idx);
                    self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                    self.ov_recovery.total_events = self.ov_recovery.total_events.saturating_add(1);
                    self.ov_recovery.recovered_count =
                        self.ov_recovery.recovered_count.saturating_add(1);
                    self.ov_recovery.last_event_us = now_us;
                    self.ov_recovery.stable_ticks = 0;

                    proprio.joints[idx].fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
                    proprio.joints[idx].error_bits &= !COMPRESSED_OVERVOLTAGE_BIT;

                    let (leg_label, can_id) = flat_index_to_leg_can(idx)
                        .map(|(l, id)| (l.label(), id))
                        .unwrap_or(("?", 0));
                    tracing::warn!(
                        joint_idx = idx,
                        leg = leg_label,
                        can_id,
                        vbus_v = proprio.joints[idx].vbus_v,
                        joint_attempts = joint_attempts + 1,
                        global_attempts = global_attempts + 1,
                        "Online single-motor overVoltage clear+reenable initiated (deferring error report until stabilized)"
                    );
                }
                Ok(false) | Err(_) => {
                    self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                    self.ov_recovery.flush_pending_to_reported();
                }
            }
        }
        if silent_ready_count > SILENT_DISABLE_MAX_SIMULTANEOUS_JOINTS {
            tracing::warn!(
                silent_ready_mask = format_args!("0x{silent_ready_mask:04x}"),
                silent_ready_count,
                "Bypassing online silent status_code=0 clear (too many simultaneous drops); letting SafetyGate handle"
            );
            silent_ready_mask = 0;
        }
        for idx in 0..NUM_JOINTS {
            if (silent_ready_mask & (1u16 << idx)) == 0 {
                continue;
            }
            let cooldown_ok = self.ov_recovery.last_attempt_us[idx] == 0
                || now_us.saturating_sub(self.ov_recovery.last_attempt_us[idx])
                    >= OV_ONLINE_PER_JOINT_COOLDOWN_US;
            let silent_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.silent_disable_recent_us[idx],
                now_us,
            );
            let global_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.global_recent_us,
                now_us,
            );
            if !cooldown_ok
                || silent_attempts >= SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW
                || global_attempts >= OV_ONLINE_MAX_GLOBAL_IN_WINDOW
            {
                tracing::warn!(
                    joint_idx = idx,
                    cooldown_ok,
                    silent_attempts,
                    global_attempts,
                    "Online silent status_code=0 recovery budget exhausted; letting SafetyGate handle"
                );
                continue;
            }
            match self.hal.recover_silent_disable_joint(idx, now_us) {
                Ok(true) => {
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.silent_disable_recent_us[idx],
                        now_us,
                    );
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.global_recent_us,
                        now_us,
                    );
                    self.ov_recovery.last_attempt_us[idx] = now_us.max(1);
                    self.ov_recovery.recovering_until_us[idx] =
                        now_us.saturating_add(OV_ONLINE_RECOVERING_WINDOW_US);
                    self.ov_recovery.regen_relief_until_us = self
                        .ov_recovery
                        .regen_relief_until_us
                        .max(now_us.saturating_add(OV_ONLINE_REGEN_RELIEF_US));
                    self.ov_recovery.vbus_high_rate_until_us = self
                        .ov_recovery
                        .vbus_high_rate_until_us
                        .max(now_us.saturating_add(OV_ONLINE_VBUS_HIGH_RATE_US));
                    self.hal.set_vbus_high_rate(true);
                    self.ov_recovery.silent_recovering_mask |= 1u16 << idx;
                    self.ov_recovery.silent_disable_streak[idx] = 0;
                    self.ov_recovery.total_events = self.ov_recovery.total_events.saturating_add(1);
                    self.ov_recovery.recovered_count =
                        self.ov_recovery.recovered_count.saturating_add(1);
                    self.ov_recovery.last_event_us = now_us;

                    let (leg_label, can_id) = flat_index_to_leg_can(idx)
                        .map(|(l, id)| (l.label(), id))
                        .unwrap_or(("?", 0));
                    tracing::warn!(
                        joint_idx = idx,
                        leg = leg_label,
                        can_id,
                        vbus_v = proprio.joints[idx].vbus_v,
                        silent_attempts = silent_attempts + 1,
                        global_attempts = global_attempts + 1,
                        "Online single-motor silent status_code=0 clear+reenable initiated"
                    );
                }
                Ok(false) | Err(_) => {
                    self.ov_recovery.silent_disable_streak[idx] = 0;
                    tracing::warn!(
                        joint_idx = idx,
                        "Online silent status_code=0 recovery rejected by HAL; letting SafetyGate handle"
                    );
                }
            }
        }
        hal_active = self.hal.ov_recovery_active_mask();
        let mut active_suppress = hal_active;
        for (idx, &until) in self.ov_recovery.recovering_until_us.iter().enumerate() {
            if now_us < until {
                active_suppress |= 1u16 << idx;
            }
        }
        self.safety.set_ov_recovering_mask(active_suppress);
    }

    /// Surfaces deferred online-cleared `overVoltage` warnings once the robot has stabilized
    /// (upright and stationary for 0.5s in Standing/zero-cmd Walking, or safely Grounded).
    fn update_deferred_overvoltage_report(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.ov_recovery.pending_joint_mask == 0 {
            self.ov_recovery.stable_ticks = 0;
            return;
        }
        if self.hal.ov_recovery_active_mask() != 0
            || self
                .ov_recovery
                .recovering_until_us
                .iter()
                .any(|&until| now_us < until)
        {
            self.ov_recovery.stable_ticks = 0;
            return;
        }
        let upright_cos = -proprio.imu.projected_gravity[2];
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .map(|j| {
                if j.dq.is_finite() {
                    j.dq.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        let max_gyro = proprio
            .imu
            .gyro_rad_s
            .iter()
            .map(|&g| {
                if g.is_finite() {
                    g.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        let fsm_steady = self.fsm == FsmState::Grounded
            || self.fsm == FsmState::Standing
            || (self.fsm == FsmState::Walking
                && self.walk_cmd.is_zero()
                && !self.handstand_cmd
                && !self.is_broadjump_active());
        let physically_steady = max_wheel_dq <= OV_DEFERRED_STABLE_WHEEL_MAX_RAD_S
            && max_gyro <= OV_DEFERRED_STABLE_GYRO_MAX_RAD_S
            && (self.fsm == FsmState::Grounded
                || (proprio.imu.online
                    && upright_cos.is_finite()
                    && upright_cos >= OV_DEFERRED_STABLE_UPRIGHT_COS));
        if fsm_steady && physically_steady {
            self.ov_recovery.stable_ticks = self.ov_recovery.stable_ticks.saturating_add(1);
            if self.fsm == FsmState::Grounded
                || self.ov_recovery.stable_ticks >= OV_DEFERRED_STABLE_TICKS_REQUIRED
            {
                let reported = self.ov_recovery.flush_pending_to_reported();
                if reported != 0 {
                    tracing::warn!(
                        fsm = ?self.fsm,
                        joint_mask = format_args!("0x{reported:04x}"),
                        total_events = self.ov_recovery.total_events,
                        recovered = self.ov_recovery.recovered_count,
                        peak_vbus_v = format_args!("{:.2}", self.ov_recovery.peak_vbus_v),
                        "Robot stabilized; reporting deferred online-cleared overVoltage fault(s)"
                    );
                }
            }
        } else {
            self.ov_recovery.stable_ticks = 0;
        }
    }

    pub fn low_voltage_lockout(&self) -> bool {
        false
    }

    pub fn set_low_voltage_config(&mut self, cfg: LowVoltageConfig) {
        self.low_voltage_cfg = cfg;
    }

    /// Computes pack bus voltage using the median of online joint samples (>= 4 samples)
    /// so a single stale/sagging motor reading never misreports whole-pack voltage.
    pub fn pack_vbus_v(proprio: &ProprioFrame) -> Option<f32> {
        let mut vbus_samples = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &proprio.joints {
            if j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0 {
                vbus_samples[n] = j.vbus_v;
                n += 1;
            }
        }
        vbus_samples[..n].sort_by(f32::total_cmp);
        if n == 0 {
            None
        } else if n >= 4 {
            Some(vbus_samples[n / 2])
        } else {
            Some(vbus_samples[0])
        }
    }

    fn tick_low_voltage_protection(&mut self, proprio: &ProprioFrame) {
        let Some(v) = Self::pack_vbus_v(proprio) else {
            self.low_voltage_ticks = 0;
            self.low_voltage_warn_ticks = 0;
            self.low_voltage_clear_ticks = 0;
            return;
        };

        let cfg = self.low_voltage_cfg;

        if v < cfg.critical_v {
            self.low_voltage_clear_ticks = 0;
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            self.low_voltage_ticks = self.low_voltage_ticks.saturating_add(1);
            if self.low_voltage_ticks >= cfg.critical_debounce_ticks {
                if self.battery_alert != BatteryAlertLevel::Critical {
                    tracing::error!(
                        vbus_min_v = v,
                        threshold_v = cfg.critical_v,
                        fsm = ?self.fsm,
                        "CRITICAL LOW VOLTAGE ALERT: bus voltage critically low (telemetry only)"
                    );
                }
                self.battery_alert = BatteryAlertLevel::Critical;
                self.low_voltage_ticks = 0;
            }
            return;
        }
        self.low_voltage_ticks = 0;

        if v < cfg.warn_v {
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            if self.battery_alert == BatteryAlertLevel::Critical && v >= cfg.lockout_release_v {
                self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
                if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                    self.battery_alert = BatteryAlertLevel::Low;
                    self.low_voltage_clear_ticks = 0;
                }
            } else {
                self.low_voltage_clear_ticks = 0;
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
            }
            return;
        }
        self.low_voltage_warn_ticks = 0;

        if v >= cfg.warn_clear_v {
            if self.battery_alert != BatteryAlertLevel::Normal {
                self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
                if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                    self.battery_alert = BatteryAlertLevel::Normal;
                    self.low_voltage_clear_ticks = 0;
                }
            } else {
                self.low_voltage_clear_ticks = 0;
            }
        } else if self.battery_alert == BatteryAlertLevel::Critical && v >= cfg.lockout_release_v {
            self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
            if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                self.battery_alert = BatteryAlertLevel::Low;
                self.low_voltage_clear_ticks = 0;
            }
        } else {
            self.low_voltage_clear_ticks = 0;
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
    ) -> std::result::Result<MitCmd16, doso_safety::SafetyTripReason> {
        let mut effective_cmd = if self.fsm == FsmState::Walking {
            if let Some(spec) = self.active_joystick_jump_spec() {
                let bj_active = self.broadjump.active_step.is_some();
                let bj_phase = if let Some(step) = self.broadjump.active_step {
                    (step as f64 / self.broadjump.total_steps.max(1) as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                Self::apply_broadjump_hw_guard(cmd, proprio, spec, bj_active, bj_phase, leg_bounds)
            } else {
                *cmd
            }
        } else {
            *cmd
        };
        if now_us < self.ov_recovery.regen_relief_until_us {
            effective_cmd = Self::apply_post_ov_wheel_regen_relief(&effective_cmd, proprio);
        }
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
                Ok(effective_cmd)
            }
            Err(reason) => {
                self.on_safety_dispatch_trip(proprio, reason);
                Err(reason)
            }
        }
    }

    fn on_safety_dispatch_trip(
        &mut self,
        proprio: &ProprioFrame,
        reason: doso_safety::SafetyTripReason,
    ) {
        self.arbiter.force_revoke();
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.ov_recovery.cancel_active_windows();
        self.ov_recovery.flush_pending_to_reported();
        if !reason.requires_hard_disable()
            && self.safety.motor_output_enabled()
            && proprio.online_mask() != 0
            && !matches!(self.fsm, FsmState::Grounded | FsmState::Damping)
        {
            if !self.is_jump_active() && self.enter_controlled_fault_sit(proprio, reason) {
                return;
            }
            tracing::warn!(
                ?reason,
                prev_fsm = ?self.fsm,
                upright_cos = format_args!("{:.3}", -proprio.imu.projected_gravity[2]),
                "SafetyGate soft-tripped while non-upright/unseated; entering slow progressive Damping"
            );
            self.enter_damp_internal(!self.recovery.selected());
            if self.recovery.selected() {
                self.recovery.abort_to_failed(false);
            }
        } else {
            tracing::warn!(
                ?reason,
                prev_fsm = ?self.fsm,
                "SafetyGate tripped in BrainEngine; resetting FSM to Grounded"
            );
            let _ = self.safety.disable_motors(self.hal.as_mut(), false);
            self.arm_grounded_overvoltage_clear_if_needed(proprio, proprio.monotonic_us);
            self.transition_task = None;
            self.pending_disable_after_sit = false;
            self.pending_disable_started_us = None;
            self.pending_disable_defer_warned = false;
            self.controlled_fault_sit = false;
            self.last_active_mit = None;
            if self.fsm == FsmState::External {
                self.external = ExternalSessionState::default();
            }
            if self.fsm == FsmState::Recovery {
                self.recovery
                    .abort_to_failed(self.hal.motor_disable_confirmed());
            } else {
                self.fsm = FsmState::Grounded;
            }
        }
    }

    fn dispatch_controlled_fault_sit_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        let res =
            self.safety
                .dispatch_controlled_fault_sit(self.hal.as_mut(), proprio, now_us, cmd);
        match res {
            Ok(()) => {
                self.last_active_mit = Some((*cmd, MitDispatchMode::ControlledFaultSit));
            }
            Err(reason) => {
                tracing::warn!(
                    ?reason,
                    "SafetyGate hard-tripped during controlled fault SitDown; forcing Grounded"
                );
                self.arbiter.force_revoke();
                self.walk_cmd = WalkCommand::default();
                self.ramped_walk_cmd = WalkCommand::default();
                self.walk_vx_zero_pause_ticks = 0;
                self.walk_vx_entered_high_reversal = false;
                self.handstand_cmd = false;
                self.handstand_ramped_yaw = 0.0;
                self.force_wheel_stop = false;
                self.transition_task = None;
                self.pending_disable_after_sit = false;
                self.pending_disable_started_us = None;
                self.pending_disable_defer_warned = false;
                self.controlled_fault_sit = false;
                self.grounded_hold_pose = None;
                self.last_active_mit = None;
                if self.recovery.selected() {
                    self.recovery
                        .set_motor_disable_confirmed(self.hal.motor_disable_confirmed());
                }
                self.fsm = FsmState::Grounded;
                self.arm_grounded_overvoltage_clear_if_needed(proprio, now_us);
            }
        }
        res
    }

    fn dispatch_sit_path_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        if self.controlled_fault_sit {
            self.dispatch_controlled_fault_sit_checked(proprio, now_us, cmd)
        } else {
            self.dispatch_mit_checked(proprio, now_us, None, cmd)
                .map(|_| ())
        }
    }

    fn dispatch_protective_damp_checked(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), doso_safety::SafetyTripReason> {
        let res = self
            .safety
            .dispatch_protective_damp(self.hal.as_mut(), proprio, now_us, cmd);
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
                self.walk_vx_zero_pause_ticks = 0;
                self.walk_vx_entered_high_reversal = false;
                self.handstand_cmd = false;
                self.handstand_ramped_yaw = 0.0;
                self.force_wheel_stop = false;
                self.transition_task = None;
                self.grounded_hold_pose = None;
                self.last_active_mit = None;
                self.fsm = FsmState::Grounded;
                self.arm_grounded_overvoltage_clear_if_needed(proprio, now_us);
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
        match res {
            Ok(()) => {
                self.last_active_mit = Some((*cmd, MitDispatchMode::Gesture));
            }
            Err(reason) => {
                self.on_safety_dispatch_trip(proprio, reason);
            }
        }
        res
    }

    pub fn play_gesture(&mut self, name: &str) -> Result<()> {
        if self.shutting_down {
            bail!("PlayGesture refused during shutdown");
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            bail!("PlayGesture refused while smooth SitDown-to-disable is in progress");
        }
        if self.fsm != FsmState::Standing {
            bail!("PlayGesture requires Standing state");
        }
        if !self.safety.motor_output_enabled() {
            bail!("PlayGesture refused: motors are disabled");
        }
        if self.is_broadjump_active() || self.handstand_cmd {
            bail!("PlayGesture refused while Broadjump or Handstand is active");
        }
        if is_asymmetric_rear_knee_branch(&self.last_commanded_pose.0) {
            bail!("PlayGesture refused: asymmetric rear-knee branch");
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
        if clip.crosses_rear_knee_branch_from(&self.last_commanded_pose.0) {
            bail!("PlayGesture refused: '{name}' crosses rear-knee branch from current pose");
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
        if self.shutting_down && !cmd.is_zero() {
            bail!("Walk velocity refused during shutdown");
        }
        if (self.pending_disable_after_sit || self.controlled_fault_sit) && !cmd.is_zero() {
            bail!("Walk velocity refused while smooth SitDown-to-disable is in progress");
        }
        let is_gesture = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::Gesture(_)));
        if self.fsm != FsmState::Standing && self.fsm != FsmState::Walking && !is_gesture {
            if cmd.is_zero() {
                self.walk_cmd = WalkCommand::default();
                let braking = self.fsm == FsmState::Transitioning
                    && matches!(
                        self.transition_task,
                        Some(TransitionTask::WalkBrakeThen { .. })
                    );
                if !braking {
                    self.ramped_walk_cmd = WalkCommand::default();
                    self.walk_vx_zero_pause_ticks = 0;
                    self.walk_vx_entered_high_reversal = false;
                }
                return Ok(());
            }
            bail!(
                "Walk velocity requires Standing or Walking state (current={:?})",
                self.fsm
            );
        }
        if !cmd.is_zero() {
            self.jump_armed_until_us = 0;
        }
        if (self.fsm == FsmState::Standing || is_gesture) && !cmd.is_zero() {
            if self.has_proprio && self.latest_proprio.imu.online {
                let uc = -self.latest_proprio.imu.projected_gravity[2];
                if !uc.is_finite() || uc < SMOOTH_SIT_MIN_UPRIGHT_COS {
                    bail!(
                        "Walk velocity refused: robot is tilted/inverted in Standing (upright_cos={uc:.2})"
                    );
                }
            }
            let seamless_height = self.fsm == FsmState::Standing && self.height.supported;
            self.transition_task = None;
            if is_gesture {
                self.last_active_mit = None;
            }
            if !seamless_height {
                let entry_pose = self.last_commanded_pose.discard_wheels();
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                    pkg.seed_previous_target(entry_pose);
                }
                self.walk_entry_pose = entry_pose;
                self.walk_entry_frame = 0;
                self.ramped_walk_cmd = WalkCommand::default();
                self.walk_vx_zero_pause_ticks = 0;
                self.walk_vx_entered_high_reversal = false;
                self.handstand_ramped_yaw = 0.0;
            } else {
                // Body-height policy is already running continuously in Standing: keep raw action
                // history intact and skip redundant walk-entry re-blend.
                self.walk_entry_pose = self.last_commanded_pose;
                self.walk_entry_frame = WALK_ENTRY_BLEND_FRAMES;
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
        if self.shutting_down {
            bail!("ExternalControl refused during shutdown");
        }
        if self.fsm != FsmState::Grounded || self.safety.motor_output_enabled() {
            bail!("ExternalControl.Enter requires Grounded state and disabled motors");
        }
        self.arbiter.force_revoke();
        self.last_active_mit = None;
        self.last_commanded_kp = JointVec16::zero();
        self.last_commanded_kd = JointVec16::zero();
        self.external = ExternalSessionState {
            active: true,
            session_id: session_id.to_string(),
            session_token: generate_session_token("ext", now_us),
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
        if now_us >= self.external.expires_us {
            bail!("ExternalControl lease already expired");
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
        let had_active_leg_kp = self.safety.motor_output_enabled()
            && self.external.latest_cmd.is_some_and(|cmd| {
                cmd.0[..WHEEL_START_INDEX]
                    .iter()
                    .any(|j| j.kp.is_finite() && j.kp > 0.0)
            });
        if had_active_leg_kp {
            self.safe_sit_and_disable("external_exit")?;
        } else {
            self.external = ExternalSessionState::default();
            let _ = self.safety.disable_motors(self.hal.as_mut(), false);
            self.last_active_mit = None;
            self.fsm = FsmState::Grounded;
        }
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
        mut proprio: ProprioFrame,
        pad: RemotePadState,
        now_us: u64,
        is_policy_tick: bool,
    ) {
        self.process_online_overvoltage_recovery(&mut proprio, now_us);
        self.record_proprio(proprio);
        self.maybe_auto_clear_grounded_overvoltage(&proprio, now_us);
        if is_policy_tick {
            self.update_deferred_overvoltage_report(&proprio, now_us);
        }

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
        let (vx_max, vy_max, yaw_max) =
            self.effective_walk_limits(lim, self.speed_mode, self.handstand_cmd);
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
            if let Some(h) = pad.h_enabled {
                if !h {
                    self.yunzhuo_h_saw_low = true;
                    if self.prev_yunzhuo_h == Some(true) {
                        tracing::info!(
                            fsm = ?self.fsm,
                            "YunZhuo H falling edge -> releasing control and smooth SitDown before motor disable"
                        );
                        self.arbiter.release_yunzhuo();
                        if let Err(err) = self.safe_sit_and_disable("yunzhuo_h_off") {
                            tracing::warn!(error = %err, "YunZhuo H safe_sit_and_disable failed");
                        }
                    }
                } else if self.prev_yunzhuo_h.is_none() {
                    if self.safety.motor_output_enabled() {
                        tracing::info!(
                            fsm = ?self.fsm,
                            "YunZhuo signal recovered (motors already enabled; resuming control)"
                        );
                    } else {
                        tracing::warn!(
                            "YunZhuo connected with H already high; toggle H low then high to enable motors"
                        );
                    }
                } else if self.prev_yunzhuo_h == Some(false) && self.yunzhuo_h_saw_low {
                    if self.safety.motor_output_enabled() {
                        if self.pending_disable_after_sit
                            && !self.controlled_fault_sit
                            && !self.recovery.selected()
                        {
                            self.pending_disable_after_sit = false;
                            self.pending_disable_started_us = None;
                            self.pending_disable_defer_warned = false;
                            tracing::info!(
                                fsm = ?self.fsm,
                                "YunZhuo H rising edge during smooth SitDown -> cancelling auto-disable"
                            );
                        } else {
                            tracing::info!(
                                fsm = ?self.fsm,
                                "YunZhuo H rising edge (motors already enabled; staying in current state)"
                            );
                        }
                    } else {
                        tracing::info!(
                            delegated = sticks_delegated,
                            "YunZhuo H rising edge -> enabling motors"
                        );
                        if self.fsm == FsmState::Recovery
                            && self.recovery.phase() == RecoveryPhase::Failed
                            && !self.safety.motor_output_enabled()
                            && self.hal.motor_disable_confirmed()
                        {
                            self.recovery.force_abort();
                            self.fsm = FsmState::Grounded;
                        }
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

            let sit_disabling = self.pending_disable_after_sit || self.controlled_fault_sit;
            let r1_jump_trigger = !jump_active && !sit_disabling && rising_r1 && jump_available;
            let r2_handstand_toggle = !jump_active
                && !sit_disabling
                && rising_r2
                && (hs_spec.is_some() || bj_spec.is_some());
            let red_estop_active = pad.damp_btn
                && (rising_red
                    || self.safety.motor_output_enabled()
                    || self.safety.latched_fault().is_some()
                    || self.recovery.selected()
                    || self.external.active);
            let stand_up_button = if jump_active || sit_disabling {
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
                    && !sit_disabling
                    && (rising_l1
                        || rising_l2
                        || stand_up_button.is_some()
                        || r1_jump_trigger
                        || r2_handstand_toggle
                        || stick_active));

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
            } else if jump_active || sit_disabling {
                // Ignore L1/L2/R1/R2/stick inputs while executing an active flip or smooth SitDown-to-disable; E-stop and H remain active.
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
                    self.cancel_pending_broadjump("yunzhuo_stand_up");
                    if self.handstand_cmd
                        || self.is_broadjump_active()
                        || (self.has_proprio
                            && (-self.latest_proprio.imu.projected_gravity[2]) < 0.85)
                    {
                        self.handstand_cmd = false;
                        self.walk_cmd = WalkCommand::default();
                        tracing::warn!(
                            button,
                            "{button} during handstand/broadjump -> landing onto 4 wheels first before fixed StandUp"
                        );
                    } else {
                        self.walk_cmd = WalkCommand::default();
                        if let Err(err) = self.stand_up() {
                            tracing::warn!(error = %err, fsm = ?self.fsm, button, "YunZhuo stand_up refused");
                        }
                    }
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
                            Some(
                                TransitionTask::StandUp { .. }
                                    | TransitionTask::WalkBrakeThen { .. }
                                    | TransitionTask::Gesture(_)
                                    | TransitionTask::StanceFlip { .. }
                            )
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
                        let entry_pose = self.last_commanded_pose.discard_wheels();
                        if let Some(pkg) = self.policies.active_mut() {
                            pkg.reset();
                            pkg.seed_previous_target(entry_pose);
                        }
                        self.walk_entry_pose = entry_pose;
                        self.walk_entry_frame = 0;
                        self.walk_cmd = WalkCommand::default();
                        self.ramped_walk_cmd = WalkCommand::default();
                        self.walk_vx_zero_pause_ticks = 0;
                        self.walk_vx_entered_high_reversal = false;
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
            if self.prev_yunzhuo_h == Some(true) || self.arbiter.owner() == ControlOwner::Yunzhuo {
                tracing::warn!(
                    fsm = ?self.fsm,
                    "Remote input lost (>500ms); zeroing velocity commands and keeping upright balance"
                );
                self.arbiter.release_yunzhuo();
                if self.broadjump.active_step.is_none() {
                    self.cancel_broadjump("remote_lost");
                }
                self.walk_cmd = WalkCommand::default();
                self.handstand_cmd = false;
                self.jump_armed_until_us = 0;
            }
            self.prev_pad_l1 = false;
            self.prev_pad_l2 = false;
            self.prev_pad_r1 = false;
            self.prev_pad_r2 = false;
            self.prev_pad_red = false;
            self.prev_yunzhuo_h = None;
            self.yunzhuo_h_saw_low = false;
        }
        // Match legacy Dart `ControlArbiter`: ownership expiry only releases owner and
        // zeroes stale velocity commands; it never sets `force_wheel_stop` (reserved for
        // real hardware link-loss `hardStopDog`), so zero-command wheel balance follows
        // the active profile's `forceZeroWheelOnStop` policy (e.g. `flat_w5` = false).
        if self.arbiter.expire_if_needed(now_us) {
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
                        self.last_commanded_kp,
                        self.last_commanded_kd,
                        Vec::new(),
                    );
                }
                return;
            }
            if self.safety.motor_output_enabled() {
                if let Some(cmd) = self.external.latest_cmd {
                    if let Ok(dispatched) = self.dispatch_mit_checked(&proprio, now_us, None, &cmd)
                    {
                        let (pose, kp, kd) = Self::extract_cmd_vectors(&dispatched);
                        self.last_commanded_pose = pose;
                        self.last_commanded_kp = kp;
                        self.last_commanded_kd = kd;
                        if is_policy_tick {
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
                } else {
                    if let Err(reason) = self.safety.check_proprio_health(&proprio, now_us) {
                        self.external = ExternalSessionState::default();
                        self.safety.latch_soft_fault(&proprio, reason);
                        let had_active_kp = self.last_commanded_kp.0[..WHEEL_START_INDEX]
                            .iter()
                            .any(|&k| k > 0.0);
                        if !reason.requires_hard_disable() && had_active_kp {
                            if !self.enter_controlled_fault_sit(&proprio, reason) {
                                self.enter_damp();
                            }
                        } else {
                            let _ = self.safety.disable_motors(self.hal.as_mut(), false);
                            self.last_active_mit = None;
                            self.fsm = FsmState::Grounded;
                            self.arm_grounded_overvoltage_clear_if_needed(&proprio, now_us);
                        }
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

        // 2. Recovery 50Hz mode (+ 200Hz sub-tick motor/SafetyGate refresh)
        if self.recovery.selected()
            && self.fsm != FsmState::Damping
            && !self.pending_disable_after_sit
            && !self.controlled_fault_sit
        {
            self.fsm = FsmState::Recovery;
            if is_policy_tick {
                let mut rec_recorded = false;
                if let Some(rec_name) = self.recovery.policy_name().map(str::to_owned) {
                    let prev_phase = self.recovery.phase();
                    let tick_res = self
                        .policies
                        .get_mut(&rec_name)
                        .map(|pkg| self.recovery.tick(&proprio, pkg, now_us));
                    if let Some(tick_out) = tick_res {
                        match tick_out {
                            Ok(Some(cmd)) => {
                                if let Ok(dispatched) =
                                    self.dispatch_mit_checked(&proprio, now_us, None, &cmd)
                                {
                                    let (pose, kp, kd) = Self::extract_cmd_vectors(&dispatched);
                                    self.last_commanded_pose = pose;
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
                            }
                            Ok(None) => {
                                if self.recovery.phase() == RecoveryPhase::Failed {
                                    self.recovery.note_failed_at(now_us);
                                    self.recovery.set_motor_disable_confirmed(
                                        self.hal.motor_disable_confirmed(),
                                    );
                                    if !self.safety.motor_output_enabled()
                                        && self.recovery.can_auto_clear_failed(now_us)
                                    {
                                        tracing::info!(
                                            "Auto-clearing expired RecoveryPhase::Failed session after confirmed motor disable -> Grounded"
                                        );
                                        self.recovery.force_abort();
                                        self.fsm = FsmState::Grounded;
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, ?prev_phase, "Recovery tick failed");
                                if self.safety.motor_output_enabled() {
                                    let can_sit = matches!(
                                        prev_phase,
                                        RecoveryPhase::Standing
                                            | RecoveryPhase::Balanced
                                            | RecoveryPhase::StandUp
                                            | RecoveryPhase::SitDown
                                    ) && self.can_smooth_sit_now(&proprio);
                                    self.recovery.abort_to_failed(false);
                                    if can_sit {
                                        self.prepare_upright_recovery_or_external_for_sit();
                                        self.fsm = FsmState::Standing;
                                        let _ = self.safe_sit_and_disable("recovery_tick_error");
                                    } else {
                                        self.enter_damp_internal(false);
                                    }
                                } else {
                                    let _ = self.safety.disable_motors(self.hal.as_mut(), false);
                                    self.recovery
                                        .abort_to_failed(self.hal.motor_disable_confirmed());
                                }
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
                        self.last_commanded_kp,
                        self.last_commanded_kd,
                        Vec::new(),
                    );
                }
            } else if let Some((cmd, mode)) = self.last_active_mit {
                match mode {
                    MitDispatchMode::ProtectiveDamp => {
                        let _ = self.dispatch_protective_damp_checked(&proprio, now_us, &cmd);
                    }
                    MitDispatchMode::ControlledFaultSit => {
                        let _ = self.dispatch_controlled_fault_sit_checked(&proprio, now_us, &cmd);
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
            return;
        } else if self.fsm == FsmState::Recovery {
            self.fsm = FsmState::Grounded;
        }
        if self.recovery.selected()
            && self.recovery.phase() == RecoveryPhase::Failed
            && self.fsm == FsmState::Grounded
        {
            self.recovery
                .set_motor_disable_confirmed(self.hal.motor_disable_confirmed());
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
            last_imu_ts_us,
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
                if proprio.imu.online && proprio.imu.timestamp_us > *last_imu_ts_us {
                    let imu_dt_s = if *last_imu_ts_us == 0 {
                        dt_s
                    } else {
                        ((proprio.imu.timestamp_us - *last_imu_ts_us) as f64 * 1e-6)
                            .clamp(0.0, 0.05)
                    };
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
                        imu_dt_s,
                        gyro_low_rate_hold_s,
                    );
                    *prev_gyro_rad_s = g_now;
                    *last_imu_ts_us = proprio.imu.timestamp_us;
                }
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
                    let _ = self.dispatch_sit_path_checked(&proprio, now_us, &cmd);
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
                        MitDispatchMode::ControlledFaultSit => {
                            let _ =
                                self.dispatch_controlled_fault_sit_checked(&proprio, now_us, &cmd);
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
        self.poll_pending_disable_sit_down(now_us);
        self.tick_low_voltage_protection(&proprio);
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
                    self.in_motion_jump_tick = matches!(task, TransitionTask::MotionJump { .. });
                    match &mut task {
                        TransitionTask::WalkBrakeThen {
                            target_after,
                            settled_ticks,
                            waited_ticks,
                            infer_err_streak,
                        } => {
                            let step_dt = self
                                .policies
                                .active()
                                .map(|p| p.graph.manifest().model.step_dt_s)
                                .unwrap_or(0.02);
                            let brake_cmd =
                                self.advance_ramped_walk_cmd(WalkCommand::default(), step_dt);
                            let bj_cmd_vec = self.peek_broadjump_cmd();
                            let mut step_out: Option<PolicyStepTarget> = None;
                            if let Some(pkg) = self.policies.active_mut() {
                                let manifest = pkg.graph.manifest();
                                let bounds = (
                                    manifest.action_decode.lower_limits,
                                    manifest.action_decode.upper_limits,
                                );
                                let ctx = PolicyEvalContext::from_proprio(
                                    &proprio, brake_cmd, bh_cmd, false,
                                )
                                .with_joystick_jump_cmd(bj_cmd_vec);
                                match pkg.step(&ctx) {
                                    Ok(out) => {
                                        *infer_err_streak = 0;
                                        step_out = Some((out.target_action, bounds));
                                    }
                                    Err(err) => {
                                        *infer_err_streak = infer_err_streak.saturating_add(1);
                                        tracing::error!(
                                            profile = pkg.graph.manifest().name.as_str(),
                                            error = %err,
                                            streak = *infer_err_streak,
                                            limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                            "WalkBrakeThen policy inference failed"
                                        );
                                    }
                                }
                            }
                            if let Some((raw_target, bounds)) = step_out {
                                let (mut pose, kp, kd) = if self.height.supported {
                                    self.height.apply_handover(raw_target, infer_kp, infer_kd)
                                } else {
                                    (raw_target, infer_kp, infer_kd)
                                };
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
                                    if self.ramped_walk_cmd.is_zero() {
                                        *waited_ticks += 1;
                                    }
                                    if self.ramped_walk_cmd.is_zero()
                                        && Self::is_walk_settle_stationary(&proprio)
                                    {
                                        *settled_ticks += 1;
                                    } else {
                                        *settled_ticks = 0;
                                    }
                                    if *settled_ticks >= STAND_UP_SETTLE_REQUIRED_TICKS
                                        || *waited_ticks >= WALK_BRAKE_MAX_TICKS
                                    {
                                        self.ramped_walk_cmd = WalkCommand::default();
                                        self.walk_vx_zero_pause_ticks = 0;
                                        self.walk_vx_entered_high_reversal = false;
                                        let target_after = *target_after;
                                        let start = Self::sanitize_joint_vec16(
                                            proprio.positions(),
                                            self.last_commanded_pose,
                                        )
                                        .discard_wheels();
                                        let residual_wheel_dq = proprio.joints
                                            [WHEEL_START_INDEX..NUM_JOINTS]
                                            .iter()
                                            .filter(|j| j.online && j.dq.is_finite())
                                            .map(|j| j.dq.abs())
                                            .fold(0.0_f64, f64::max);
                                        let upright_and_symmetric =
                                            !is_asymmetric_rear_knee_branch(&start.0)
                                                && self.can_smooth_sit_now(&proprio);
                                        if !upright_and_symmetric {
                                            self.enter_damp();
                                        } else if residual_wheel_dq
                                            > WALK_BRAKE_BEFORE_OPENLOOP_WHEEL_MAX_RAD_S
                                        {
                                            if target_after == WalkBrakeTarget::StandUp
                                                || (!self.pending_disable_after_sit
                                                    && !self.shutting_down)
                                            {
                                                tracing::warn!(
                                                    ?target_after,
                                                    residual_wheel_dq = format_args!("{residual_wheel_dq:.2}"),
                                                    "WalkBrakeThen timed out while wheels still > 4.0 rad/s; returning to active zero-cmd Walking"
                                                );
                                                self.fsm = FsmState::Walking;
                                                self.walk_cmd = WalkCommand::default();
                                            } else {
                                                self.enter_damp();
                                            }
                                        } else if let Some((active_name, kinematics)) =
                                            self.policies.active().map(|p| {
                                                (
                                                    self.policies.active_name().to_string(),
                                                    p.graph.manifest().kinematics.clone(),
                                                )
                                            })
                                        {
                                            match target_after {
                                                WalkBrakeTarget::StandUp => {
                                                    let standing_target =
                                                        JointVec16(kinematics.standing_pose)
                                                            .discard_wheels();
                                                    if crosses_rear_knee_branch(
                                                        &start.0,
                                                        &standing_target.0,
                                                    ) {
                                                        let dir = if is_all_elbow_pose(
                                                            &standing_target.0,
                                                        ) {
                                                            StanceDirection::XToElbow
                                                        } else {
                                                            StanceDirection::ElbowToX
                                                        };
                                                        self.begin_stance_flip(
                                                            active_name,
                                                            dir,
                                                            start,
                                                            kp,
                                                            kd,
                                                            false,
                                                        );
                                                    } else {
                                                        self.begin_stand_up_from(
                                                            start,
                                                            standing_target,
                                                            kinematics.stand_up_counts,
                                                            false,
                                                        );
                                                    }
                                                }
                                                WalkBrakeTarget::SitDown => {
                                                    if self.height.supported {
                                                        let dock_h = self.height.max_m;
                                                        if self.height.current_m
                                                            < dock_h - HEIGHT_DOCK_TOL_M
                                                        {
                                                            self.height.target_m = dock_h;
                                                            self.transition_task = Some(
                                                                TransitionTask::HeightRiseThenSit {
                                                                    dock_height_m: dock_h,
                                                                    rise_ticks: 0,
                                                                    settled_ticks: 0,
                                                                    infer_err_streak: 0,
                                                                },
                                                            );
                                                        } else {
                                                            let standing_target = JointVec16(
                                                                kinematics.standing_pose,
                                                            )
                                                            .discard_wheels();
                                                            self.begin_stand_up_from(
                                                                start,
                                                                standing_target,
                                                                HEIGHT_SIT_STAND_BLEND_COUNTS,
                                                                true,
                                                            );
                                                        }
                                                    } else {
                                                        let standing_target =
                                                            if is_all_elbow_pose(&start.0) {
                                                                leg12_to_joint16(&E_POSE)
                                                            } else if is_all_elbow_pose(
                                                                &kinematics.standing_pose,
                                                            ) {
                                                                leg12_to_joint16(&X_POSE)
                                                            } else {
                                                                JointVec16(kinematics.standing_pose)
                                                                    .discard_wheels()
                                                            };
                                                        self.begin_stand_up_from(
                                                            start,
                                                            standing_target,
                                                            kinematics.stand_up_counts.min(50),
                                                            true,
                                                        );
                                                    }
                                                }
                                            }
                                        } else {
                                            self.enter_damp();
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
                            } else if self.policies.active().is_some()
                                && *infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT
                            {
                                let hold_pose = self.last_commanded_pose.discard_wheels();
                                let hold_cmd = MitCmd16::from_action_and_gains(
                                    &hold_pose, &infer_kp, &infer_kd,
                                );
                                if self
                                    .dispatch_mit_checked(&proprio, now_us, None, &hold_cmd)
                                    .is_ok()
                                {
                                    self.transition_task = Some(task);
                                }
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    hold_pose,
                                    infer_kp,
                                    infer_kd,
                                    Vec::new(),
                                );
                            } else {
                                self.analytic_smooth_sit_and_disable(
                                    &proprio,
                                    now_us,
                                    "walk_brake_inference_error",
                                );
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    self.last_commanded_pose,
                                    self.last_commanded_kp,
                                    self.last_commanded_kd,
                                    Vec::new(),
                                );
                            }
                        }
                        TransitionTask::StandUp {
                            start,
                            target,
                            entry_kp,
                            entry_kd,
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
                            let kp = JointVec16::lerp(entry_kp, &stand_kp, t).discard_wheels();
                            let kd = JointVec16::lerp(entry_kd, &stand_kd, t);
                            self.last_commanded_pose = pose;
                            let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                            if self
                                .dispatch_sit_path_checked(&proprio, now_us, &cmd)
                                .is_ok()
                            {
                                self.maybe_log_trace10(&proprio, &pose, &kp, &kd);
                                if *step >= *total {
                                    if *pending_sit_down {
                                        let sit_start =
                                            Self::sanitize_joint_vec16(proprio.positions(), pose)
                                                .discard_wheels();
                                        if is_all_elbow_pose(&sit_start.0)
                                            || is_all_elbow_pose(&pose.0)
                                        {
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
                                        if let Some(pkg) = self.policies.active_mut() {
                                            pkg.reset();
                                        }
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
                                kp,
                                kd,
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
                                .dispatch_sit_path_checked(&proprio, now_us, &cmd)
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
                                        if let Some(pkg) = self.policies.active_mut() {
                                            pkg.reset();
                                        }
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
                            entry_kp,
                            entry_kd,
                            step,
                            total,
                        } => {
                            let t = if *total == 0 {
                                1.0
                            } else {
                                (*step as f64 / *total as f64).clamp(0.0, 1.0)
                            };
                            let gain_t =
                                (*step as f64 / SIT_GAIN_BLEND_TICKS as f64).clamp(0.0, 1.0);
                            let pose = JointVec16::lerp(start, target, t).discard_wheels();
                            let kp = JointVec16::lerp(entry_kp, &stand_kp, gain_t).discard_wheels();
                            let kd = JointVec16::lerp(entry_kd, &stand_kd, gain_t);
                            self.last_commanded_pose = pose;
                            let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                            if self
                                .dispatch_sit_path_checked(&proprio, now_us, &cmd)
                                .is_ok()
                            {
                                self.maybe_log_trace10(&proprio, &pose, &kp, &kd);
                                if *step >= *total {
                                    self.fsm = FsmState::Grounded;
                                    self.grounded_hold_pose = Some(pose);
                                    if self.pending_disable_after_sit {
                                        tracing::info!(
                                            controlled_fault_sit = self.controlled_fault_sit,
                                            "Smooth SitDown completed; disabling motors safely on floor"
                                        );
                                        let _ = self.disable_motors(false);
                                        self.arm_grounded_overvoltage_clear_if_needed(
                                            &proprio, now_us,
                                        );
                                    } else {
                                        tracing::info!("SitDown completed; FSM entered Grounded (motors remain enabled, holding sitting pose)");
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
                                kp,
                                kd,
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
                                Self::sanitize_joint_vec16(
                                    proprio.positions(),
                                    self.last_commanded_pose,
                                )
                                .discard_wheels()
                            };
                            let damp_target_kd = Self::build_damp_kd(
                                &stand_kd,
                                self.safety.config().damp_kd_leg,
                                self.safety.config().damp_kd_wheel,
                            );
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
                                        self.arm_grounded_overvoltage_clear_if_needed(
                                            &proprio, now_us,
                                        );
                                        if self.recovery.selected() {
                                            self.recovery.set_motor_disable_confirmed(
                                                self.hal.motor_disable_confirmed(),
                                            );
                                        }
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
                            let cmd = MitCmd16::from_action_and_gains(
                                &applied_pose,
                                &stand_kp,
                                &stand_kd,
                            );
                            if self
                                .dispatch_gesture_checked(&proprio, now_us, &cmd)
                                .is_ok()
                            {
                                self.last_commanded_pose = applied_pose;
                                if done {
                                    match player.end_pose() {
                                        GesturePose::Standing => {
                                            if let Some(pkg) = self.policies.active_mut() {
                                                pkg.reset();
                                            }
                                            self.fsm = FsmState::Standing;
                                            if self.height.supported {
                                                self.height.anchor_height(self.height.max_m);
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
                            infer_err_streak,
                        } => {
                            if *settling_walk || *rising_to_dock {
                                // Run the currently active policy at zero velocity while settling / rising smoothly.
                                let bj_cmd_vec = self.peek_broadjump_cmd();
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
                                    )
                                    .with_joystick_jump_cmd(bj_cmd_vec);
                                    match pkg.step(&ctx) {
                                        Ok(out) => {
                                            *infer_err_streak = 0;
                                            step_out = Some((out.target_action, bounds));
                                        }
                                        Err(err) => {
                                            *infer_err_streak = infer_err_streak.saturating_add(1);
                                            tracing::error!(
                                                profile = pkg.graph.manifest().name.as_str(),
                                                error = %err,
                                                streak = *infer_err_streak,
                                                limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                                "ProfileSwitch policy inference failed"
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
                                            let prev_height_supported = self.height.supported;
                                            let prev_h = self.height.current_m;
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
                                                    let anchor = if prev_height_supported {
                                                        prev_h.clamp(
                                                            self.height.min_m,
                                                            self.height.max_m,
                                                        )
                                                    } else {
                                                        self.height.max_m
                                                    };
                                                    self.height.anchor_height(anchor);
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
                                } else if self.policies.active().is_some()
                                    && *infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT
                                {
                                    let hold_pose = self.last_commanded_pose.discard_wheels();
                                    let hold_cmd = MitCmd16::from_action_and_gains(
                                        &hold_pose, &infer_kp, &infer_kd,
                                    );
                                    if self
                                        .dispatch_mit_checked(&proprio, now_us, None, &hold_cmd)
                                        .is_ok()
                                    {
                                        self.transition_task = Some(task);
                                    }
                                    self.record_history(
                                        now_us,
                                        &proprio,
                                        prev_action,
                                        hold_pose,
                                        infer_kp,
                                        infer_kd,
                                        Vec::new(),
                                    );
                                } else {
                                    self.analytic_smooth_sit_and_disable(
                                        &proprio,
                                        now_us,
                                        "profile_switch_inference_error",
                                    );
                                    self.record_history(
                                        now_us,
                                        &proprio,
                                        prev_action,
                                        self.last_commanded_pose,
                                        self.last_commanded_kp,
                                        self.last_commanded_kd,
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
                                        self.walk_vx_zero_pause_ticks = 0;
                                        self.walk_vx_entered_high_reversal = false;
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
                            infer_err_streak,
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
                                    Ok(out) => {
                                        *infer_err_streak = 0;
                                        step_out = Some((out.target_action, bounds));
                                    }
                                    Err(err) => {
                                        *infer_err_streak = infer_err_streak.saturating_add(1);
                                        tracing::error!(
                                            profile = pkg.graph.manifest().name.as_str(),
                                            error = %err,
                                            streak = *infer_err_streak,
                                            limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                            "HeightRiseThenSit policy inference failed"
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
                                            let start = Self::sanitize_joint_vec16(
                                                proprio.positions(),
                                                pose,
                                            )
                                            .discard_wheels();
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
                            } else if self.policies.active().is_some()
                                && *infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT
                            {
                                let hold_pose = self.last_commanded_pose.discard_wheels();
                                let hold_cmd = MitCmd16::from_action_and_gains(
                                    &hold_pose, &infer_kp, &infer_kd,
                                );
                                if self
                                    .dispatch_mit_checked(&proprio, now_us, None, &hold_cmd)
                                    .is_ok()
                                {
                                    self.transition_task = Some(task);
                                }
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    hold_pose,
                                    infer_kp,
                                    infer_kd,
                                    Vec::new(),
                                );
                            } else {
                                self.analytic_smooth_sit_and_disable(
                                    &proprio,
                                    now_us,
                                    "height_rise_sit_inference_error",
                                );
                                self.record_history(
                                    now_us,
                                    &proprio,
                                    prev_action,
                                    self.last_commanded_pose,
                                    self.last_commanded_kp,
                                    self.last_commanded_kd,
                                    Vec::new(),
                                );
                            }
                        }
                        TransitionTask::MotionJump {
                            policy_name,
                            step,
                            total_policy_steps,
                            in_blend,
                            blend_hold_entry_pose,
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
                            landing_grace_ticks,
                            infer_err_streak,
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
                                .with_motion_frame(
                                    (*step).min(total_policy_steps.saturating_sub(1)) as u64,
                                );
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
                                        *infer_err_streak = 0;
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
                                            Ok(_) => {
                                                self.maybe_log_trace10(
                                                    &proprio, &pose_vec, &kp_vec, &kd_vec,
                                                );
                                                *step = (*step + 1).min(*total_policy_steps);
                                                if *step >= *total_policy_steps {
                                                    let upright_cos =
                                                        -proprio.imu.projected_gravity[2];
                                                    if upright_cos.is_finite()
                                                        && upright_cos >= *landing_min_upright_cos
                                                    {
                                                        *in_blend = true;
                                                        *blend_hold_entry_pose = false;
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
                                                    } else if *landing_grace_ticks
                                                        < MOTION_JUMP_LANDING_GRACE_TICKS
                                                    {
                                                        *landing_grace_ticks += 1;
                                                        tracing::info!(
                                                            policy = %policy_name,
                                                            upright_cos = format_args!("{upright_cos:.3}"),
                                                            grace_tick = *landing_grace_ticks,
                                                            max_grace = MOTION_JUMP_LANDING_GRACE_TICKS,
                                                            "MotionJump landing tilted; holding final landing frame during recovery grace window"
                                                        );
                                                        self.transition_task = Some(task);
                                                    } else if upright_cos.is_finite()
                                                        && upright_cos
                                                            >= MOTION_JUMP_WALK_RECOVERY_MIN_COS
                                                        && self.policies.active().is_some()
                                                    {
                                                        self.set_last_jump_summary(
                                                            now_us,
                                                            metrics,
                                                            &format!(
                                                                "landed_tilted_walk_recover:cos={upright_cos:.2}"
                                                            ),
                                                        );
                                                        tracing::warn!(
                                                            policy = %policy_name,
                                                            upright_cos = format_args!("{upright_cos:.3}"),
                                                            min_cos = *landing_min_upright_cos,
                                                            "MotionJump grace expired while tilted; handing over to active Walking balance recovery"
                                                        );
                                                        self.handover_motion_jump_to_walking(
                                                            pose_vec.discard_wheels(),
                                                            kp_vec.discard_wheels(),
                                                            kd_vec,
                                                        );
                                                    } else {
                                                        self.set_last_jump_summary(
                                                            now_us,
                                                            metrics,
                                                            &format!(
                                                                "landed_inverted_hold:cos={upright_cos:.2}"
                                                            ),
                                                        );
                                                        *in_blend = true;
                                                        *blend_hold_entry_pose = true;
                                                        *blend_step = 0;
                                                        *blend_entry_pose =
                                                            pose_vec.discard_wheels();
                                                        *blend_entry_kp = kp_vec.discard_wheels();
                                                        *blend_entry_kd = kd_vec;
                                                        tracing::warn!(
                                                            policy = %policy_name,
                                                            upright_cos = format_args!("{upright_cos:.3}"),
                                                            min_cos = *landing_min_upright_cos,
                                                            "MotionJump grace expired while inverted; holding stiff Standing blend instead of dropping stiffness"
                                                        );
                                                        self.transition_task = Some(task);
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
                                        *infer_err_streak = infer_err_streak.saturating_add(1);
                                        if *infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT {
                                            tracing::warn!(
                                                error = %err,
                                                streak = *infer_err_streak,
                                                limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                                "Transient MotionJump inference failed; holding last pose"
                                            );
                                            let hold_pose =
                                                self.last_commanded_pose.discard_wheels();
                                            let hold_cmd = MitCmd16::from_action_and_gains(
                                                &hold_pose, &infer_kp, &infer_kd,
                                            );
                                            match self.dispatch_mit_checked(
                                                &proprio, now_us, None, &hold_cmd,
                                            ) {
                                                Ok(_) => {
                                                    self.transition_task = Some(task);
                                                }
                                                Err(reason) => {
                                                    self.set_last_jump_summary(
                                                        now_us,
                                                        metrics,
                                                        &format!("hold_safety_trip:{reason:?}"),
                                                    );
                                                }
                                            }
                                            self.record_history(
                                                now_us,
                                                &proprio,
                                                prev_action,
                                                hold_pose,
                                                infer_kp,
                                                infer_kd,
                                                Vec::new(),
                                            );
                                        } else {
                                            self.set_last_jump_summary(
                                                now_us,
                                                metrics,
                                                &format!("inference_error:{err}"),
                                            );
                                            let upright_cos = -proprio.imu.projected_gravity[2];
                                            if self.policies.active().is_some()
                                                && upright_cos.is_finite()
                                                && upright_cos >= MOTION_JUMP_WALK_RECOVERY_MIN_COS
                                            {
                                                tracing::warn!(
                                                    error = %err,
                                                    upright_cos = format_args!("{upright_cos:.3}"),
                                                    "MotionJump sustained inference failure; handing over to active Walking balance recovery"
                                                );
                                                let entry_pose =
                                                    self.last_commanded_pose.discard_wheels();
                                                let entry_kp = if self.last_commanded_kp.0[0] > 0.0
                                                {
                                                    self.last_commanded_kp.discard_wheels()
                                                } else {
                                                    infer_kp
                                                };
                                                let entry_kd = if self.last_commanded_kd.0[0] > 0.0
                                                {
                                                    self.last_commanded_kd
                                                } else {
                                                    infer_kd
                                                };
                                                self.handover_motion_jump_to_walking(
                                                    entry_pose, entry_kp, entry_kd,
                                                );
                                            } else {
                                                tracing::warn!(
                                                    error = %err,
                                                    "MotionJump sustained inference failure; analytic smooth SitDown"
                                                );
                                                self.analytic_smooth_sit_and_disable(
                                                    &proprio,
                                                    now_us,
                                                    "motion_jump_inference_error",
                                                );
                                            }
                                            self.record_history(
                                                now_us,
                                                &proprio,
                                                prev_action,
                                                self.last_commanded_pose,
                                                self.last_commanded_kp,
                                                self.last_commanded_kd,
                                                Vec::new(),
                                            );
                                        }
                                    }
                                    None => {
                                        self.set_last_jump_summary(
                                            now_us,
                                            metrics,
                                            "jump_policy_missing",
                                        );
                                        tracing::warn!(
                                            policy = %policy_name,
                                            "MotionJump policy unavailable; analytic smooth SitDown"
                                        );
                                        self.analytic_smooth_sit_and_disable(
                                            &proprio,
                                            now_us,
                                            "motion_jump_policy_missing",
                                        );
                                        self.record_history(
                                            now_us,
                                            &proprio,
                                            prev_action,
                                            self.last_commanded_pose,
                                            self.last_commanded_kp,
                                            self.last_commanded_kd,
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
                                let pose = if *blend_hold_entry_pose {
                                    blend_entry_pose.discard_wheels()
                                } else {
                                    let target_stand_pose = self
                                        .policies
                                        .active()
                                        .map(|p| {
                                            JointVec16(p.graph.manifest().kinematics.standing_pose)
                                                .discard_wheels()
                                        })
                                        .unwrap_or(*blend_entry_pose);
                                    JointVec16::lerp(blend_entry_pose, &target_stand_pose, smooth)
                                        .discard_wheels()
                                };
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
                                    Ok(_) => {
                                        if *blend_step >= *blend_total {
                                            self.walk_cmd = WalkCommand::default();
                                            self.handstand_cmd = false;
                                            self.jump_stable_ticks = 0;
                                            if let Some(pkg) = self.policies.active_mut() {
                                                pkg.reset();
                                            }
                                            self.fsm = FsmState::Standing;
                                            if !*blend_hold_entry_pose && self.height.supported {
                                                self.height.anchor_height(self.height.max_m);
                                                self.height
                                                    .start_handover(pose, stand_kp, stand_kd);
                                            }
                                            if !*blend_hold_entry_pose {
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
                                                tracing::warn!(
                                                    policy = %policy_name,
                                                    outcome = %self.last_jump_outcome,
                                                    "MotionJump inverted hold blend completed; holding Standing stiff without Damping drop"
                                                );
                                            }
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
                    self.in_motion_jump_tick = false;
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
                // Keep policy history warm while holding standing pose (or running height policy if active and upright!)
                let upright_for_height = !self.has_proprio
                    || (proprio.imu.online
                        && proprio.imu.projected_gravity[2].is_finite()
                        && (-proprio.imu.projected_gravity[2]) >= 0.50);
                if self.height.supported && upright_for_height {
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
                            Ok(out) => {
                                self.standing_height_infer_err_streak = 0;
                                height_step = Some((out.target_action, bounds));
                            }
                            Err(err) => {
                                self.standing_height_infer_err_streak =
                                    self.standing_height_infer_err_streak.saturating_add(1);
                                tracing::error!(
                                    profile = pkg.graph.manifest().name.as_str(),
                                    error = %err,
                                    streak = self.standing_height_infer_err_streak,
                                    limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                    "Body-height policy inference failed in Standing"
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
                    if self.standing_height_infer_err_streak >= WALKING_INFER_ERR_STREAK_LIMIT {
                        self.standing_height_infer_err_streak = 0;
                        self.analytic_smooth_sit_and_disable(
                            &proprio,
                            now_us,
                            "standing_height_inference_error",
                        );
                        self.record_history(
                            now_us,
                            &proprio,
                            prev_action,
                            self.last_commanded_pose,
                            self.last_commanded_kp,
                            self.last_commanded_kd,
                            Vec::new(),
                        );
                        return;
                    }
                    let hold_pose = self.last_commanded_pose.discard_wheels();
                    let hold_kp = if self.last_commanded_kp.0[0] > 0.0 {
                        self.last_commanded_kp.discard_wheels()
                    } else {
                        infer_kp
                    };
                    let hold_kd = if self.last_commanded_kd.0[0] > 0.0 {
                        self.last_commanded_kd
                    } else {
                        infer_kd
                    };
                    let hold_cmd = MitCmd16::from_action_and_gains(&hold_pose, &hold_kp, &hold_kd);
                    let _ = self.dispatch_mit_checked(&proprio, now_us, None, &hold_cmd);
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        hold_pose,
                        hold_kp,
                        hold_kd,
                        Vec::new(),
                    );
                    return;
                }
                let pose = self.last_commanded_pose.discard_wheels();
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
                    if hs.yaw_ramp_s > 0.0
                        && (walk_cmd.yaw - self.handstand_ramped_yaw).abs() > 1e-9
                    {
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
                self.ramped_walk_cmd = if self.force_wheel_stop {
                    self.walk_vx_zero_pause_ticks = 0;
                    self.walk_vx_entered_high_reversal = false;
                    WalkCommand::default()
                } else {
                    let mut next = self.advance_ramped_walk_cmd(walk_cmd, step_dt);
                    if hs_spec.is_some() {
                        next.yaw = walk_cmd.yaw;
                        self.ramped_walk_cmd.yaw = walk_cmd.yaw;
                    }
                    next
                };
                let policy_walk_cmd = self.ramped_walk_cmd;
                let handstand_val = if self.handstand_cmd { 1.0 } else { 0.0 };
                let bj_cmd_vec = self.peek_broadjump_cmd();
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
                                if self.broadjump.active_step.is_some() || self.handstand_cmd {
                                    out.target_action
                                } else {
                                    blend_walk_entry(
                                        &entry_pose,
                                        &out.target_action,
                                        entry_frame,
                                        WALK_ENTRY_BLEND_FRAMES,
                                    )
                                };
                            for i in 0..NUM_JOINTS {
                                blended.0[i] = blended.0[i].clamp(lower[i], upper[i]);
                            }
                            if force_wheel_stop {
                                blended = blended.discard_wheels();
                            }
                            target_opt = Some(blended);
                            self.walking_infer_err_streak = 0;
                            self.walk_entry_frame = self.walk_entry_frame.saturating_add(1);
                        }
                        Err(err) => {
                            self.walking_infer_err_streak =
                                self.walking_infer_err_streak.saturating_add(1);
                            tracing::error!(
                                profile = pkg.graph.manifest().name.as_str(),
                                error = %err,
                                streak = self.walking_infer_err_streak,
                                limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                "Walking policy inference failed"
                            );
                        }
                    }
                }

                if let Some(blended) = target_opt {
                    let (mut pose, kp, kd) = if self.height.supported {
                        self.height.apply_handover(blended, infer_kp, infer_kd)
                    } else {
                        (blended, infer_kp, infer_kd)
                    };
                    if let Some(ref b) = bounds_opt {
                        Self::clamp_pose_to_bounds(&mut pose, b);
                    }
                    if force_wheel_stop {
                        pose = pose.discard_wheels();
                    }
                    self.last_commanded_pose = pose;
                    let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                    let b_ref = bounds_opt.as_ref().map(|(l, u)| (l, u));
                    match self.dispatch_mit_checked(&proprio, now_us, b_ref, &cmd) {
                        Ok(dispatched) => {
                            self.commit_broadjump_tick(now_us);
                            let (hist_pose, hist_kp, hist_kd) =
                                Self::extract_cmd_vectors(&dispatched);
                            self.maybe_log_trace10(&proprio, &hist_pose, &hist_kp, &hist_kd);
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                hist_pose,
                                hist_kp,
                                hist_kd,
                                obs_vec,
                            );
                        }
                        Err(_) => {
                            self.record_history(
                                now_us,
                                &proprio,
                                prev_action,
                                pose,
                                kp,
                                kd,
                                obs_vec,
                            );
                        }
                    }
                } else if self.policies.active().is_some()
                    && self.walking_infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT
                {
                    let hold_pose = self.last_commanded_pose.discard_wheels();
                    let hold_cmd =
                        MitCmd16::from_action_and_gains(&hold_pose, &infer_kp, &infer_kd);
                    let _ = self.dispatch_mit_checked(&proprio, now_us, None, &hold_cmd);
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        hold_pose,
                        infer_kp,
                        infer_kd,
                        Vec::new(),
                    );
                } else {
                    self.walking_infer_err_streak = 0;
                    self.analytic_smooth_sit_and_disable(
                        &proprio,
                        now_us,
                        "walking_inference_error",
                    );
                    self.record_history(
                        now_us,
                        &proprio,
                        prev_action,
                        self.last_commanded_pose,
                        self.last_commanded_kp,
                        self.last_commanded_kd,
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

    fn apply_broadjump_hw_guard(
        cmd: &MitCmd16,
        _proprio: &ProprioFrame,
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
        for i in 0..WHEEL_START_INDEX {
            if out.0[i].q.is_finite() {
                if let Some((low, high)) = leg_bounds {
                    if low[i].is_finite() && high[i].is_finite() && low[i] <= high[i] {
                        out.0[i].q = out.0[i].q.clamp(low[i], high[i]);
                    }
                } else {
                    out.0[i].q = out.0[i].q.clamp(-12.57, 12.57);
                }
            }
        }
        for i in WHEEL_START_INDEX..NUM_JOINTS {
            if out.0[i].dq.is_finite() {
                let (dq_lo, dq_hi) = leg_bounds
                    .map(|(low, high)| (low[i].max(-44.0), high[i].min(44.0)))
                    .unwrap_or((-44.0, 44.0));
                if dq_lo <= dq_hi {
                    out.0[i].dq = out.0[i].dq.clamp(dq_lo, dq_hi);
                } else {
                    out.0[i].dq = out.0[i].dq.clamp(-44.0, 44.0);
                }
            }
        }
        out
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
            enqueue_jump_trace_csv(samples);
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

    fn cancel_pending_broadjump(&mut self, reason: &str) {
        if self.broadjump.active_step.is_none() && self.broadjump.pending_delay_ticks > 0 {
            self.cancel_broadjump(reason);
        }
    }

    fn clamp_broadjump_xy(spec: JoystickJumpSpec, dx: f64, dy: f64) -> (f64, f64) {
        let mut x = if dx.is_finite() { dx } else { 0.0 };
        let mut y = if dy.is_finite() { dy } else { 0.0 };
        let mx = spec.max_dx_m.max(0.0);
        let my = spec.max_dy_m.max(0.0);
        // Rolling-cruise mid-run leap policies (`runjump`):
        // x is forward cruise speed [0, mx] (no reverse leap), y is lateral shift [-my, +my].
        if spec.is_rolling_cruise() {
            return (x.clamp(0.0, mx), y.clamp(-my, my));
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

    fn evaluate_broadjump_preconditions(&self, _now_us: u64) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.shutting_down {
            reasons.push("shutting_down".to_string());
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            reasons.push("sit_down_to_disable_active".to_string());
        }
        if self.active_joystick_jump_spec().is_none() {
            reasons.push("profile_has_no_joystick_jump".to_string());
            return reasons;
        }
        if !self.safety.motor_output_enabled() {
            reasons.push("motors_disabled".to_string());
        }
        if self.safety.latched_fault().is_some() {
            reasons.push("latched_safety_fault".to_string());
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
        reasons
    }

    pub fn broadjump_status(&self, now_us: u64) -> BroadjumpStatusSnapshot {
        let spec_opt = self.active_joystick_jump_spec();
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
            cooldown_remaining_ms: 0,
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
        let cruise_vx = if self.fsm == FsmState::Walking {
            self.ramped_walk_cmd.vx
        } else {
            self.walk_cmd.vx
        };
        let effective_dx =
            if spec.is_rolling_cruise() && dx.is_finite() && dx.abs() <= 1e-6 && cruise_vx > 0.0 {
                cruise_vx
            } else {
                dx
            };
        let (clamped_dx, clamped_dy) = Self::clamp_broadjump_xy(spec, effective_dx, dy);

        let delay_ticks = if self.fsm == FsmState::Standing {
            let entry_pose = self.last_commanded_pose.discard_wheels();
            if let Some(pkg) = self.policies.active_mut() {
                pkg.reset();
                pkg.seed_previous_target(entry_pose);
            }
            self.walk_entry_pose = entry_pose;
            self.walk_entry_frame = 0;
            if !spec.is_rolling_cruise() {
                self.walk_cmd = WalkCommand::default();
            }
            self.ramped_walk_cmd = WalkCommand::default();
            self.walk_vx_zero_pause_ticks = 0;
            self.walk_vx_entered_high_reversal = false;
            self.force_wheel_stop = false;
            self.fsm = FsmState::Walking;
            spec.entry_settle_ticks.max(WALK_ENTRY_BLEND_FRAMES)
        } else {
            spec.entry_settle_ticks
                .saturating_sub(self.walk_entry_frame)
        };

        self.jump_trace.clear();
        self.jump_trace_start_us = now_us;
        self.hal.set_vbus_high_rate(true);
        self.jump_armed_until_us = 0;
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

    fn peek_broadjump_cmd(&self) -> [f64; 5] {
        let Some(spec) = self.active_joystick_jump_spec() else {
            return [0.0; 5];
        };
        let idle_cmd = if spec.is_rolling_cruise() {
            let cruise_vx = if self.force_wheel_stop {
                0.0
            } else {
                self.ramped_walk_cmd.vx.clamp(0.0, spec.max_dx_m)
            };
            [cruise_vx, 0.0, 0.0, 0.0, 0.0]
        } else {
            [0.0; 5]
        };
        if self.broadjump.pending_delay_ticks > 0 {
            return idle_cmd;
        }
        let Some(step) = self.broadjump.active_step else {
            return idle_cmd;
        };
        let total = self.broadjump.total_steps.max(1);
        if step >= total {
            return idle_cmd;
        }
        let phase = (step as f64 / total as f64).clamp(0.0, 1.0);
        [
            self.broadjump.cmd_dx,
            self.broadjump.cmd_dy,
            1.0,
            phase,
            (std::f64::consts::PI * phase).sin(),
        ]
    }

    fn commit_broadjump_tick(&mut self, now_us: u64) {
        if self.active_joystick_jump_spec().is_none() {
            return;
        }
        if self.broadjump.pending_delay_ticks > 0 {
            self.broadjump.pending_delay_ticks -= 1;
            if self.broadjump.pending_delay_ticks == 0 {
                self.broadjump.active_step = Some(0);
                self.broadjump.last_outcome = "running".to_string();
            }
            return;
        }
        let Some(step) = self.broadjump.active_step else {
            return;
        };
        let total = self.broadjump.total_steps.max(1);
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
    }

    pub fn handstand_enabled(&self) -> bool {
        self.handstand_cmd
    }

    pub fn set_handstand_cmd(&mut self, enabled: bool) -> Result<()> {
        if enabled && self.shutting_down {
            bail!("Handstand command refused during shutdown");
        }
        if enabled && (self.pending_disable_after_sit || self.controlled_fault_sit) {
            bail!("Handstand command refused while smooth SitDown-to-disable is in progress");
        }
        if self.is_jump_active() {
            bail!("Handstand command refused while MotionJump is active");
        }
        if enabled && self.active_handstand_spec().is_none() {
            bail!("Active profile does not support handstand capability");
        }
        if enabled {
            if let Some(reason) = self.safety.latched_fault() {
                bail!("Handstand refused: latched safety fault {reason:?}");
            }
            self.jump_armed_until_us = 0;
            if !self.safety.motor_output_enabled() {
                bail!("Handstand requires motors to be enabled");
            }
            if self.fsm == FsmState::Standing {
                let entry_pose = self.last_commanded_pose.discard_wheels();
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                    pkg.seed_previous_target(entry_pose);
                }
                self.walk_entry_pose = entry_pose;
                self.walk_entry_frame = 0;
                self.walk_cmd = WalkCommand::default();
                self.ramped_walk_cmd = WalkCommand::default();
                self.walk_vx_zero_pause_ticks = 0;
                self.walk_vx_entered_high_reversal = false;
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
        self.in_motion_jump_tick
            || matches!(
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
            enqueue_jump_trace_csv(samples);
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
        let min_vbus = Self::pack_vbus_v(proprio);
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

    fn evaluate_jump_preconditions(&self, _now_us: u64) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.shutting_down {
            reasons.push("shutting_down".to_string());
        }
        if self.pending_disable_after_sit || self.controlled_fault_sit {
            reasons.push("sit_down_to_disable_active".to_string());
        }
        let jump_entry = self.jump_policy_entry();
        if jump_entry.is_none() {
            reasons.push("no_jump_policy".to_string());
        }
        if !self.safety.motor_output_enabled() {
            reasons.push("motors_disabled".to_string());
        }
        if self.safety.latched_fault().is_some() {
            reasons.push("latched_safety_fault".to_string());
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
        if self.height.supported
            && (self.height.current_m < self.height.max_m - 0.05
                || self.height.is_handover_active())
        {
            reasons.push("height_not_at_standing_max".to_string());
        }
        let cur_q = self.latest_proprio.positions();
        if is_asymmetric_rear_knee_branch(&cur_q.0) {
            reasons.push("asymmetric_rear_knee_branch".to_string());
        } else if let Some((_, _, jump_stand)) = jump_entry {
            if self.has_proprio && crosses_rear_knee_branch(&cur_q.0, &jump_stand) {
                reasons.push("rear_knee_branch_mismatch".to_string());
            }
        }
        if self.has_proprio {
            if !self.latest_proprio.imu.online {
                reasons.push("imu_offline".to_string());
            } else {
                let uc = -self.latest_proprio.imu.projected_gravity[2];
                if !uc.is_finite() || uc < 0.70 {
                    reasons.push("robot_not_upright".to_string());
                }
            }
            if self.latest_proprio.online_mask() != 0xFFFF {
                reasons.push("motors_offline".to_string());
            }
            if !self.ramped_walk_cmd.is_zero()
                || self.is_walking_high_speed_for_openloop(&self.latest_proprio)
            {
                reasons.push("wheels_moving_too_fast".to_string());
            }
        }
        reasons
    }

    fn update_jump_stable_ticks(&mut self, _proprio: &ProprioFrame) {
        let can_be_ready = self.is_jump_eligible_fsm()
            && self.safety.motor_output_enabled()
            && self.safety.latched_fault().is_none()
            && !self.handstand_cmd;
        if can_be_ready {
            self.jump_stable_ticks = (self.jump_stable_ticks + 1).min(JUMP_REQUIRED_STABLE_TICKS);
        } else {
            self.jump_stable_ticks = 0;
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

    pub fn trigger_jump(&mut self, now_us: u64, _require_armed: bool) -> Result<String> {
        self.jump_armed_until_us = 0;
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
            blend_hold_entry_pose: false,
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
            landing_grace_ticks: 0,
            infer_err_streak: 0,
            last_tick_us: now_us,
            last_imu_ts_us: self.latest_proprio.imu.timestamp_us,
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

    fn effective_walk_limits(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
        handstand_active: bool,
    ) -> (f64, f64, f64) {
        let (vx_max, vy_max, _) = lim.effective_limits(mode == SpeedMode::High);
        let yaw_max = self.effective_yaw_limit(lim, mode, handstand_active);
        (vx_max, vy_max, yaw_max)
    }

    fn effective_yaw_limit(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
        handstand_active: bool,
    ) -> f64 {
        let (_, _, base) = lim.effective_limits(mode == SpeedMode::High);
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
            (lim.yaw_max * hs.right_stick_yaw_gain).min(12.5)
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
        let (vx_lim, vy_lim, yaw_lim) = self.effective_walk_limits(lim, mode, self.handstand_cmd);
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

    fn build_damp_kd(reference_kd: &JointVec16, leg_kd: f64, wheel_kd: f64) -> JointVec16 {
        JointVec16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                let v = reference_kd.0[i];
                if !v.is_finite() || v < leg_kd {
                    leg_kd
                } else {
                    v
                }
            } else {
                wheel_kd
            }
        }))
    }

    fn sanitize_joint_vec16(v: JointVec16, fallback: JointVec16) -> JointVec16 {
        JointVec16(std::array::from_fn(|i| {
            let val = v.0[i];
            let fb = if fallback.0[i].is_finite() {
                fallback.0[i]
            } else {
                0.0
            };
            if !val.is_finite() {
                fb
            } else if i < WHEEL_START_INDEX {
                val.clamp(-12.57, 12.57)
            } else {
                val.clamp(-44.0, 44.0)
            }
        }))
    }

    pub fn sync_height_spec(&mut self) {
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
fn jump_trace_worker_sender() -> &'static std::sync::mpsc::SyncSender<Vec<JumpTraceSample>> {
    use std::sync::{mpsc, OnceLock};
    static SENDER: OnceLock<mpsc::SyncSender<Vec<JumpTraceSample>>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Vec<JumpTraceSample>>(8);
        let _ = std::thread::Builder::new()
            .name("doso-jump-csv".to_string())
            .spawn(move || {
                while let Ok(samples) = rx.recv() {
                    write_jump_trace_csv(samples);
                }
            });
        tx
    })
}

#[cfg(not(test))]
fn init_jump_trace_worker() {
    let _ = jump_trace_worker_sender();
}

#[cfg(not(test))]
fn enqueue_jump_trace_csv(samples: Vec<JumpTraceSample>) {
    if let Err(err) = jump_trace_worker_sender().try_send(samples) {
        tracing::warn!("MotionJump CSV worker queue full/closed; dropping trace dump: {err}");
    }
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
            let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine
            .safety
            .disable_motors(engine.hal.as_mut(), false)
            .unwrap();
        let err = engine.play_gesture("play_bow").unwrap_err();
        assert!(err.to_string().contains("motors are disabled"));

        // 2. Yunzhuo remote ownership blocks gRPC gesture trigger.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_height_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
                j.vbus_updated_us = now_us;
                j.status_code = 2;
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
                j.vbus_updated_us = now_us;
                j.status_code = 2;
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

        // 2) Tier 2 critical (< 43.0V): sets Critical telemetry alert WITHOUT SitDown, disable, or lockout.
        for _ in 0..3 {
            now_us += 20_000;
            let p = make_frame(42.8, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Critical);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());

        // Recovery into [44.2, 44.5)V steps Critical down to Low cleanly after clear_debounce_ticks.
        for _ in 0..3 {
            now_us += 20_000;
            let p = make_frame(44.3, now_us);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.battery_alert(), BatteryAlertLevel::Low);
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.fsm, FsmState::Standing);

        // Charging back above 45.2V restores Normal alert.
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
            j.vbus_updated_us = now_us;
            j.status_code = 2;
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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let active_before = engine.policies.active_name().to_string();
        register_mock_jump(&mut engine);
        assert_eq!(
            engine.jump_policy_name().as_deref(),
            Some("motion_jump_mock_v2")
        );
        // Registering `kind: custom` jump policy must NOT change active locomotion profile!
        assert_eq!(engine.policies.active_name(), active_before);

        // 1. Even before 25 settled ticks, jump is ready immediately and arm works if called.
        let mut now_us = 100_000;
        let st_early = engine.jump_status(now_us);
        assert!(
            st_early.ready_for_jump,
            "jump should be ready without 0.5s settle wait: {:?}",
            st_early.block_reasons
        );
        engine.set_jump_armed(true, now_us).unwrap();
        assert!(engine.jump_status(now_us).armed);

        // 2. Arm TTL (> 15s) expires armed indicator, yet unarmed HTTP trigger still succeeds directly.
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

        // 3. Low battery (< 46.5V), overtemp (72C), tilted, moving wheels, and crouched pose do NOT block!
        let mut low_bat = standing_proprio(now_us + 20_000, 45.0, 30.0);
        low_bat.monotonic_us = now_us + 20_000;
        engine.record_proprio(low_bat);
        assert!(engine.jump_status(now_us + 20_000).ready_for_jump);

        let mut hot = standing_proprio(now_us + 40_000, 50.4, 72.0);
        hot.monotonic_us = now_us + 40_000;
        engine.record_proprio(hot);
        assert!(engine.jump_status(now_us + 40_000).ready_for_jump);

        let mut moving_wheel = standing_proprio(now_us + 60_000, 50.4, 30.0);
        moving_wheel.joints[12].dq = 0.6;
        engine.record_proprio(moving_wheel);
        assert!(engine.jump_status(now_us + 60_000).ready_for_jump);

        let mut crouched = standing_proprio(now_us + 80_000, 50.4, 30.0);
        crouched.joints[1].q -= 0.45;
        engine.record_proprio(crouched);
        assert!(engine.jump_status(now_us + 80_000).ready_for_jump);

        let mut tilted = standing_proprio(now_us + 100_000, 50.4, 30.0);
        tilted.imu.projected_gravity = [0.40, 0.0, -0.91];
        engine.record_proprio(tilted);
        assert!(engine.jump_status(now_us + 100_000).ready_for_jump);

        // 4. Real structural blockers (motors_disabled / fsm_not_standing) still refuse jump,
        //    and re-enabled Standing allows immediate unarmed trigger_jump(t, true).
        engine.disable_motors(false).unwrap();
        let dis_reasons = engine.jump_status(now_us + 120_000).block_reasons;
        assert!(dis_reasons.contains(&"motors_disabled".to_string()));
        assert!(dis_reasons.contains(&"fsm_not_standing".to_string()));
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let t_up = drive_to_completion(&mut engine, now_us + 140_000, 200);
        assert!(engine.trigger_jump(t_up, true).is_ok());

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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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

        // Zero cooldown: immediately ready for single-button YunZhuo R1 re-jump without waiting!
        let mut t_r1 = settle_standing_with_jump(&mut engine, now_us + 20_000);
        assert!(engine.jump_status(t_r1).ready_for_jump);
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
    fn motion_jump_landing_grace_and_non_collapsing_recovery() {
        // 1. Mid-flip lateral roll does NOT trip SafetyGate (keeps Transitioning until post-landing check)
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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

        // 2. Momentary deep tilt (cos=0.20 < 0.35) gets full 1.0s grace window instead of instant drop,
        //    and blends cleanly to Standing once upright recovers.
        let mut engine2 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine2);
        let mut t2 = settle_standing_with_jump(&mut engine2, 100_000);
        engine2.set_jump_armed(true, t2).unwrap();
        engine2.trigger_jump(t2, true).unwrap();
        for step in 0..4 {
            t2 += 20_000;
            let mut p = standing_proprio(t2, 50.4, 30.0);
            if step == 3 {
                p.imu.projected_gravity = [0.98, 0.0, -0.20]; // deep transient tilt cos=0.20
            }
            engine2.step_with_inputs(p, doso_core::RemotePadState::default(), t2, true);
        }
        assert_eq!(engine2.fsm, FsmState::Transitioning);
        assert!(engine2.jump_status(t2).active);
        assert!(!engine2.jump_status(t2).in_blend);
        t2 += 20_000;
        engine2.step_with_inputs(
            standing_proprio(t2, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            t2,
            true,
        );
        assert_eq!(engine2.fsm, FsmState::Transitioning);
        assert!(engine2.jump_status(t2).in_blend);

        // 3. Sustained tilt (cos=0.52) past 1.0s grace window hands over to active Walking balance recovery (never Damping).
        let mut engine3 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine3);
        let mut t3 = settle_standing_with_jump(&mut engine3, 100_000);
        engine3.set_jump_armed(true, t3).unwrap();
        engine3.trigger_jump(t3, true).unwrap();
        for step in 0..(4 + super::MOTION_JUMP_LANDING_GRACE_TICKS) {
            t3 += 20_000;
            let mut p = standing_proprio(t3, 50.4, 30.0);
            if step >= 3 {
                p.imu.projected_gravity = [0.85, 0.0, -0.52];
            }
            engine3.step_with_inputs(p, doso_core::RemotePadState::default(), t3, true);
            assert_ne!(engine3.fsm, FsmState::Damping);
        }
        assert_eq!(engine3.fsm, FsmState::Walking);
        assert!(engine3.safety.motor_output_enabled());
        assert_eq!(engine3.walk_command(), doso_core::WalkCommand::default());
        assert!(engine3
            .jump_status(t3)
            .last_outcome
            .starts_with("landed_tilted_walk_recover"));

        // 4. Sustained inverted landing (cos=-0.80) past grace blends into stiff Standing hold (never Damping).
        let mut engine4 = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut engine4);
        let mut t4 = settle_standing_with_jump(&mut engine4, 100_000);
        engine4.set_jump_armed(true, t4).unwrap();
        engine4.trigger_jump(t4, true).unwrap();
        for step in 0..(4 + super::MOTION_JUMP_LANDING_GRACE_TICKS) {
            t4 += 20_000;
            let mut p = standing_proprio(t4, 50.4, 30.0);
            if step >= 3 {
                p.imu.projected_gravity = [0.60, 0.0, 0.80]; // upside-down cos = -0.80
            }
            engine4.step_with_inputs(p, doso_core::RemotePadState::default(), t4, true);
            assert_ne!(engine4.fsm, FsmState::Damping);
        }
        assert_eq!(engine4.fsm, FsmState::Transitioning);
        assert!(engine4.jump_status(t4).in_blend);
        assert!(engine4
            .jump_status(t4)
            .last_outcome
            .starts_with("landed_inverted_hold"));
        for _ in 0..4 {
            t4 += 20_000;
            let mut p = standing_proprio(t4, 50.4, 30.0);
            p.imu.projected_gravity = [0.60, 0.0, 0.80];
            engine4.step_with_inputs(p, doso_core::RemotePadState::default(), t4, true);
            assert_ne!(engine4.fsm, FsmState::Damping);
        }
        assert_eq!(engine4.fsm, FsmState::Standing);
        assert!(engine4.safety.motor_output_enabled());
        assert!(engine4.last_commanded_kp.0[0] > 150.0);
        assert!(engine4
            .jump_status(t4)
            .last_outcome
            .starts_with("landed_inverted_hold"));
    }

    #[test]
    fn motion_jump_records_blackbox_trace_across_200hz_and_blend() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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

        let t_next = settle_standing_with_jump(&mut engine, now_us + 20_000);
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
        // Completed -> back to idle and immediately ready for re-trigger with 0 settle delay in Walking!
        assert!(!engine.is_broadjump_active());
        let st2 = engine.trigger_broadjump(0.0, 0.0, now_us + 20_000).unwrap();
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
        // 1. Standing switch on +5 deg slope succeeds without overly defensive slope refusal,
        //    switching cleanly to mock_elbow on E_POSE, then back to mock_x.
        let mut tilted = pose_proprio(now_us, &X_POSE);
        tilted.imu.projected_gravity = [-0.09, 0.0, -0.996];
        engine.step_with_inputs(tilted, doso_core::RemotePadState::default(), now_us, true);
        engine.enable_motors().unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = crate::stance_transition::leg12_to_joint16(&X_POSE);
        engine.switch_profile("elbow").unwrap();
        for _ in 0..1200 {
            now_us += 5_000;
            let q_track: [f64; 12] = std::array::from_fn(|k| engine.last_commanded_pose.0[k]);
            let is_50 = (now_us / 5_000).is_multiple_of(4);
            let mut p = pose_proprio(now_us, &q_track);
            p.imu.projected_gravity = [-0.09, 0.0, -0.996];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, is_50);
            if engine.fsm != FsmState::Transitioning {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.policies.active_name(), "mock_elbow");
        assert!(is_all_elbow_pose(&engine.last_commanded_pose.0));

        // Reset back onto X_POSE on mock_x for Walking X -> elbow verification.
        engine.disable_motors(false).unwrap();
        engine.switch_profile("stairs").unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            pose_proprio(now_us, &X_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.last_commanded_pose = crate::stance_transition::leg12_to_joint16(&X_POSE);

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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
        //     keeps dynamic landing Kp/Kd targets and leg_bounds clamp without torque/regen reduction!
        let safe_land =
            BrainEngine::apply_broadjump_hw_guard(&cmd, &p, spec, true, 0.48, Some((&low, &high)));
        assert!((safe_land.0[0].kp - 68.0).abs() < 1e-6);
        assert!((safe_land.0[1].kp - 44.0).abs() < 1e-6);
        assert!((safe_land.0[0].kd - 8.5).abs() < 1e-6);
        assert!((safe_land.0[1].kd - 9.8).abs() < 1e-6);
        for i in 0..WHEEL_START_INDEX {
            assert!(
                safe_land.0[i].q >= low[i] - 1e-9 && safe_land.0[i].q <= high[i] + 1e-9,
                "joint {i} q={} out of leg bounds [{}, {}]",
                safe_land.0[i].q,
                low[i],
                high[i]
            );
        }

        // 2. Motoring takeoff (phase = 0.20): full Kp=90, NO artificial axis torque/power caps!
        let mut p_takeoff = standing_proprio(1_000_000, 52.0, 35.0);
        for i in 0..WHEEL_START_INDEX {
            p_takeoff.joints[i].dq = 4.0;
        }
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
        assert!((safe_mot.0[1].kp - 90.0).abs() < 1e-6);
        let mut p_pos_after = 0.0;
        for i in 0..WHEEL_START_INDEX {
            let tau_i = safe_mot.0[i].kp * (safe_mot.0[i].q - p_takeoff.joints[i].q)
                - safe_mot.0[i].kd * p_takeoff.joints[i].dq;
            p_pos_after += (tau_i * p_takeoff.joints[i].dq).max(0.0);
        }
        assert!(
            p_pos_after > 1_400.5,
            "motoring takeoff must not be artificially capped: {p_pos_after}"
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
            Box::new(doso_hal::BenchNullHal::new(true)),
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

        // Push forward walk velocity -> enters Walking and ramps smoothly into obs[250]=1.60 while active=0
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 1.6,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        for _ in 0..20 {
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

        // P0-3: peek_broadjump_cmd tracks ramped_walk_cmd.vx (not raw target) and respects force_wheel_stop.
        engine.walk_cmd.vx = 0.0;
        assert!((engine.peek_broadjump_cmd()[0] - 1.6).abs() < 1e-9);
        engine.force_wheel_stop = true;
        assert_eq!(engine.peek_broadjump_cmd()[0], 0.0);
        engine.force_wheel_stop = false;
        engine.walk_cmd.vx = 1.6;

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
        let mut engine = standing_engine("thunder_flat_v1_0_0");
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
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_stairs_v0_0_10")).unwrap();
        let pkg_height =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_height_v1_0_0")).unwrap();
        let pkg_bj =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_broadjump_v0_0_19")).unwrap();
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

        // Enable global SpeedMode::High and verify stairs stays strictly within (3.8, 1.0, 1.7)
        engine.set_speed_mode(super::SpeedMode::High);
        assert_eq!(engine.speed_mode(), super::SpeedMode::High);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 4.5,
                vy: -2.5,
                yaw: 2.5,
            })
            .unwrap();
        assert!((engine.walk_command().vx - 3.8).abs() < 1e-6);
        assert!((engine.walk_command().vy + 1.0).abs() < 1e-6);
        assert!((engine.walk_command().yaw - 1.7).abs() < 1e-6);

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

        // Verify platform, elbow, handstand, and flat also stay strictly bound to policy.yaml under SpeedMode::High
        for (pkg_name, slot, exp_vx, exp_vy, exp_yaw) in [
            ("thunder_flat_v1_0_0", "flat", 2.5_f64, 1.0_f64, 1.0_f64),
            ("thunder_platform_v2_7_0", "platform", 2.5, 0.8, 1.2),
            ("thunder_elbow_v0_2_5", "elbow", 1.0, 0.8, 1.5),
            ("thunder_handstand_v3_0_0", "handstand", 1.2, 0.5, 9.5),
        ] {
            let pkg = LoadedPolicyPackage::load_from_dir(pkg_dir.join(pkg_name)).unwrap();
            engine.register_policy(pkg, Some(slot)).unwrap();
            engine.disable_motors(false).unwrap();
            engine.switch_profile(slot).unwrap();
            engine.enable_motors().unwrap();
            engine.fsm = FsmState::Standing;
            engine
                .set_walk_velocity(doso_core::WalkCommand {
                    vx: 5.0,
                    vy: -5.0,
                    yaw: 15.0,
                })
                .unwrap();
            assert!(
                (engine.walk_command().vx - exp_vx).abs() < 1e-6,
                "{slot} vx under High expected {exp_vx}, got {}",
                engine.walk_command().vx
            );
            assert!(
                (engine.walk_command().vy + exp_vy).abs() < 1e-6,
                "{slot} vy under High expected -{exp_vy}, got {}",
                engine.walk_command().vy
            );
            assert!(
                (engine.walk_command().yaw - exp_yaw).abs() < 1e-6,
                "{slot} yaw under High expected {exp_yaw}, got {}",
                engine.walk_command().yaw
            );
            engine
                .set_walk_velocity(doso_core::WalkCommand::default())
                .unwrap();
        }
    }

    #[test]
    fn recovery_v0_0_13_seeds_rate_limit_from_fallen_pose_and_enables_wheel_assist() {
        let pkg_dir = repo_root().join("models").join("packages");
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();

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

        // Tick 0 @ 50Hz: leg targets must slew from fallen_q (max delta <= 7.4 * 0.02 = 0.148 rad)
        // and wheel targets must enable L2R assist in +-8.0 rad/s (not forced to zero).
        now_us += 20_000;
        engine.step_with_inputs(
            make_fallen_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let cmd_pose = engine.last_commanded_pose;
        let max_leg_step = 7.4 * 0.02 + 1e-6;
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
            max_wheel > 1e-3 && max_wheel <= 8.0 + 1e-6,
            "expected non-zero L2R wheel assist within +-8.0 rad/s, got {:?}",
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
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Normal);
        assert_eq!(engine.fsm, FsmState::Standing);

        // True pack-wide drop below 43.0V sets Critical alert WITHOUT forced SitDown, disable, or lockout.
        for _ in 0..155 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 41.5, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(!engine.low_voltage_lockout());
        assert_eq!(engine.battery_alert, BatteryAlertLevel::Critical);
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());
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

        // Case B1: Standing upright single-joint StaleProprioception triggers Controlled Fault SitDown
        // (smoothly lowers robot onto floor instead of dropping kp=0) and disables motors upon Grounded.
        {
            let (mut engine, mut now_us) = make_standing();
            for _ in 0..5 {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[3].online = false;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                assert_eq!(engine.fsm, FsmState::Transitioning);
                assert!(engine.controlled_fault_sit());
                assert!(engine.pending_disable_after_sit());
                assert!(engine.safety.motor_output_enabled());
                assert_eq!(
                    engine.safety.latched_fault(),
                    Some(doso_safety::SafetyTripReason::StaleProprioception)
                );
            }
            for _ in 0..200 {
                now_us += 20_000;
                let mut p = standing_proprio(now_us, 50.4, 30.0);
                p.joints[3].online = false;
                engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
                if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                    break;
                }
            }
            assert_eq!(engine.fsm, FsmState::Grounded);
            assert!(!engine.safety.motor_output_enabled());
            assert_eq!(
                engine.safety.latched_fault(),
                Some(doso_safety::SafetyTripReason::StaleProprioception)
            );
        }

        // Case B2: Tilted (non-upright) single-joint StaleProprioception falls back to slow progressive Damping.
        {
            let (mut engine, mut now_us) = make_standing();
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 50.4, 30.0);
            p.imu.projected_gravity = [1.0, 0.0, 0.0];
            p.joints[3].online = false;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Damping);
            assert!(engine.safety.motor_output_enabled());
            for _ in 0..120 {
                now_us += 20_000;
                let mut p_settle = standing_proprio(now_us, 50.4, 30.0);
                p_settle.imu.projected_gravity = [1.0, 0.0, 0.0];
                p_settle.joints[3].online = false;
                engine.step_with_inputs(
                    p_settle,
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

        // At both 50.4V and 58.0V with wheels braking from 38 rad/s, walking dispatches un-derated cmd.
        let mut p_low = standing_proprio(20_000, 50.4, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_low.joints[w].dq = 38.0;
        }
        engine
            .dispatch_mit_checked(&p_low, 20_000, None, &raw_cmd)
            .unwrap();
        let sent_low = *captured.lock().unwrap();
        let (tot_low, _) = total_and_max_regen_w(&sent_low, &p_low);
        assert!(tot_low > 2_000.0, "walking must not regen-cap: {tot_low}");
        assert_eq!(engine.last_active_mit.unwrap().0, raw_cmd);

        let mut p_high = standing_proprio(25_000, 58.0, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_high.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_high, doso_core::RemotePadState::default(), 25_000, false);
        let sent_high = *captured.lock().unwrap();
        assert_eq!(sent_high, raw_cmd);
    }

    #[test]
    fn protective_damp_regen_guard_scales_kd_purely_at_high_wheel_speed() {
        use std::sync::{Arc, Mutex};

        // End-to-end ProtectiveDamp via CaptureHal after StaleProprioception soft-trip passes kd=3.0 un-derated.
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
        // Non-upright orientation exercises ProtectiveDamp fallback path directly.
        p_trip.imu.projected_gravity = [1.0, 0.0, 0.0];
        p_trip.joints[3].online = false;
        engine.step_with_inputs(p_trip, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.fsm, FsmState::Damping);

        // Advance through the 0.50s (25-tick) progressive damp ramp while wheels spin fast (38 rad/s).
        for _ in 0..super::DAMP_RAMP_COUNTS {
            now_us += 20_000;
            let mut p_spin = standing_proprio(now_us, 50.4, 30.0);
            p_spin.imu.projected_gravity = [1.0, 0.0, 0.0];
            p_spin.joints[3].online = false;
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p_spin.joints[w].dq = 38.0;
            }
            engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), now_us, true);
        }
        now_us += 5_000;
        let mut p_spin = standing_proprio(now_us, 50.4, 30.0);
        p_spin.imu.projected_gravity = [1.0, 0.0, 0.0];
        p_spin.joints[3].online = false;
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_spin.joints[w].dq = 38.0;
        }
        engine.step_with_inputs(p_spin, doso_core::RemotePadState::default(), now_us, false);
        let sent = *captured.lock().unwrap();
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert_eq!(sent.0[w].kp, 0.0);
            assert_eq!(sent.0[w].dq, 0.0);
            assert!((sent.0[w].kd - 3.0).abs() < 1e-9);
        }
    }

    #[test]
    fn walk_cmd_constant_decel_preserves_low_speed_crispness_and_is_vbus_invariant() {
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

        // 1. Low-speed zone (|vx|<=0.50, |vy|<=0.25, |yaw|<=0.40) updates instantaneously.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.45,
                vy: -0.20,
                yaw: 0.35,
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
        assert!((obs1[6] - 0.45).abs() < 1e-6);
        assert!((obs1[7] + 0.20).abs() < 1e-6);
        assert!((obs1[8] - 0.35).abs() < 1e-6);

        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let obs2 = &engine.latest_history().unwrap().observation;
        assert!(obs2[6].abs() < 1e-6);
        assert!(obs2[7].abs() < 1e-6);
        assert!(obs2[8].abs() < 1e-6);

        // 2. High-speed hard brake (-2.8 -> 0.0) uses constant 4.0 m/s^2 regardless of Vbus.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.8,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx + 2.8).abs() < 1e-6);

        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let vx_after_50v_brake = engine.ramped_walk_cmd.vx;
        let decel_step_50v = (-2.8 - vx_after_50v_brake).abs();
        assert!(
            (decel_step_50v - 0.08).abs() < 1e-6,
            "constant 4.0 m/s^2 brake must step 0.08 m/s per 20ms tick, got {decel_step_50v}"
        );

        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.8,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..5 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx + 2.8).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 58.5, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let decel_step_58v = (-2.8 - engine.ramped_walk_cmd.vx).abs();
        assert!(
            (decel_step_58v - decel_step_50v).abs() < 1e-9,
            "constant decel at 58.5V ({decel_step_58v}) must match 50.4V ({decel_step_50v})"
        );
        for _ in 0..60 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.is_zero());

        // 3. High-speed reversal (+2.0 -> -2.0) uses 0.85x decel + 80ms (4-tick) zero-crossing pause.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..25 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx - 2.0).abs() < 1e-6);
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let mut zero_ticks = 0usize;
        let mut saw_negative = false;
        for _ in 0..40 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            let vx = engine.latest_history().unwrap().observation[6];
            if vx.abs() < 1e-9 {
                zero_ticks += 1;
            } else if vx < -1e-4 {
                saw_negative = true;
                break;
            }
        }
        assert!(saw_negative);
        assert!(
            zero_ticks >= usize::from(super::WALK_VX_REVERSAL_PAUSE_TICKS),
            "expected >= 4 ticks (80ms) zero-crossing pause on +2.0 -> -2.0 reversal, got {zero_ticks}"
        );

        // 4. Arbiter lease expiry decays ramped_walk_cmd smoothly rather than snapping to zero.
        engine.arbiter.acquire_grpc("test-client", now_us).unwrap();
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..45 {
            now_us += 20_000;
            let _ = engine.arbiter.renew_grpc("test-client", now_us);
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!((engine.ramped_walk_cmd.vx - 2.0).abs() < 1e-6);
        now_us += 2_000_000; // exceed default lease timeout
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(
            engine.ramped_walk_cmd.vx > 1.8 && engine.ramped_walk_cmd.vx < 2.0,
            "lease expiry must ramp smoothly instead of 1-tick zeroing, got {}",
            engine.ramped_walk_cmd.vx
        );

        // 5. High-speed SitDown enters WalkBrakeThen before StandUp->SitDown->Grounded.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 2.0);
        engine.sit_down().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                target_after: super::WalkBrakeTarget::SitDown,
                ..
            })
        ));
        for _ in 0..160 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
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

        // Robot returns onto 4 wheels: stays upright in Walking with motors enabled and zero velocity (no forced SitDown or disable).
        for _ in 0..60 {
            now_us += 20_000;
            let up = standing_proprio(now_us, 52.0, 30.0);
            engine.step_with_inputs(up, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Walking);
            assert!(engine.safety.motor_output_enabled());
            assert!(!engine.handstand_enabled());
            assert_eq!(engine.walk_command(), doso_core::WalkCommand::default());
        }
    }

    #[test]
    fn recovery_enable_motors_energizes_hardware_and_rejects_bad_token() {
        let yaml = r#"
schema_version: 2
name: recovery_mock
kind: recovery
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
inputs:
  - tensor: obs
    obs:
      - gravity
      - { source: gyro_rad_s, scale: 1.0 }
      - { source: joint_pos_rel, subset: legs12, scale: 1.0 }
      - { source: joint_vel, scale_per_group: [1.0, 1.0, 1.0, 1.0] }
      - last_action
action_decode:
  scale_per_group: [0.25, 0.5, 0.5, 1.0]
gains:
  kp: { hip: 65.0, thigh: 65.0, calf: 65.0 }
  kd: { hip: 5.5, thigh: 5.5, calf: 5.5, wheel: 1.2 }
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
            b"mock-rec",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("recovery")).unwrap();
        engine
            .recovery
            .set_policy("recovery_mock".to_string(), true);

        let now_us = 10_000u64;
        let p = standing_proprio(now_us, 51.0, 30.0);
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        let tok = engine.recovery.enter("op-rec-01", true, now_us).unwrap();

        assert!(engine.recovery_enable_motors("wrong-tok", now_us).is_err());
        assert!(!engine.safety.motor_output_enabled());

        engine.recovery_enable_motors(&tok, now_us).unwrap();
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Recovery);
        assert_eq!(
            engine.recovery.phase(),
            crate::recovery::RecoveryPhase::Waiting
        );
    }

    #[test]
    fn graceful_shutdown_retries_sit_down_after_handstand_settles() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 200_000u64;
        let p0 = standing_proprio(now_us, 52.0, 30.0);
        engine.step_with_inputs(p0, doso_core::RemotePadState::default(), now_us, true);
        engine.set_handstand_cmd(true).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);

        assert!(engine.begin_graceful_shutdown());
        // Inverted on first sit_down -> deferred, stays Walking without dropping power.
        let mut inverted = standing_proprio(now_us + 20_000, 52.0, 30.0);
        inverted.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(
            inverted,
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Walking);

        // Once back upright on 4 wheels, poll_graceful_shutdown_sit_down initiates SitDown transition.
        now_us += 40_000;
        let upright = standing_proprio(now_us, 52.0, 30.0);
        engine.step_with_inputs(upright, doso_core::RemotePadState::default(), now_us, true);
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn pack_vbus_v_uses_median_and_enable_allows_transient_bus_voltage() {
        let mut engine = BrainEngine::new(
            Box::new(doso_hal::BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let flat_pkg = LoadedPolicyPackage::load_from_dir(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.switch_profile("flat").unwrap();

        let now_us = 10_000u64;
        let mut p = standing_proprio(now_us, 51.2, 32.0);
        p.joints[0].vbus_v = 9.5; // Single stale low outlier
        p.joints[1].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p.joints[1].error_bits = 0x40;
        assert!((BrainEngine::pack_vbus_v(&p).unwrap() - 51.2).abs() < 1e-4);

        engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        engine
            .enable_motors()
            .expect("transient bus voltage flag must not block EnableMotors");

        // Real hard fault (e.g., overTemperature 0x04) must still block EnableMotors.
        engine.disable_motors(false).unwrap();
        p.joints[1].fault_bits = 0;
        p.joints[1].error_bits = 0x04;
        engine.step_with_inputs(
            p,
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(engine.enable_motors().is_err());
    }

    #[test]
    fn audit_regression_guards_for_tokens_freshness_profile_switch_and_shutdown() {
        // 1. Stale proprio refused by enable_motors_at / stand_up_at, plus headless handstand + jump_armed preserved.
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let now_us = 1_000_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.set_handstand_cmd(true).unwrap();
        // Stepping with no remote active must NOT clear HTTP handstand_cmd.
        engine.step_with_inputs(
            standing_proprio(now_us + 20_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 20_000,
            true,
        );
        assert!(engine.handstand_enabled());
        // No-op switch_profile while already active refuses handstand only if not same? Handstand refuses switch_profile.
        assert!(engine.switch_profile("handstand").is_err());

        // SetWalkVelocity non-zero refused when Grounded.
        engine.disable_motors(false).unwrap();
        assert!(engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.2,
                vy: 0.0,
                yaw: 0.0
            })
            .is_err());
        assert!(
            engine.enable_motors_at(now_us + 2_000_000).is_err(),
            "stale proprio > timeout must fail enable_motors_at"
        );
        engine.enable_motors_at(now_us + 30_000).unwrap();
        assert!(
            engine.stand_up_at(now_us + 2_000_000).is_err(),
            "stale proprio > timeout must fail stand_up_at"
        );

        // 2. ExternalSessionState generates distinct secret session_token != session_id and updates pose on every 200Hz sub-tick.
        engine.disable_motors(false).unwrap();
        engine
            .external_enter("pub-shm-id", now_us + 40_000)
            .unwrap();
        assert_eq!(engine.external.session_id, "pub-shm-id");
        assert!(!engine.external.session_token.is_empty());
        assert_ne!(engine.external.session_token, "pub-shm-id");
        assert!(engine.verify_external_token("pub-shm-id").is_err());
        let tok = engine.external.session_token.clone();
        assert!(engine.verify_external_token(&tok).is_ok());
        engine.external_enable_motors().unwrap();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.15, 90.0, 6.0);
        engine
            .external_submit_frame(1, cmd, now_us + 50_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 55_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 55_000,
            false,
        );
        assert!((engine.last_commanded_pose.0[0] - 0.15).abs() < 1e-6);
        engine.external_exit().unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        let mut t_ext_exit = now_us + 55_000;
        for _ in 0..300 {
            t_ext_exit += 5_000;
            engine.step_with_inputs(
                standing_proprio(t_ext_exit, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_ext_exit,
                true,
            );
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // 3. Recovery exit/cancel verify token BEFORE disabling motors; asymmetric rear knee blocks stand_up.
        let rec_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_recovery_v0_0_13"),
        )
        .unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        let rtok = engine
            .recovery_enter("op-check", t_ext_exit + 5_000)
            .unwrap();
        engine
            .recovery_enable_motors(&rtok, t_ext_exit + 10_000)
            .unwrap();
        assert!(engine.recovery_exit("wrong-token").is_err());
        assert!(engine.recovery_cancel("wrong-token").is_err());
        assert!(engine.safety.motor_output_enabled());
        engine.recovery_exit(&rtok).unwrap();
        assert!(!engine.safety.motor_output_enabled());

        let mut asym = standing_proprio(t_ext_exit + 20_000, 52.0, 30.0);
        asym.joints[8].q = -4.0; // RR on elbow branch, RL remains X (+1.96)
        engine.step_with_inputs(
            asym,
            doso_core::RemotePadState::default(),
            t_ext_exit + 20_000,
            true,
        );
        engine.enable_motors().unwrap();
        assert!(engine.stand_up().is_err());

        // 4. Graceful shutdown timeout past 3s escalates to Damping.
        engine.disable_motors(false).unwrap();
        engine.step_with_inputs(
            standing_proprio(t_ext_exit + 30_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_ext_exit + 30_000,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let t_stand = drive_to_completion(&mut engine, t_ext_exit + 30_000, 200);
        assert_eq!(engine.fsm, FsmState::Standing);
        engine.handstand_cmd = true; // Force initial sit_down deferral inside Walking after toggling
        engine.fsm = FsmState::Walking;
        assert!(engine.begin_graceful_shutdown());
        // Simulate inverted hold past 3s so poll_graceful_shutdown_sit_down hits 3s timeout -> Damping.
        let mut inverted = standing_proprio(t_stand + 3_200_000, 52.0, 30.0);
        inverted.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.handstand_cmd = true;
        engine.step_with_inputs(
            inverted,
            doso_core::RemotePadState::default(),
            t_stand + 3_200_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(engine.fsm, FsmState::Damping);
    }

    #[test]
    fn graceful_shutdown_preserves_active_sit_down_and_stance_flip_past_3s() {
        // 1. Active SitDown is never aborted to Damping at 3s while transition_task is active.
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(engine.begin_graceful_shutdown());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.transition_task.is_some());

        engine.step_with_inputs(
            standing_proprio(now_us + 3_500_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 3_500_000,
            true,
        );
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_ne!(engine.fsm, FsmState::Damping);

        let t_done = drive_to_completion(&mut engine, now_us + 3_500_000, 300);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.poll_graceful_shutdown_sit_down());
        let _ = t_done;

        // 2. Active StanceFlip is also preserved past 3s until it finishes flipping and sitting.
        let mut flip_engine = standing_engine("thunder_flat_v1_0_0");
        let elbow_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_elbow_v0_2_5"),
        )
        .unwrap();
        flip_engine
            .register_policy(elbow_pkg, Some("elbow"))
            .unwrap();
        let t_flip = 200_000u64;
        flip_engine.step_with_inputs(
            standing_proprio(t_flip, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_flip,
            true,
        );
        flip_engine.switch_profile("elbow").unwrap();
        assert!(flip_engine.begin_graceful_shutdown());
        assert_eq!(flip_engine.fsm, FsmState::Transitioning);

        flip_engine.step_with_inputs(
            standing_proprio(t_flip + 3_500_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_flip + 3_500_000,
            true,
        );
        assert!(!flip_engine.poll_graceful_shutdown_sit_down());
        assert_eq!(flip_engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn broadjump_final_tick_preserves_landing_impedance_and_trace() {
        let yaml_bj = r#"
schema_version: 2
name: thunder_jump_final_tick_mock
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
gains:
  kp: { hip: 90.0, thigh: 90.0, calf: 90.0 }
  kd: { hip: 6.93, thigh: 6.93, calf: 6.93, wheel: 1.0 }
capabilities:
  joystick_jump:
    duration_s: 1.6
    max_dx_m: 0.66
    max_dy_m: 0.4
    entry_settle_ticks: 0
    dynamic_landing_impedance: true
    landing_phase_window: [0.35, 0.45, 0.99, 1.0]
    landing_kp: [50.0, 42.0, 42.0]
    landing_kd: [9.0, 9.5, 9.5]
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
            b"mock-bj-final-tick",
            None,
            Some(Box::new(doso_policy::AnalyticalMockBackend::default())),
        )
        .unwrap();
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        let mut now_us = drive_to_completion(&mut engine, 20_000, 200);
        let st = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        let settle = st.pending_settle_ticks;
        assert_eq!(settle, super::WALK_ENTRY_BLEND_FRAMES);
        for _ in 0..settle {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.broadjump_status(now_us).active);
        assert_eq!(engine.jump_trace.len(), settle);

        for _ in 0..79 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 35.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.broadjump_status(now_us).active);
        assert_eq!(engine.jump_trace.len(), settle + 79);

        // 80th and final tick (phase = 79/80 = 0.9875) must still dispatch with landing impedance & record final trace.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(engine.jump_trace.len(), settle + 80);
        let bj = engine.broadjump_status(now_us);
        assert!(!bj.active);
        assert_eq!(bj.last_outcome, "completed");
        let hist = engine.latest_history().unwrap();
        assert!(
            hist.kp.0[0] < 89.0 && hist.kp.0[1] < 89.0,
            "final broadjump tick must apply dynamic landing impedance before completing, got kp={:?}",
            &hist.kp.0[..3]
        );
    }

    #[test]
    fn recovery_exit_from_standing_hands_over_to_standing() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("flat").unwrap();

        let mut now_us = 20_000u64;
        let upright_proprio = |ts: u64| standing_proprio(ts, 50.4, 30.0);
        engine.step_with_inputs(
            upright_proprio(now_us),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok = engine.recovery_enter("op-handover", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "op-handover", pkg, now_us)
                .unwrap();
        }
        for _ in 0..220 {
            now_us += 20_000;
            engine.recovery.heartbeat(&tok, now_us).unwrap();
            engine.step_with_inputs(
                upright_proprio(now_us),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.recovery.phase() == super::super::recovery::RecoveryPhase::Standing {
                break;
            }
        }
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Standing
        );
        engine.recovery_exit(&tok).unwrap();
        assert_eq!(engine.fsm, FsmState::Standing);
        assert!(engine.safety.motor_output_enabled());
        assert!(!engine.recovery.selected());
        assert!(engine.last_active_mit.is_some());
    }

    #[test]
    fn body_height_jump_precondition_rejects_crouched_0_15m() {
        let mut engine = standing_engine("thunder_height_v1_0_0");
        register_mock_jump(&mut engine);
        let mut now_us = settle_standing_with_jump(&mut engine, 100_000);
        assert!(engine.evaluate_jump_preconditions(now_us).is_empty());

        engine.set_body_height(0.15).unwrap();
        for _ in 0..140 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.body_height_status().current_height_m < 0.25);
        let reasons = engine.evaluate_jump_preconditions(now_us);
        assert!(
            reasons.iter().any(|r| r == "height_not_at_standing_max"),
            "crouched height must block jump, got reasons={reasons:?}"
        );
        assert!(engine.set_jump_armed(true, now_us).is_err());
    }

    #[test]
    fn rollback_slot_allows_inactive_when_armed_and_rejects_active_when_armed() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_dir = pkg_dir.join("thunder_flat_v1_0_0");
        let flat_yaml = std::fs::read_to_string(flat_dir.join("policy.yaml")).unwrap();
        let flat_m = doso_policy::PolicyManifest::from_yaml_str(&flat_yaml).unwrap();
        let flat_onnx = std::fs::read(flat_dir.join(&flat_m.model.file)).unwrap();
        let stairs_dir = pkg_dir.join("thunder_stairs_v0_0_10");
        let stairs_yaml = std::fs::read_to_string(stairs_dir.join("policy.yaml")).unwrap();
        let stairs_m = doso_policy::PolicyManifest::from_yaml_str(&stairs_yaml).unwrap();
        let stairs_onnx = std::fs::read(stairs_dir.join(&stairs_m.model.file)).unwrap();

        let make_renamed = |raw_yaml: &str, bytes: &[u8], new_name: &str| {
            let m = doso_policy::PolicyManifest::from_yaml_str(raw_yaml).unwrap();
            let yaml = raw_yaml.replacen(
                &format!("name: {}", m.name),
                &format!("name: {new_name}"),
                1,
            );
            LoadedPolicyPackage::load_and_verify(&yaml, bytes, None, None).unwrap()
        };

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine
            .register_policy(
                make_renamed(&flat_yaml, &flat_onnx, "flat_v1"),
                Some("flat"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&flat_yaml, &flat_onnx, "flat_v2"),
                Some("flat"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v1"),
                Some("stairs"),
            )
            .unwrap();
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v2"),
                Some("stairs"),
            )
            .unwrap();
        engine.switch_profile("flat").unwrap();
        let now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();

        assert_eq!(engine.rollback_slot("stairs").unwrap(), "stairs_v1");
        assert!(engine.rollback_slot("flat").is_err());

        // P1-4: Rolling back an inactive slot while active_locomotion is selected directly by name
        // (not targeted by any slot) must NEVER swap active_locomotion.
        engine.disable_motors(false).unwrap();
        engine.switch_profile("flat_v1").unwrap();
        assert_eq!(engine.policies.active_name(), "flat_v1");
        engine
            .register_policy(
                make_renamed(&stairs_yaml, &stairs_onnx, "stairs_v3"),
                Some("stairs"),
            )
            .unwrap();
        assert_eq!(engine.rollback_slot("stairs").unwrap(), "stairs_v1");
        assert_eq!(
            engine.policies.active_name(),
            "flat_v1",
            "rolling back an inactive slot must not hijack active_locomotion"
        );
    }

    #[test]
    fn switch_profile_rejects_asymmetric_rear_knee() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let elbow_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_elbow_v0_2_5"),
        )
        .unwrap();
        engine.register_policy(elbow_pkg, Some("elbow")).unwrap();
        let mut p = standing_proprio(20_000, 52.0, 30.0);
        p.joints[8].q = -4.0;
        p.joints[11].q = 1.96;
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), 20_000, true);
        assert!(engine.switch_profile("elbow").is_err());
    }

    #[test]
    fn rt_shm_flags_and_external_enable_disable_clear_stale_cmd() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.disable_motors(false).unwrap();
        assert!(!engine.rt_shm_flags().3);

        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.external_enter("ext-1", now_us).unwrap();
        assert!(engine.external.active);
        assert!(
            !engine.rt_shm_flags().3,
            "active External session without fault must NOT set critical_motor_fault"
        );

        engine.external_enable_motors_at(now_us).unwrap();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.2, 60.0, 4.0);
        engine.external_submit_frame(1, cmd, now_us).unwrap();
        assert!(engine.external.latest_cmd.is_some());

        engine.disable_motors(false).unwrap();
        assert!(engine.external.latest_cmd.is_none());
        assert_eq!(engine.external.last_sequence, 0);

        engine
            .external_submit_frame(1, cmd, now_us + 5_000)
            .unwrap();
        assert!(engine.external.latest_cmd.is_some());
        engine.external_enable_motors_at(now_us + 5_000).unwrap();
        assert!(engine.external.latest_cmd.is_none());
        assert_eq!(engine.external.last_sequence, 0);

        let p = standing_proprio(now_us + 10_000, 50.4, 30.0);
        let mut bad = cmd;
        bad.0[0].q = f64::NAN;
        let _ =
            engine
                .safety
                .filter_and_dispatch(engine.hal.as_mut(), &p, now_us + 10_000, None, &bad);
        assert!(engine.rt_shm_flags().3);
    }

    #[test]
    fn enter_damp_internal_seeds_entry_kp_without_zero_dip() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        assert!(engine.last_commanded_kp.0[0] > 0.0);
        let expected_kp = engine.last_commanded_kp.0[0];

        engine.enter_damp();
        assert_eq!(engine.fsm, FsmState::Damping);
        let (seeded_cmd, _) = engine
            .last_active_mit
            .expect("last_active_mit must be seeded");
        assert!(
            (seeded_cmd.0[0].kp - expected_kp).abs() < 1e-9,
            "enter_damp must preserve entry kp={expected_kp} across 200Hz sub-ticks, got {}",
            seeded_cmd.0[0].kp
        );

        let p = standing_proprio(6_000_000, 50.4, 30.0);
        engine.step_with_inputs(p, doso_core::RemotePadState::default(), 6_005_000, false);
        let (subtick_cmd, _) = engine.last_active_mit.unwrap();
        assert!(
            (subtick_cmd.0[0].kp - expected_kp).abs() < 1e-9,
            "200Hz sub-tick before 50Hz ramp step must not dip kp to 0"
        );
    }

    #[test]
    fn recovery_blocks_all_elbow_enable_and_chains_x_to_elbow_on_exit() {
        let pkg_dir = repo_root().join("models").join("packages");
        let elbow_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_elbow_v0_2_5")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(elbow_pkg, Some("elbow")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("elbow").unwrap();

        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            pose_proprio(now_us, &crate::stance_transition::E_POSE),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok_elbow = engine.recovery_enter("op-elbow-block", now_us).unwrap();
        assert!(
            engine.recovery_enable_motors(&tok_elbow, now_us).is_err(),
            "All-Elbow rear calves must block Recovery.Enable before energizing motors"
        );
        assert!(!engine.safety.motor_output_enabled());
        engine.recovery_cancel(&tok_elbow).unwrap();
        engine.recovery.force_abort();

        now_us += 40_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            false,
        );
        let tok = engine.recovery_enter("op-elbow-exit", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        {
            let rec_name = engine.recovery.policy_name().unwrap().to_owned();
            let pkg = engine.policies.get_mut(&rec_name).unwrap();
            engine
                .recovery
                .start(&tok, "op-elbow-exit", pkg, now_us)
                .unwrap();
        }
        for _ in 0..220 {
            now_us += 20_000;
            engine.recovery.heartbeat(&tok, now_us).unwrap();
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.recovery.phase() == super::super::recovery::RecoveryPhase::Standing {
                break;
            }
        }
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Standing
        );
        engine.recovery_exit(&tok).unwrap();
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert_eq!(
            engine.status_snapshot(now_us).gesture_name,
            "stance_x_to_elbow"
        );
    }

    #[test]
    fn handstand_yaw_sign_reversal_ramps_smoothly() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 6_000_000u64;
        let pad_pos = doso_core::RemotePadState {
            active: true,
            rx: -1.0,
            ..Default::default()
        };
        for _ in 0..25 {
            now_us += 20_000;
            engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), pad_pos, now_us, true);
        }
        assert!(engine.ramped_walk_cmd.yaw > 8.0);

        // Sudden full reversal of right stick must ramp smoothly rather than snapping negative in 1 tick.
        let pad_neg = doso_core::RemotePadState {
            active: true,
            rx: 1.0,
            ..Default::default()
        };
        now_us += 20_000;
        engine.step_with_inputs(standing_proprio(now_us, 50.4, 30.0), pad_neg, now_us, true);
        assert!(
            engine.ramped_walk_cmd.yaw > 0.0,
            "yaw reversal must ramp through zero instead of 1-tick snap, got {}",
            engine.ramped_walk_cmd.yaw
        );
    }

    #[test]
    fn poll_graceful_shutdown_sits_down_after_3s_motion_jump_and_frozen_imu_ts_skips_gyro() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(engine.begin_graceful_shutdown());
        // Simulate MotionJump finishing >3s after shutdown began, landing cleanly in Standing.
        engine.transition_task = None;
        engine.fsm = FsmState::Standing;
        let later_us = now_us + 5_500_000;
        engine.latest_proprio = standing_proprio(later_us, 50.4, 30.0);
        assert!(!engine.poll_graceful_shutdown_sit_down());
        assert_eq!(
            engine.fsm,
            FsmState::Transitioning,
            "finished Standing after >3s shutdown must initiate SitDown, not Damping"
        );
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::SitDown { .. })
        ));

        // Verify frozen IMU timestamp skips step_gyro_gravity integration during MotionJump.
        let mut j_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut j_engine);
        let mut j_us = settle_standing_with_jump(&mut j_engine, 100_000);
        j_engine.set_jump_armed(true, j_us).unwrap();
        j_engine.trigger_jump(j_us, true).unwrap();
        let frozen_imu_ts = j_engine.latest_proprio.imu.timestamp_us;
        for tick in 0..12u64 {
            j_us += 5_000;
            let mut p = standing_proprio(j_us, 50.4, 30.0);
            p.imu.timestamp_us = frozen_imu_ts; // frozen!
            p.imu.gyro_rad_s = [0.0, -9.817_477_042, 0.0];
            j_engine.step_with_inputs(p, doso_core::RemotePadState::default(), j_us, tick % 4 == 0);
        }
        if let Some(super::TransitionTask::MotionJump { gyro_gravity, .. }) =
            j_engine.transition_task
        {
            assert!(
                gyro_gravity[2] < -0.99 && gyro_gravity[0].abs() < 0.01,
                "frozen IMU timestamp must not integrate stale gyro, got {gyro_gravity:?}"
            );
        } else {
            panic!("expected active MotionJump");
        }
    }

    #[test]
    fn motion_jump_100hz_imu_uses_imu_timestamp_delta_without_losing_rotation() {
        let mut j_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut j_engine);
        let mut j_us = settle_standing_with_jump(&mut j_engine, 100_000);
        j_engine.set_jump_armed(true, j_us).unwrap();
        j_engine.trigger_jump(j_us, true).unwrap();

        // Feed 100Hz IMU (timestamp advances 10ms every 2nd 200Hz tick) at ~pi/2 over 0.06s (12 ticks,
        // staying inside total_policy_steps=4 = 16 ticks of mock MotionJump).
        let omega_y = -std::f64::consts::FRAC_PI_2 / 0.06;
        let mut imu_ts = j_engine.latest_proprio.imu.timestamp_us;
        for tick in 0..12u64 {
            j_us += 5_000;
            if tick % 2 == 1 {
                imu_ts += 10_000;
            }
            let mut p = standing_proprio(j_us, 50.4, 30.0);
            p.imu.timestamp_us = imu_ts;
            p.imu.gyro_rad_s = [0.0, omega_y, 0.0];
            j_engine.step_with_inputs(p, doso_core::RemotePadState::default(), j_us, tick % 4 == 0);
        }
        if let Some(super::TransitionTask::MotionJump { gyro_gravity, .. }) =
            j_engine.transition_task
        {
            // Full 90 deg rotation rotates [0, 0, -1] to roughly [±1, 0, 0] (|gz| < 0.25, |gx| > 0.9);
            // using 5ms loop dt instead of 10ms IMU delta would only rotate 45 deg (|gz| ~ 0.71).
            assert!(
                gyro_gravity[2].abs() < 0.25 && gyro_gravity[0].abs() > 0.9,
                "100Hz IMU must integrate full 10ms IMU delta, got {gyro_gravity:?}"
            );
        } else {
            panic!("expected active MotionJump");
        }
    }

    #[test]
    fn pending_broadjump_is_cancelled_on_sit_down_stand_up_and_shutdown() {
        let yaml = r#"
schema_version: 2
name: thunder_jump_pending_cancel_unit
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
        engine.register_policy(pkg, Some("broadjump")).unwrap();
        engine.switch_profile("broadjump").unwrap();
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 35.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. SitDown cancels pending (unlaunched) settle countdown immediately.
        let st = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st.pending_settle_ticks, 5);
        assert!(!st.active);
        engine.sit_down().unwrap();
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Grounded);
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 2. StandUp while settling cancels pending countdown and transitions cleanly to Standing.
        let st2 = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st2.pending_settle_ticks, 5);
        engine.stand_up().unwrap();
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        now_us = drive_to_completion(&mut engine, now_us, 300);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 3. Graceful shutdown while settling cancels pending countdown and initiates SitDown.
        let st3 = engine.trigger_broadjump(0.5, 0.0, now_us).unwrap();
        assert_eq!(st3.pending_settle_ticks, 5);
        assert!(engine.begin_graceful_shutdown());
        assert!(!engine.is_broadjump_active());
        assert_eq!(engine.fsm, FsmState::Transitioning);
    }

    #[test]
    fn disable_motors_aborts_active_recovery_and_external_rejects_expired_submit() {
        let pkg_dir = repo_root().join("models").join("packages");
        let flat_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_flat_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(flat_pkg, Some("flat")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("flat").unwrap();

        let now_us = 50_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let tok = engine.recovery_enter("op-disable-abort", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Waiting
        );
        // Disabling motors while Recovery is Waiting must abort Recovery to Failed while keeping token valid for exit.
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Failed
        );
        assert!(engine.recovery.selected());
        engine.recovery_exit(&tok).unwrap();
        assert!(!engine.recovery.selected());
        assert_eq!(engine.fsm, FsmState::Grounded);

        // ExternalControl must reject expired submit/token and never mutate last_active_mit while motors disabled.
        engine.external_enter("ext-exp", now_us).unwrap();
        let ext_tok = engine.external.session_token.clone();
        let mut cmd = doso_core::MitCmd16::default();
        cmd.0[0] = doso_core::MitTarget::leg_pd(0.2, 60.0, 4.0);
        engine
            .external_submit_frame(1, cmd, now_us + 10_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 15_000, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 15_000,
            true,
        );
        assert!(
            engine.last_active_mit.is_none(),
            "disabled External session must not populate last_active_mit"
        );
        let expired_us = engine.external.expires_us + 1;
        assert!(engine
            .verify_external_token_at(&ext_tok, expired_us)
            .is_err());
        assert!(engine.external_submit_frame(2, cmd, expired_us).is_err());
    }

    #[test]
    fn online_overvoltage_clears_without_trip_relieves_wheel_regen_and_reports_after_stabilizing() {
        use std::sync::{Arc, Mutex};

        struct OvTrackHal {
            inner: BenchNullHal,
            captured: Arc<Mutex<doso_core::MitCmd16>>,
            recovered_joints: Arc<Mutex<Vec<usize>>>,
        }
        impl doso_hal::HalBackend for OvTrackHal {
            fn name(&self) -> &'static str {
                "ov-track-hal"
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
                *self.captured.lock().unwrap() = *cmd;
                self.inner.send_mit_verified(cmd)
            }
            fn recover_overvoltage_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.recovered_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let captured = Arc::new(Mutex::new(doso_core::MitCmd16::default()));
        let recovered = Arc::new(Mutex::new(Vec::new()));
        let mut engine = BrainEngine::new(
            Box::new(OvTrackHal {
                inner: BenchNullHal::new(true),
                captured: captured.clone(),
                recovered_joints: recovered.clone(),
            }),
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

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 32.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Start fast reverse walk (`vx = -3.0`) and inject pure overVoltage on RL thigh (idx=10)
        // with high wheel braking speed (32 rad/s).
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: -3.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let rl_thigh_idx = 10usize;
        now_us += 20_000;
        let mut p_ov = standing_proprio(now_us, 54.2, 32.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_ov.joints[w].dq = 32.0;
        }
        p_ov.joints[rl_thigh_idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_ov.joints[rl_thigh_idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(p_ov, doso_core::RemotePadState::default(), now_us, true);

        // Must NOT trip SafetyGate or leave Walking; must invoke online single-joint clear!
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(*recovered.lock().unwrap(), vec![rl_thigh_idx]);

        // While still moving, error report is DEFERRED (pending != 0, reported == 0) and regen relief is active!
        let snap_moving = engine.deferred_overvoltage_snapshot(now_us);
        assert_eq!(snap_moving.pending_joint_mask, 1u16 << rl_thigh_idx);
        assert_eq!(snap_moving.reported_joint_mask, 0);
        assert!(snap_moving.regen_relief_active);

        // Verify post-OV wheel regen relief caps aggressive braking power while preserving leg stiffness.
        let mut brake_cmd = doso_core::MitCmd16::default();
        for (i, &q) in STANDING.iter().enumerate().take(WHEEL_START_INDEX) {
            brake_cmd.0[i] = doso_core::MitTarget::leg_pd(q, 90.0, 6.93);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            brake_cmd.0[w] = doso_core::MitTarget::wheel_vel(0.0, 5.0);
        }
        let mut p_brake = standing_proprio(now_us + 5_000, 54.5, 32.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_brake.joints[w].dq = 32.0;
        }
        let relieved = engine
            .dispatch_mit_checked(&p_brake, now_us + 5_000, None, &brake_cmd)
            .unwrap();
        let (tot_w, max_w) = total_and_max_regen_w(&relieved, &p_brake);
        assert!(
            tot_w <= super::OV_REGEN_RELIEF_TOTAL_W + 1.0
                && max_w <= super::OV_REGEN_RELIEF_PER_WHEEL_W + 1.0,
            "post-OV regen relief must bound wheel braking watts: tot={tot_w}, max={max_w}"
        );
        assert_eq!(relieved.0[0].kp, 90.0);

        // Stop moving and hold upright & stationary for 0.5s (25 policy ticks after 25ms recovery window):
        // deferred overVoltage report MUST surface cleanly WITHOUT tripping!
        engine
            .set_walk_velocity(doso_core::WalkCommand::default())
            .unwrap();
        now_us += 30_000;
        for _ in 0..super::OV_DEFERRED_STABLE_TICKS_REQUIRED {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 53.8, 32.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        let snap_stable = engine.deferred_overvoltage_snapshot(now_us);
        assert_eq!(snap_stable.pending_joint_mask, 0);
        assert_eq!(snap_stable.reported_joint_mask, 1u16 << rl_thigh_idx);
        assert_eq!(engine.safety.latched_fault(), None);
        assert!(engine.safety.motor_output_enabled());

        // ClearFault clears the deferred report cleanly.
        engine.clear_motor_fault().unwrap();
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 0);
    }

    #[test]
    fn overvoltage_storm_and_non_ov_fault_escalate_to_soft_damp() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 32.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        let idx = 10usize;
        // 4 online recoveries within 5s are permitted; the 5th exceeds storm budget and lets SafetyGate soft-damp.
        for attempt in 0..super::OV_ONLINE_MAX_PER_JOINT_IN_WINDOW {
            now_us += super::OV_ONLINE_PER_JOINT_COOLDOWN_US + 5_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(
                engine.safety.latched_fault(),
                None,
                "attempt {} must recover online without tripping",
                attempt + 1
            );
        }
        // 5th persistent overVoltage past debounce must escalate to Controlled Fault SitDown
        // (smoothly sitting onto floor before disabling motors) and flush deferred OV report.
        for _ in 0..10 {
            now_us += 25_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.controlled_fault_sit());
        assert!(engine.pending_disable_after_sit());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 1u16 << idx);

        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 54.0, 32.0);
            p.joints[idx].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[idx].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn anti_slam_smooth_sit_covers_motor_fault_h_cancel_and_handstand_disable() {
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

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. 1-9 frame transient non-OV motor fault (stallOverload) is debounced without tripping!
        let streak_limit = doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD;
        for _ in 1..streak_limit {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10; // stallOverload
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(engine.fsm, FsmState::Standing);
            assert!(engine.safety.latched_fault().is_none());
        }
        // Clean frame resets streak cleanly.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // 2. Sustained 10-frame motor fault while upright enters Controlled Fault SitDown
        //    (NEVER dropping healthy legs to kp=0!) and survives secondary faults mid-descent.
        for frame in 1..=streak_limit {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if frame < streak_limit {
                assert_eq!(engine.fsm, FsmState::Standing);
            } else {
                assert_eq!(engine.fsm, FsmState::Transitioning);
                assert!(engine.controlled_fault_sit());
                assert!(engine.pending_disable_after_sit());
                let cmd = *captured.lock().unwrap();
                assert_eq!(cmd.0[10].kp, 0.0, "faulted joint must be gated to kp=0");
                assert!(
                    cmd.0[0].kp > 50.0,
                    "healthy leg joints must keep active kp during controlled fault SitDown (got {})",
                    cmd.0[0].kp
                );
            }
        }
        // Secondary fault on joint 4 mid-SitDown gates joint 4 without hard-cutting healthy joints!
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.joints[10].error_bits = 0x10;
            p.joints[4].error_bits = 0x04;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Transitioning {
                let cmd = *captured.lock().unwrap();
                assert_eq!(cmd.0[10].kp, 0.0);
                assert_eq!(cmd.0[4].kp, 0.0);
                assert!(cmd.0[0].kp > 50.0);
            }
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );

        // 3. Clear fault, stand back up, test safe_sit_and_disable (gRPC Disable) while upright
        //    AND verify YunZhuo H rising edge cancels non-fault auto-disable cleanly!
        engine.clear_motor_fault().unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // Establish YunZhuo H=true while Standing, then drop H=false -> smooth SitDown with auto-disable queued
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(true),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(false),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        assert!(engine.safety.motor_output_enabled());

        // Flip H back ON mid-SitDown -> cancels auto-disable so motors remain enabled upon Grounded
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState {
                active: true,
                h_enabled: Some(true),
                ..doso_core::RemotePadState::default()
            },
            now_us,
            true,
        );
        assert!(!engine.pending_disable_after_sit());
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(engine.safety.motor_output_enabled());

        // Calling safe_sit_and_disable when already Grounded disables immediately!
        engine.safe_sit_and_disable("grpc_disable").unwrap();
        assert!(!engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Grounded);
        let _ = now_us;
    }

    #[test]
    fn online_overvoltage_failure_and_sustained_ov_auto_clear_when_grounded() {
        use std::sync::{Arc, Mutex};

        struct OvLifecycleHal {
            inner: BenchNullHal,
            failed_mask: Arc<Mutex<u16>>,
            disable_clear_calls: Arc<Mutex<usize>>,
            vbus_high_rate: Arc<Mutex<bool>>,
            disable_confirmed: Arc<Mutex<bool>>,
        }
        impl doso_hal::HalBackend for OvLifecycleHal {
            fn name(&self) -> &'static str {
                "ov-lifecycle-hal"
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
                if clear_errors {
                    *self.disable_clear_calls.lock().unwrap() += 1;
                }
                self.inner.disable_motors(clear_errors)
            }
            fn send_mit_verified(&mut self, cmd: &doso_core::MitCmd16) -> anyhow::Result<()> {
                self.inner.send_mit_verified(cmd)
            }
            fn set_vbus_high_rate(&mut self, high_rate: bool) {
                *self.vbus_high_rate.lock().unwrap() = high_rate;
            }
            fn motor_disable_confirmed(&self) -> bool {
                *self.disable_confirmed.lock().unwrap()
            }
            fn take_ov_recovery_failed_mask(&mut self) -> u16 {
                std::mem::take(&mut *self.failed_mask.lock().unwrap())
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        let failed_mask = Arc::new(Mutex::new(0u16));
        let disable_clear_calls = Arc::new(Mutex::new(0usize));
        let vbus_high_rate = Arc::new(Mutex::new(false));
        let disable_confirmed = Arc::new(Mutex::new(true));
        let mut engine = BrainEngine::new(
            Box::new(OvLifecycleHal {
                inner: BenchNullHal::new(true),
                failed_mask: failed_mask.clone(),
                disable_clear_calls: disable_clear_calls.clone(),
                vbus_high_rate: vbus_high_rate.clone(),
                disable_confirmed: disable_confirmed.clone(),
            }),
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

        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 54.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. HAL OV recovery failure mask escalates immediately to controlled SitDown with pure-OV latch.
        *failed_mask.lock().unwrap() = 1u16 << 10;
        now_us += 20_000;
        let mut p_fail = standing_proprio(now_us, 59.8, 30.0);
        p_fail.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_fail.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        p_fail.joints[10].status_code = 0;
        engine.step_with_inputs(p_fail, doso_core::RemotePadState::default(), now_us, true);
        assert!(engine.controlled_fault_sit());
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.safety.latched_trip_is_pure_overvoltage());

        // Drive SitDown to Grounded while Vbus remains >= 59.5V: auto-clear MUST wait!
        for _ in 0..200 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 60.2, 30.0);
            p.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // In Grounded with Vbus = 60.2V >= 59.5V: defers Type-4(clear=1), polls Vbus high-rate, blocks enable!
        now_us += 20_000;
        let mut p_high_grounded = standing_proprio(now_us, 60.2, 30.0);
        for j in &mut p_high_grounded.joints {
            j.status_code = 0;
        }
        p_high_grounded.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_high_grounded.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(
            p_high_grounded,
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert_eq!(*disable_clear_calls.lock().unwrap(), 0);
        assert!(*vbus_high_rate.lock().unwrap());
        assert!(engine.enable_motors().is_err());

        // Vbus drops below 59.5V (57.0V): automatically emits Type-4(clear=1), then once clean releases latch!
        now_us += 20_000;
        let mut p_drop = standing_proprio(now_us, 57.0, 30.0);
        for j in &mut p_drop.joints {
            j.status_code = 0;
        }
        p_drop.joints[10].fault_bits = doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_drop.joints[10].error_bits = doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
        engine.step_with_inputs(p_drop, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(*disable_clear_calls.lock().unwrap(), 1);
        assert!(engine.safety.latched_fault().is_some());

        now_us += 20_000;
        let mut p_clean = standing_proprio(now_us, 56.5, 30.0);
        for j in &mut p_clean.joints {
            j.status_code = 0;
        }
        engine.step_with_inputs(p_clean, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(engine.safety.latched_fault(), None);
        assert_eq!(engine.deferred_overvoltage_reported_mask(), 1u16 << 10);
        engine
            .enable_motors()
            .expect("pure-OV latch release must allow re-enabling without ClearFault");

        // 2. Non-OV fault (stallOverload) MUST NEVER auto-clear or release SafetyGate latch in Grounded!
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        *disable_clear_calls.lock().unwrap() = 0;
        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            now_us += 20_000;
            let mut p_non_ov = standing_proprio(now_us, 52.0, 30.0);
            p_non_ov.joints[4].error_bits = 0x10; // stallOverload
            engine.step_with_inputs(p_non_ov, doso_core::RemotePadState::default(), now_us, true);
        }
        for _ in 0..200 {
            now_us += 20_000;
            let mut p_non_ov = standing_proprio(now_us, 52.0, 30.0);
            p_non_ov.joints[4].error_bits = 0x10;
            engine.step_with_inputs(p_non_ov, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        for _ in 0..15 {
            now_us += 20_000;
            let mut p_after = standing_proprio(now_us, 52.0, 30.0);
            for j in &mut p_after.joints {
                j.status_code = 0;
            }
            engine.step_with_inputs(p_after, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(*disable_clear_calls.lock().unwrap(), 0);
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn smooth_sit_three_boundary_fixes_nan_external_and_elbow_rear_fault() {
        use crate::stance_transition::E_POSE;
        use std::sync::{Arc, Mutex};

        // Edge 1: NaN joint positions in sit_down() are sanitized to last_commanded_pose.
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
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Standing);

        now_us += 20_000;
        let mut p_nan_sit = standing_proprio(now_us, 52.0, 30.0);
        p_nan_sit.joints[2].q = f64::NAN;
        engine.step_with_inputs(
            p_nan_sit,
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.sit_down().unwrap();
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(captured.lock().unwrap().0[2].q.is_finite());
        now_us = drive_to_completion(&mut engine, now_us, 200);
        assert_eq!(engine.fsm, FsmState::Grounded);

        // Edge 2: External session with latest_cmd == None sets SafetyGate::latched_fault on proprio fault.
        engine.disable_motors(false).unwrap();
        engine.external_enter("ext-edge2", now_us).unwrap();
        engine.external_enable_motors().unwrap();
        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            now_us += 5_000;
            let mut p_ext_fault = standing_proprio(now_us, 52.0, 30.0);
            p_ext_fault.joints[1].error_bits = 0x10;
            engine.step_with_inputs(
                p_ext_fault,
                doso_core::RemotePadState::default(),
                now_us,
                false,
            );
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert_eq!(
            engine.safety.latched_fault(),
            Some(doso_safety::SafetyTripReason::MotorFaultOrOvertemp)
        );
        engine.clear_motor_fault().unwrap();

        // Edge 3: All-Elbow rear-leg fault in enter_controlled_fault_sit skips ElbowToX flip into Damping.
        use crate::stance_transition::X_SIT_POSE;
        let mut elbow_engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        elbow_engine
            .register_policy(
                make_mock_locomotion_pkg("mock_elbow", &E_POSE),
                Some("elbow"),
            )
            .unwrap();
        elbow_engine.switch_profile("elbow").unwrap();
        let mut t = 100_000u64;
        elbow_engine.step_with_inputs(
            pose_proprio(t, &X_SIT_POSE),
            doso_core::RemotePadState::default(),
            t,
            true,
        );
        elbow_engine.enable_motors().unwrap();
        elbow_engine.stand_up().unwrap();
        for _ in 0..800 {
            t += 20_000;
            let q12 = if elbow_engine.fsm == FsmState::Standing {
                E_POSE
            } else {
                std::array::from_fn(|k| elbow_engine.last_commanded_pose.0[k])
            };
            elbow_engine.step_with_inputs(
                pose_proprio(t, &q12),
                doso_core::RemotePadState::default(),
                t,
                true,
            );
            if elbow_engine.fsm == FsmState::Standing {
                break;
            }
        }
        assert_eq!(elbow_engine.fsm, FsmState::Standing);

        for _ in 0..doso_safety::DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            t += 20_000;
            let mut p_rear_fault = pose_proprio(t, &E_POSE);
            p_rear_fault.joints[8].error_bits = 0x10; // RR_calf faulted
            elbow_engine.step_with_inputs(
                p_rear_fault,
                doso_core::RemotePadState::default(),
                t,
                true,
            );
        }
        assert_eq!(
            elbow_engine.fsm,
            FsmState::Damping,
            "All-Elbow with faulted rear calf must skip ElbowToX flip and enter slow Damping"
        );
        assert!(!elbow_engine.controlled_fault_sit());
    }

    #[test]
    fn walk_brake_then_tolerates_transient_infer_errors_and_smooth_sits_on_sustained_error() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct SwitchableFailBackend {
            fail: Arc<AtomicBool>,
            inner: doso_policy::AnalyticalMockBackend,
        }
        impl doso_policy::InferenceBackend for SwitchableFailBackend {
            fn backend_name(&self) -> &'static str {
                "switchable-fail-mock"
            }
            fn infer_into(
                &mut self,
                inputs: &[(&str, &[f32])],
                outputs: &mut [Vec<f32>],
            ) -> anyhow::Result<()> {
                if self.fail.load(Ordering::SeqCst) {
                    anyhow::bail!("injected onnx failure");
                }
                self.inner.infer_into(inputs, outputs)
            }
        }

        let yaml = format!(
            r#"
schema_version: 2
name: walk_brake_fail_mock
kind: locomotion
robot: thunder_v4
joint_order: thunder_leg_major
model: "mock.onnx"
kinematics:
  standing_pose: {:?}
  stand_up_counts: 10
  sit_down_counts: 10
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
command_limits:
  vx_max: 2.5
  vy_max: 0.8
  yaw_max: 2.0
"#,
            STANDING
        );

        let fail_flag = Arc::new(AtomicBool::new(false));
        let pkg = LoadedPolicyPackage::load_and_verify(
            &yaml,
            b"mock-walk-fail",
            None,
            Some(Box::new(SwitchableFailBackend {
                fail: fail_flag.clone(),
                inner: doso_policy::AnalyticalMockBackend::default(),
            })),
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
        engine.switch_profile("flat").unwrap();
        engine.set_speed_mode(super::SpeedMode::High);
        let mut now_us = 100_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.enable_motors().unwrap();
        engine.stand_up().unwrap();
        for _ in 0..20 {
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
        assert_eq!(engine.fsm, FsmState::Standing);

        // 1. Enter high-speed Walking -> StandUp triggers WalkBrakeThen; 2 transient errors must hold kp & resume.
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 2.0);
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                target_after: super::WalkBrakeTarget::StandUp,
                infer_err_streak: 0,
                ..
            })
        ));

        fail_flag.store(true, Ordering::SeqCst);
        for expected_streak in 1..=2u8 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_eq!(engine.fsm, FsmState::Transitioning);
            assert!(engine.last_commanded_kp.0[0] > 50.0);
            assert!(matches!(
                engine.transition_task,
                Some(super::TransitionTask::WalkBrakeThen {
                    infer_err_streak,
                    ..
                }) if infer_err_streak == expected_streak
            ));
        }

        fail_flag.store(false, Ordering::SeqCst);
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 50.4, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen {
                infer_err_streak: 0,
                ..
            })
        ));
        for _ in 0..160 {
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
        assert_eq!(engine.fsm, FsmState::Standing);

        // 2. Sustained 3-tick ONNX error in WalkBrakeThen smoothly runs analytic SitDown (never Damping).
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.4,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..30 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::WalkBrakeThen { .. })
        ));
        fail_flag.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 50.4, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_ne!(engine.fsm, FsmState::Damping);
        }
        assert_eq!(engine.fsm, FsmState::Transitioning);
        assert!(engine.pending_disable_after_sit());
        assert!(matches!(
            engine.transition_task,
            Some(super::TransitionTask::SitDown { .. })
        ));
        for _ in 0..50 {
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

    #[test]
    fn deferred_pending_disable_never_damps_past_3s_and_sits_on_slope_or_landing() {
        // Subcase A: Handstand active past 3s (5.0s inverted) keeps Walking balance active, then smooth SitDown when upright.
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 200_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.set_handstand_cmd(true).unwrap();
        assert_eq!(engine.fsm, FsmState::Walking);
        let mut inv = standing_proprio(now_us, 52.0, 30.0);
        inv.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.latest_proprio = inv;
        engine.safe_sit_and_disable("yunzhuo_h_off").unwrap();
        assert!(engine.pending_disable_after_sit());
        for _ in 0..250 {
            now_us += 20_000; // 5.0s total inverted (> 3.0s)
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.imu.projected_gravity = [0.99, 0.0, -0.05];
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            assert_eq!(
                engine.fsm,
                FsmState::Walking,
                "deferred SitDown must never drop handstand into Damping"
            );
            assert!(engine.safety.motor_output_enabled());
        }
        assert!(engine.pending_disable_defer_warned);
        for _ in 0..400 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            assert_ne!(engine.fsm, FsmState::Damping);
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.safety.motor_output_enabled());

        // Subcase B: Walking settled stationary on a 38-deg slope (cos=0.78 < 0.85) smooth-sits after 0.5s settle.
        let mut slope_engine = standing_engine("thunder_flat_v1_0_0");
        let mut t_slope = 300_000u64;
        slope_engine.step_with_inputs(
            standing_proprio(t_slope, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_slope,
            true,
        );
        slope_engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.2,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        t_slope += 20_000;
        let mut slope_p = standing_proprio(t_slope, 52.0, 30.0);
        slope_p.imu.projected_gravity = [0.625, 0.0, -0.78];
        slope_engine.step_with_inputs(slope_p, doso_core::RemotePadState::default(), t_slope, true);
        slope_engine.safe_sit_and_disable("slope_stop").unwrap();
        assert_eq!(slope_engine.fsm, FsmState::Walking);
        assert!(slope_engine.pending_disable_after_sit());
        for _ in 0..400 {
            t_slope += 20_000;
            let mut p = standing_proprio(t_slope, 52.0, 30.0);
            p.imu.projected_gravity = [0.625, 0.0, -0.78];
            slope_engine.step_with_inputs(p, doso_core::RemotePadState::default(), t_slope, true);
            assert_ne!(slope_engine.fsm, FsmState::Damping);
            if slope_engine.fsm == FsmState::Grounded && !slope_engine.safety.motor_output_enabled()
            {
                break;
            }
        }
        assert_eq!(slope_engine.fsm, FsmState::Grounded);
        assert!(!slope_engine.safety.motor_output_enabled());

        // Subcase C: Mid-MotionJump tilted (cos=0.25) defers safe_sit_and_disable without Damping, then sits on landing.
        let mut jump_engine = standing_engine("thunder_flat_v1_0_0");
        register_mock_jump(&mut jump_engine);
        let mut t_jump = settle_standing_with_jump(&mut jump_engine, 400_000);
        jump_engine.set_jump_armed(true, t_jump).unwrap();
        jump_engine.trigger_jump(t_jump, true).unwrap();
        t_jump += 20_000;
        let mut air_p = standing_proprio(t_jump, 52.0, 30.0);
        air_p.imu.projected_gravity = [0.968, 0.0, -0.25];
        jump_engine.step_with_inputs(air_p, doso_core::RemotePadState::default(), t_jump, true);
        jump_engine.safe_sit_and_disable("yunzhuo_h_off").unwrap();
        assert_eq!(jump_engine.fsm, FsmState::Transitioning);
        assert!(jump_engine.jump_status(t_jump).active);
        assert!(jump_engine.pending_disable_after_sit());
        for _ in 0..400 {
            t_jump += 20_000;
            jump_engine.step_with_inputs(
                standing_proprio(t_jump, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_jump,
                true,
            );
            assert_ne!(jump_engine.fsm, FsmState::Damping);
            if jump_engine.fsm == FsmState::Grounded && !jump_engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(jump_engine.fsm, FsmState::Grounded);
        assert!(!jump_engine.safety.motor_output_enabled());
    }

    #[test]
    fn silent_status_zero_drop_recovers_online_and_full_charge_biased_adc_does_not_block_ov() {
        use std::sync::atomic::{AtomicU16, Ordering};
        use std::sync::{Arc, Mutex};

        use doso_core::{WalkCommand, ROBSTRIDE_FAULT_OVERVOLTAGE};
        use doso_hal::HalBackend;
        use doso_safety::COMPRESSED_OVERVOLTAGE_BIT;

        struct SilentAndOvTrackHal {
            inner: BenchNullHal,
            ov_joints: Arc<Mutex<Vec<usize>>>,
            silent_joints: Arc<Mutex<Vec<usize>>>,
            failed_mask: Arc<AtomicU16>,
        }
        impl HalBackend for SilentAndOvTrackHal {
            fn name(&self) -> &'static str {
                "socketcan-mock"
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
                self.inner.send_mit_verified(cmd)
            }
            fn recover_overvoltage_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.ov_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn recover_silent_disable_joint(
                &mut self,
                flat_idx: usize,
                now_us: u64,
            ) -> anyhow::Result<bool> {
                self.silent_joints.lock().unwrap().push(flat_idx);
                self.inner.recover_overvoltage_joint(flat_idx, now_us)
            }
            fn take_ov_recovery_failed_mask(&mut self) -> u16 {
                self.failed_mask.swap(0, Ordering::AcqRel)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        // 1. Single biased ADC reading (59.6V) among 16 motors at 58.8V must not raise fresh_bus_vbus_v >= 59.5V.
        let mut p_bias = standing_proprio(1_000_000, 58.8, 30.0);
        p_bias.joints[15].vbus_v = 59.6;
        let median_v = BrainEngine::fresh_bus_vbus_v(&p_bias, 1_000_000).unwrap();
        assert!(
            (median_v - 58.8).abs() < 1e-3,
            "expected median 58.8V, got {median_v}"
        );

        // With only 2 fresh joints [58.8, 59.6], n <= 2 falls back conservatively to max (59.6V).
        for j in &mut p_bias.joints[..14] {
            j.online = false;
        }
        let pair_v = BrainEngine::fresh_bus_vbus_v(&p_bias, 1_000_000).unwrap();
        assert!(
            (pair_v - 59.6).abs() < 1e-3,
            "expected 2-joint fallback 59.6V, got {pair_v}"
        );

        // 2. Setup enabled Standing engine using trackable HAL.
        let ov_joints = Arc::new(Mutex::new(Vec::new()));
        let silent_joints = Arc::new(Mutex::new(Vec::new()));
        let failed_mask = Arc::new(AtomicU16::new(0));
        let mut engine = BrainEngine::new(
            Box::new(SilentAndOvTrackHal {
                inner: BenchNullHal::new(true),
                ov_joints: ov_joints.clone(),
                silent_joints: silent_joints.clone(),
                failed_mask: failed_mask.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let pkg = LoadedPolicyPackage::load_from_dir(
            repo_root()
                .join("models")
                .join("packages")
                .join("thunder_flat_v1_0_0"),
        )
        .expect("baseline package must load");
        engine.register_policy(pkg, Some("active")).unwrap();
        engine.switch_profile("active").unwrap();
        engine.step_with_inputs(
            standing_proprio(5_000, 58.8, 30.0),
            doso_core::RemotePadState::default(),
            5_000,
            false,
        );
        engine.enable_motors_at(10_000).unwrap();
        engine.fsm = FsmState::Standing;
        engine.last_commanded_pose = JointVec16(STANDING);

        let mut now_us = 10_000u64;
        for _ in 0..15 {
            now_us += 20_000; // advance past DEFAULT_ENABLE_STATUS_GRACE_US (150ms) -> 310_000us
            let p = standing_proprio(now_us, 58.8, 30.0);
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert!(engine.safety.motor_output_enabled());

        // 3. Single motor silent status_code=0 drop for 2 ticks (10ms) recovers online without OV masking.
        now_us += 5_000;
        let mut p_drop1 = standing_proprio(now_us, 58.8, 30.0);
        p_drop1.joints[3].status_code = 0;
        engine.step_with_inputs(p_drop1, doso_core::RemotePadState::default(), now_us, false);
        assert!(silent_joints.lock().unwrap().is_empty());

        now_us += 5_000;
        let mut p_drop2 = standing_proprio(now_us, 58.8, 30.0);
        p_drop2.joints[3].status_code = 0;
        engine.step_with_inputs(p_drop2, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(*silent_joints.lock().unwrap(), vec![3]);
        assert!(ov_joints.lock().unwrap().is_empty());
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Standing);
        assert_eq!(engine.ov_recovery.reported_joint_mask, 0);

        // Return motor 3 to enabled state cleanly.
        now_us += 20_000;
        engine.step_with_inputs(
            standing_proprio(now_us, 58.8, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );

        // 4. Simultaneous 8-motor OV at 58.8V with 1 biased 59.6V ADC recovers online without Damping.
        now_us += 20_000;
        let mut p_ov8 = standing_proprio(now_us, 58.8, 30.0);
        p_ov8.joints[15].vbus_v = 59.6;
        for j in &mut p_ov8.joints[..8] {
            j.status_code = 0;
            j.fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
            j.error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        }
        engine.step_with_inputs(p_ov8, doso_core::RemotePadState::default(), now_us, true);
        assert_eq!(*ov_joints.lock().unwrap(), vec![0, 1, 2, 3, 4, 5, 6, 7]);
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Standing);

        // 5. Constant deceleration on vy (5.0 m/s^2) and yaw (8.0 rad/s^2) independent of Vbus.
        engine.fsm = FsmState::Walking;
        engine.ramped_walk_cmd = WalkCommand {
            vx: 0.0,
            vy: 1.0,
            yaw: 2.0,
        };
        let cmd_decel = engine.advance_ramped_walk_cmd(WalkCommand::default(), 0.02);
        assert!(
            (cmd_decel.vy - 0.90).abs() < 1e-9 && (cmd_decel.yaw - 1.84).abs() < 1e-9,
            "expected constant vy/yaw decel (0.90, 1.84), got {cmd_decel:?}"
        );

        // 6. Failed silent-drop HAL recovery escalates without stamping synthetic OV reported bits.
        engine.fsm = FsmState::Standing;
        engine.ov_recovery.clear_all();
        now_us += 5_000;
        let mut p_s1 = standing_proprio(now_us, 58.8, 30.0);
        p_s1.joints[4].status_code = 0;
        engine.step_with_inputs(p_s1, doso_core::RemotePadState::default(), now_us, false);
        now_us += 5_000;
        let mut p_s2 = standing_proprio(now_us, 58.8, 30.0);
        p_s2.joints[4].status_code = 0;
        engine.step_with_inputs(p_s2, doso_core::RemotePadState::default(), now_us, false);
        assert_ne!(engine.ov_recovery.silent_recovering_mask & (1u16 << 4), 0);

        now_us += 5_000;
        failed_mask.store(1u16 << 4, Ordering::Release);
        let mut p_s3 = standing_proprio(now_us, 58.8, 30.0);
        p_s3.joints[4].status_code = 0;
        engine.step_with_inputs(p_s3, doso_core::RemotePadState::default(), now_us, false);
        assert_eq!(
            engine.ov_recovery.reported_joint_mask, 0,
            "failed silent drop recovery must not stamp deferred OV bits"
        );
        assert!(engine.safety.latched_fault().is_some());
    }

    #[test]
    fn p0_walk_brake_preserves_ramp_blocks_high_speed_profile_switch_and_uses_ramped_runjump_vx() {
        use super::{TransitionTask, WalkBrakeTarget};
        use doso_core::WalkCommand;

        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let stairs_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_stairs_v0_0_10"),
        )
        .unwrap();
        engine.register_policy(stairs_pkg, Some("stairs")).unwrap();

        // Enter Walking and build up ramped forward velocity.
        let mut now_us = 20_000u64;
        engine
            .set_walk_velocity(WalkCommand {
                vx: 1.5,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        let mut p = standing_proprio(now_us, 52.0, 30.0);
        for w in 12..16 {
            p.joints[w].dq = 10.0;
        }
        for _ in 0..80 {
            now_us += 5_000;
            p.monotonic_us = now_us;
            p.imu.timestamp_us = now_us;
            for j in &mut p.joints {
                j.last_seen_us = now_us;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
        }
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.ramped_walk_cmd.vx > 0.8);

        // P0-5a: High-speed profile switch must be refused instead of snapping open-loop mid-sprint.
        assert!(
            engine.switch_profile("stairs").is_err(),
            "switch_profile must reject high-speed Walking switch"
        );

        // P0-2: Entering WalkBrakeThen and receiving set_walk_velocity(0) must preserve smooth ramp.
        let vx_before_brake = engine.ramped_walk_cmd.vx;
        engine.safe_sit_and_disable("test_high_speed_stop").unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::SitDown,
                ..
            })
        ));
        engine.set_walk_velocity(WalkCommand::default()).unwrap();
        assert!(
            (engine.ramped_walk_cmd.vx - vx_before_brake).abs() < 1e-6,
            "set_walk_velocity(0) during WalkBrakeThen must not slam ramped_walk_cmd to 0"
        );

        // P0-5b: safe_sit_and_disable during ProfileSwitch{settling_walk: true} routes through WalkBrakeThen.
        engine.force_wheel_stop = false;
        engine.pending_disable_after_sit = false;
        engine.fsm = FsmState::Transitioning;
        engine.transition_task = Some(TransitionTask::ProfileSwitch {
            target_profile: "stairs".to_string(),
            settling_walk: true,
            settle_ticks: 10,
            waited_settle_ticks: 0,
            rising_to_dock: false,
            dock_height_m: 0.45,
            rise_ticks: 0,
            dock_settled_ticks: 0,
            entry_pose: JointVec16::default(),
            entry_kp: JointVec16::default(),
            entry_kd: JointVec16::default(),
            step: 0,
            total: 40,
            infer_err_streak: 0,
        });
        engine
            .safe_sit_and_disable("test_profile_switch_stop")
            .unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::SitDown,
                ..
            })
        ));
    }

    #[test]
    fn pending_disable_escalates_side_fallen_handstand_tilted_moving_and_sit_err() {
        // 1. Side-fallen handstand (|gy| > 0.70, cos < 0.55) escalates to Damping past PENDING_DISABLE_MAX_DEFER_US.
        let mut hs = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 100_000u64;
        hs.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        hs.set_handstand_cmd(true).unwrap();
        let mut side = standing_proprio(now_us, 52.0, 30.0);
        side.imu.projected_gravity = [0.0, 0.99, -0.05];
        hs.latest_proprio = side;
        hs.safe_sit_and_disable("side_fallen_hs").unwrap();
        assert_eq!(hs.fsm, FsmState::Walking);
        for _ in 0..255 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            p.imu.projected_gravity = [0.0, 0.99, -0.05];
            hs.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if hs.fsm == FsmState::Damping {
                break;
            }
        }
        assert_eq!(
            hs.fsm,
            FsmState::Damping,
            "side-fallen handstand must escalate to Damping past 5s defer timeout"
        );

        // 2. Non-handstand tilted [0.55..0.85) with wheels spinning fast escalates past PENDING_DISABLE_MAX_DEFER_US.
        let mut tilt = standing_engine("thunder_flat_v1_0_0");
        let mut t_tilt = 200_000u64;
        tilt.step_with_inputs(
            standing_proprio(t_tilt, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            t_tilt,
            true,
        );
        tilt.set_walk_velocity(doso_core::WalkCommand {
            vx: 0.2,
            vy: 0.0,
            yaw: 0.0,
        })
        .unwrap();
        t_tilt += 20_000;
        let mut p_init = standing_proprio(t_tilt, 52.0, 30.0);
        p_init.imu.projected_gravity = [0.71, 0.0, -0.70]; // cos=0.70 in [0.55, 0.85)
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_init.joints[w].dq = 6.0;
        }
        tilt.step_with_inputs(p_init, doso_core::RemotePadState::default(), t_tilt, true);
        tilt.safe_sit_and_disable("tilted_moving").unwrap();
        assert_eq!(tilt.fsm, FsmState::Walking);
        assert!(tilt.pending_disable_after_sit());
        for _ in 0..255 {
            t_tilt += 20_000;
            let mut p = standing_proprio(t_tilt, 52.0, 30.0);
            p.imu.projected_gravity = [0.71, 0.0, -0.70]; // cos=0.70 in [0.55, 0.85)
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0; // > 4.0 rad/s blocks stationary SitDown
            }
            tilt.step_with_inputs(p, doso_core::RemotePadState::default(), t_tilt, true);
            if tilt.fsm == FsmState::Damping {
                break;
            }
        }
        assert_eq!(
            tilt.fsm,
            FsmState::Damping,
            "tilted fast-rolling dead zone must escalate to Damping after 5s"
        );

        // 3. Asymmetric rear knee making deferred sit_down() return Err escalates to Damping instead of dropping pending flag.
        let mut asym = standing_engine("thunder_flat_v1_0_0");
        asym.fsm = FsmState::Walking;
        let mut t_a = 300_000u64;
        let mut p_asym = standing_proprio(t_a, 52.0, 30.0);
        p_asym.joints[8].q = -4.0; // RR_calf negative (< -PI elbow-branch)
        p_asym.joints[11].q = 1.96; // RL_calf positive -> asymmetric rear knee branch!
        asym.latest_proprio = p_asym;
        asym.pending_disable_after_sit = true;
        asym.pending_disable_started_us = Some(t_a);
        t_a += 20_000;
        p_asym.monotonic_us = t_a;
        p_asym.imu.timestamp_us = t_a;
        for j in &mut p_asym.joints {
            j.last_seen_us = t_a;
        }
        asym.step_with_inputs(p_asym, doso_core::RemotePadState::default(), t_a, true);
        assert_eq!(
            asym.fsm,
            FsmState::Damping,
            "Err from deferred sit_down must escalate to Damping"
        );
    }

    #[test]
    fn inverted_standing_refuses_sit_and_walk_and_damp_defers_dynamic() {
        let mut engine = standing_engine("thunder_flat_v1_0_0");
        let mut inv = standing_proprio(50_000, 52.0, 30.0);
        inv.imu.projected_gravity = [0.0, 0.0, 1.0]; // upside-down in Standing (e.g. post-jump hold)
        engine.latest_proprio = inv;
        assert!(engine.sit_down().is_err());
        assert!(engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 0.5,
                vy: 0.0,
                yaw: 0.0
            })
            .is_err());

        // damp() while handstand_cmd is active defers smoothly instead of cutting stiffness immediately.
        let mut hs = standing_engine("thunder_handstand_v3_0_0");
        hs.step_with_inputs(
            standing_proprio(60_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            60_000,
            true,
        );
        hs.set_handstand_cmd(true).unwrap();
        let mut vertical = standing_proprio(80_000, 52.0, 30.0);
        vertical.imu.projected_gravity = [0.99, 0.0, -0.05];
        hs.step_with_inputs(vertical, doso_core::RemotePadState::default(), 80_000, true);
        hs.damp().unwrap();
        assert_eq!(hs.fsm, FsmState::Walking);
        assert!(hs.pending_disable_after_sit());
    }

    #[test]
    fn walk_brake_starts_timer_post_ramp_returns_to_walking_above_4rad_and_analytic_guards_wheels()
    {
        use super::{TransitionTask, WalkBrakeTarget, WALK_BRAKE_MAX_TICKS};

        let mut engine = standing_engine("thunder_flat_v1_0_0");
        engine.set_speed_mode(super::SpeedMode::High);
        let mut now_us = 20_000u64;
        engine
            .set_walk_velocity(doso_core::WalkCommand {
                vx: 2.0,
                vy: 0.0,
                yaw: 0.0,
            })
            .unwrap();
        for _ in 0..35 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
        }
        assert!(engine.ramped_walk_cmd.vx > 1.5);
        engine.stand_up().unwrap();
        assert!(matches!(
            engine.transition_task,
            Some(TransitionTask::WalkBrakeThen {
                target_after: WalkBrakeTarget::StandUp,
                ..
            })
        ));

        // While ramped_walk_cmd > 0, waited_ticks MUST stay 0; keep wheels at 6.0 rad/s (> 4.0 rad/s).
        for _ in 0..10 {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if !engine.ramped_walk_cmd.is_zero() {
                if let Some(TransitionTask::WalkBrakeThen { waited_ticks, .. }) =
                    engine.transition_task
                {
                    assert_eq!(
                        waited_ticks, 0,
                        "waited_ticks must not start counting until ramped_walk_cmd reaches zero"
                    );
                }
            }
        }

        // Advance past ramp + WALK_BRAKE_MAX_TICKS while wheels stay at 6.0 rad/s (> 4.0):
        // StandUp target must return safely to Walking(0), never Damping or open-loop StandUp!
        for _ in 0..(WALK_BRAKE_MAX_TICKS + 40) {
            now_us += 20_000;
            let mut p = standing_proprio(now_us, 52.0, 30.0);
            for w in WHEEL_START_INDEX..NUM_JOINTS {
                p.joints[w].dq = 6.0;
            }
            engine.step_with_inputs(p, doso_core::RemotePadState::default(), now_us, true);
            if engine.fsm == FsmState::Walking {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Walking);
        assert!(engine.walk_cmd.is_zero());

        // analytic_smooth_sit_and_disable with fast wheels (> 4.0 rad/s) falls back to progressive Damping.
        let mut p_fast = standing_proprio(now_us + 20_000, 52.0, 30.0);
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            p_fast.joints[w].dq = 8.0;
        }
        engine.analytic_smooth_sit_and_disable(&p_fast, p_fast.monotonic_us, "test_fast_wheel");
        assert_eq!(engine.fsm, FsmState::Damping);
    }

    #[test]
    fn handstand_yaw_ramps_smoothly_on_remote_loss_and_arbiter_expiry() {
        let mut engine = standing_engine("thunder_handstand_v3_0_0");
        let mut now_us = 100_000u64;
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), h_low, now_us, true);
        now_us += 20_000;
        let pad_yaw = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            rx: 0.8,
            ..Default::default()
        };
        engine.step_with_inputs(standing_proprio(now_us, 52.0, 30.0), pad_yaw, now_us, true);
        engine.set_handstand_cmd(true).unwrap();
        engine.handstand_ramped_yaw = 9.0;

        // Lose YunZhuo link (>500ms timeout): handstand_ramped_yaw must ramp down smoothly, NOT snap to 0 in 1 tick!
        now_us += 600_000;
        let mut inv = standing_proprio(now_us, 52.0, 30.0);
        inv.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(inv, doso_core::RemotePadState::default(), now_us, true);
        assert!(!engine.handstand_enabled());
        assert!(
            engine.handstand_ramped_yaw > 1.0 && engine.handstand_ramped_yaw < 9.0,
            "remote loss must smoothly ramp handstand_ramped_yaw down, got {}",
            engine.handstand_ramped_yaw
        );

        // Arbiter lease expiry must also preserve smooth handstand_ramped_yaw decay.
        engine.arbiter.acquire_grpc("hs-op", now_us).unwrap();
        engine.handstand_ramped_yaw = 9.0;
        let exp_us = engine.arbiter.lease_expires_us();
        let mut inv2 = standing_proprio(exp_us + 20_000, 52.0, 30.0);
        inv2.imu.projected_gravity = [0.99, 0.0, -0.05];
        engine.step_with_inputs(
            inv2,
            doso_core::RemotePadState::default(),
            exp_us + 20_000,
            true,
        );
        assert!(
            engine.handstand_ramped_yaw > 1.0 && engine.handstand_ramped_yaw < 9.0,
            "arbiter expiry must smoothly ramp handstand_ramped_yaw down, got {}",
            engine.handstand_ramped_yaw
        );
    }

    #[test]
    fn recovery_and_external_height_resets_before_sit_and_failed_recovery_auto_clears_and_reclaims()
    {
        let pkg_dir = repo_root().join("models").join("packages");
        let h_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_height_v1_0_0")).unwrap();
        let rec_pkg =
            LoadedPolicyPackage::load_from_dir(pkg_dir.join("thunder_recovery_v0_0_13")).unwrap();

        let mut engine = BrainEngine::new(
            Box::new(BenchNullHal::new(true)),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        engine.register_policy(h_pkg, Some("height")).unwrap();
        engine.register_policy(rec_pkg, Some("recovery")).unwrap();
        engine.switch_profile("height").unwrap();

        // Simulate stale pre-fall 0.15m height before entering External/Recovery, then sit-exit while upright.
        engine.set_body_height(0.15).unwrap();
        engine.height.current_m = 0.15;
        let mut now_us = 20_000u64;
        engine.step_with_inputs(
            standing_proprio(now_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us,
            true,
        );
        engine.external_enter("ext-height", now_us).unwrap();
        engine.external_enable_motors_at(now_us).unwrap();
        let mut ext_cmd = doso_core::MitCmd16::default();
        ext_cmd.0[0] = doso_core::MitTarget::leg_pd(0.0, 90.0, 5.0);
        engine
            .external_submit_frame(1, ext_cmd, now_us + 5_000)
            .unwrap();
        engine.step_with_inputs(
            standing_proprio(now_us + 10_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            now_us + 10_000,
            true,
        );
        engine.safe_sit_and_disable("ext_upright_exit").unwrap();
        assert!(
            (engine.height.current_m - engine.height.max_m).abs() < 1e-6,
            "upright External/Recovery sit-exit must reset height to max_m ({}) instead of stale 0.15m (got {})",
            engine.height.max_m,
            engine.height.current_m
        );
        for _ in 0..200 {
            now_us += 20_000;
            engine.step_with_inputs(
                standing_proprio(now_us, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                now_us,
                true,
            );
            if engine.fsm == FsmState::Grounded && !engine.safety.motor_output_enabled() {
                break;
            }
        }
        assert_eq!(engine.fsm, FsmState::Grounded);

        // Failed recovery session with disabled motors is reclaimable by recovery_enter, YunZhuo H, and auto-clears past lease timeout.
        let tok = engine.recovery_enter("op-stale", now_us).unwrap();
        engine.recovery_enable_motors(&tok, now_us).unwrap();
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Failed
        );

        // 1) Auto-clears after lease expiry when ticking in Failed.
        let exp_us = now_us + super::super::recovery::RecoveryRuntime::LEASE_TIMEOUT_US + 50_000;
        engine.step_with_inputs(
            standing_proprio(exp_us, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            exp_us,
            true,
        );
        assert!(!engine.recovery.selected());
        assert_eq!(engine.fsm, FsmState::Grounded);

        // 2) Immediate reclaim by recovery_enter before auto-clear timeout.
        let tok2 = engine.recovery_enter("op-reclaim-1", exp_us).unwrap();
        engine.recovery_enable_motors(&tok2, exp_us).unwrap();
        engine.disable_motors(false).unwrap();
        assert_eq!(
            engine.recovery.phase(),
            super::super::recovery::RecoveryPhase::Failed
        );
        let tok3 = engine
            .recovery_enter("op-reclaim-2", exp_us + 20_000)
            .unwrap();
        assert!(!tok3.is_empty());

        // 3) Immediate reclaim by YunZhuo H rising edge.
        engine
            .recovery_enable_motors(&tok3, exp_us + 20_000)
            .unwrap();
        engine.disable_motors(false).unwrap();
        let h_low = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(false),
            ..Default::default()
        };
        engine.step_with_inputs(
            standing_proprio(exp_us + 40_000, 52.0, 30.0),
            h_low,
            exp_us + 40_000,
            true,
        );
        let h_high = doso_core::RemotePadState {
            active: true,
            h_enabled: Some(true),
            ..Default::default()
        };
        engine.step_with_inputs(
            standing_proprio(exp_us + 60_000, 52.0, 30.0),
            h_high,
            exp_us + 60_000,
            true,
        );
        assert!(engine.safety.motor_output_enabled());
        assert_eq!(engine.fsm, FsmState::Grounded);
        assert!(!engine.recovery.selected());
    }

    #[test]
    fn sit_disable_rejects_profile_switch_and_height_low_reversal_ramps_and_ov_preserves_hal_mask()
    {
        use std::sync::{
            atomic::{AtomicU16, Ordering},
            Arc,
        };

        struct ActiveMaskHal {
            inner: BenchNullHal,
            active_mask: Arc<AtomicU16>,
        }
        impl doso_hal::HalBackend for ActiveMaskHal {
            fn name(&self) -> &'static str {
                "socketcan-mock"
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
                self.inner.send_mit_verified(cmd)
            }
            fn ov_recovery_active_mask(&self) -> u16 {
                self.active_mask.load(Ordering::Acquire)
            }
            fn diagnostics(&self) -> doso_hal::HalDiagnostics {
                self.inner.diagnostics()
            }
        }

        // 1. switch_profile and set_body_height refuse when pending_disable_after_sit is active;
        //    low-speed reversal +0.5 -> -0.5 ramps instead of snapping.
        let mut h_engine = standing_engine("thunder_height_v1_0_0");
        let flat_pkg = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        h_engine.register_policy(flat_pkg, Some("flat")).unwrap();
        h_engine.ramped_walk_cmd = doso_core::WalkCommand {
            vx: 0.5,
            vy: 0.0,
            yaw: 0.0,
        };
        let rev = h_engine.advance_ramped_walk_cmd(
            doso_core::WalkCommand {
                vx: -0.5,
                vy: 0.0,
                yaw: 0.0,
            },
            0.02,
        );
        assert!(
            rev.vx > 0.35 && rev.vx < 0.5,
            "low-speed reversal +0.5 -> -0.5 must ramp cleanly instead of 1.0 m/s snap, got {}",
            rev.vx
        );
        h_engine.pending_disable_after_sit = true;
        assert!(h_engine.switch_profile("flat").is_err());
        assert!(h_engine.set_body_height(0.30).is_err());

        // 2. On socketcan, maybe_auto_clear_grounded_overvoltage waits for fresh Vbus instead of trusting stale pack_vbus_v;
        //    1-frame unrelated non-OV fault does NOT wipe hal_active suppression mask on an actively recovering OV joint.
        let active_mask = Arc::new(AtomicU16::new(1u16 << 2));
        let mut can_engine = BrainEngine::new(
            Box::new(ActiveMaskHal {
                inner: BenchNullHal::new(true),
                active_mask: active_mask.clone(),
            }),
            SafetyConfig {
                allow_motor_enable: true,
                ..SafetyConfig::default()
            },
        );
        let flat_pkg2 = LoadedPolicyPackage::load_from_dir(
            repo_root().join("models/packages/thunder_flat_v1_0_0"),
        )
        .unwrap();
        can_engine.register_policy(flat_pkg2, Some("flat")).unwrap();
        can_engine.switch_profile("flat").unwrap();
        can_engine.ov_recovery.pending_grounded_clear = true;
        let mut stale_p = standing_proprio(500_000, 50.0, 30.0);
        for j in &mut stale_p.joints {
            j.vbus_updated_us = 100_000; // stale (> 50ms old)
            j.status_code = 0;
        }
        stale_p.joints[0].fault_bits = super::ROBSTRIDE_FAULT_OVERVOLTAGE;
        can_engine.maybe_auto_clear_grounded_overvoltage(&stale_p, 500_000);
        assert_eq!(
            can_engine.ov_recovery.grounded_clear_attempts, 0,
            "stale pack_vbus_v on socketcan must defer grounded clear until fresh Vbus arrives"
        );

        can_engine.ov_recovery.clear_all();
        can_engine.step_with_inputs(
            standing_proprio(595_000, 52.0, 30.0),
            doso_core::RemotePadState::default(),
            595_000,
            false,
        );
        can_engine.enable_motors_at(600_000).unwrap();
        can_engine.fsm = FsmState::Standing;
        // Advance past 150ms enable status grace window.
        let mut t_mix = 620_000u64;
        for _ in 0..10 {
            t_mix += 20_000;
            can_engine.step_with_inputs(
                standing_proprio(t_mix, 52.0, 30.0),
                doso_core::RemotePadState::default(),
                t_mix,
                true,
            );
        }
        assert!(can_engine.safety.past_enable_status_grace(t_mix));
        // Run 7 consecutive ticks (6 <= 7 < 10): joint 2 is in hal_active (status_code=0),
        // joint 3 shows OV (ov_count=1), and unrelated joint 5 has transient error_bits=0x04 (< 10-frame trip).
        // Preserving hal_active OV suppression on joint 2 keeps unexpected_disabled_streak[2] == 0 so motors stay enabled.
        for _ in 0..7 {
            t_mix += 5_000;
            let mut p_mix = standing_proprio(t_mix, 52.0, 30.0);
            p_mix.joints[2].status_code = 0;
            p_mix.joints[3].fault_bits = super::ROBSTRIDE_FAULT_OVERVOLTAGE;
            p_mix.joints[3].error_bits = super::COMPRESSED_OVERVOLTAGE_BIT;
            p_mix.joints[5].error_bits = 0x04;
            can_engine.step_with_inputs(p_mix, doso_core::RemotePadState::default(), t_mix, false);
        }
        assert!(
            can_engine.safety.motor_output_enabled(),
            "unrelated transient non-OV glitches must not wipe hal_active OV suppression on joint 2"
        );
    }
}
