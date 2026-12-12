use anyhow::{bail, Result};
use doso_core::{
    ControlOwner, FsmState, JointVec16, MitCmd16, ProprioFrame, WalkCommand, NUM_JOINTS,
    WHEEL_START_INDEX,
};
use doso_policy::AllPoseRole;

use super::types::*;
use super::BrainEngine;
use crate::gestures::{GestureClip, GesturePlayer, GesturePose};
use crate::recovery::RecoveryPhase;
use crate::stance_transition::{
    crosses_rear_knee_branch, fk_leg, has_any_elbow_rear_calf, is_all_elbow_pose,
    is_asymmetric_rear_knee_branch, leg12_to_joint16, pitch_from_projected_gravity,
    StanceDirection, StanceTransitionController, E_POSE, X_POSE,
};

impl BrainEngine {
    pub(super) fn measure_wheelbase_m(q: &[f64]) -> f64 {
        if q.len() < 12 {
            return 0.748;
        }
        let fr = fk_leg(0, [q[0], q[1], q[2]]);
        let fl = fk_leg(1, [q[3], q[4], q[5]]);
        let rr = fk_leg(2, [q[6], q[7], q[8]]);
        let rl = fk_leg(3, [q[9], q[10], q[11]]);
        let w = 0.5 * (fr[0] + fl[0]) - 0.5 * (rr[0] + rl[0]);
        if w.is_finite() {
            w
        } else {
            0.748
        }
    }

