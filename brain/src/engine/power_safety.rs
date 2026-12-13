use doso_core::{
    flat_index_to_leg_can, FsmState, MitCmd16, ProprioFrame, NUM_JOINTS,
    ROBSTRIDE_FAULT_OVERVOLTAGE, WHEEL_START_INDEX,
};
use doso_safety::{SafetyGate, COMPRESSED_OVERVOLTAGE_BIT};

use super::types::*;
use super::BrainEngine;

impl BrainEngine {
    pub fn battery_alert(&self) -> BatteryAlertLevel {
        self.battery_alert
    }

    pub fn deferred_overvoltage_reported_mask(&self) -> u16 {
        self.ov_recovery.reported_joint_mask
    }

    pub fn deferred_overvoltage_snapshot(&self, now_us: u64) -> DeferredOvervoltageSnapshot {
        DeferredOvervoltageSnapshot {
            pending_joint_mask: self.ov_recovery.pending_joint_mask,
            reported_joint_mask: self.ov_recovery.reported_joint_mask,
            total_events: self.ov_recovery.total_events,
            recovered_count: self.ov_recovery.recovered_count,
            peak_vbus_v: self.ov_recovery.peak_vbus_v,
            regen_relief_active: now_us < self.ov_recovery.regen_relief_until_us,
        }
    }

    /// Temporarily limits ONLY wheel regenerative braking power after an online-cleared `overVoltage`
    /// spike so the shared DC bus drops back to safe margin while all 12 leg joints keep 100% stiffness.
    pub(super) fn apply_post_ov_wheel_regen_relief(cmd: &MitCmd16, proprio: &ProprioFrame) -> MitCmd16 {
        let mut out = *cmd;
        let mut regen_w = [0.0_f64; 4];
        let mut total_regen = 0.0_f64;
        for (w, rw) in regen_w.iter_mut().enumerate() {
            let idx = WHEEL_START_INDEX + w;
            let t = cmd.0[idx];
            let dq_meas = proprio.joints[idx].dq;
            if !dq_meas.is_finite() || !t.dq.is_finite() || !t.kd.is_finite() || !t.tau.is_finite()
            {
                continue;
            }
            let tau_est = t.tau + t.kd * (t.dq - dq_meas);
            let p_regen = -(tau_est * dq_meas);
            if p_regen > 0.0 {
                *rw = p_regen;
                total_regen += p_regen;
            }
        }
        if total_regen <= 0.0 {
            return out;
        }
        let mut per_wheel_scale = [1.0_f64; 4];
        let mut capped_total = 0.0_f64;
        for (rw, scale) in regen_w.iter().zip(per_wheel_scale.iter_mut()) {
            if *rw > OV_REGEN_RELIEF_PER_WHEEL_W {
                *scale = OV_REGEN_RELIEF_PER_WHEEL_W / *rw;
            }
            capped_total += *rw * *scale;
        }
        let global_scale = if capped_total > OV_REGEN_RELIEF_TOTAL_W {
            OV_REGEN_RELIEF_TOTAL_W / capped_total
        } else {
            1.0
        };
        for (w, (&rw, &pw_scale)) in regen_w.iter().zip(per_wheel_scale.iter()).enumerate() {
            if rw > 0.0 {
                let s = (pw_scale * global_scale).clamp(0.0, 1.0);
                if s < 0.9999 {
                    let idx = WHEEL_START_INDEX + w;
                    let t = &mut out.0[idx];
                    let dq_meas = proprio.joints[idx].dq;
                    t.dq = (dq_meas + s * (t.dq - dq_meas)).clamp(-44.0, 44.0);
                    t.tau *= s;
                }
            }
        }
        out
    }

