mod lifecycle;
mod policy_ops;
mod posture;
mod power_safety;
mod remote;
mod special_moves;
mod speed_limit;
mod tick;
mod transitions;
pub mod types;

#[cfg(test)]
mod tests;

pub use types::{
    BatteryAlertLevel, BodyHeightState, BrainStatusSnapshot, BroadjumpStatusSnapshot,
    DeferredOvervoltageSnapshot, ExternalSessionState, HistoryFrameSnapshot, JumpStatusSnapshot,
    LowVoltageConfig, RemoteStickSnapshot, SpeedLimitSnapshot, SpeedMode,
    DEFAULT_LOW_VOLTAGE_CRITICAL_V, DEFAULT_LOW_VOLTAGE_LOCKOUT_RELEASE_V,
    DEFAULT_LOW_VOLTAGE_WARN_CLEAR_V, DEFAULT_LOW_VOLTAGE_WARN_V, DEFAULT_SPEED_SCALE,
    MAX_SPEED_SCALE, MIN_SPEED_SCALE,
};

use std::collections::VecDeque;

use anyhow::{bail, Result};
use doso_core::{
    BodyTransitionKind, ControlArbiter, ControlOwner, FsmState, JointVec16, MitCmd16, ProprioFrame,
    WalkCommand, WHEEL_START_INDEX,
};
use doso_hal::HalBackend;
use doso_policy::PolicyRegistry;
use doso_safety::{SafetyConfig, SafetyGate};

