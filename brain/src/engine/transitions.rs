use anyhow::Result;
use doso_core::{
    FsmState, JointVec16, MitCmd16, MitTarget, ProprioFrame, WalkCommand, NUM_JOINTS,
    WHEEL_START_INDEX,
};
use doso_policy::PolicyEvalContext;

use super::types::*;
use super::BrainEngine;
use crate::gestures::GesturePose;
use crate::stance_transition::{
    crosses_rear_knee_branch, is_all_elbow_pose, is_asymmetric_rear_knee_branch, leg12_to_joint16,
    pitch_from_projected_gravity, static_standing_pose_with_ff, StanceDirection, E_POSE, X_POSE,
    X_SIT_POSE,
};

impl BrainEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn step_transition_task(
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
                                            let standing_target = if is_all_elbow_pose(
                                                &kinematics.standing_pose,
                                            ) {
                                                let q12: [f64; 12] = std::array::from_fn(|k| {
                                                    kinematics.standing_pose[k]
                                                });
                                                let kp12: [f64; 12] =
                                                    std::array::from_fn(|k| stand_kp.0[k]);
                                                static_standing_pose_with_ff(&q12, &kp12)
                                            } else {
                                                JointVec16(kinematics.standing_pose)
                                                    .discard_wheels()
                                            };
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
                                let active_name = self.policies.active_name().to_string();
                                if is_all_elbow_pose(&sit_start.0)
                                    || is_all_elbow_pose(&pose.0)
                                {
                                    if !self.try_begin_rl_posture(
                                        "07_elbow_to_sit",
                                        active_name.clone(),
                                        None,
                                        false,
                                    ) {
                                        self.begin_stance_flip(
                                            active_name,
                                            StanceDirection::ElbowToX,
                                            pose,
                                            stand_kp,
                                            stand_kd,
                                            true,
                                        );
                                    }
                                } else {
                                    let rl_sit_clip = Self::select_rl_x_to_sit_clip(&sit_start.0);
                                    if !self.try_begin_rl_posture(
                                        rl_sit_clip,
                                        active_name,
                                        None,
                                        false,
                                    ) {
                                        if let Some(kinematics) = self
                                            .policies
                                            .active()
                                            .map(|pkg| pkg.graph.manifest().kinematics.clone())
                                        {
                                            let sit_target =
                                                JointVec16(kinematics.sitting_pose).discard_wheels();
                                            self.begin_sit_down_from(
                                                sit_start,
                                                sit_target,
                                                kinematics.sit_down_counts,
                                            );
                                        } else {
                                            self.fsm = FsmState::Standing;
                                        }
                                    }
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
                        let mut proprio_for_policy = *proprio;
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
                TransitionTask::RlPosture {
                    policy_name,
                    clip_name,
                    clip_idx,
                    step,
                    total_policy_steps,
                    target_is_sit,
                    target_is_elbow,
                    target_profile,
                    pending_chain_clip,
                    pending_sit_down,
                    in_blend,
                    blend_step,
                    blend_total,
                    blend_entry_pose,
                    blend_entry_kp,
                    blend_entry_kd,
                    blend_target_pose,
                    wheel_q_rel,
                    prev_wheel_dq,
                    wheel_q_des,
                    wheel_virtual_kp,
                    wheel_kd,
                    infer_err_streak,
                    gyro_gravity,
                    prev_gyro_rad_s,
                    gyro_low_rate_hold_s,
                    ..
                } => {
                    if !*in_blend {
                        type PostureStepData = Result<(
                            JointVec16,
                            JointVec16,
                            JointVec16,
                            JointBounds,
                            Vec<f64>,
                        )>;
                        let mut step_data: Option<PostureStepData> = None;
                        let mut proprio_for_policy = *proprio;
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
                        )
                        .with_motion_clip_idx(*clip_idx);
                        if let Some(pkg) = self.policies.get_mut(policy_name.as_str()) {
                            let manifest = pkg.graph.manifest();
                            let post_kp = JointVec16(manifest.gains.infer_kp);
                            let post_kd = JointVec16(manifest.gains.infer_kd);
                            let bounds = (
                                manifest.action_decode.lower_limits,
                                manifest.action_decode.upper_limits,
                            );
                            step_data = Some(pkg.step(&ctx).map(|out| {
                                let obs = pkg.graph.packed_input_f64(0).to_vec();
                                (out.target_action, post_kp, post_kd, bounds, obs)
                            }));
                        }
                        match step_data {
                            Some(Ok((
                                target_action,
                                post_kp,
                                post_kd,
                                bounds,
                                obs_vec,
                            ))) => {
                                *infer_err_streak = 0;
                                let mut cmd = MitCmd16::default();
                                for i in 0..WHEEL_START_INDEX {
                                    cmd.0[i] = MitTarget::leg_pd(
                                        target_action.0[i],
                                        post_kp.0[i],
                                        post_kd.0[i],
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
                                if self
                                    .dispatch_mit_checked(
                                        &proprio,
                                        now_us,
                                        Some((&bounds.0, &bounds.1)),
                                        &cmd,
                                    )
                                    .is_ok()
                                {
                                    self.maybe_log_trace10(&proprio, &pose_vec, &kp_vec, &kd_vec);
                                    *step = (*step + 1).min(*total_policy_steps);
                                    if *step >= *total_policy_steps {
                                        let want_sit = *pending_sit_down;
                                        let end_is_sit = *target_is_sit;
                                        let end_is_elbow = *target_is_elbow;
                                        let done_profile = target_profile.clone();
                                        if let Some(next_clip) = pending_chain_clip.take() {
                                            if !self.try_begin_rl_posture(
                                                &next_clip,
                                                done_profile,
                                                None,
                                                want_sit,
                                            ) {
                                                *in_blend = true;
                                                *blend_step = 0;
                                                *blend_entry_pose = pose_vec.discard_wheels();
                                                *blend_entry_kp = kp_vec.discard_wheels();
                                                *blend_entry_kd = kd_vec;
                                                self.transition_task = Some(task);
                                            }
                                        } else if want_sit && !end_is_sit {
                                            let next_sit_clip = if end_is_elbow {
                                                "07_elbow_to_sit"
                                            } else {
                                                Self::select_rl_x_to_sit_clip(&pose_vec.0)
                                            };
                                            if !self.try_begin_rl_posture(
                                                next_sit_clip,
                                                done_profile,
                                                None,
                                                false,
                                            ) {
                                                self.analytic_smooth_sit_and_disable(
                                                    &proprio,
                                                    now_us,
                                                    "rl_posture_chain_sit_missing",
                                                );
                                            }
                                        } else {
                                            let stand_clip = if end_is_elbow {
                                                "10_stand_elbow_eco"
                                            } else {
                                                "09_stand_x_eco"
                                            };
                                            let handed_to_rl_standing = !end_is_sit
                                                && !self.height.supported
                                                && self.try_enter_rl_standing_from_live(
                                                    &proprio,
                                                    stand_clip,
                                                    false,
                                                    *wheel_q_rel,
                                                    *prev_wheel_dq,
                                                    *gyro_gravity,
                                                    *prev_gyro_rad_s,
                                                    *gyro_low_rate_hold_s,
                                                );
                                            if handed_to_rl_standing {
                                                self.walk_cmd = WalkCommand::default();
                                                self.handstand_cmd = false;
                                                if let Some(pkg) = self.policies.active_mut() {
                                                    pkg.reset();
                                                }
                                                self.fsm = FsmState::Standing;
                                                tracing::info!(
                                                    policy = %policy_name,
                                                    clip = %clip_name,
                                                    stand_clip,
                                                    profile = %done_profile,
                                                    "RL Posture transition handed directly into continuous RL eco-standing (zero PD hop)"
                                                );
                                            } else {
                                                *in_blend = true;
                                                *blend_step = 0;
                                                *blend_entry_pose = pose_vec.discard_wheels();
                                                *blend_entry_kp = kp_vec.discard_wheels();
                                                *blend_entry_kd = kd_vec;
                                                tracing::info!(
                                                    policy = %policy_name,
                                                    clip = %clip_name,
                                                    blend_steps = *blend_total,
                                                    target_is_sit = end_is_sit,
                                                    "RL Posture clip finished; blending gains cleanly"
                                                );
                                                self.transition_task = Some(task);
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
                                        policy = %policy_name,
                                        clip = %clip_name,
                                        error = %err,
                                        streak = *infer_err_streak,
                                        limit = WALKING_INFER_ERR_STREAK_LIMIT,
                                        "Transient RlPosture inference failed; holding last pose"
                                    );
                                    let hold_pose = self.last_commanded_pose.discard_wheels();
                                    let hold_kp = if self.last_commanded_kp.0[0] > 0.0 {
                                        self.last_commanded_kp.discard_wheels()
                                    } else {
                                        stand_kp
                                    };
                                    let hold_kd = if self.last_commanded_kd.0[0] > 0.0 {
                                        self.last_commanded_kd
                                    } else {
                                        stand_kd
                                    };
                                    let hold_cmd = MitCmd16::from_action_and_gains(
                                        &hold_pose, &hold_kp, &hold_kd,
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
                                        hold_kp,
                                        hold_kd,
                                        Vec::new(),
                                    );
                                } else {
                                    tracing::warn!(
                                        policy = %policy_name,
                                        clip = %clip_name,
                                        error = %err,
                                        "RlPosture sustained inference failure; smoothly falling back to analytic SitDown"
                                    );
                                    self.analytic_smooth_sit_and_disable(
                                        &proprio,
                                        now_us,
                                        "rl_posture_inference_error",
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
                            None => {
                                tracing::warn!(
                                    policy = %policy_name,
                                    clip = %clip_name,
                                    "RlPosture policy unavailable; smoothly falling back to analytic SitDown"
                                );
                                self.analytic_smooth_sit_and_disable(
                                    &proprio,
                                    now_us,
                                    "rl_posture_policy_missing",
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
                        let pose = JointVec16::lerp(blend_entry_pose, blend_target_pose, smooth)
                            .discard_wheels();
                        let kp = JointVec16::lerp(blend_entry_kp, &stand_kp, smooth)
                            .discard_wheels();
                        let kd = JointVec16::lerp(blend_entry_kd, &stand_kd, smooth);
                        self.last_commanded_pose = pose;
                        let cmd = MitCmd16::from_action_and_gains(&pose, &kp, &kd);
                        if self
                            .dispatch_sit_path_checked(&proprio, now_us, &cmd)
                            .is_ok()
                        {
                            if *blend_step >= *blend_total {
                                if *target_is_sit {
                                    self.fsm = FsmState::Grounded;
                                    self.grounded_hold_pose = Some(pose);
                                    if self.pending_disable_after_sit {
                                        tracing::info!(
                                            policy = %policy_name,
                                            clip = %clip_name,
                                            "RL Posture SitDown completed; disabling motors safely on floor"
                                        );
                                        let _ = self.disable_motors(false);
                                        self.arm_grounded_overvoltage_clear_if_needed(
                                            &proprio, now_us,
                                        );
                                    } else {
                                        tracing::info!(
                                            policy = %policy_name,
                                            clip = %clip_name,
                                            "RL Posture SitDown completed; FSM entered Grounded"
                                        );
                                    }
                                } else {
                                    self.walk_cmd = WalkCommand::default();
                                    self.handstand_cmd = false;
                                    if let Some(pkg) = self.policies.active_mut() {
                                        pkg.reset();
                                    }
                                    self.fsm = FsmState::Standing;
                                    if self.height.supported {
                                        self.height.anchor_height(self.height.max_m);
                                        self.height.start_handover(pose, stand_kp, stand_kd);
                                    }
                                    tracing::info!(
                                        policy = %policy_name,
                                        clip = %clip_name,
                                        profile = %target_profile,
                                        "RL Posture transition completed; FSM entered Standing"
                                    );
                                }
                            } else {
                                *blend_step += 1;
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
                TransitionTask::AllPose {
                    policy_name,
                    mode,
                    target_profile,
                    step,
                    timeout_ticks,
                    settle_ticks,
                    settled_streak,
                    prev_leg_target,
                    max_leg_rate_rad_s,
                    stand_rms_tol_rad,
                    sit_rms_tol_rad,
                    infer_err_streak,
                } => {
                    type AllPoseStepData = Result<(
                        JointVec16,
                        JointVec16,
                        JointVec16,
                        JointBounds,
                        Vec<f64>,
                    )>;
                    let ctx = PolicyEvalContext::from_proprio(
                        proprio,
                        mode.to_walk_cmd(),
                        0.0,
                        false,
                    );
                    let step_data: Option<AllPoseStepData> =
                        self.policies.get_mut(policy_name.as_str()).map(|pkg| {
                            let manifest = pkg.graph.manifest();
                            let post_kp = JointVec16(manifest.gains.infer_kp).discard_wheels();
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
                            *infer_err_streak = 0;
                            let max_step = ((*max_leg_rate_rad_s).max(0.5) * 0.02).clamp(0.01, 1.0);
                            let mut cmd = MitCmd16::default();
                            for i in 0..WHEEL_START_INDEX {
                                let clamped = prev_leg_target[i]
                                    + (target_action.0[i] - prev_leg_target[i])
                                        .clamp(-max_step, max_step);
                                prev_leg_target[i] = clamped;
                                cmd.0[i] = MitTarget::leg_pd(clamped, post_kp.0[i], post_kd.0[i]);
                            }
                            for w in 0..4 {
                                let dq_cmd = target_action.0[WHEEL_START_INDEX + w]
                                    .clamp(-10.0, 10.0);
                                let kd_w = post_kd.0[WHEEL_START_INDEX + w].clamp(0.5, 5.0);
                                cmd.0[WHEEL_START_INDEX + w] = MitTarget::wheel_vel(dq_cmd, kd_w);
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
                                self.maybe_log_trace10(proprio, &pose_vec, &kp_vec, &kd_vec);
                                *step = step.saturating_add(1);

                                let uc = -proprio.imu.projected_gravity[2];
                                let gyro_norm_sq: f64 =
                                    proprio.imu.gyro_rad_s.iter().map(|w| w * w).sum();
                                let q_target_12: [f64; 12] = match mode {
                                    AllPoseMode::StandX => X_POSE,
                                    AllPoseMode::StandElbow => E_POSE,
                                    AllPoseMode::Sit => {
                                        let on_eb = 0.5
                                            * (proprio.joints[8].q.abs()
                                                + proprio.joints[11].q.abs())
                                            > 3.20;
                                        if on_eb {
                                            [
                                                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.65, -5.50,
                                                0.0, -2.65, 5.50,
                                            ]
                                        } else {
                                            X_SIT_POSE
                                        }
                                    }
                                };
                                let leg_rms = ((0..12)
                                    .map(|k| {
                                        let e = proprio.joints[k].q - q_target_12[k];
                                        e * e
                                    })
                                    .sum::<f64>()
                                    / 12.0)
                                    .sqrt();
                                let max_leg_dq = proprio.joints[..WHEEL_START_INDEX]
                                    .iter()
                                    .map(|j| if j.dq.is_finite() { j.dq.abs() } else { 99.0 })
                                    .fold(0.0_f64, f64::max);

                                let goal_ok = match mode {
                                    AllPoseMode::StandX | AllPoseMode::StandElbow => {
                                        uc.is_finite()
                                            && uc >= 0.90
                                            && gyro_norm_sq <= 0.45
                                            && leg_rms <= *stand_rms_tol_rad
                                    }
                                    AllPoseMode::Sit => {
                                        uc.is_finite()
                                            && uc >= 0.85
                                            && gyro_norm_sq <= 0.36
                                            && leg_rms <= *sit_rms_tol_rad
                                            && max_leg_dq <= 0.45
                                    }
                                };
                                if goal_ok {
                                    *settled_streak = settled_streak.saturating_add(1);
                                } else {
                                    *settled_streak = 0;
                                }

                                if *settled_streak >= (*settle_ticks).max(1) {
                                    let done_mode = *mode;
                                    let done_profile = target_profile.clone();
                                    let done_prev_leg = *prev_leg_target;
                                    if done_mode.is_sit() {
                                        self.fsm = FsmState::Grounded;
                                        self.grounded_hold_pose = Some(pose_vec.discard_wheels());
                                        if self.pending_disable_after_sit {
                                            tracing::info!(
                                                policy = %policy_name,
                                                "AllPose Sit completed; disabling motors safely on floor"
                                            );
                                            let _ = self.disable_motors(false);
                                            self.arm_grounded_overvoltage_clear_if_needed(
                                                proprio, now_us,
                                            );
                                        } else {
                                            tracing::info!(
                                                policy = %policy_name,
                                                "AllPose Sit completed; FSM entered Grounded"
                                            );
                                        }
                                    } else {
                                        self.walk_cmd = WalkCommand::default();
                                        self.handstand_cmd = false;
                                        if let Some(pkg) = self.policies.active_mut() {
                                            pkg.reset();
                                        }
                                        let handed = !self.height.supported
                                            && self.try_enter_allpose_standing(
                                                proprio,
                                                done_mode,
                                                false,
                                                done_prev_leg,
                                            );
                                        self.fsm = FsmState::Standing;
                                        if self.height.supported {
                                            self.height.anchor_height(self.height.max_m);
                                            self.height.start_handover(
                                                pose_vec.discard_wheels(),
                                                stand_kp,
                                                stand_kd,
                                            );
                                        }
                                        tracing::info!(
                                            policy = %policy_name,
                                            mode = done_mode.label(),
                                            profile = %done_profile,
                                            eco_standing = handed,
                                            "AllPose transition settled -> FSM entered Standing"
                                        );
                                    }
                                } else if *step >= *timeout_ticks {
                                    tracing::warn!(
                                        policy = %policy_name,
                                        mode = mode.label(),
                                        step = *step,
                                        "AllPose transition timed out; falling back smoothly"
                                    );
                                    self.analytic_smooth_sit_and_disable(
                                        proprio,
                                        now_us,
                                        "allpose_timeout",
                                    );
                                } else {
                                    self.transition_task = Some(task);
                                }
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
                        }
                        Some(Err(err)) => {
                            *infer_err_streak = infer_err_streak.saturating_add(1);
                            if *infer_err_streak < WALKING_INFER_ERR_STREAK_LIMIT {
                                tracing::warn!(
                                    policy = %policy_name,
                                    mode = mode.label(),
                                    error = %err,
                                    streak = *infer_err_streak,
                                    "Transient AllPose inference failed; holding last pose"
                                );
                                let hold_pose = self.last_commanded_pose.discard_wheels();
                                let hold_kp = if self.last_commanded_kp.0[0] > 0.0 {
                                    self.last_commanded_kp.discard_wheels()
                                } else {
                                    stand_kp
                                };
                                let hold_kd = if self.last_commanded_kd.0[0] > 0.0 {
                                    self.last_commanded_kd
                                } else {
                                    stand_kd
                                };
                                let hold_cmd =
                                    MitCmd16::from_action_and_gains(&hold_pose, &hold_kp, &hold_kd);
                                if self
                                    .dispatch_mit_checked(proprio, now_us, None, &hold_cmd)
                                    .is_ok()
                                {
                                    self.transition_task = Some(task);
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
                            } else {
                                tracing::warn!(
                                    policy = %policy_name,
                                    mode = mode.label(),
                                    error = %err,
                                    "Sustained AllPose inference failure; smoothly falling back"
                                );
                                self.analytic_smooth_sit_and_disable(
                                    proprio,
                                    now_us,
                                    "allpose_inference_error",
                                );
                                self.record_history(
                                    now_us,
                                    proprio,
                                    prev_action,
                                    self.last_commanded_pose,
                                    self.last_commanded_kp,
                                    self.last_commanded_kd,
                                    Vec::new(),
                                );
                            }
                        }
                        None => {
                            self.analytic_smooth_sit_and_disable(
                                proprio,
                                now_us,
                                "allpose_policy_missing",
                            );
                            self.record_history(
                                now_us,
                                proprio,
                                prev_action,
                                self.last_commanded_pose,
                                self.last_commanded_kp,
                                self.last_commanded_kd,
                                Vec::new(),
                            );
                        }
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
}