    /// Vbus-gated proactive DC-bus regenerative braking guard for active locomotion (`Walking`,
    /// `BodyHeight` `Standing`, and height-dock / braking transitions).
    ///
    /// Leaves normal 14S battery braking (`<= 59.5 V`) completely un-derated so stairs/slope
    /// stopping authority is never weakened. Once DC bus voltage rises above full charge
    /// (`> 59.5 V` toward the `63 V` motor OV trip), sheds excess braking regeneration on the
    /// 4 wheels FIRST (preserving 100% of leg `kp` weight-bearing stiffness), and if legs alone
    /// still exceed the bus budget gently scales ONLY excess leg `kd` down to >= 55%.
    pub(super) fn apply_locomotion_bus_regen_guard(
        &mut self,
        cmd: &MitCmd16,
        proprio: &ProprioFrame,
        now_us: u64,
    ) -> MitCmd16 {
        let mut out = *cmd;
        let Some(vbus) =
            Self::fresh_bus_vbus_v(proprio, now_us).or_else(|| Self::pack_vbus_v(proprio))
        else {
            return out;
        };
        if !vbus.is_finite() || vbus <= WALK_REGEN_VBUS_TRIGGER_V {
            return out;
        }
        if vbus >= WALK_REGEN_VBUS_HIGH_RATE_V {
            self.hal.set_vbus_high_rate(true);
        }
        let ramp = ((vbus - WALK_REGEN_VBUS_TRIGGER_V)
            / (WALK_REGEN_VBUS_FULL_V - WALK_REGEN_VBUS_TRIGGER_V))
            .clamp(0.0, 1.0) as f64;
        let total_cap_w = WALK_REGEN_TRIGGER_TOTAL_CAP_W
            + ramp * (WALK_REGEN_HIGH_VBUS_TOTAL_CAP_W - WALK_REGEN_TRIGGER_TOTAL_CAP_W);
        let wheel_cap_w = WALK_REGEN_TRIGGER_WHEEL_CAP_W
            + ramp * (WALK_REGEN_HIGH_VBUS_WHEEL_CAP_W - WALK_REGEN_TRIGGER_WHEEL_CAP_W);

        let mut leg_regen_w = [0.0_f64; WHEEL_START_INDEX];
        let mut total_leg_regen_w = 0.0_f64;
        for (i, slot) in leg_regen_w.iter_mut().enumerate() {
            let t = cmd.0[i];
            let q_m = proprio.joints[i].q;
            let dq_m = proprio.joints[i].dq;
            if !q_m.is_finite()
                || !dq_m.is_finite()
                || !t.q.is_finite()
                || !t.dq.is_finite()
                || !t.kp.is_finite()
                || !t.kd.is_finite()
                || !t.tau.is_finite()
            {
                continue;
            }
            let tau_est = (t.tau + t.kp * (t.q - q_m) + t.kd * (t.dq - dq_m)).clamp(-120.0, 120.0);
            let p_regen = -(tau_est * dq_m);
            if p_regen > 0.0 {
                *slot = p_regen;
                total_leg_regen_w += p_regen;
            }
        }

        let mut wheel_regen_w = [0.0_f64; 4];
        let mut wheel_tau_est = [0.0_f64; 4];
        let mut total_wheel_regen_w = 0.0_f64;
        for w in 0..4 {
            let idx = WHEEL_START_INDEX + w;
            let t = cmd.0[idx];
            let dq_m = proprio.joints[idx].dq;
            if !dq_m.is_finite() || !t.dq.is_finite() || !t.kd.is_finite() || !t.tau.is_finite() {
                continue;
            }
            let tau_est = (t.tau + t.kd * (t.dq - dq_m)).clamp(-17.0, 17.0);
            let p_regen = -(tau_est * dq_m);
            if p_regen > 0.0 {
                wheel_regen_w[w] = p_regen;
                wheel_tau_est[w] = tau_est;
                total_wheel_regen_w += p_regen;
            }
        }

        let needs_wheel_clip = total_leg_regen_w + total_wheel_regen_w > total_cap_w
            || wheel_regen_w.iter().any(|&p| p > wheel_cap_w);
        if !needs_wheel_clip {
            return out;
        }

        // Priority 1: shed excess regeneration on wheels while keeping leg support 100% stiff.
        if total_wheel_regen_w > 0.0 {
            let mut per_wheel_scale = [1.0_f64; 4];
            let mut capped_wheel_total = 0.0_f64;
            for (rw, sc) in wheel_regen_w.iter().zip(per_wheel_scale.iter_mut()) {
                if *rw > wheel_cap_w {
                    *sc = wheel_cap_w / *rw;
                }
                capped_wheel_total += *rw * *sc;
            }
            let wheel_budget_w = (total_cap_w - total_leg_regen_w).max(0.0);
            let global_wheel_scale = if capped_wheel_total > wheel_budget_w {
                wheel_budget_w / capped_wheel_total.max(1e-6)
            } else {
                1.0
            };
            for (w, (&rw, &pw_sc)) in wheel_regen_w.iter().zip(per_wheel_scale.iter()).enumerate() {
                if rw > 0.0 {
                    let s = (pw_sc * global_wheel_scale).clamp(0.0, 1.0);
                    if s < 0.9999 {
                        let idx = WHEEL_START_INDEX + w;
                        let t = &mut out.0[idx];
                        let dq_m = proprio.joints[idx].dq;
                        let target_tau = s * wheel_tau_est[w];
                        t.tau *= s;
                        if t.kd > 1e-6 {
                            t.dq = (dq_m + (target_tau - t.tau) / t.kd).clamp(-44.0, 44.0);
                        } else {
                            t.dq = (dq_m + s * (t.dq - dq_m)).clamp(-44.0, 44.0);
                        }
                    }
                }
            }
        }

        // Priority 2: if leg regeneration alone exceeds total bus budget, soften ONLY excess leg
        // damping `kd` (down to safe floor >= 55% nominal) on high-regen joints; never reduce `kp`.
        if total_leg_regen_w > total_cap_w {
            let leg_scale = (total_cap_w / total_leg_regen_w).clamp(WALK_REGEN_LEG_KD_FLOOR_SCALE, 1.0);
            for (i, &p_leg) in leg_regen_w.iter().enumerate() {
                if p_leg > WALK_REGEN_LEG_JOINT_TRIGGER_W {
                    out.0[i].kd = (out.0[i].kd * leg_scale).max(1.0);
                }
            }
        }
        out
    }