    pub(super) fn select_rl_x_to_sit_clip(q: &[f64]) -> &'static str {
        if Self::measure_wheelbase_m(q) >= 0.69 {
            "02a_x_to_sit_wx"
        } else {
            "02b_x_to_sit_wsit"
        }
    }

    pub(super) fn select_rl_x_to_elbow_clip(q: &[f64]) -> &'static str {
        if Self::measure_wheelbase_m(q) >= 0.69 {
            "03_x_to_elbow_wx"
        } else {
            "04_x_to_elbow_wsit"
        }
    }

    pub(super) fn select_rl_elbow_to_x_clip(q: &[f64]) -> &'static str {
        if Self::measure_wheelbase_m(q) >= 0.69 {
            "05_elbow_to_x_wx"
        } else {
            "06_elbow_to_x_we"
        }
    }

    pub fn allpose_policy_name(&self) -> Option<String> {
        self.allpose_policy_for_role(AllPoseRole::Unified)
    }

    pub fn has_any_allpose_policy(&self) -> bool {
        self.policies.reports().iter().any(|r| {
            self.policies
                .get(&r.name)
                .is_some_and(|p| p.graph.manifest().capabilities.all_pose.is_some())
        })
    }

    /// Resolves the best specialist micro-model for `role` (`posture_x`, `posture_elbow`, `stance_switch`),
    /// falling back transparently to a `Unified` `allpose` package if loaded.
    pub fn allpose_policy_for_role(&self, role: AllPoseRole) -> Option<String> {
        let find_exact = |target: AllPoseRole| -> Option<String> {
            if let Some(name) = self.policies.slots().get(target.default_slot()) {
                if self.policies.get(name).is_some_and(|p| {
                    p.graph
                        .manifest()
                        .capabilities
                        .all_pose
                        .is_some_and(|ap| ap.role == target)
                }) {
                    return Some(name.clone());
                }
            }
            for r in self.policies.reports() {
                if self.policies.get(&r.name).is_some_and(|p| {
                    p.graph
                        .manifest()
                        .capabilities
                        .all_pose
                        .is_some_and(|ap| ap.role == target)
                }) {
                    return Some(r.name);
                }
            }
            None
        };
        if let Some(name) = find_exact(role) {
            return Some(name);
        }
        if role != AllPoseRole::Unified {
            return find_exact(AllPoseRole::Unified);
        }
        None
    }

    pub(super) fn sit_role_for_current_pose(&self) -> AllPoseRole {
        let q = if self.has_proprio {
            self.latest_proprio.positions().0
        } else {
            self.last_commanded_pose.0
        };
        if is_all_elbow_pose(&q) {
            AllPoseRole::PostureElbow
        } else {
            AllPoseRole::PostureX
        }
    }

    pub(super) fn try_begin_allpose(
        &mut self,
        mode: AllPoseMode,
        target_profile: String,
    ) -> bool {
        let role = match mode {
            AllPoseMode::StandX => AllPoseRole::PostureX,
            AllPoseMode::StandElbow => AllPoseRole::PostureElbow,
            AllPoseMode::Sit => self.sit_role_for_current_pose(),
        };
        self.try_begin_allpose_with_role(role, mode, target_profile)
    }

    pub(super) fn try_begin_allpose_with_role(
        &mut self,
        role: AllPoseRole,
        mode: AllPoseMode,
        target_profile: String,
    ) -> bool {
        if self.controlled_fault_sit {
            return false;
        }
        let Some(policy_name) = self.allpose_policy_for_role(role) else {
            return false;
        };
        // Time-free 1-tick in-place retargeting when the SAME specialist policy is already running!
        if let Some(TransitionTask::AllPose {
            policy_name: active_policy,
            mode: active_mode,
            target_profile: active_prof,
            step,
            settled_streak,
            ..
        }) = &mut self.transition_task
        {
            if *active_policy == policy_name {
                if *active_mode != mode {
                    tracing::info!(
                        policy = %policy_name,
                        from = active_mode.label(),
                        to = mode.label(),
                        "Specialist AllPose in-place 1-tick mode retarget"
                    );
                    *active_mode = mode;
                    *step = 0;
                    *settled_streak = 0;
                }
                *active_prof = target_profile;
                return true;
            }
        }
        // Carry forward prev_leg_target smoothly if swapping between specialist micro-models mid-transition!
        let carried_prev_leg = match &self.transition_task {
            Some(TransitionTask::AllPose {
                prev_leg_target, ..
            }) => Some(*prev_leg_target),
            _ => None,
        };
        let Some(ap) = self.policies.get_mut(&policy_name).and_then(|pkg| {
            let ap = pkg.graph.manifest().capabilities.all_pose?;
            if self.has_proprio && !ap.supports_fall_recovery {
                let uc = -self.latest_proprio.imu.projected_gravity[2];
                if !self.latest_proprio.imu.online || !uc.is_finite() || uc < 0.65 {
                    return None;
                }
            }
            pkg.reset();
            Some(ap)
        }) else {
            return false;
        };
        let prev_leg_target: [f64; 12] = carried_prev_leg.unwrap_or_else(|| {
            let start_pose = if self.has_proprio {
                Self::sanitize_joint_vec16(self.latest_proprio.positions(), self.last_commanded_pose)
            } else {
                self.last_commanded_pose
            };
            std::array::from_fn(|k| start_pose.0[k])
        });
        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("allpose");
        self.clear_rl_standing_state();
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;
        self.transition_task = Some(TransitionTask::AllPose {
            policy_name: policy_name.clone(),
            mode,
            target_profile,
            step: 0,
            timeout_ticks: ap.timeout_ticks,
            settle_ticks: ap.settle_ticks,
            settled_streak: 0,
            prev_leg_target,
            max_leg_rate_rad_s: ap.max_leg_rate_rad_s,
            stand_rms_tol_rad: ap.stand_rms_tol_rad,
            sit_rms_tol_rad: ap.sit_rms_tol_rad,
            infer_err_streak: 0,
        });
        tracing::info!(
            policy = %policy_name,
            ?role,
            mode = mode.label(),
            timeout_ticks = ap.timeout_ticks,
            "Specialist AllPose transition started"
        );
        true
    }

    pub(super) fn try_enter_allpose_standing(
        &mut self,
        proprio: &ProprioFrame,
        mode: AllPoseMode,
        reset_policy: bool,
        prev_leg_target: [f64; 12],
    ) -> bool {
        if self.height.supported
            || self.controlled_fault_sit
            || self.pending_disable_after_sit
            || !self.safety.motor_output_enabled()
            || mode.is_sit()
        {
            return false;
        }
        let uc = -proprio.imu.projected_gravity[2];
        if proprio.online_mask() != 0xFFFF
            || !proprio.imu.online
            || !uc.is_finite()
            || uc < RL_STANDING_MIN_UPRIGHT_COS
        {
            return false;
        }
        let stand_role = match mode {
            AllPoseMode::StandX => AllPoseRole::PostureX,
            AllPoseMode::StandElbow => AllPoseRole::PostureElbow,
            AllPoseMode::Sit => return false,
        };
        let Some(policy_name) = self.allpose_policy_for_role(stand_role) else {
            return false;
        };
        let Some(max_leg_rate_rad_s) = self.policies.get_mut(&policy_name).and_then(|pkg| {
            let ap = pkg.graph.manifest().capabilities.all_pose?;
            if reset_policy {
                pkg.reset();
            }
            Some(ap.max_leg_rate_rad_s)
        }) else {
            return false;
        };
        self.clear_standing_eco_state();
        self.rl_standing = Some(RlStandingState {
            policy_name: policy_name.clone(),
            clip_name: mode.label().to_string(),
            clip_idx: 0,
            allpose_mode: Some(mode),
            prev_leg_target,
            max_leg_rate_rad_s,
            step: 0,
            hold_frame: 0,
            wheel_q_rel: [0.0; 4],
            prev_wheel_dq: [0.0; 4],
            wheel_q_des: [0.0; 4],
            wheel_virtual_kp: 0.0,
            wheel_kd: [4.5; 4],
            infer_err_streak: 0,
            last_tick_us: proprio.monotonic_us,
            last_imu_ts_us: proprio.imu.timestamp_us,
            gyro_gravity: [0.0, 0.0, -1.0],
            prev_gyro_rad_s: [0.0; 3],
            gyro_low_rate_hold_s: 0.25,
        });
        tracing::info!(
            policy = %policy_name,
            mode = mode.label(),
            reset_policy,
            "Entered continuous closed-loop AllPose eco-standing"
        );
        true
    }

    pub fn posture_policy_name(&self) -> Option<String> {
        if let Some(name) = self.policies.slots().get("posture") {
            if self
                .policies
                .get(name)
                .is_some_and(|p| p.graph.manifest().capabilities.posture_transitions.is_some())
            {
                return Some(name.clone());
            }
        }
        for r in self.policies.reports() {
            if self
                .policies
                .get(&r.name)
                .is_some_and(|p| p.graph.manifest().capabilities.posture_transitions.is_some())
            {
                return Some(r.name);
            }
        }
        None
    }

    pub(super) fn try_begin_rl_posture(
        &mut self,
        clip_name: &str,
        target_profile: String,
        pending_chain_clip: Option<String>,
        pending_sit_down: bool,
    ) -> bool {
        if self.controlled_fault_sit {
            return false;
        }
        if self.has_proprio {
            let uc = -self.latest_proprio.imu.projected_gravity[2];
            if !self.latest_proprio.imu.online || !uc.is_finite() || uc < 0.65 {
                return false;
            }
        }
        let Some(policy_name) = self.posture_policy_name() else {
            return false;
        };
        let Some((
            clip_idx,
            total_policy_steps,
            blend_steps,
            target_is_sit,
            target_is_elbow,
            wheel_virtual_kp,
            wheel_kd,
            blend_target_pose,
        )) = self.policies.get_mut(&policy_name).and_then(|pkg| {
            let manifest = pkg.graph.manifest();
            let pt = manifest.capabilities.posture_transitions.as_ref()?;
            let clip_idx = pt.clip_index(clip_name)?;
            let clip = pt.clips.get(clip_name)?;
            if clip.total_policy_steps == 0 || clip.ref_joint_pos.is_empty() {
                return None;
            }
            let wheel_kd: [f64; 4] = std::array::from_fn(|w| {
                let v = manifest.gains.infer_kd[WHEEL_START_INDEX + w];
                if v.is_finite() && v > 0.1 {
                    v.clamp(0.5, 5.0)
                } else {
                    4.0
                }
            });
            let mut end_can = [0.0_f64; NUM_JOINTS];
            if let Some(last_pol) = clip.ref_joint_pos.last() {
                for (pol_i, &can_i) in manifest.kinematics.joint_map.iter().enumerate() {
                    if can_i < WHEEL_START_INDEX {
                        end_can[can_i] = last_pol[pol_i];
                    }
                }
            }
            let out = (
                clip_idx,
                clip.total_policy_steps,
                clip.blend_steps,
                clip.target_is_sit,
                clip.target_is_elbow,
                pt.wheel_virtual_kp,
                wheel_kd,
                JointVec16(end_can).discard_wheels(),
            );
            pkg.reset();
            Some(out)
        }) else {
            return false;
        };

        let now_us = self.latest_proprio.monotonic_us;
        let prev_wheel_dq: [f64; 4] = std::array::from_fn(|w| {
            let dq = self.latest_proprio.joints[WHEEL_START_INDEX + w].dq;
            if dq.is_finite() {
                dq
            } else {
                0.0
            }
        });
        let init_pg = self.latest_proprio.imu.projected_gravity;
        let init_gyro_gravity = if init_pg.iter().all(|v| v.is_finite()) {
            let n2 =
                init_pg[0] * init_pg[0] + init_pg[1] * init_pg[1] + init_pg[2] * init_pg[2];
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

        self.walk_cmd = WalkCommand::default();
        self.ramped_walk_cmd = WalkCommand::default();
        self.walk_vx_zero_pause_ticks = 0;
        self.walk_vx_entered_high_reversal = false;
        self.handstand_cmd = false;
        self.handstand_ramped_yaw = 0.0;
        self.cancel_broadjump("rl_posture");
        self.clear_rl_standing_state();
        self.force_wheel_stop = false;
        self.grounded_hold_pose = None;
        self.trace_tick_counter = 0;
        self.fsm = FsmState::Transitioning;
        self.transition_task = Some(TransitionTask::RlPosture {
            policy_name: policy_name.clone(),
            clip_name: clip_name.to_string(),
            clip_idx,
            step: 0,
            total_policy_steps,
            target_is_sit,
            target_is_elbow,
            target_profile,
            pending_chain_clip,
            pending_sit_down,
            in_blend: false,
            blend_step: 0,
            blend_total: blend_steps,
            blend_entry_pose: self.last_commanded_pose.discard_wheels(),
            blend_entry_kp: JointVec16::zero(),
            blend_entry_kd: JointVec16::zero(),
            blend_target_pose,
            wheel_q_rel: [0.0; 4],
            prev_wheel_dq,
            wheel_q_des: [0.0; 4],
            wheel_virtual_kp,
            wheel_kd,
            infer_err_streak: 0,
            last_tick_us: now_us,
            last_imu_ts_us: self.latest_proprio.imu.timestamp_us,
            gyro_gravity: init_gyro_gravity,
            prev_gyro_rad_s: init_gyro_rad_s,
            gyro_low_rate_hold_s: 0.25,
        });
        tracing::info!(
            policy = %policy_name,
            clip = clip_name,
            clip_idx,
            total_steps = total_policy_steps,
            blend_steps,
            target_is_sit,
            target_is_elbow,
            wheel_virtual_kp,
            "RL Posture transition started (4-wheel-locked)"
        );
        true
    }

    pub(super) fn select_rl_eco_stand_clip(q: &[f64]) -> &'static str {
        if is_all_elbow_pose(q) {
            "10_stand_elbow_eco"
        } else {
            "09_stand_x_eco"
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_enter_rl_standing_from_live(
        &mut self,
        proprio: &ProprioFrame,
        clip_name: &str,
        reset_policy: bool,
        wheel_q_rel: [f64; 4],
        prev_wheel_dq: [f64; 4],
        gyro_gravity: [f64; 3],
        prev_gyro_rad_s: [f64; 3],
        gyro_low_rate_hold_s: f64,
    ) -> bool {
        if self.height.supported
            || self.controlled_fault_sit
            || self.pending_disable_after_sit
            || !self.safety.motor_output_enabled()
        {
            return false;
        }
        let uc = -proprio.imu.projected_gravity[2];
        if proprio.online_mask() != 0xFFFF
            || !proprio.imu.online
            || !uc.is_finite()
            || uc < RL_STANDING_MIN_UPRIGHT_COS
        {
            return false;
        }
        let Some(policy_name) = self.posture_policy_name() else {
            return false;
        };
        let Some((clip_idx, hold_frame, wheel_virtual_kp, wheel_kd)) =
            self.policies.get_mut(&policy_name).and_then(|pkg| {
                let manifest = pkg.graph.manifest();
                let pt = manifest.capabilities.posture_transitions.as_ref()?;
                let clip_idx = pt.clip_index(clip_name)?;
                let clip = pt.clips.get(clip_name)?;
                if clip.total_policy_steps == 0 || clip.ref_joint_pos.is_empty() {
                    return None;
                }
                let hold_frame = RL_STANDING_HOLD_FRAME.min(clip.total_policy_steps - 1);
                let wheel_virtual_kp = pt.wheel_virtual_kp;
                let wheel_kd: [f64; 4] = std::array::from_fn(|w| {
                    let v = manifest.gains.infer_kd[WHEEL_START_INDEX + w];
                    if v.is_finite() && v > 0.1 {
                        v.clamp(0.5, 5.0)
                    } else {
                        4.0
                    }
                });
                if reset_policy {
                    pkg.reset();
                }
                Some((clip_idx, hold_frame, wheel_virtual_kp, wheel_kd))
            })
        else {
            return false;
        };
        self.clear_standing_eco_state();
        self.rl_standing = Some(RlStandingState {
            policy_name: policy_name.clone(),
            clip_name: clip_name.to_string(),
            clip_idx,
            allpose_mode: None,
            prev_leg_target: [0.0; 12],
            max_leg_rate_rad_s: 0.0,
            step: 0,
            hold_frame,
            wheel_q_rel,
            prev_wheel_dq,
            wheel_q_des: wheel_q_rel,
            wheel_virtual_kp,
            wheel_kd,
            infer_err_streak: 0,
            last_tick_us: proprio.monotonic_us,
            last_imu_ts_us: proprio.imu.timestamp_us,
            gyro_gravity,
            prev_gyro_rad_s,
            gyro_low_rate_hold_s,
        });
        tracing::info!(
            policy = %policy_name,
            clip = clip_name,
            hold_frame,
            reset_policy,
            "Entered continuous closed-loop RL eco-standing"
        );
        true
    }

    pub(super) fn try_enter_rl_standing(&mut self, proprio: &ProprioFrame) -> bool {
        if !self.has_proprio {
            return false;
        }
        if self.has_any_allpose_policy() {
            let mode = if is_all_elbow_pose(&proprio.positions().0) {
                AllPoseMode::StandElbow
            } else {
                AllPoseMode::StandX
            };
            let prev_leg: [f64; 12] = std::array::from_fn(|k| {
                let q = proprio.joints[k].q;
                if q.is_finite() {
                    q
                } else {
                    self.last_commanded_pose.0[k]
                }
            });
            if self.try_enter_allpose_standing(proprio, mode, true, prev_leg) {
                return true;
            }
        }
        let clip_name = Self::select_rl_eco_stand_clip(&proprio.positions().0);
        let prev_wheel_dq: [f64; 4] = std::array::from_fn(|w| {
            let dq = proprio.joints[WHEEL_START_INDEX + w].dq;
            if dq.is_finite() { dq } else { 0.0 }
        });
        let pg = proprio.imu.projected_gravity;
        let gg = if pg.iter().all(|v| v.is_finite()) {
            let n2 = pg[0] * pg[0] + pg[1] * pg[1] + pg[2] * pg[2];
            if n2 > 1e-12 {
                let inv = 1.0 / n2.sqrt();
                [pg[0] * inv, pg[1] * inv, pg[2] * inv]
            } else {
                [0.0, 0.0, -1.0]
            }
        } else {
            [0.0, 0.0, -1.0]
        };
        let gyro: [f64; 3] = std::array::from_fn(|k| {
            let v = proprio.imu.gyro_rad_s[k];
            if v.is_finite() { v } else { 0.0 }
        });
        self.try_enter_rl_standing_from_live(
            proprio,
            clip_name,
            true,
            [0.0; 4],
            prev_wheel_dq,
            gg,
            gyro,
            0.25,
        )
    }

    pub(super) fn is_walking_high_speed_for_openloop(&self, proprio: &ProprioFrame) -> bool {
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

    pub(super) fn stand_up_internal(&mut self, now_us: Option<u64>) -> Result<()> {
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
        let is_allpose = self.fsm == FsmState::Transitioning
            && matches!(self.transition_task, Some(TransitionTask::AllPose { .. }));
        if self.fsm != FsmState::Grounded
            && self.fsm != FsmState::Walking
            && !is_gesture
            && !is_allpose
        {
            bail!(
                "StandUp requires Grounded, Walking, or active Gesture/AllPose state (current={:?})",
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
        let target_elbow = is_all_elbow_pose(&target.0);
        let allpose_mode = if target_elbow {
            AllPoseMode::StandElbow
        } else {
            AllPoseMode::StandX
        };
        if self.try_begin_allpose(allpose_mode, active_name.clone()) {
            return Ok(());
        }
        if is_asymmetric_rear_knee_branch(&start.0) {
            bail!(
                "StandUp refused: asymmetric rear-knee branch (RR_calf={:.2}, RL_calf={:.2})",
                start.0[8],
                start.0[11]
            );
        }

        if from_grounded && has_any_elbow_rear_calf(&start.0) {
            if is_all_elbow_pose(&start.0) {
                let chain = if target_elbow {
                    None
                } else {
                    Some("06_elbow_to_x_we".to_string())
                };
                if self.try_begin_rl_posture("08_sit_to_elbow", active_name.clone(), chain, false)
                {
                    return Ok(());
                }
            }
            bail!(
                "StandUp refused: rear calves are on All-Elbow branch while Grounded (RR_calf={:.2}, RL_calf={:.2}); disable motors and return rear legs to X-zero before standing",
                start.0[8],
                start.0[11]
            );
        } else if from_grounded && target_elbow {
            if self.try_begin_rl_posture(
                "01_sit_to_x",
                active_name.clone(),
                Some("04_x_to_elbow_wsit".to_string()),
                false,
            ) {
                return Ok(());
            }
            self.begin_stand_up_chained(
                start,
                leg12_to_joint16(&X_POSE),
                counts,
                false,
                Some(active_name),
            );
        } else if from_grounded {
            if self.try_begin_rl_posture("01_sit_to_x", active_name.clone(), None, false) {
                return Ok(());
            }
            self.begin_stand_up_from(start, target, counts, false);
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

    pub(super) fn begin_stand_up_from(
        &mut self,
        start: JointVec16,
        target: JointVec16,
        total: usize,
        pending_sit_down: bool,
    ) {
        self.begin_stand_up_chained(start, target, total, pending_sit_down, None);
    }

    pub(super) fn begin_stand_up_chained(
        &mut self,
        start: JointVec16,
        target: JointVec16,
        total: usize,
        pending_sit_down: bool,
        pending_stance_flip_to: Option<String>,
    ) {
        let (stand_kp, stand_kd) = self.active_stand_gains();
        let entry_kp = if self.fsm == FsmState::Grounded && self.grounded_eco_blend == 0.0 {
            stand_kp
        } else if self.last_commanded_kp.0[0] > 0.0 {
            self.last_commanded_kp
        } else {
            stand_kp
        };
        let entry_kd = if self.fsm == FsmState::Grounded && self.grounded_eco_blend == 0.0 {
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

    pub(super) fn begin_stance_flip(
        &mut self,
        target_profile: String,
        direction: StanceDirection,
        entry_pose: JointVec16,
        entry_kp: JointVec16,
        entry_kd: JointVec16,
        pending_sit_down: bool,
    ) {
        if !pending_sit_down {
            let ap_mode = match direction {
                StanceDirection::XToElbow => AllPoseMode::StandElbow,
                StanceDirection::ElbowToX => AllPoseMode::StandX,
            };
            if self.try_begin_allpose_with_role(
                AllPoseRole::StanceSwitch,
                ap_mode,
                target_profile.clone(),
            ) {
                return;
            }
        } else if self.try_begin_allpose(AllPoseMode::Sit, target_profile.clone()) {
            return;
        }
        let q12_meas_rl: [f64; 12] = if self.has_proprio {
            std::array::from_fn(|k| self.latest_proprio.joints[k].q)
        } else {
            std::array::from_fn(|k| entry_pose.0[k])
        };
        let rl_clip = match direction {
            StanceDirection::XToElbow => Self::select_rl_x_to_elbow_clip(&q12_meas_rl),
            StanceDirection::ElbowToX => Self::select_rl_elbow_to_x_clip(&q12_meas_rl),
        };
        if self.try_begin_rl_posture(rl_clip, target_profile.clone(), None, pending_sit_down) {
            return;
        }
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

    pub(super) fn can_smooth_sit_now(&self, proprio: &ProprioFrame) -> bool {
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

    pub(super) fn begin_sit_down_from(&mut self, start: JointVec16, target: JointVec16, total: usize) {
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

    pub(super) fn sit_down_with_walking_min_cos(&mut self, walking_min_upright_cos: f64) -> Result<()> {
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
                    | Some(TransitionTask::RlPosture {
                        target_is_sit: true,
                        ..
                    })
                    | Some(TransitionTask::RlPosture {
                        pending_sit_down: true,
                        ..
                    })
                    | Some(TransitionTask::AllPose {
                        mode: AllPoseMode::Sit,
                        ..
                    })
            ) {
                // Already recovering/sitting down; ignore duplicate L2/SitDown.
                return Ok(());
            }
            if matches!(self.transition_task, Some(TransitionTask::AllPose { .. })) {
                let active_name = self.policies.active_name().to_string();
                if self.try_begin_allpose(AllPoseMode::Sit, active_name) {
                    return Ok(());
                }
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
            if let Some(TransitionTask::RlPosture {
                pending_sit_down,
                pending_chain_clip,
                ..
            }) = &mut self.transition_task
            {
                *pending_sit_down = true;
                *pending_chain_clip = None;
                tracing::info!("SitDown queued after active RlPosture completes");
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
        } else if !self.controlled_fault_sit
            && self.try_begin_allpose(AllPoseMode::Sit, self.policies.active_name().to_string())
        {
            return Ok(());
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
            let active_name = self.policies.active_name().to_string();
            if is_all_elbow_pose(&start.0)
                && self.try_begin_rl_posture("07_elbow_to_sit", active_name.clone(), None, false)
            {
                return Ok(());
            }
            // Fallback All-Elbow SitDown when no RL posture policy is loaded:
            // flip back to X (><) on all 4 wheels first, then fold cleanly into canonical X-zero [0;12].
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
            self.begin_stance_flip(
                active_name,
                StanceDirection::ElbowToX,
                entry,
                entry_kp,
                entry_kd,
                true,
            );
        } else {
            let active_name = self.policies.active_name().to_string();
            let rl_sit_clip = Self::select_rl_x_to_sit_clip(&start.0);
            if self.try_begin_rl_posture(rl_sit_clip, active_name, None, false) {
                return Ok(());
            }
            let sitting_target = JointVec16(kinematics.sitting_pose).discard_wheels();
            self.begin_sit_down_from(start, sitting_target, kinematics.sit_down_counts);
        }
        Ok(())
    }

    /// Analytic smooth `SitDown -> Grounded -> disable_motors(false)` used when an ONNX policy
    /// fails repeatedly (`>= WALKING_INFER_ERR_STREAK_LIMIT`). Never calls `HeightRiseThenSit` so it
    /// never re-enters a broken neural network policy, falling back to `enter_damp()` only when
    /// smooth analytic sitting is physically impossible.
    pub(super) fn analytic_smooth_sit_and_disable(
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
    pub(super) fn handover_motion_jump_to_walking(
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
        self.walk_entry_kp = entry_kp.discard_wheels();
        self.walk_entry_kd = entry_kd;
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

    pub(super) fn prepare_upright_recovery_or_external_for_sit(&mut self) {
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
                    }
                    | TransitionTask::RlPosture {
                        target_is_sit: true,
                        ..
                    }
                    | TransitionTask::RlPosture {
                        pending_sit_down: true,
                        ..
                    }
                    | TransitionTask::AllPose {
                        mode: AllPoseMode::Sit,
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
                Some(TransitionTask::AllPose { .. }) => {
                    let active_name = self.policies.active_name().to_string();
                    if self.try_begin_allpose(AllPoseMode::Sit, active_name) {
                        self.arbiter.force_revoke();
                        self.pending_disable_after_sit = true;
                        if self.pending_disable_started_us.is_none() {
                            self.pending_disable_started_us = Some(now_us);
                            self.pending_disable_defer_warned = false;
                        }
                        tracing::info!(
                            reason,
                            "AllPose active; switched directly to Sit specialist and queued motor disable"
                        );
                        return Ok(());
                    }
                    self.enter_damp();
                    let _ = self.disable_motors(false);
                    return Ok(());
                }
                Some(TransitionTask::RlPosture {
                    pending_sit_down,
                    pending_chain_clip,
                    ..
                }) => {
                    *pending_sit_down = true;
                    *pending_chain_clip = None;
                    self.arbiter.force_revoke();
                    self.pending_disable_after_sit = true;
                    if self.pending_disable_started_us.is_none() {
                        self.pending_disable_started_us = Some(now_us);
                        self.pending_disable_defer_warned = false;
                    }
                    tracing::info!(
                        reason,
                        "RlPosture active; chained SitDown and motor disable upon completion"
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

    pub(super) fn poll_pending_disable_sit_down(&mut self, now_us: u64) {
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

    pub(super) fn enter_controlled_fault_sit(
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

    pub(super) fn enter_damp(&mut self) {
        self.enter_damp_internal(true);
    }

    pub(super) fn enter_damp_internal(&mut self, abort_recovery: bool) {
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

    pub(super) fn is_walk_settle_stationary(proprio: &ProprioFrame) -> bool {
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
            self.standing_handover_pose(),
        )));
        Ok(())
    }
}
