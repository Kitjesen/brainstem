use anyhow::{bail, Result};
use doso_core::{
    FsmState, JointVec16, MitCmd16, ProprioFrame, WalkCommand, NUM_JOINTS, WHEEL_START_INDEX,
};
use doso_safety::SafetyGate;

use super::types::*;
use super::BrainEngine;
use crate::recovery::{generate_session_token, RecoveryPhase};
use crate::stance_transition::{has_any_elbow_rear_calf, is_all_elbow_pose, StanceDirection};

impl BrainEngine {
    pub(super) fn validate_enable_proprio_at(&self, now_us: Option<u64>) -> Result<()> {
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

    pub(super) fn enable_motors_internal(&mut self, now_us: Option<u64>) -> Result<()> {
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
        if grounded_free {
            if self.arbiter.owner() != doso_core::ControlOwner::None {
                self.arbiter.force_revoke();
            }
            if self.safety.motor_output_enabled() || self.fsm != FsmState::Grounded {
                let _ = self.disable_motors(false);
            }
        }
        self.recovery.enter(op_id, grounded_free, now_us)
    }

    pub fn recovery_enable_motors(&mut self, token: &str, now_us: u64) -> Result<()> {
        if !self.recovery.selected() {
            bail!("Recovery.Enable requires active Recovery session");
        }
        self.recovery.authorize_for_enable(token, now_us)?;
        self.validate_enable_proprio_at(Some(now_us))?;
        let pos = self.latest_proprio.positions();
        let rec_supports_allpose = self
            .recovery
            .policy_name()
            .and_then(|n| self.policies.get(n))
            .is_some_and(|p| p.graph.manifest().capabilities.all_pose.is_some());
        if has_any_elbow_rear_calf(&pos.0) && !rec_supports_allpose {
            bail!(
                "Recovery.Enable refused: rear calves are on All-Elbow branch (RR_calf={:.2}, RL_calf={:.2}); disable motors and return rear legs to X-zero before recovery",
                pos.0[8],
                pos.0[11]
            );
        }
        let active_is_elbow = self
            .policies
            .active()
            .is_some_and(|p| is_all_elbow_pose(&p.graph.manifest().kinematics.standing_pose));
        self.recovery
            .set_target_elbow(rec_supports_allpose && (active_is_elbow || is_all_elbow_pose(&pos.0)));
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
            let already_elbow = is_all_elbow_pose(&hold_pose.0);
            if target_elbow != already_elbow {
                let active_name = self.policies.active_name().to_string();
                let dir = if target_elbow {
                    StanceDirection::XToElbow
                } else {
                    StanceDirection::ElbowToX
                };
                self.begin_stance_flip(
                    active_name,
                    dir,
                    hold_pose,
                    stand_kp,
                    stand_kd,
                    false,
                );
                tracing::info!(
                    direction = dir.label(),
                    "Recovery exited cleanly from Standing -> chaining StanceFlip to match active profile"
                );
            } else {
                self.clear_rl_standing_state();
                self.clear_standing_eco_state();
                if self.height.supported {
                    self.height.anchor_height(self.height.max_m);
                    self.height.start_handover(hold_pose, stand_kp, stand_kd);
                }
                self.fsm = FsmState::Standing;
                tracing::info!(
                    already_elbow,
                    "Recovery exited cleanly from Standing -> handed over directly to Standing"
                );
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

    pub(super) fn external_enable_motors_internal(&mut self, now_us: Option<u64>) -> Result<()> {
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

    pub(super) fn dispatch_mit_checked(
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

    pub(super) fn on_safety_dispatch_trip(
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

    pub(super) fn dispatch_controlled_fault_sit_checked(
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

    pub(super) fn dispatch_sit_path_checked(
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

    pub(super) fn dispatch_protective_damp_checked(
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

    pub(super) fn dispatch_gesture_checked(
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

}