    pub fn fresh_max_vbus_v(proprio: &ProprioFrame, now_us: u64) -> Option<f32> {
        let mut max_v: Option<f32> = None;
        for j in &proprio.joints {
            if j.online
                && j.vbus_updated_us > 0
                && now_us.saturating_sub(j.vbus_updated_us) <= doso_hal::OV_FRESH_VBUS_MAX_AGE_US
                && j.vbus_v.is_finite()
                && j.vbus_v > 1.0
            {
                max_v = Some(max_v.map_or(j.vbus_v, |m| m.max(j.vbus_v)));
            }
        }
        max_v
    }

    pub fn fresh_bus_vbus_v(proprio: &ProprioFrame, now_us: u64) -> Option<f32> {
        let mut vals = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &proprio.joints {
            if j.online
                && j.vbus_updated_us > 0
                && now_us.saturating_sub(j.vbus_updated_us) <= doso_hal::OV_FRESH_VBUS_MAX_AGE_US
                && j.vbus_v.is_finite()
                && j.vbus_v > 1.0
            {
                vals[n] = j.vbus_v;
                n += 1;
            }
        }
        if n == 0 {
            return None;
        }
        vals[..n].sort_by(f32::total_cmp);
        if n <= 2 {
            Some(vals[n - 1])
        } else {
            Some(vals[n / 2])
        }
    }

