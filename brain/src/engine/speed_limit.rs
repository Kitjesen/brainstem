use anyhow::{bail, Result};
use doso_core::{FsmState, WalkCommand};
use doso_hal::shape_signed_command;
use doso_policy::CommandLimitsSpec;

use super::types::*;
use super::BrainEngine;

impl BrainEngine {
    pub fn set_speed_mode(&mut self, mode: SpeedMode) {
        self.speed_mode = mode;
        self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, mode);
    }

    pub fn speed_mode(&self) -> SpeedMode {
        self.speed_mode
    }

    /// Sets the robot-wide velocity scale (`0.10..=1.00`) applied uniformly to ALL motion
    /// sources (YunZhuo sticks, delegated obstacle-avoidance sticks, App/gRPC WalkChecked,
    /// and external Walk commands). Immediately re-clamps any active walk target.
    pub fn set_speed_scale(&mut self, scale: f64) -> f64 {
        if scale.is_finite() {
            self.speed_scale = scale.clamp(MIN_SPEED_SCALE, MAX_SPEED_SCALE);
            self.walk_cmd = self.clamp_walk_for_mode(self.walk_cmd, self.speed_mode);
        }
        self.speed_scale
    }

    pub fn speed_scale(&self) -> f64 {
        self.speed_scale
    }

    pub fn speed_limit_snapshot(&self) -> SpeedLimitSnapshot {
        let lim = self.active_command_limits();
        let (raw_normal_vx_max, _, _) = lim.effective_limits(false);
        let normal_vx_max = if self.active_policy_is_stairs() {
            raw_normal_vx_max.min(STAIRS_NORMAL_VX_HARD_CAP_MPS)
        } else {
            raw_normal_vx_max
        };
        let (high_vx_max, _, _) = lim.effective_limits(true);
        let (effective_vx_max, effective_vy_max, effective_yaw_max) =
            self.effective_walk_limits(lim, self.speed_mode, self.handstand_cmd);
        SpeedLimitSnapshot {
            mode: self.speed_mode,
            scale: self.speed_scale,
            normal_vx_max,
            high_vx_max,
            effective_vx_max,
            effective_vy_max,
            effective_yaw_max,
        }
    }

    pub(super) fn active_policy_is_stairs(&self) -> bool {
        let active_name = self.policies.active_name();
        if active_name.is_empty() {
            return false;
        }
        if active_name.to_ascii_lowercase().contains("stairs") {
            return true;
        }
        self.policies
            .slots()
            .iter()
            .any(|(slot, target)| {
                target == active_name && slot.to_ascii_lowercase().contains("stairs")
            })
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

    pub(super) fn advance_ramped_walk_cmd(&mut self, target: WalkCommand, step_dt: f64) -> WalkCommand {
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
        let is_elbow_bwd_brake =
            self.active_policy_is_all_elbow() && cur_vx < -1e-6 && tgt_vx > cur_vx;
        let vx_decel_max = if is_elbow_bwd_brake {
            WALK_ELBOW_BWD_DECEL_MAX_MPS2
        } else {
            WALK_VX_DECEL_MAX_MPS2
        };
        let vx_low_instant = if is_elbow_bwd_brake {
            0.12
        } else {
            WALK_VX_LOW_SPEED_INSTANT_MPS
        };
        let next_vx = if self.walk_vx_zero_pause_ticks > 0 {
            self.walk_vx_entered_high_reversal = false;
            if tgt_vx.abs() <= vx_low_instant {
                self.walk_vx_zero_pause_ticks = 0;
                tgt_vx
            } else {
                self.walk_vx_zero_pause_ticks -= 1;
                0.0
            }
        } else if cur_vx.abs() <= vx_low_instant
            && tgt_vx.abs() <= vx_low_instant
            && (tgt_vx - cur_vx).abs() <= vx_low_instant
        {
            self.walk_vx_entered_high_reversal = false;
            tgt_vx
        } else if cur_vx * tgt_vx < -1e-6 {
            if cur_vx.abs() > WALK_VX_REVERSAL_PAUSE_ENTRY_MPS {
                self.walk_vx_entered_high_reversal = true;
            }
            let a_decel = vx_decel_max * WALK_VX_REVERSAL_SCALE;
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
            let step = vx_decel_max * dt;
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

    pub(super) fn active_command_limits(&self) -> CommandLimitsSpec {
        self.policies
            .active()
            .map(|p| p.graph.manifest().command_limits)
            .unwrap_or_default()
    }

    pub(super) fn effective_walk_limits(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
        handstand_active: bool,
    ) -> (f64, f64, f64) {
        let scale = self.speed_scale.clamp(MIN_SPEED_SCALE, MAX_SPEED_SCALE);
        let (raw_vx_base, mut vy_base, _) = lim.effective_limits(mode == SpeedMode::High);
        let mut vx_base = if mode == SpeedMode::Normal && self.active_policy_is_stairs() {
            raw_vx_base.min(STAIRS_NORMAL_VX_HARD_CAP_MPS)
        } else {
            raw_vx_base
        };
        if self.height.supported {
            if let Some(env) = self.height.velocity_envelope {
                let h = self.height.effective_velocity_height_m();
                vx_base = env.vx_cap_at_height(h, vx_base);
                vy_base = env.vy_cap_at_height(h, vy_base);
            }
        }
        let yaw_max = self.effective_yaw_limit(lim, mode, handstand_active);
        (vx_base * scale, vy_base * scale, yaw_max)
    }

    pub(super) fn effective_vx_reverse_limit(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
    ) -> f64 {
        let scale = self.speed_scale.clamp(MIN_SPEED_SCALE, MAX_SPEED_SCALE);
        let raw_rev = lim.effective_vx_reverse_max(mode == SpeedMode::High);
        let mut rev_base = if mode == SpeedMode::Normal && self.active_policy_is_stairs() {
            raw_rev.min(STAIRS_NORMAL_VX_REV_HARD_CAP_MPS)
        } else {
            raw_rev
        };
        if self.height.supported {
            if let Some(env) = self.height.velocity_envelope {
                let h = self.height.effective_velocity_height_m();
                rev_base = env.vx_cap_at_height(h, rev_base);
            }
        }
        rev_base * scale
    }

    pub(super) fn effective_yaw_limit(
        &self,
        lim: CommandLimitsSpec,
        mode: SpeedMode,
        handstand_active: bool,
    ) -> f64 {
        let scale = self.speed_scale.clamp(MIN_SPEED_SCALE, MAX_SPEED_SCALE);
        let (_, _, base) = lim.effective_limits(mode == SpeedMode::High);
        let mut unscaled = if !handstand_active {
            base
        } else if let Some(hs) = self.active_handstand_spec() {
            if let Some(explicit) = hs.handstand_yaw_max {
                explicit.max(base)
            } else if lim.yaw_max >= 9.0
                && hs.right_stick_yaw_gain > 1.0
                && hs.right_stick_yaw_gain <= 1.5
            {
                // Published v3.0 ExactSym manifest declares `yaw_max: 9.5` (T2 4-wheel spin) and
                // `right_stick_yaw_gain: 1.25` targeting Pose D' ±11.875 rad/s (`9.5 * 1.25`).
                (lim.yaw_max * hs.right_stick_yaw_gain).min(12.5)
            } else {
                base
            }
        } else {
            base
        };
        if self.height.supported && !handstand_active {
            if let Some(env) = self.height.velocity_envelope {
                let h = self.height.effective_velocity_height_m();
                unscaled = env.yaw_cap_at_height(h, unscaled);
            }
        }
        unscaled * scale
    }

    pub(super) fn shape_yunzhuo_yaw(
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

    pub(super) fn clamp_walk_for_mode(&self, cmd: WalkCommand, mode: SpeedMode) -> WalkCommand {
        let lim = self.active_command_limits();
        let (vx_lim, vy_lim, yaw_lim) = self.effective_walk_limits(lim, mode, self.handstand_cmd);
        let vx_rev_lim = self.effective_vx_reverse_limit(lim, mode);
        let clean = |v: f64| {
            if v == 0.0 {
                0.0
            } else {
                v
            }
        };
        WalkCommand {
            vx: clean(cmd.vx.clamp(-vx_rev_lim, vx_lim)),
            vy: clean(cmd.vy.clamp(-vy_lim, vy_lim)),
            yaw: clean(cmd.yaw.clamp(-yaw_lim, yaw_lim)),
        }
    }
}
