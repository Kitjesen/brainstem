use anyhow::{bail, Result};
use doso_core::{FsmState, JointVec16, ProprioFrame, WalkCommand};
use doso_policy::{LoadedPolicyPackage, PolicyLoadReport, ShadowEvalReport, ShadowEvaluator};

use super::types::*;
use super::BrainEngine;
use crate::stance_transition::{
    crosses_rear_knee_branch, is_all_elbow_pose, is_asymmetric_rear_knee_branch, StanceDirection,
};

impl BrainEngine {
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
        let allpose_rec = pkg
            .graph
            .manifest()
            .capabilities
            .all_pose
            .is_some_and(|ap| ap.supports_fall_recovery);
        let (report, prev) = self.policies.register_returning_prev(pkg);
        if kind == doso_policy::PolicyKind::Recovery
            || (allpose_rec && self.recovery.policy_name().is_none())
        {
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
        let has_posture = pkg.graph.manifest().capabilities.posture_transitions.is_some();
        let allpose_spec = pkg.graph.manifest().capabilities.all_pose;
        let (report, prev) = self.policies.register_returning_prev(pkg);
        if kind == doso_policy::PolicyKind::Recovery
            || (allpose_spec.is_some_and(|ap| ap.supports_fall_recovery)
                && self.recovery.policy_name().is_none())
        {
            self.recovery.set_policy(report.name.clone(), true);
        }
        if let Some(s) = slot {
            self.policies.bind_slot(s, &report.name)?;
        } else if let Some(ap) = allpose_spec {
            self.policies.bind_slot(ap.role.default_slot(), &report.name)?;
        } else if has_jump {
            self.policies.bind_slot("backflip", &report.name)?;
        } else if has_posture {
            self.policies.bind_slot("posture", &report.name)?;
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

    pub(super) fn execute_online_profile_switch(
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
            || self.is_rl_posture_active()
        {
            bail!(
                "Policy rollback refused during shutdown, Recovery, ExternalControl, MotionJump, or RlPosture"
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
}