    pub(super) fn ov_joints_max_vbus_v(proprio: &ProprioFrame, ov_mask: u16) -> Option<f32> {
        let mut max_v: Option<f32> = None;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if (ov_mask & (1u16 << idx)) != 0 && j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0
            {
                max_v = Some(max_v.map_or(j.vbus_v, |m| m.max(j.vbus_v)));
            }
        }
        max_v
    }

    pub(super) fn arm_grounded_overvoltage_clear_if_needed(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.shutting_down
            || self.recovery.selected()
            || !self.safety.latched_trip_is_pure_overvoltage()
        {
            return;
        }
        self.ov_recovery.pending_grounded_clear = true;
        self.ov_recovery.grounded_clear_attempts = 0;
        self.ov_recovery.grounded_clear_last_tx_us = 0;
        self.ov_recovery.grounded_clear_exhausted = false;
        let vbus = Self::fresh_bus_vbus_v(proprio, now_us).or_else(|| Self::pack_vbus_v(proprio));
        if vbus.is_none() || vbus.unwrap_or(0.0) >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V {
            self.hal.set_vbus_high_rate(true);
        }
    }

    pub(super) fn maybe_auto_clear_grounded_overvoltage(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.fsm != FsmState::Grounded
            || self.safety.motor_output_enabled()
            || self.shutting_down
            || self.recovery.selected()
        {
            return;
        }
        let max_temp_c = self.safety.config().max_temp_c;
        let mut current_ov_mask = 0u16;
        let mut any_non_ov_fault = false;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if !j.online {
                continue;
            }
            if SafetyGate::is_overvoltage_only_fault(j, max_temp_c) {
                current_ov_mask |= 1u16 << idx;
            } else if j.fault_bits != 0
                || j.error_bits != 0
                || !j.temp_c.is_finite()
                || j.temp_c > max_temp_c
            {
                any_non_ov_fault = true;
            }
        }
        if any_non_ov_fault {
            if self.ov_recovery.pending_grounded_clear {
                tracing::warn!(
                    "Aborting grounded overVoltage auto-clear due to non-OV fault or overtemp"
                );
            }
            self.safety.clear_pure_ov_only_flag();
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_attempts = 0;
            self.ov_recovery.grounded_clear_exhausted = false;
            return;
        }
        if self.ov_recovery.grounded_clear_exhausted {
            return;
        }
        if self.safety.latched_trip_is_pure_overvoltage() {
            self.ov_recovery.pending_grounded_clear = true;
        }
        let need_cleanup = self.ov_recovery.pending_grounded_clear || current_ov_mask != 0;
        if !need_cleanup {
            return;
        }

        let fresh_vbus = Self::fresh_bus_vbus_v(proprio, now_us);
        let known_vbus = fresh_vbus
            .or_else(|| Self::ov_joints_max_vbus_v(proprio, current_ov_mask))
            .or_else(|| Self::pack_vbus_v(proprio));
        let vbus_unknown_on_can = self.hal.name().starts_with("socketcan") && fresh_vbus.is_none();
        if vbus_unknown_on_can || known_vbus.is_some_and(|v| v >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V)
        {
            if !self.ov_recovery.pending_grounded_clear {
                tracing::warn!(
                    vbus_v = known_vbus.unwrap_or(0.0),
                    unknown = vbus_unknown_on_can,
                    "Deferring grounded overVoltage clear while fresh bus voltage is missing or >= 62.5V"
                );
            }
            self.ov_recovery.pending_grounded_clear = true;
            self.hal.set_vbus_high_rate(true);
            return;
        }
        let vbus = known_vbus;

        let all_online_clean = proprio.online_mask() != 0
            && proprio
                .joints
                .iter()
                .filter(|j| j.online)
                .all(|j| j.fault_bits == 0 && j.error_bits == 0 && j.status_code == 0)
            && self.hal.motor_disable_confirmed();
        if self.ov_recovery.grounded_clear_attempts > 0 && all_online_clean {
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_attempts = 0;
            self.ov_recovery.grounded_clear_last_tx_us = 0;
            self.ov_recovery.grounded_clear_exhausted = false;
            if !self.is_jump_active()
                && !self.is_broadjump_active()
                && self.hal.ov_recovery_active_mask() == 0
                && now_us >= self.ov_recovery.vbus_high_rate_until_us
            {
                self.hal.set_vbus_high_rate(false);
            }
            let released = self.safety.release_pure_ov_latch_when_grounded();
            tracing::info!(
                reported_mask = format_args!("0x{:04x}", self.ov_recovery.reported_joint_mask),
                released_latch = released,
                "Grounded sustained overVoltage hardware faults cleared (<62.5V)"
            );
            return;
        }

        if self.ov_recovery.grounded_clear_attempts >= OV_GROUNDED_CLEAR_MAX_ATTEMPTS {
            self.ov_recovery.pending_grounded_clear = false;
            self.ov_recovery.grounded_clear_exhausted = true;
            tracing::warn!(
                attempts = self.ov_recovery.grounded_clear_attempts,
                current_ov_mask = format_args!("0x{current_ov_mask:04x}"),
                "Grounded overVoltage auto-clear exhausted retries; keeping SafetyGate latched"
            );
            return;
        }

        let due = self.ov_recovery.grounded_clear_last_tx_us == 0
            || now_us.saturating_sub(self.ov_recovery.grounded_clear_last_tx_us)
                >= OV_GROUNDED_CLEAR_RETRY_US;
        if due {
            if self.safety.latched_trip_is_pure_overvoltage() {
                self.ov_recovery.pending_grounded_clear = true;
            }
            self.ov_recovery.reported_joint_mask |= current_ov_mask;
            let _ = self.hal.disable_motors(true);
            self.ov_recovery.grounded_clear_last_tx_us = now_us.max(1);
            self.ov_recovery.grounded_clear_attempts =
                self.ov_recovery.grounded_clear_attempts.saturating_add(1);
            tracing::warn!(
                attempt = self.ov_recovery.grounded_clear_attempts,
                vbus_v = vbus.unwrap_or(0.0),
                ov_mask = format_args!("0x{current_ov_mask:04x}"),
                "Grounded sustained overVoltage auto-clear issued Type-4(clear=1)"
            );
        }
    }

    /// Detects pure `overVoltage` on 1..=4 energized joints and triggers non-blocking single-joint
    /// `Type-4(clear=1) -> Type-3(enable)` online recovery plus a 400ms wheel regen-relief window,
    /// suppressing immediate `SafetyGate` trips while deferring error reporting until stabilized.
    pub(super) fn process_online_overvoltage_recovery(&mut self, proprio: &mut ProprioFrame, now_us: u64) {
        let mut hal_active = self.hal.ov_recovery_active_mask();
        let hal_failed = self.hal.take_ov_recovery_failed_mask();
        if self.ov_recovery.vbus_high_rate_until_us > 0
            && now_us >= self.ov_recovery.vbus_high_rate_until_us
        {
            self.ov_recovery.vbus_high_rate_until_us = 0;
        }
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .filter(|j| j.online && j.dq.is_finite())
            .map(|j| j.dq.abs())
            .fold(0.0_f64, f64::max);
        let high_speed_walking = (self.fsm == FsmState::Walking
            || matches!(
                self.transition_task,
                Some(TransitionTask::WalkBrakeThen { .. })
            ))
            && max_wheel_dq >= WALK_HIGH_SPEED_VBUS_WHEEL_RAD_S;
        self.hal.set_vbus_high_rate(
            self.is_jump_active()
                || self.is_broadjump_active()
                || hal_active != 0
                || self.ov_recovery.vbus_high_rate_until_us > now_us
                || self.ov_recovery.pending_grounded_clear
                || high_speed_walking,
        );

        for idx in 0..NUM_JOINTS {
            let bit = 1u16 << idx;
            let confirmed_online = proprio.joints[idx].online
                && proprio.joints[idx].status_code == 2
                && proprio.joints[idx].fault_bits == 0
                && proprio.joints[idx].error_bits == 0;
            if (hal_active & bit) == 0
                && (hal_failed & bit) == 0
                && (now_us >= self.ov_recovery.recovering_until_us[idx] || confirmed_online)
            {
                self.ov_recovery.silent_recovering_mask &= !bit;
            }
            if now_us < self.ov_recovery.recovering_until_us[idx]
                && (hal_active & bit) == 0
                && confirmed_online
            {
                self.ov_recovery.recovering_until_us[idx] = 0;
            }
        }

        if hal_failed != 0 {
            for idx in 0..NUM_JOINTS {
                if (hal_failed & (1u16 << idx)) != 0 {
                    self.ov_recovery.recovering_until_us[idx] = 0;
                }
            }
            let ov_failed = hal_failed & !self.ov_recovery.silent_recovering_mask;
            self.ov_recovery.silent_recovering_mask &= !hal_failed;
            if ov_failed != 0 {
                self.ov_recovery.pending_joint_mask |= ov_failed;
                self.ov_recovery.flush_pending_to_reported();
            }
            tracing::warn!(
                failed_mask = format_args!("0x{hal_failed:04x}"),
                "Online single-motor overVoltage recovery failed/timed out without confirming status_code=2; escalating to SafetyGate"
            );
            if self.safety.motor_output_enabled()
                && self.safety.latched_fault().is_none()
                && self.fsm != FsmState::Damping
            {
                self.safety.set_ov_recovering_mask(0);
                self.safety
                    .latch_soft_fault(proprio, doso_safety::SafetyTripReason::MotorFaultOrOvertemp);
                self.on_safety_dispatch_trip(
                    proprio,
                    doso_safety::SafetyTripReason::MotorFaultOrOvertemp,
                );
                return;
            }
        }

        if !self.safety.motor_output_enabled()
            || self.safety.latched_fault().is_some()
            || self.fsm == FsmState::Damping
        {
            self.safety.set_ov_recovering_mask(0);
            self.ov_recovery.high_vbus_since_us = 0;
            self.ov_recovery.silent_disable_streak = [0; NUM_JOINTS];
            self.ov_recovery.silent_recovering_mask = 0;
            return;
        }
        let max_temp_c = self.safety.config().max_temp_c;
        let past_enable_grace = self.safety.past_enable_status_grace(now_us);
        let mut ov_mask = 0u16;
        let mut ov_count = 0usize;
        let mut silent_ready_mask = 0u16;
        let mut silent_ready_count = 0usize;
        let mut any_non_ov_fault = false;
        for (idx, j) in proprio.joints.iter().enumerate() {
            if !j.online {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                continue;
            }
            if SafetyGate::is_overvoltage_only_fault(j, max_temp_c) {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                ov_mask |= 1u16 << idx;
                ov_count += 1;
            } else if j.fault_bits != 0
                || j.error_bits != 0
                || !j.temp_c.is_finite()
                || j.temp_c > max_temp_c
            {
                self.ov_recovery.silent_disable_streak[idx] = 0;
                any_non_ov_fault = true;
            } else if (hal_active & (1u16 << idx)) != 0
                || now_us < self.ov_recovery.recovering_until_us[idx]
            {
                self.ov_recovery.silent_disable_streak[idx] = 0;
            } else if past_enable_grace && j.status_code == 0 {
                self.ov_recovery.silent_disable_streak[idx] =
                    self.ov_recovery.silent_disable_streak[idx].saturating_add(1);
                if self.ov_recovery.silent_disable_streak[idx] >= SILENT_DISABLE_DEBOUNCE_TICKS {
                    silent_ready_mask |= 1u16 << idx;
                    silent_ready_count += 1;
                }
            } else {
                self.ov_recovery.silent_disable_streak[idx] = 0;
            }
        }
        if ov_count == 0 && silent_ready_count == 0 {
            let mut active_suppress = hal_active;
            for (idx, &until) in self.ov_recovery.recovering_until_us.iter().enumerate() {
                if now_us < until {
                    active_suppress |= 1u16 << idx;
                }
            }
            self.safety.set_ov_recovering_mask(active_suppress);
            if hal_active == 0
                || Self::fresh_bus_vbus_v(proprio, now_us)
                    .is_some_and(|v| v < OV_ONLINE_SUSTAINED_VBUS_ABORT_V)
            {
                self.ov_recovery.high_vbus_since_us = 0;
            }
            return;
        }
        let fresh_vbus = Self::fresh_bus_vbus_v(proprio, now_us)
            .or_else(|| {
                if ov_mask != 0 {
                    Self::ov_joints_max_vbus_v(proprio, ov_mask)
                } else {
                    None
                }
            })
            .or_else(|| Self::pack_vbus_v(proprio));
        if let Some(v) = fresh_vbus {
            if v.is_finite() && v > self.ov_recovery.peak_vbus_v {
                self.ov_recovery.peak_vbus_v = v;
            }
        }
        let vbus_high = fresh_vbus.unwrap_or(0.0) >= OV_ONLINE_SUSTAINED_VBUS_ABORT_V;
        let sustained_high_vbus = if vbus_high {
            if !self.hal.name().starts_with("socketcan") {
                true
            } else {
                if self.ov_recovery.high_vbus_since_us == 0 {
                    self.ov_recovery.high_vbus_since_us = now_us.max(1);
                }
                now_us.saturating_sub(self.ov_recovery.high_vbus_since_us)
                    >= OV_SUSTAINED_HIGH_VBUS_ABORT_US
            }
        } else {
            self.ov_recovery.high_vbus_since_us = 0;
            false
        };
        if any_non_ov_fault || ov_count > OV_ONLINE_MAX_SIMULTANEOUS_JOINTS || sustained_high_vbus {
            tracing::warn!(
                ov_mask = format_args!("0x{ov_mask:04x}"),
                ov_count,
                any_non_ov_fault,
                fresh_vbus_v = fresh_vbus.unwrap_or(0.0),
                sustained_high_vbus,
                "Bypassing online overVoltage clear (storm/high-vbus/mixed-fault); letting SafetyGate handle"
            );
            self.ov_recovery.pending_joint_mask |= ov_mask;
            self.ov_recovery.flush_pending_to_reported();
            let suppress_mask =
                if ov_count > OV_ONLINE_MAX_SIMULTANEOUS_JOINTS || sustained_high_vbus {
                    0
                } else {
                    hal_active
                };
            self.safety.set_ov_recovering_mask(suppress_mask);
            return;
        }

        for idx in 0..NUM_JOINTS {
            if (ov_mask & (1u16 << idx)) == 0 {
                continue;
            }
            if (hal_active & (1u16 << idx)) != 0
                || now_us < self.ov_recovery.recovering_until_us[idx]
            {
                proprio.joints[idx].fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
                proprio.joints[idx].error_bits &= !COMPRESSED_OVERVOLTAGE_BIT;
                continue;
            }
            let cooldown_ok = self.ov_recovery.last_attempt_us[idx] == 0
                || now_us.saturating_sub(self.ov_recovery.last_attempt_us[idx])
                    >= OV_ONLINE_PER_JOINT_COOLDOWN_US;
            let joint_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.per_joint_recent_us[idx],
                now_us,
            );
            let global_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.global_recent_us,
                now_us,
            );
            if !cooldown_ok
                || joint_attempts >= OV_ONLINE_MAX_PER_JOINT_IN_WINDOW
                || global_attempts >= OV_ONLINE_MAX_GLOBAL_IN_WINDOW
            {
                tracing::warn!(
                    joint_idx = idx,
                    cooldown_ok,
                    joint_attempts,
                    global_attempts,
                    "Online overVoltage recovery budget exhausted; escalating to SafetyGate soft-damp"
                );
                self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                self.ov_recovery.flush_pending_to_reported();
                continue;
            }
            match self.hal.recover_overvoltage_joint(idx, now_us) {
                Ok(true) => {
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.per_joint_recent_us[idx],
                        now_us,
                    );
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.global_recent_us,
                        now_us,
                    );
                    self.ov_recovery.last_attempt_us[idx] = now_us.max(1);
                    self.ov_recovery.recovering_until_us[idx] =
                        now_us.saturating_add(OV_ONLINE_RECOVERING_WINDOW_US);
                    self.ov_recovery.regen_relief_until_us = self
                        .ov_recovery
                        .regen_relief_until_us
                        .max(now_us.saturating_add(OV_ONLINE_REGEN_RELIEF_US));
                    self.ov_recovery.vbus_high_rate_until_us = self
                        .ov_recovery
                        .vbus_high_rate_until_us
                        .max(now_us.saturating_add(OV_ONLINE_VBUS_HIGH_RATE_US));
                    self.hal.set_vbus_high_rate(true);
                    self.ov_recovery.silent_recovering_mask &= !(1u16 << idx);
                    self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                    self.ov_recovery.total_events = self.ov_recovery.total_events.saturating_add(1);
                    self.ov_recovery.recovered_count =
                        self.ov_recovery.recovered_count.saturating_add(1);
                    self.ov_recovery.last_event_us = now_us;
                    self.ov_recovery.stable_ticks = 0;

                    proprio.joints[idx].fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
                    proprio.joints[idx].error_bits &= !COMPRESSED_OVERVOLTAGE_BIT;

                    let (leg_label, can_id) = flat_index_to_leg_can(idx)
                        .map(|(l, id)| (l.label(), id))
                        .unwrap_or(("?", 0));
                    tracing::warn!(
                        joint_idx = idx,
                        leg = leg_label,
                        can_id,
                        vbus_v = proprio.joints[idx].vbus_v,
                        joint_attempts = joint_attempts + 1,
                        global_attempts = global_attempts + 1,
                        "Online single-motor overVoltage clear+reenable initiated (deferring error report until stabilized)"
                    );
                }
                Ok(false) | Err(_) => {
                    self.ov_recovery.pending_joint_mask |= 1u16 << idx;
                    self.ov_recovery.flush_pending_to_reported();
                }
            }
        }
        if silent_ready_count > SILENT_DISABLE_MAX_SIMULTANEOUS_JOINTS {
            tracing::warn!(
                silent_ready_mask = format_args!("0x{silent_ready_mask:04x}"),
                silent_ready_count,
                "Bypassing online silent status_code=0 clear (too many simultaneous drops); letting SafetyGate handle"
            );
            silent_ready_mask = 0;
        }
        for idx in 0..NUM_JOINTS {
            if (silent_ready_mask & (1u16 << idx)) == 0 {
                continue;
            }
            let cooldown_ok = self.ov_recovery.last_attempt_us[idx] == 0
                || now_us.saturating_sub(self.ov_recovery.last_attempt_us[idx])
                    >= OV_ONLINE_PER_JOINT_COOLDOWN_US;
            let silent_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.silent_disable_recent_us[idx],
                now_us,
            );
            let global_attempts = OvervoltageRecoveryState::count_in_window(
                &self.ov_recovery.global_recent_us,
                now_us,
            );
            if !cooldown_ok
                || silent_attempts >= SILENT_DISABLE_MAX_PER_JOINT_IN_WINDOW
                || global_attempts >= OV_ONLINE_MAX_GLOBAL_IN_WINDOW
            {
                tracing::warn!(
                    joint_idx = idx,
                    cooldown_ok,
                    silent_attempts,
                    global_attempts,
                    "Online silent status_code=0 recovery budget exhausted; letting SafetyGate handle"
                );
                continue;
            }
            match self.hal.recover_silent_disable_joint(idx, now_us) {
                Ok(true) => {
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.silent_disable_recent_us[idx],
                        now_us,
                    );
                    OvervoltageRecoveryState::record_attempt(
                        &mut self.ov_recovery.global_recent_us,
                        now_us,
                    );
                    self.ov_recovery.last_attempt_us[idx] = now_us.max(1);
                    self.ov_recovery.recovering_until_us[idx] =
                        now_us.saturating_add(OV_ONLINE_RECOVERING_WINDOW_US);
                    self.ov_recovery.regen_relief_until_us = self
                        .ov_recovery
                        .regen_relief_until_us
                        .max(now_us.saturating_add(OV_ONLINE_REGEN_RELIEF_US));
                    self.ov_recovery.vbus_high_rate_until_us = self
                        .ov_recovery
                        .vbus_high_rate_until_us
                        .max(now_us.saturating_add(OV_ONLINE_VBUS_HIGH_RATE_US));
                    self.hal.set_vbus_high_rate(true);
                    self.ov_recovery.silent_recovering_mask |= 1u16 << idx;
                    self.ov_recovery.silent_disable_streak[idx] = 0;
                    self.ov_recovery.total_events = self.ov_recovery.total_events.saturating_add(1);
                    self.ov_recovery.recovered_count =
                        self.ov_recovery.recovered_count.saturating_add(1);
                    self.ov_recovery.last_event_us = now_us;

                    let (leg_label, can_id) = flat_index_to_leg_can(idx)
                        .map(|(l, id)| (l.label(), id))
                        .unwrap_or(("?", 0));
                    tracing::warn!(
                        joint_idx = idx,
                        leg = leg_label,
                        can_id,
                        vbus_v = proprio.joints[idx].vbus_v,
                        silent_attempts = silent_attempts + 1,
                        global_attempts = global_attempts + 1,
                        "Online single-motor silent status_code=0 clear+reenable initiated"
                    );
                }
                Ok(false) | Err(_) => {
                    self.ov_recovery.silent_disable_streak[idx] = 0;
                    tracing::warn!(
                        joint_idx = idx,
                        "Online silent status_code=0 recovery rejected by HAL; letting SafetyGate handle"
                    );
                }
            }
        }
        hal_active = self.hal.ov_recovery_active_mask();
        let mut active_suppress = hal_active;
        for (idx, &until) in self.ov_recovery.recovering_until_us.iter().enumerate() {
            if now_us < until {
                active_suppress |= 1u16 << idx;
            }
        }
        self.safety.set_ov_recovering_mask(active_suppress);
    }

    /// Surfaces deferred online-cleared `overVoltage` warnings once the robot has stabilized
    /// (upright and stationary for 0.5s in Standing/zero-cmd Walking, or safely Grounded).
    pub(super) fn update_deferred_overvoltage_report(&mut self, proprio: &ProprioFrame, now_us: u64) {
        if self.ov_recovery.pending_joint_mask == 0 {
            self.ov_recovery.stable_ticks = 0;
            return;
        }
        if self.hal.ov_recovery_active_mask() != 0
            || self
                .ov_recovery
                .recovering_until_us
                .iter()
                .any(|&until| now_us < until)
        {
            self.ov_recovery.stable_ticks = 0;
            return;
        }
        let upright_cos = -proprio.imu.projected_gravity[2];
        let max_wheel_dq = proprio.joints[WHEEL_START_INDEX..NUM_JOINTS]
            .iter()
            .map(|j| {
                if j.dq.is_finite() {
                    j.dq.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        let max_gyro = proprio
            .imu
            .gyro_rad_s
            .iter()
            .map(|&g| {
                if g.is_finite() {
                    g.abs()
                } else {
                    f64::INFINITY
                }
            })
            .fold(0.0_f64, f64::max);
        let fsm_steady = self.fsm == FsmState::Grounded
            || self.fsm == FsmState::Standing
            || (self.fsm == FsmState::Walking
                && self.walk_cmd.is_zero()
                && !self.handstand_cmd
                && !self.is_broadjump_active());
        let physically_steady = max_wheel_dq <= OV_DEFERRED_STABLE_WHEEL_MAX_RAD_S
            && max_gyro <= OV_DEFERRED_STABLE_GYRO_MAX_RAD_S
            && (self.fsm == FsmState::Grounded
                || (proprio.imu.online
                    && upright_cos.is_finite()
                    && upright_cos >= OV_DEFERRED_STABLE_UPRIGHT_COS));
        if fsm_steady && physically_steady {
            self.ov_recovery.stable_ticks = self.ov_recovery.stable_ticks.saturating_add(1);
            if self.fsm == FsmState::Grounded
                || self.ov_recovery.stable_ticks >= OV_DEFERRED_STABLE_TICKS_REQUIRED
            {
                let reported = self.ov_recovery.flush_pending_to_reported();
                if reported != 0 {
                    tracing::warn!(
                        fsm = ?self.fsm,
                        joint_mask = format_args!("0x{reported:04x}"),
                        total_events = self.ov_recovery.total_events,
                        recovered = self.ov_recovery.recovered_count,
                        peak_vbus_v = format_args!("{:.2}", self.ov_recovery.peak_vbus_v),
                        "Robot stabilized; reporting deferred online-cleared overVoltage fault(s)"
                    );
                }
            }
        } else {
            self.ov_recovery.stable_ticks = 0;
        }
    }

    pub fn low_voltage_lockout(&self) -> bool {
        false
    }

    pub fn set_low_voltage_config(&mut self, cfg: LowVoltageConfig) {
        self.low_voltage_cfg = cfg;
    }

    /// Computes pack bus voltage using the median of online joint samples (>= 4 samples)
    /// so a single stale/sagging motor reading never misreports whole-pack voltage.
    pub fn pack_vbus_v(proprio: &ProprioFrame) -> Option<f32> {
        let mut vbus_samples = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &proprio.joints {
            if j.online && j.vbus_v.is_finite() && j.vbus_v > 1.0 {
                vbus_samples[n] = j.vbus_v;
                n += 1;
            }
        }
        vbus_samples[..n].sort_by(f32::total_cmp);
        if n == 0 {
            None
        } else if n >= 4 {
            Some(vbus_samples[n / 2])
        } else {
            Some(vbus_samples[0])
        }
    }

    pub(super) fn tick_low_voltage_protection(&mut self, proprio: &ProprioFrame) {
        let Some(v) = Self::pack_vbus_v(proprio) else {
            self.low_voltage_ticks = 0;
            self.low_voltage_warn_ticks = 0;
            self.low_voltage_clear_ticks = 0;
            return;
        };

        let cfg = self.low_voltage_cfg;

        if v < cfg.critical_v {
            self.low_voltage_clear_ticks = 0;
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            self.low_voltage_ticks = self.low_voltage_ticks.saturating_add(1);
            if self.low_voltage_ticks >= cfg.critical_debounce_ticks {
                if self.battery_alert != BatteryAlertLevel::Critical {
                    tracing::error!(
                        vbus_min_v = v,
                        threshold_v = cfg.critical_v,
                        fsm = ?self.fsm,
                        "CRITICAL LOW VOLTAGE ALERT: bus voltage critically low (telemetry only)"
                    );
                }
                self.battery_alert = BatteryAlertLevel::Critical;
                self.low_voltage_ticks = 0;
            }
            return;
        }
        self.low_voltage_ticks = 0;

        if v < cfg.warn_v {
            self.low_voltage_warn_ticks = self.low_voltage_warn_ticks.saturating_add(1);
            if self.battery_alert == BatteryAlertLevel::Critical && v >= cfg.lockout_release_v {
                self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
                if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                    self.battery_alert = BatteryAlertLevel::Low;
                    self.low_voltage_clear_ticks = 0;
                }
            } else {
                self.low_voltage_clear_ticks = 0;
                if self.low_voltage_warn_ticks >= cfg.warn_debounce_ticks
                    && self.battery_alert == BatteryAlertLevel::Normal
                {
                    tracing::warn!(
                        vbus_min_v = v,
                        threshold_v = cfg.warn_v,
                        "LOW BATTERY WARNING: bus voltage below alert threshold"
                    );
                    self.battery_alert = BatteryAlertLevel::Low;
                }
            }
            return;
        }
        self.low_voltage_warn_ticks = 0;

        if v >= cfg.warn_clear_v {
            if self.battery_alert != BatteryAlertLevel::Normal {
                self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
                if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                    self.battery_alert = BatteryAlertLevel::Normal;
                    self.low_voltage_clear_ticks = 0;
                }
            } else {
                self.low_voltage_clear_ticks = 0;
            }
        } else if self.battery_alert == BatteryAlertLevel::Critical && v >= cfg.lockout_release_v {
            self.low_voltage_clear_ticks = self.low_voltage_clear_ticks.saturating_add(1);
            if self.low_voltage_clear_ticks >= cfg.clear_debounce_ticks {
                self.battery_alert = BatteryAlertLevel::Low;
                self.low_voltage_clear_ticks = 0;
            }
        } else {
            self.low_voltage_clear_ticks = 0;
        }
    }

    pub(super) fn is_proprio_stationary(proprio: &ProprioFrame) -> bool {
        for j in &proprio.joints[..WHEEL_START_INDEX] {
            if !j.dq.is_finite() || j.dq.abs() > DAMP_LEG_VEL_THRESH_RAD_S {
                return false;
            }
        }
        for j in &proprio.joints[WHEEL_START_INDEX..NUM_JOINTS] {
            if !j.dq.is_finite() || j.dq.abs() > DAMP_WHEEL_VEL_THRESH_RAD_S {
                return false;
            }
        }
        proprio
            .imu
            .gyro_rad_s
            .iter()
            .all(|&g| g.is_finite() && g.abs() <= DAMP_GYRO_THRESH_RAD_S)
    }
}
