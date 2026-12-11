use doso_core::{ControlOwner, FsmState, ProprioFrame, RemotePadState, WalkCommand};
use doso_hal::shape_signed_command;

use super::types::*;
use super::BrainEngine;
use crate::recovery::RecoveryPhase;

impl BrainEngine {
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

    pub(super) fn process_remote_pad_inputs(
        &mut self,
        _proprio: &ProprioFrame,
        pad: RemotePadState,
        now_us: u64,
    ) {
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
        let vx_rev_max = self.effective_vx_reverse_limit(lim, self.speed_mode);
        let pad_vx = if pad.active {
            let axis_max = if pad.ly < 0.0 { vx_rev_max } else { vx_max };
            shape_signed_command(pad.ly, 0.10, lim.forward_min, axis_max)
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
                        && matches!(
                            self.transition_task,
                            Some(TransitionTask::Gesture(_) | TransitionTask::AllPose { .. })
                        ))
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
                                    | TransitionTask::RlPosture { .. }
                                    | TransitionTask::AllPose { .. }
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
                        let entry_pose = self.standing_handover_pose();
                        let (entry_kp, entry_kd) = self.capture_walk_entry_gains();
                        if let Some(pkg) = self.policies.active_mut() {
                            pkg.reset();
                            pkg.seed_previous_target(entry_pose);
                        }
                        self.walk_entry_pose = entry_pose;
                        self.walk_entry_kp = entry_kp;
                        self.walk_entry_kd = entry_kd;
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
    }
}
