use doso_core::{
    FsmState, JointVec16, MitCmd16, MitTarget, ProprioFrame, RemotePadState, WalkCommand,
    NUM_JOINTS, WHEEL_START_INDEX,
};
use doso_policy::PolicyEvalContext;

use super::types::*;
use super::BrainEngine;
use crate::handover::blend_walk_entry;
use crate::recovery::RecoveryPhase;
use crate::stance_transition::{
    is_all_elbow_pose, leg12_to_joint16, static_sagittal_gravity_ff_torques,
    static_standing_pose_with_ff, E_POSE, Q_MAX, Q_MIN,
};

impl BrainEngine {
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

    pub(super) fn step_with_inputs(
        &mut self,
        mut proprio: ProprioFrame,
        pad: RemotePadState,
        now_us: u64,
        is_policy_tick: bool,
    ) {
        self.process_online_overvoltage_recovery(&mut proprio, now_us);
        self.record_proprio(proprio);
        self.update_body_height_estimate(&proprio);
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

        self.process_remote_pad_inputs(&proprio, pad, now_us);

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
        if let Some(TransitionTask::RlPosture {
            wheel_q_rel,
            prev_wheel_dq,
            last_tick_us,
            last_imu_ts_us,
            gyro_gravity,
            prev_gyro_rad_s,
            gyro_low_rate_hold_s,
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
        }
        if let Some(st) = &mut self.rl_standing {
            let dt_s = if st.last_tick_us > 0 {
                ((now_us.saturating_sub(st.last_tick_us)) as f64 * 1e-6).clamp(0.0, 0.02)
            } else {
                0.0
            };
            st.last_tick_us = now_us;
            if dt_s > 0.0 {
                for w in 0..4 {
                    let dq_raw = proprio.joints[WHEEL_START_INDEX + w].dq;
                    let dq = if dq_raw.is_finite() { dq_raw } else { 0.0 };
                    st.wheel_q_rel[w] += 0.5 * (st.prev_wheel_dq[w] + dq) * dt_s;
                    st.prev_wheel_dq[w] = dq;
                }
                if proprio.imu.online && proprio.imu.timestamp_us > st.last_imu_ts_us {
                    let imu_dt_s = if st.last_imu_ts_us == 0 {
                        dt_s
                    } else {
                        ((proprio.imu.timestamp_us - st.last_imu_ts_us) as f64 * 1e-6)
                            .clamp(0.0, 0.05)
                    };
                    let g_now: [f64; 3] = std::array::from_fn(|k| {
                        let v = proprio.imu.gyro_rad_s[k];
                        if v.is_finite() { v } else { 0.0 }
                    });
                    st.gyro_gravity = doso_policy::step_gyro_gravity(
                        st.gyro_gravity,
                        st.prev_gyro_rad_s,
                        g_now,
                        proprio.imu.projected_gravity,
                        imu_dt_s,
                        &mut st.gyro_low_rate_hold_s,
                    );
                    st.prev_gyro_rad_s = g_now;
                    st.last_imu_ts_us = proprio.imu.timestamp_us;
                }
            }
        }
        if self.fsm == FsmState::Standing
            && self.standing_wheel_lock_active
            && self.rl_standing.is_none()
            && !self.height.supported
        {
            let dt_s = if self.standing_wheel_last_us > 0 {
                ((now_us.saturating_sub(self.standing_wheel_last_us)) as f64 * 1e-6)
                    .clamp(0.0, 0.02)
            } else {
                0.0
            };
            self.standing_wheel_last_us = now_us;
            if dt_s > 0.0 {
                for w in 0..4 {
                    let dq_raw = proprio.joints[WHEEL_START_INDEX + w].dq;
                    let dq = if dq_raw.is_finite() { dq_raw } else { 0.0 };
                    self.standing_wheel_q_rel[w] = (self.standing_wheel_q_rel[w]
                        + 0.5 * (self.standing_wheel_prev_dq[w] + dq) * dt_s)
                        .clamp(
                            -STANDING_WHEEL_LOCK_RELATCH_RAD,
                            STANDING_WHEEL_LOCK_RELATCH_RAD,
                        );
                    self.standing_wheel_prev_dq[w] = dq;
                }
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
                if let Some(TransitionTask::RlPosture {
                    step,
                    in_blend: false,
                    wheel_q_rel,
                    wheel_q_des,
                    wheel_virtual_kp,
                    wheel_kd,
                    ..
                }) = &self.transition_task
                {
                    if *step > 0 {
                        if let Some((mut cmd, mode)) = self.last_active_mit {
                            let wheel_q_rel = *wheel_q_rel;
                            let wheel_q_des = *wheel_q_des;
                            let wheel_virtual_kp = *wheel_virtual_kp;
                            let wheel_kd = *wheel_kd;
                            for w in 0..4 {
                                let kd_w = wheel_kd[w].max(1e-3);
                                let dq_cmd = (wheel_virtual_kp * (wheel_q_des[w] - wheel_q_rel[w])
                                    / kd_w)
                                    .clamp(-44.0, 44.0);
                                cmd.0[WHEEL_START_INDEX + w] =
                                    MitTarget::wheel_vel(dq_cmd, wheel_kd[w]);
                            }
                            let leg_bounds = match mode {
                                MitDispatchMode::Normal { leg_bounds } => leg_bounds,
                                _ => None,
                            };
                            let b_ref = leg_bounds.as_ref().map(|(lo, hi)| (lo, hi));
                            let _ = self.dispatch_mit_checked(&proprio, now_us, b_ref, &cmd);
                        }
                        return;
                    }
                }
                if let Some(st) = &self.rl_standing {
                    if st.step > 0 {
                        if let Some((mut cmd, mode)) = self.last_active_mit {
                            let wheel_q_rel = st.wheel_q_rel;
                            let wheel_q_des = st.wheel_q_des;
                            let wheel_virtual_kp = st.wheel_virtual_kp;
                            let wheel_kd = st.wheel_kd;
                            for w in 0..4 {
                                let kd_w = wheel_kd[w].max(1e-3);
                                let dq_cmd = (wheel_virtual_kp * (wheel_q_des[w] - wheel_q_rel[w])
                                    / kd_w)
                                    .clamp(-44.0, 44.0);
                                cmd.0[WHEEL_START_INDEX + w] =
                                    MitTarget::wheel_vel(dq_cmd, wheel_kd[w]);
                            }
                            let leg_bounds = match mode {
                                MitDispatchMode::Normal { leg_bounds } => leg_bounds,
                                _ => None,
                            };
                            let b_ref = leg_bounds.as_ref().map(|(lo, hi)| (lo, hi));
                            let _ = self.dispatch_mit_checked(&proprio, now_us, b_ref, &cmd);
                        }
                        return;
                    }
                }
                if self.fsm == FsmState::Standing
                    && self.standing_wheel_lock_active
                    && self.rl_standing.is_none()
                    && !self.height.supported
                {
                    if let Some((mut cmd, mode)) = self.last_active_mit {
                        for w in 0..4 {
                            let kd_w = cmd.0[WHEEL_START_INDEX + w].kd.max(1e-3);
                            let dq_cmd = (-STANDING_WHEEL_LOCK_VIRTUAL_KP
                                * self.standing_wheel_q_rel[w]
                                / kd_w)
                                .clamp(-STANDING_WHEEL_LOCK_MAX_DQ_CMD, STANDING_WHEEL_LOCK_MAX_DQ_CMD);
                            cmd.0[WHEEL_START_INDEX + w] =
                                MitTarget::wheel_vel(dq_cmd, cmd.0[WHEEL_START_INDEX + w].kd);
                        }
                        let leg_bounds = match mode {
                            MitDispatchMode::Normal { leg_bounds } => leg_bounds,
                            _ => None,
                        };
                        let b_ref = leg_bounds.as_ref().map(|(lo, hi)| (lo, hi));
                        let _ = self.dispatch_mit_checked(&proprio, now_us, b_ref, &cmd);
                    }
                    return;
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

        if self.fsm != FsmState::Standing {
            self.clear_standing_eco_state();
        }
        if self.fsm != FsmState::Standing && self.fsm != FsmState::Walking {
            self.clear_rl_standing_state();
        }
        if self.fsm != FsmState::Walking {
            self.walking_eco_idle_ticks = 0;
        }
        if self.fsm != FsmState::Grounded {
            self.clear_grounded_eco_state();
        }

        match self.fsm {
            FsmState::Grounded => {
                if self.safety.motor_output_enabled() {
                    if self.grounded_hold_pose.is_none()
                        && proprio.online_mask() == 0xFFFF
                        && proprio.imu.online
                    {
                        let hold = proprio.positions().discard_wheels();
                        self.grounded_hold_pose = Some(hold);
                        self.clear_grounded_eco_state();
                        tracing::info!(
                            thigh = format_args!(
                                "[{:.3},{:.3},{:.3},{:.3}]",
                                hold.0[1], hold.0[4], hold.0[7], hold.0[10]
                            ),
                            "Grounded hold latched: 12 leg joints fixed, wheel targets zero"
                        );
                    }
                    if let Some(hold) = self.grounded_hold_pose {
                        let online_full = proprio.online_mask() == 0xFFFF && proprio.imu.online;
                        let max_leg_dq = proprio.joints[..WHEEL_START_INDEX]
                            .iter()
                            .map(|j| if j.dq.is_finite() { j.dq.abs() } else { 99.0 })
                            .fold(0.0_f64, f64::max);
                        let max_gyro = proprio
                            .imu
                            .gyro_rad_s
                            .iter()
                            .map(|&g| if g.is_finite() { g.abs() } else { 99.0 })
                            .fold(0.0_f64, f64::max);
                        if !online_full
                            || max_leg_dq > GROUNDED_IDLE_WAKE_LEG_DQ_MAX
                            || max_gyro > GROUNDED_IDLE_WAKE_GYRO_MAX
                        {
                            self.clear_grounded_eco_state();
                        } else if Self::is_proprio_stationary(&proprio) {
                            self.grounded_idle_ticks =
                                self.grounded_idle_ticks.saturating_add(1);
                            if self.grounded_idle_ticks >= GROUNDED_IDLE_UNLOAD_DELAY_TICKS {
                                let step = 1.0 / GROUNDED_IDLE_UNLOAD_RAMP_TICKS as f64;
                                self.grounded_eco_blend =
                                    (self.grounded_eco_blend + step).min(1.0);
                            }
                        } else if self.grounded_eco_blend == 0.0 {
                            self.grounded_idle_ticks = 0;
                        }

                        let u = self.grounded_eco_blend;
                        let s = u * u * (3.0 - 2.0 * u);
                        let mut pose = hold;
                        let mut kp = stand_kp;
                        let mut kd = stand_kd;
                        if s > 0.0 {
                            for k in 0..WHEEL_START_INDEX {
                                let q_m = proprio.joints[k].q;
                                let q_settled = if q_m.is_finite() {
                                    q_m.clamp(
                                        hold.0[k] - GROUNDED_IDLE_DRIFT_CLAMP_RAD,
                                        hold.0[k] + GROUNDED_IDLE_DRIFT_CLAMP_RAD,
                                    )
                                } else {
                                    hold.0[k]
                                };
                                pose.0[k] = hold.0[k] + s * (q_settled - hold.0[k]);
                                kp.0[k] = stand_kp.0[k] + s * (GROUNDED_IDLE_LEG_KP - stand_kp.0[k]);
                                kd.0[k] = stand_kd.0[k] + s * (GROUNDED_IDLE_LEG_KD - stand_kd.0[k]);
                            }
                            for w in WHEEL_START_INDEX..NUM_JOINTS {
                                pose.0[w] = 0.0;
                                kp.0[w] = 0.0;
                                kd.0[w] =
                                    stand_kd.0[w] + s * (GROUNDED_IDLE_WHEEL_KD - stand_kd.0[w]);
                            }
                        }
                        self.last_commanded_pose = pose;
                        let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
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
                    self.clear_grounded_eco_state();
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
                self.step_transition_task(
                    &proprio,
                    now_us,
                    prev_action,
                    bh_cmd,
                    stand_kp,
                    stand_kd,
                    infer_kp,
                    infer_kd,
                );
            }
            FsmState::Standing => {
                self.step_standing(
                    &proprio,
                    now_us,
                    prev_action,
                    bh_cmd,
                    stand_kp,
                    stand_kd,
                    infer_kp,
                    infer_kd,
                );
            }
            FsmState::Walking => {
                self.step_walking(
                    &proprio,
                    now_us,
                    prev_action,
                    bh_cmd,
                    stand_kp,
                    stand_kd,
                    infer_kp,
                    infer_kd,
                );
            }
            FsmState::External | FsmState::Recovery => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_standing(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        prev_action: JointVec16,
        bh_cmd: f64,
        stand_kp: JointVec16,
        stand_kd: JointVec16,
        infer_kp: JointVec16,
        infer_kd: JointVec16,
    ) {
        // Keep policy history warm while holding standing pose (or running height policy if active and upright!)
        let upright_for_height = !self.has_proprio
            || (proprio.imu.online
                && proprio.imu.projected_gravity[2].is_finite()
                && (-proprio.imu.projected_gravity[2]) >= 0.50);
        if self.height.supported && upright_for_height {
            self.clear_standing_eco_state();
            self.clear_rl_standing_state();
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
        // Full-RL continuous eco-standing (`09_stand_x_eco` / `10_stand_elbow_eco`) when available.
        if self.rl_standing.is_some() || self.try_enter_rl_standing(proprio) {
            self.clear_standing_wheel_lock();
            if self.step_rl_standing_tick(proprio, now_us, prev_action) {
                return;
            }
        }

        let entry_pose = *self
            .standing_entry_pose
            .get_or_insert_with(|| self.last_commanded_pose.discard_wheels());
        let nominal_pose = *self.standing_nominal_pose.get_or_insert_with(|| {
            if is_all_elbow_pose(&entry_pose.0) {
                let kp12: [f64; 12] = std::array::from_fn(|k| stand_kp.0[k]);
                let e_ff = static_standing_pose_with_ff(&E_POSE, &kp12);
                let already_ff = (0..12).all(|k| (entry_pose.0[k] - e_ff.0[k]).abs() < 0.03);
                if already_ff {
                    return leg12_to_joint16(&E_POSE);
                }
            }
            entry_pose
        });

        let online_full =
            self.has_proprio && proprio.online_mask() == 0xFFFF && proprio.imu.online;
        let uc = -proprio.imu.projected_gravity[2];
        let max_gyro = proprio
            .imu
            .gyro_rad_s
            .iter()
            .map(|&g| if g.is_finite() { g.abs() } else { 99.0 })
            .fold(0.0_f64, f64::max);
        let max_leg_dq = proprio.joints[..WHEEL_START_INDEX]
            .iter()
            .map(|j| if j.dq.is_finite() { j.dq.abs() } else { 99.0 })
            .fold(0.0_f64, f64::max);
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .map(|j| if j.dq.is_finite() { j.dq.abs() } else { 99.0 })
            .fold(0.0_f64, f64::max);
        let max_q_err = (0..WHEEL_START_INDEX)
            .map(|k| {
                let qm = proprio.joints[k].q;
                if qm.is_finite() {
                    (qm - nominal_pose.0[k]).abs()
                } else {
                    99.0
                }
            })
            .fold(0.0_f64, f64::max);

        // 1-tick instant stiff wake-up on tilt, push, angular velocity, or sensor drop.
        let disturbed = !online_full
            || !uc.is_finite()
            || uc < STANDING_ECO_WAKE_UPRIGHT_COS
            || max_gyro > STANDING_ECO_WAKE_GYRO_MAX
            || (self.standing_eco_blend > 0.0 && max_q_err > STANDING_ECO_WAKE_Q_ERR_RAD);

        if disturbed {
            self.standing_eco_idle_ticks = 0;
            self.standing_eco_blend = 0.0;
            self.clear_standing_wheel_lock();
        } else {
            if !self.standing_wheel_lock_active {
                if max_wheel_dq <= STANDING_WHEEL_LOCK_MAX_DQ_RAD_S {
                    self.standing_wheel_lock_ticks =
                        self.standing_wheel_lock_ticks.saturating_add(1);
                    if self.standing_wheel_lock_ticks >= STANDING_WHEEL_LOCK_IDLE_TICKS {
                        self.standing_wheel_lock_active = true;
                        self.standing_wheel_q_rel = [0.0; 4];
                        self.standing_wheel_prev_dq = std::array::from_fn(|w| {
                            let dq = proprio.joints[WHEEL_START_INDEX + w].dq;
                            if dq.is_finite() { dq } else { 0.0 }
                        });
                        self.standing_wheel_last_us = now_us;
                    }
                } else {
                    self.standing_wheel_lock_ticks = 0;
                }
            }
            if uc >= STANDING_ECO_IDLE_UPRIGHT_COS
                && max_gyro <= STANDING_ECO_IDLE_GYRO_MAX
                && max_leg_dq <= STANDING_ECO_IDLE_LEG_DQ_MAX
            {
                self.standing_eco_idle_ticks = self.standing_eco_idle_ticks.saturating_add(1);
                if self.standing_eco_idle_ticks >= STANDING_ECO_IDLE_TICKS {
                    let step = 1.0 / STANDING_ECO_RAMP_TICKS as f64;
                    self.standing_eco_blend = (self.standing_eco_blend + step).min(1.0);
                }
            } else if self.standing_eco_blend == 0.0 {
                self.standing_eco_idle_ticks = 0;
            }
        }

        let u = self.standing_eco_blend;
        let s = u * u * (3.0 - 2.0 * u);
        let (pose, kp, kd) = if s > 0.0 {
            let is_elbow = is_all_elbow_pose(&nominal_pose.0);
            let kp_floor = if is_elbow {
                STANDING_ECO_KP_MIN_ELBOW
            } else {
                STANDING_ECO_KP_MIN_X
            };
            let mut q_eq = [0.0; 12];
            for k in 0..12 {
                if k % 3 == 0 {
                    // Gently relax hip lateral-squeeze torque toward settled tire footprint.
                    let qm = proprio.joints[k].q;
                    q_eq[k] = if qm.is_finite() {
                        qm.clamp(
                            nominal_pose.0[k] - STANDING_ECO_HIP_RELAX_MAX_RAD,
                            nominal_pose.0[k] + STANDING_ECO_HIP_RELAX_MAX_RAD,
                        )
                    } else {
                        nominal_pose.0[k]
                    };
                } else {
                    q_eq[k] = nominal_pose.0[k];
                }
            }
            let tau_ff = static_sagittal_gravity_ff_torques(&q_eq);
            let mut cmd_pose = entry_pose;
            let mut cmd_kp = stand_kp;
            let mut cmd_kd = stand_kd;
            for k in 0..WHEEL_START_INDEX {
                let target_kp = (stand_kp.0[k] * STANDING_ECO_KP_SCALE)
                    .max(kp_floor)
                    .min(stand_kp.0[k]);
                let target_kd = (stand_kd.0[k] * STANDING_ECO_KD_SCALE).min(stand_kd.0[k]);
                let kp_eff = stand_kp.0[k] + s * (target_kp - stand_kp.0[k]);
                let kd_eff = stand_kd.0[k] + s * (target_kd - stand_kd.0[k]);
                let ff_rad = if kp_eff > 1.0 { tau_ff[k] / kp_eff } else { 0.0 };
                let q_eco_cmd = (q_eq[k] + ff_rad).clamp(Q_MIN[k], Q_MAX[k]);
                cmd_pose.0[k] = entry_pose.0[k] + s * (q_eco_cmd - entry_pose.0[k]);
                cmd_kp.0[k] = kp_eff;
                cmd_kd.0[k] = kd_eff;
            }
            (cmd_pose.discard_wheels(), cmd_kp.discard_wheels(), cmd_kd)
        } else {
            (entry_pose, stand_kp, stand_kd)
        };

        self.last_commanded_pose = pose;
        let mut cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
        if self.standing_wheel_lock_active {
            for w in 0..4 {
                let kd_w = kd.0[WHEEL_START_INDEX + w].max(1e-3);
                let dq_cmd = (-STANDING_WHEEL_LOCK_VIRTUAL_KP * self.standing_wheel_q_rel[w] / kd_w)
                    .clamp(-STANDING_WHEEL_LOCK_MAX_DQ_CMD, STANDING_WHEEL_LOCK_MAX_DQ_CMD);
                cmd.0[WHEEL_START_INDEX + w] =
                    MitTarget::wheel_vel(dq_cmd, kd.0[WHEEL_START_INDEX + w]);
            }
        }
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
    }

    /// Executes one 50Hz closed-loop RL eco-standing tick (`09_stand_x_eco` / `10_stand_elbow_eco`).
    /// Returns `true` if handled, or `false` if dropped back to fallback PD/Walking.
    fn step_rl_standing_tick(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        prev_action: JointVec16,
    ) -> bool {
        let uc = -proprio.imu.projected_gravity[2];
        if proprio.online_mask() != 0xFFFF
            || !proprio.imu.online
            || !uc.is_finite()
            || uc < SMOOTH_SIT_MIN_UPRIGHT_COS
        {
            self.rl_standing = None;
            return false;
        }
        let Some(mut st) = self.rl_standing.take() else {
            return false;
        };
        let mut proprio_for_policy = *proprio;
        for (w, val) in st.wheel_q_rel.iter().enumerate() {
            proprio_for_policy.joints[WHEEL_START_INDEX + w].q = *val;
        }
        let frame_idx = st.step.min(st.hold_frame) as u64;
        let ctx = PolicyEvalContext::from_proprio(
            &proprio_for_policy,
            WalkCommand::default(),
            0.0,
            false,
        )
        .with_gyro_gravity(st.gyro_gravity)
        .with_motion_frame(frame_idx)
        .with_motion_clip_idx(st.clip_idx);

        type StandStepData = anyhow::Result<(
            JointVec16,
            JointVec16,
            JointVec16,
            JointBounds,
            Vec<f64>,
        )>;
        let step_data: Option<StandStepData> =
            self.policies.get_mut(st.policy_name.as_str()).map(|pkg| {
                let manifest = pkg.graph.manifest();
                let post_kp = JointVec16(manifest.gains.infer_kp);
                let post_kd = JointVec16(manifest.gains.infer_kd);
                let bounds = (
                    manifest.action_decode.lower_limits,
                    manifest.action_decode.upper_limits,
                );
                pkg.step(&ctx).map(|out| {
                    let obs = pkg.graph.packed_input_f64(0).to_vec();
                    (out.target_action, post_kp, post_kd, bounds, obs)
                })
            });

        match step_data {
            Some(Ok((target_action, post_kp, post_kd, bounds, obs_vec))) => {
                st.infer_err_streak = 0;
                let mut cmd = MitCmd16::default();
                for i in 0..WHEEL_START_INDEX {
                    cmd.0[i] = MitTarget::leg_pd(target_action.0[i], post_kp.0[i], post_kd.0[i]);
                }
                for w in 0..4 {
                    let q_des = target_action.0[WHEEL_START_INDEX + w];
                    st.wheel_q_des[w] = q_des;
                    let kd_w = st.wheel_kd[w].max(1e-3);
                    let dq_cmd = (st.wheel_virtual_kp * (q_des - st.wheel_q_rel[w]) / kd_w)
                        .clamp(-44.0, 44.0);
                    cmd.0[WHEEL_START_INDEX + w] = MitTarget::wheel_vel(dq_cmd, st.wheel_kd[w]);
                }
                let (pose_vec, kp_vec, kd_vec) = Self::extract_cmd_vectors(&cmd);
                self.last_commanded_pose = pose_vec;
                if self
                    .dispatch_mit_checked(
                        proprio,
                        now_us,
                        Some((&bounds.0, &bounds.1)),
                        &cmd,
                    )
                    .is_ok()
                {
                    st.step = st.step.saturating_add(1).min(st.hold_frame);
                    self.rl_standing = Some(st);
                }
                self.record_history(
                    now_us,
                    proprio,
                    prev_action,
                    pose_vec,
                    kp_vec,
                    kd_vec,
                    obs_vec,
                );
                true
            }
            Some(Err(err)) => {
                st.infer_err_streak = st.infer_err_streak.saturating_add(1);
                tracing::warn!(
                    policy = %st.policy_name,
                    clip = %st.clip_name,
                    error = %err,
                    streak = st.infer_err_streak,
                    "RL eco-standing inference failed"
                );
                if st.infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT {
                    let hold_pose = self.last_commanded_pose.discard_wheels();
                    let hold_kp = self.last_commanded_kp.discard_wheels();
                    let hold_kd = self.last_commanded_kd;
                    let hold_cmd = MitCmd16::from_action_and_gains(&hold_pose, &hold_kp, &hold_kd);
                    if self
                        .dispatch_mit_checked(proprio, now_us, None, &hold_cmd)
                        .is_ok()
                    {
                        self.rl_standing = Some(st);
                    }
                    self.record_history(
                        now_us,
                        proprio,
                        prev_action,
                        hold_pose,
                        hold_kp,
                        hold_kd,
                        Vec::new(),
                    );
                    true
                } else {
                    // Sustained error: drop cleanly to fallback Standing PD without slamming.
                    self.last_commanded_pose = proprio.positions().discard_wheels();
                    false
                }
            }
            None => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_walking(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
        prev_action: JointVec16,
        bh_cmd: f64,
        stand_kp: JointVec16,
        stand_kd: JointVec16,
        infer_kp: JointVec16,
        infer_kd: JointVec16,
    ) {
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

        // (0,0,0) Walking auto-eco-standing: after 1.5s stationary upright with posture eco-stand clips,
        // delegate to closed-loop RL eco-standing (cutting heat by ~60-75% & locking wheels on slopes).
        // Any non-zero command, handstand, broadjump, or tilt wakes locomotion RL in 1 tick!
        let can_eco_idle = self.walk_cmd.is_zero()
            && self.ramped_walk_cmd.is_zero()
            && !self.handstand_cmd
            && !self.is_broadjump_active()
            && !self.height.supported
            && !self.force_wheel_stop
            && self.posture_policy_name().is_some();
        let uc_walk = -proprio.imu.projected_gravity[2];
        let max_whl_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .map(|j| if j.dq.is_finite() { j.dq.abs() } else { 99.0 })
            .fold(0.0_f64, f64::max);
        let max_gyro_walk = proprio
            .imu
            .gyro_rad_s
            .iter()
            .map(|&g| if g.is_finite() { g.abs() } else { 99.0 })
            .fold(0.0_f64, f64::max);

        if can_eco_idle
            && proprio.online_mask() == 0xFFFF
            && proprio.imu.online
            && uc_walk.is_finite()
        {
            if self.rl_standing.is_some() {
                if uc_walk >= WALKING_ECO_WAKE_UPRIGHT_COS
                    && self.step_rl_standing_tick(proprio, now_us, prev_action)
                {
                    return;
                }
                // Severe disturbance or failure -> instant 1-tick wake back to locomotion RL!
                self.rl_standing = None;
                self.walking_eco_idle_ticks = 0;
                let wake_pose = proprio.positions().discard_wheels();
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                    pkg.seed_previous_target(wake_pose);
                }
                self.walk_entry_pose = wake_pose;
                self.walk_entry_kp = self.last_commanded_kp.discard_wheels();
                self.walk_entry_kd = self.last_commanded_kd;
                self.walk_entry_frame = 0;
            } else if uc_walk >= WALKING_ECO_IDLE_UPRIGHT_COS
                && max_whl_dq <= WALKING_ECO_IDLE_WHEEL_MAX_RAD_S
                && max_gyro_walk <= WALKING_ECO_IDLE_GYRO_MAX_RAD_S
            {
                self.walking_eco_idle_ticks = self.walking_eco_idle_ticks.saturating_add(1);
                if self.walking_eco_idle_ticks >= WALKING_ECO_IDLE_TICKS
                    && self.try_enter_rl_standing(proprio)
                    && self.step_rl_standing_tick(proprio, now_us, prev_action)
                {
                    return;
                }
            } else {
                self.walking_eco_idle_ticks = 0;
            }
        } else {
            self.walking_eco_idle_ticks = 0;
            if self.rl_standing.take().is_some() {
                // 1-tick seamless wake-up from RL eco-standing back into active locomotion RL!
                let wake_pose = proprio.positions().discard_wheels();
                if let Some(pkg) = self.policies.active_mut() {
                    pkg.reset();
                    pkg.seed_previous_target(wake_pose);
                }
                self.walk_entry_pose = wake_pose;
                self.walk_entry_kp = self.last_commanded_kp.discard_wheels();
                self.walk_entry_kd = self.last_commanded_kd;
                self.walk_entry_frame = 0;
            }
        }

        let mut walk_cmd = if self.height.supported && self.height.velocity_envelope.is_some() {
            self.clamp_walk_for_mode(self.walk_cmd, self.speed_mode)
        } else {
            self.walk_cmd
        };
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
            let needs_walk_entry_gain_ramp = self.active_policy_is_all_elbow()
                || self.walk_entry_kp.0[..WHEEL_START_INDEX]
                    .iter()
                    .any(|&k| k > 250.0);
            let (mut pose, kp, kd) = if self.height.supported {
                self.height.apply_handover(blended, infer_kp, infer_kd)
            } else if !needs_walk_entry_gain_ramp
                || self.broadjump.active_step.is_some()
                || self.handstand_cmd
                || entry_frame >= WALK_ENTRY_BLEND_FRAMES
            {
                (blended, infer_kp, infer_kd)
            } else {
                let entry_kp = if self.walk_entry_kp.0[..WHEEL_START_INDEX]
                    .iter()
                    .any(|&k| k > 0.0)
                {
                    self.walk_entry_kp
                } else {
                    infer_kp
                };
                let entry_kd = if self.walk_entry_kd.0[..WHEEL_START_INDEX]
                    .iter()
                    .any(|&k| k > 0.0)
                {
                    self.walk_entry_kd
                } else {
                    infer_kd
                };
                (
                    blended,
                    blend_walk_entry(
                        &entry_kp,
                        &infer_kp,
                        entry_frame,
                        WALK_ENTRY_BLEND_FRAMES,
                    )
                    .discard_wheels(),
                    blend_walk_entry(
                        &entry_kd,
                        &infer_kd,
                        entry_frame,
                        WALK_ENTRY_BLEND_FRAMES,
                    ),
                )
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
}
