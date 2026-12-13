use anyhow::{bail, Result};
use doso_core::{
    FsmState, JointVec16, MitCmd16, ProprioFrame, WalkCommand, NUM_JOINTS, WHEEL_START_INDEX,
};
use doso_policy::{JoystickJumpSpec, MotionJumpSpec};

use super::types::*;
use super::BrainEngine;
use crate::stance_transition::{crosses_rear_knee_branch, is_asymmetric_rear_knee_branch};

impl BrainEngine {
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

    pub(super) fn broadjump_soft_factor(active: bool, phase: f64, window: [f64; 4]) -> f64 {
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

    pub(super) fn apply_broadjump_hw_guard(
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

    pub(super) fn finalize_broadjump_trace(&mut self, outcome: &str) {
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

    pub(super) fn cancel_broadjump(&mut self, reason: &str) {
        if self.broadjump.active_step.is_some() || self.broadjump.pending_delay_ticks > 0 {
            self.broadjump.active_step = None;
            self.broadjump.pending_delay_ticks = 0;
            self.broadjump.last_outcome = format!("cancelled:{reason}");
            self.finalize_broadjump_trace(&format!("broadjump_cancelled:{reason}"));
        }
    }

    pub(super) fn cancel_pending_broadjump(&mut self, reason: &str) {
        if self.broadjump.active_step.is_none() && self.broadjump.pending_delay_ticks > 0 {
            self.cancel_broadjump(reason);
        }
    }

    pub(super) fn clamp_broadjump_xy(spec: JoystickJumpSpec, dx: f64, dy: f64) -> (f64, f64) {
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

    pub(super) fn evaluate_broadjump_preconditions(&self, _now_us: u64) -> Vec<String> {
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
            let (entry_kp, entry_kd) = self.capture_walk_entry_gains();
            if let Some(pkg) = self.policies.active_mut() {
                pkg.reset();
                pkg.seed_previous_target(entry_pose);
            }
            self.walk_entry_pose = entry_pose;
            self.walk_entry_kp = entry_kp;
            self.walk_entry_kd = entry_kd;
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

    pub(super) fn peek_broadjump_cmd(&self) -> [f64; 5] {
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

    pub(super) fn commit_broadjump_tick(&mut self, now_us: u64) {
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

    pub(super) fn jump_policy_entry(&self) -> Option<(String, &MotionJumpSpec, [f64; NUM_JOINTS])> {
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

    pub(super) fn is_jump_eligible_fsm(&self) -> bool {
        self.fsm == FsmState::Standing
            || (self.fsm == FsmState::Walking && self.walk_cmd.is_zero() && !self.handstand_cmd)
    }

    pub(super) fn set_last_jump_summary(&mut self, now_us: u64, metrics: (f64, f64, f64), outcome: &str) {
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

    pub(super) fn record_jump_trace_sample(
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

    pub(super) fn record_jump_abort(&mut self, now_us: u64, outcome: &str) {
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

    pub(super) fn compute_jump_preflight_metrics(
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

    pub(super) fn evaluate_jump_preconditions(&self, _now_us: u64) -> Vec<String> {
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
            && ((self.height.current_m - self.height.dock_m).abs() > 0.05
                || !self.is_height_physically_at_dock(self.height.dock_m)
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

    pub(super) fn update_jump_stable_ticks(&mut self, _proprio: &ProprioFrame) {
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
}

pub(super) fn format_jump_trace_csv(samples: &[JumpTraceSample]) -> String {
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
pub(super) fn init_jump_trace_worker() {
    let _ = jump_trace_worker_sender();
}

#[cfg(not(test))]
pub(super) fn enqueue_jump_trace_csv(samples: Vec<JumpTraceSample>) {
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