use crate::gestures::GestureCatalog;
use crate::handover::BodyHeightController;
use crate::recovery::{RecoveryRuntime, RecoverySnapshot};
use crate::stance_transition::{estimate_body_height_m, is_all_elbow_pose};
use types::*;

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
    speed_scale: f64,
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
    walk_entry_kp: JointVec16,
    walk_entry_kd: JointVec16,
    walk_entry_frame: usize,
    last_commanded_pose: JointVec16,
    last_commanded_kp: JointVec16,
    last_commanded_kd: JointVec16,
    /// Cached `(cmd, dispatch_mode)` re-dispatched on 200Hz non-policy ticks.
    last_active_mit: Option<(MitCmd16, MitDispatchMode)>,
    grounded_hold_pose: Option<JointVec16>,
    grounded_idle_ticks: usize,
    grounded_eco_blend: f64,
    standing_entry_pose: Option<JointVec16>,
    standing_nominal_pose: Option<JointVec16>,
    standing_eco_idle_ticks: usize,
    standing_eco_blend: f64,
    standing_wheel_q_rel: [f64; 4],
    standing_wheel_prev_dq: [f64; 4],
    standing_wheel_lock_ticks: u16,
    standing_wheel_lock_active: bool,
    standing_wheel_last_us: u64,
    rl_standing: Option<RlStandingState>,
    walking_eco_idle_ticks: usize,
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
        special_moves::init_jump_trace_worker();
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
            speed_scale: DEFAULT_SPEED_SCALE,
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
            walk_entry_kp: JointVec16::zero(),
            walk_entry_kd: JointVec16::zero(),
            walk_entry_frame: 0,
            last_commanded_pose: JointVec16::zero(),
            last_commanded_kp: JointVec16::zero(),
            last_commanded_kd: JointVec16::zero(),
            last_active_mit: None,
            grounded_hold_pose: None,
            grounded_idle_ticks: 0,
            grounded_eco_blend: 0.0,
            standing_entry_pose: None,
            standing_nominal_pose: None,
            standing_eco_idle_ticks: 0,
            standing_eco_blend: 0.0,
            standing_wheel_q_rel: [0.0; 4],
            standing_wheel_prev_dq: [0.0; 4],
            standing_wheel_lock_ticks: 0,
            standing_wheel_lock_active: false,
            standing_wheel_last_us: 0,
            rl_standing: None,
            walking_eco_idle_ticks: 0,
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

    pub fn is_rl_posture_active(&self) -> bool {
        matches!(self.transition_task, Some(TransitionTask::RlPosture { .. }))
    }

    pub fn is_rl_standing_active(&self) -> bool {
        self.rl_standing.is_some()
    }

    pub(super) fn clear_standing_eco_state(&mut self) {
        self.standing_entry_pose = None;
        self.standing_nominal_pose = None;
        self.standing_eco_idle_ticks = 0;
        self.standing_eco_blend = 0.0;
        self.clear_standing_wheel_lock();
    }

    pub(super) fn clear_standing_wheel_lock(&mut self) {
        self.standing_wheel_q_rel = [0.0; 4];
        self.standing_wheel_prev_dq = [0.0; 4];
        self.standing_wheel_lock_ticks = 0;
        self.standing_wheel_lock_active = false;
        self.standing_wheel_last_us = 0;
    }

    pub(super) fn clear_rl_standing_state(&mut self) {
        self.rl_standing = None;
        self.walking_eco_idle_ticks = 0;
    }

    pub(super) fn clear_grounded_eco_state(&mut self) {
        self.grounded_idle_ticks = 0;
        self.grounded_eco_blend = 0.0;
    }

    pub(super) fn standing_handover_pose(&self) -> JointVec16 {
        if self.rl_standing.is_some() && self.has_proprio {
            return self.latest_proprio.positions().discard_wheels();
        }
        self.standing_nominal_pose
            .unwrap_or(self.last_commanded_pose)
            .discard_wheels()
    }

    pub fn rt_shm_flags(&self) -> (FsmState, ControlOwner, bool, bool) {
        (
            self.fsm,
            self.arbiter.owner(),
            self.safety.motor_output_enabled(),
            self.safety.latched_fault().is_some(),
        )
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
            dock_height_m: self.height.dock_m,
            estimated_height_m: self.height.estimated_m,
            rate_mps: self.height.rate_mps,
        }
    }

    pub(super) fn update_body_height_estimate(&mut self, proprio: &ProprioFrame) {
        if !self.height.supported {
            self.height.update_estimated_height(None);
            return;
        }
        let legs_ok = proprio.imu.online
            && proprio.joints[..WHEEL_START_INDEX]
                .iter()
                .all(|j| j.online && j.q.is_finite());
        if !legs_ok {
            self.height.update_estimated_height(None);
            return;
        }
        let q12: [f64; 12] = std::array::from_fn(|k| proprio.joints[k].q);
        let est = estimate_body_height_m(&q12, proprio.imu.projected_gravity);
        self.height.update_estimated_height(est);
    }

    pub(super) fn is_height_physically_at_dock(&self, dock_h: f64) -> bool {
        if !self.has_proprio {
            return true;
        }
        self.height
            .estimated_m
            .is_some_and(|est| (est - dock_h).abs() <= HEIGHT_DOCK_ACTUAL_TOL_M)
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
        self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, self.speed_mode);
        Ok(self.body_height_status())
    }

    pub fn recovery_status(&self) -> RecoverySnapshot {
        let is_fallen = self.has_proprio
            && self.latest_proprio.imu.online
            && self.latest_proprio.imu.projected_gravity[2].is_finite()
            && (-self.latest_proprio.imu.projected_gravity[2]) < 0.65;
        let grounded_or_fallen = self.fsm == FsmState::Grounded || is_fallen;
        let grounded_free = !self.shutting_down
            && grounded_or_fallen
            && self.arbiter.owner() != ControlOwner::Yunzhuo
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
            Some(TransitionTask::RlPosture {
                clip_name,
                target_is_sit,
                pending_sit_down,
                ..
            }) => {
                if *target_is_sit || *pending_sit_down {
                    (BodyTransitionKind::SitDown, clip_name.clone())
                } else if clip_name.contains("sit_to_") {
                    (BodyTransitionKind::StandUp, clip_name.clone())
                } else {
                    (BodyTransitionKind::Gesture, clip_name.clone())
                }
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

    pub(super) fn active_policy_is_all_elbow(&self) -> bool {
        self.policies
            .active()
            .is_some_and(|p| is_all_elbow_pose(&p.graph.manifest().kinematics.standing_pose))
    }

    pub(super) fn capture_walk_entry_gains(&self) -> (JointVec16, JointVec16) {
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
        (entry_kp, entry_kd)
    }
}

