use anyhow::{bail, Result};
use doso_core::JointVec16;
use doso_policy::{BodyHeightSpec, HeightVelocityEnvelopeSpec};

/// Smoothstep entry blend (`3t^2 - 2t^3`) matching `blendWalkEntryAction` in `behaviour.dart`.
pub fn blend_walk_entry(
    entry: &JointVec16,
    policy: &JointVec16,
    frame: usize,
    total_frames: usize,
) -> JointVec16 {
    if total_frames == 0 || frame >= total_frames {
        return *policy;
    }
    let linear = (frame as f64 / total_frames as f64).clamp(0.0, 1.0);
    let smooth = linear * linear * (3.0 - 2.0 * linear);
    JointVec16::lerp(entry, policy, smooth)
}

/// Rate-limited body-height controller + 100-frame handover blender matching `body_height_handover.dart`.
#[derive(Debug, Clone)]
pub struct BodyHeightController {
    pub supported: bool,
    pub current_m: f64,
    pub target_m: f64,
    pub min_m: f64,
    pub max_m: f64,
    /// Standard standing dock height decoupled from `max_m` (defaults to `spec.default_m`).
    pub dock_m: f64,
    /// Latest FK-estimated physical base height (m) from live leg angles + IMU gravity.
    pub estimated_m: Option<f64>,
    pub rate_mps: f64,
    pub velocity_envelope: Option<HeightVelocityEnvelopeSpec>,
    handover_frames: usize,
    handover_progress: usize,
    entry_pose: JointVec16,
    entry_kp: JointVec16,
    entry_kd: JointVec16,
}

impl Default for BodyHeightController {
    fn default() -> Self {
        Self {
            supported: false,
            current_m: 0.0,
            target_m: 0.0,
            min_m: 0.25,
            max_m: 0.50,
            dock_m: 0.46,
            estimated_m: None,
            rate_mps: 0.05,
            velocity_envelope: None,
            handover_frames: 100,
            handover_progress: 100,
            entry_pose: JointVec16::zero(),
            entry_kp: JointVec16::zero(),
            entry_kd: JointVec16::zero(),
        }
    }
}

impl BodyHeightController {
    pub fn configure_from_spec(&mut self, spec: Option<&BodyHeightSpec>) {
        match spec {
            Some(s) => {
                let was_active = self.is_handover_active();
                self.supported = true;
                self.min_m = s.min_m;
                self.max_m = s.max_m;
                self.dock_m = s.resolved_dock_height_m();
                self.rate_mps = s.rate_mps;
                self.velocity_envelope = s.velocity_envelope;
                self.handover_frames = s.handover_frames;
                if !was_active {
                    self.handover_progress = s.handover_frames;
                }
                if self.target_m < s.min_m || self.target_m > s.max_m {
                    self.current_m = s.default_m;
                    self.target_m = s.default_m;
                } else {
                    self.current_m = self.current_m.clamp(s.min_m, s.max_m);
                }
            }
            None => {
                self.supported = false;
                self.current_m = 0.0;
                self.target_m = 0.0;
                self.dock_m = 0.0;
                self.estimated_m = None;
                self.velocity_envelope = None;
                self.handover_progress = self.handover_frames;
            }
        }
    }

    pub fn update_estimated_height(&mut self, est_m: Option<f64>) {
        self.estimated_m = est_m.filter(|v| v.is_finite());
    }

    /// Conservative operating height used for velocity attenuation: takes the minimum of
    /// commanded height and physical FK height (when valid) so lowering tapers `vy` proactively
    /// and rising waits until the legs physically extend.
    pub fn effective_velocity_height_m(&self) -> f64 {
        match self.estimated_m {
            Some(est) if est.is_finite() => self.current_m.min(est),
            _ => self.current_m,
        }
    }

    pub fn set_target(&mut self, height_m: f64, grounded: bool) -> Result<()> {
        if !self.supported {
            bail!("Active profile does not support body-height control");
        }
        if !height_m.is_finite() || height_m < self.min_m || height_m > self.max_m {
            bail!(
                "Target body height {:.3}m outside [{:.3}, {:.3}]m",
                height_m,
                self.min_m,
                self.max_m
            );
        }
        self.target_m = height_m;
        if grounded {
            self.current_m = height_m;
        }
        Ok(())
    }

    pub fn anchor_height(&mut self, height_m: f64) {
        if !self.supported || !height_m.is_finite() {
            return;
        }
        let clamped = height_m.clamp(self.min_m, self.max_m);
        self.current_m = clamped;
        self.target_m = clamped;
    }

    pub fn start_handover(&mut self, pose: JointVec16, kp: JointVec16, kd: JointVec16) {
        self.entry_pose = pose;
        self.entry_kp = kp;
        self.entry_kd = kd;
        self.handover_progress = 0;
    }

    pub fn clear_handover(&mut self) {
        self.handover_progress = self.handover_frames;
    }

    pub fn is_handover_active(&self) -> bool {
        self.supported && self.handover_progress < self.handover_frames
    }

    /// Advances `current_m` toward `target_m` at `rate_mps * dt_s`.
    pub fn tick_height(&mut self, dt_s: f64) -> f64 {
        self.tick_height_with_rate(dt_s, self.rate_mps)
    }

    /// Advances `current_m` toward `target_m` using an explicit ramp rate (`rate_mps * dt_s`).
    pub fn tick_height_with_rate(&mut self, dt_s: f64, rate_mps: f64) -> f64 {
        if !self.supported {
            return 0.0;
        }
        let max_step = rate_mps.max(0.0) * dt_s;
        let diff = self.target_m - self.current_m;
        self.current_m += diff.clamp(-max_step, max_step);
        self.current_m
    }

    /// Blends `(pose, kp, kd)` smoothly across `handover_frames` ticks when body-height control is supported.
    pub fn apply_handover(
        &mut self,
        target_pose: JointVec16,
        target_kp: JointVec16,
        target_kd: JointVec16,
    ) -> (JointVec16, JointVec16, JointVec16) {
        if !self.supported
            || self.handover_frames == 0
            || self.handover_progress >= self.handover_frames
        {
            return (target_pose, target_kp, target_kd);
        }
        let t = (self.handover_progress as f64 / self.handover_frames as f64).clamp(0.0, 1.0);
        let smooth = t * t * (3.0 - 2.0 * t);
        self.handover_progress += 1;
        (
            JointVec16::lerp(&self.entry_pose, &target_pose, smooth),
            JointVec16::lerp(&self.entry_kp, &target_kp, smooth),
            JointVec16::lerp(&self.entry_kd, &target_kd, smooth),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_from_spec_does_not_rearm_inactive_handover_when_frames_grow() {
        let mut ctrl = BodyHeightController::default();
        assert!(!ctrl.is_handover_active());

        ctrl.configure_from_spec(Some(&BodyHeightSpec {
            default_m: 0.40,
            min_m: 0.25,
            max_m: 0.50,
            dock_height_m: None,
            rate_mps: 0.1,
            handover_frames: 150,
            velocity_envelope: None,
        }));
        assert!(!ctrl.is_handover_active());
    }
}
