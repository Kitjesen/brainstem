#![forbid(unsafe_code)]

use anyhow::{bail, Result};
use doso_core::kinematics::motor_limits_for_flat_index;
use doso_core::{
    flat_index_to_leg_can, JointFeedback, MitCmd16, MitTarget, ProprioFrame, NUM_JOINTS,
    ROBSTRIDE_FAULT_BUS_VOLTAGE_MASK, WHEEL_START_INDEX,
};
use doso_hal::HalBackend;

/// Final software joint position envelope matching `_deployActionMin`/`_deployActionMax` in `behaviour.dart`,
/// with rear calves (`RR_calf = 8`, `RL_calf = 11`) extended to support Parallel All-Elbow (`>>`) poses.
pub const DEPLOY_ACTION_MIN: [f64; NUM_JOINTS] = [
    -0.39,
    -3.12,
    0.02,
    -0.39,
    0.02,
    -3.12,
    -0.39,
    0.02,
    -5.65,
    -0.39,
    -3.12,
    -3.12,
    -37.69911184307752,
    -37.69911184307752,
    -37.69911184307752,
    -37.69911184307752,
];

pub const DEPLOY_ACTION_MAX: [f64; NUM_JOINTS] = [
    0.39,
    -0.02,
    3.12,
    0.39,
    3.12,
    -0.02,
    0.39,
    3.12,
    3.12,
    0.39,
    -0.02,
    5.65,
    37.69911184307752,
    37.69911184307752,
    37.69911184307752,
    37.69911184307752,
];

/// Default maximum acceptable proprioception age (us) before tripping `StaleProprioception`.
pub const DEFAULT_MAX_PROPRIO_AGE_US: u64 = 1_000_000;
/// Debounce window (us) for transient shared-bus underVoltage/overVoltage bits during dynamic jumps/braking.
pub const DEFAULT_BUS_VOLTAGE_FAULT_DEBOUNCE_US: u64 = 150_000;

/// Compressed `error_bits` synthetic bit for RobStride Type-21 `overVoltage`.
pub const COMPRESSED_OVERVOLTAGE_BIT: u8 = 1 << 6;
const COMPRESSED_BUS_VOLTAGE_MASK: u8 = (1 << 0) | COMPRESSED_OVERVOLTAGE_BIT;

#[derive(Debug, Clone)]
pub struct SafetyConfig {
    pub allow_motor_enable: bool,
    pub max_proprio_age_us: u64,
    pub bus_voltage_fault_debounce_us: u64,
    pub max_temp_c: f32,
    pub damp_kd_leg: f64,
    pub damp_kd_wheel: f64,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            allow_motor_enable: false,
            max_proprio_age_us: DEFAULT_MAX_PROPRIO_AGE_US,
            bus_voltage_fault_debounce_us: DEFAULT_BUS_VOLTAGE_FAULT_DEBOUNCE_US,
            max_temp_c: 85.0,
            damp_kd_leg: 8.0,
            damp_kd_wheel: 3.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetyTripReason {
    NonFiniteCommand,
    WheelNonZeroStiffness,
    HardwareLimitExceeded,
    ProfileBoundExceeded,
    MotorFaultOrOvertemp,
    StaleProprioception,
}

impl SafetyTripReason {
    pub const fn requires_hard_disable(self) -> bool {
        matches!(
            self,
            Self::NonFiniteCommand | Self::WheelNonZeroStiffness | Self::HardwareLimitExceeded
        )
    }
}

/// The single unbypassable gateway to `HalBackend::send_mit_verified`.
pub struct SafetyGate {
    cfg: SafetyConfig,
    motor_output_enabled: bool,
    latched_fault: Option<SafetyTripReason>,
    rejected_frames: u64,
    soft_damp_fault_bits: [u32; NUM_JOINTS],
    soft_damp_error_bits: [u8; NUM_JOINTS],
    soft_damp_overtemp_mask: u16,
    soft_damp_allow_proprio_fault: bool,
    bus_voltage_fault_since_us: [Option<u64>; NUM_JOINTS],
}

impl SafetyGate {
    pub fn new(cfg: SafetyConfig) -> Self {
        Self {
            cfg,
            motor_output_enabled: false,
            latched_fault: None,
            rejected_frames: 0,
            soft_damp_fault_bits: [0; NUM_JOINTS],
            soft_damp_error_bits: [0; NUM_JOINTS],
            soft_damp_overtemp_mask: 0,
            soft_damp_allow_proprio_fault: false,
            bus_voltage_fault_since_us: [None; NUM_JOINTS],
        }
    }

    pub fn config(&self) -> &SafetyConfig {
        &self.cfg
    }

    pub fn set_allow_motor_enable(&mut self, allow: bool) {
        self.cfg.allow_motor_enable = allow;
    }

    pub fn motor_output_enabled(&self) -> bool {
        self.motor_output_enabled
    }

    pub fn latched_fault(&self) -> Option<SafetyTripReason> {
        self.latched_fault
    }

    pub fn rejected_frames(&self) -> u64 {
        self.rejected_frames
    }

    fn clear_soft_damp_fault_snapshot(&mut self) {
        self.soft_damp_fault_bits = [0; NUM_JOINTS];
        self.soft_damp_error_bits = [0; NUM_JOINTS];
        self.soft_damp_overtemp_mask = 0;
        self.soft_damp_allow_proprio_fault = false;
        self.bus_voltage_fault_since_us = [None; NUM_JOINTS];
    }

    fn record_soft_damp_fault_snapshot(&mut self, proprio: &ProprioFrame) {
        self.soft_damp_fault_bits = [0; NUM_JOINTS];
        self.soft_damp_error_bits = [0; NUM_JOINTS];
        self.soft_damp_overtemp_mask = 0;
        for (idx, j) in proprio.joints.iter().enumerate() {
            self.soft_damp_fault_bits[idx] = j.fault_bits;
            self.soft_damp_error_bits[idx] = j.error_bits;
            if !j.temp_c.is_finite() || j.temp_c > self.cfg.max_temp_c {
                self.soft_damp_overtemp_mask |= 1u16 << idx;
            }
        }
    }

    pub fn clear_fault(&mut self, hal: &mut dyn HalBackend) -> Result<()> {
        self.latched_fault = None;
        self.motor_output_enabled = false;
        self.clear_soft_damp_fault_snapshot();
        hal.disable_motors(true)
    }

    pub fn enable_motors(&mut self, hal: &mut dyn HalBackend) -> Result<()> {
        if let Some(reason) = self.latched_fault {
            bail!("Motor enable refused: latched fault {reason:?}");
        }
        if !self.cfg.allow_motor_enable {
            hal.disable_motors(false)?;
            bail!("Motor enable refused: allow_motor_enable=false");
        }
        hal.enable_motors()?;
        self.motor_output_enabled = true;
        self.clear_soft_damp_fault_snapshot();
        Ok(())
    }

    pub fn disable_motors(&mut self, hal: &mut dyn HalBackend, clear_errors: bool) -> Result<()> {
        self.motor_output_enabled = false;
        self.clear_soft_damp_fault_snapshot();
        hal.disable_motors(clear_errors)
    }

    /// Strict validation matching hardware protocol limits + wheel `kp == 0` invariant.
    /// Per-profile leg bounds are clamped softly in `filter_and_dispatch` rather than tripping.
    pub fn validate_mit_frame(
        cmd: &MitCmd16,
        _leg_bounds: Option<(&[f64; NUM_JOINTS], &[f64; NUM_JOINTS])>,
    ) -> std::result::Result<(), SafetyTripReason> {
        for (i, t) in cmd.0.iter().enumerate() {
            let (leg_label, can_id) = flat_index_to_leg_can(i)
                .map(|(l, id)| (l.label(), id))
                .unwrap_or(("?", 0));
            if !t.is_finite() || t.kp < 0.0 || t.kd < 0.0 {
                tracing::warn!(
                    joint_idx = i,
                    leg = leg_label,
                    can_id,
                    q = t.q,
                    dq = t.dq,
                    tau = t.tau,
                    kp = t.kp,
                    kd = t.kd,
                    "MIT command contains non-finite or negative gain value"
                );
                return Err(SafetyTripReason::NonFiniteCommand);
            }
            if i >= WHEEL_START_INDEX && t.kp != 0.0 {
                tracing::warn!(
                    joint_idx = i,
                    leg = leg_label,
                    can_id,
                    kp = t.kp,
                    "Wheel motor received non-zero kp"
                );
                return Err(SafetyTripReason::WheelNonZeroStiffness);
            }
            let limits =
                motor_limits_for_flat_index(i).ok_or(SafetyTripReason::HardwareLimitExceeded)?;
            if t.q.abs() > limits.position_max
                || t.dq.abs() > limits.velocity_max
                || t.tau.abs() > limits.torque_max
                || t.kp > limits.kp_max
                || t.kd > limits.kd_max
            {
                tracing::warn!(
                    joint_idx = i,
                    leg = leg_label,
                    can_id,
                    q = t.q,
                    dq = t.dq,
                    tau = t.tau,
                    kp = t.kp,
                    kd = t.kd,
                    ?limits,
                    "MIT command exceeded hardware protocol limit"
                );
                return Err(SafetyTripReason::HardwareLimitExceeded);
            }
        }
        Ok(())
    }

    /// Checks proprioception health (online/freshness and hardware fault/overtemperature);
    /// transient bus-voltage-only bits (`underVoltage`/`overVoltage`) are debounced for
    /// `bus_voltage_fault_debounce_us`, and runtime joint angles / tilt never trip here.
    pub fn check_proprio_health(
        &mut self,
        proprio: &ProprioFrame,
        now_us: u64,
    ) -> std::result::Result<(), SafetyTripReason> {
        let imu_age_us = now_us.saturating_sub(proprio.imu.timestamp_us);
        if !proprio.imu.online || imu_age_us > self.cfg.max_proprio_age_us {
            tracing::warn!(
                imu_online = proprio.imu.online,
                age_ms = imu_age_us / 1000,
                max_age_ms = self.cfg.max_proprio_age_us / 1000,
                "IMU proprioception offline or stale"
            );
            return Err(SafetyTripReason::StaleProprioception);
        }
        for (idx, j) in proprio.joints.iter().enumerate() {
            let (leg_label, can_id) = flat_index_to_leg_can(idx)
                .map(|(l, id)| (l.label(), id))
                .unwrap_or(("?", 0));
            let age_us = now_us.saturating_sub(j.last_seen_us);
            if !j.online || age_us > self.cfg.max_proprio_age_us {
                tracing::warn!(
                    joint_idx = idx,
                    leg = leg_label,
                    can_id,
                    joint_online = j.online,
                    age_ms = age_us / 1000,
                    max_age_ms = self.cfg.max_proprio_age_us / 1000,
                    "Motor proprioception offline or stale"
                );
                return Err(SafetyTripReason::StaleProprioception);
            }
            if j.error_bits == 0
                && j.fault_bits == 0
                && j.temp_c.is_finite()
                && j.temp_c <= self.cfg.max_temp_c
            {
                self.bus_voltage_fault_since_us[idx] = None;
                continue;
            }
            if Self::is_bus_voltage_only_fault(j, self.cfg.max_temp_c) {
                let since = *self.bus_voltage_fault_since_us[idx].get_or_insert(now_us);
                if now_us.saturating_sub(since) < self.cfg.bus_voltage_fault_debounce_us {
                    if since == now_us {
                        tracing::warn!(
                            joint_idx = idx,
                            leg = leg_label,
                            can_id,
                            error_bits = format_args!("0x{:02x}", j.error_bits),
                            fault_bits = format_args!("0x{:08x}", j.fault_bits),
                            vbus_v = j.vbus_v,
                            debounce_ms = self.cfg.bus_voltage_fault_debounce_us / 1000,
                            "Transient bus voltage fault debouncing (not tripping)"
                        );
                    }
                    continue;
                }
            } else {
                self.bus_voltage_fault_since_us[idx] = None;
            }
            tracing::warn!(
                joint_idx = idx,
                leg = leg_label,
                can_id,
                error_bits = format_args!("0x{:02x}", j.error_bits),
                fault_bits = format_args!("0x{:08x}", j.fault_bits),
                temp_c = j.temp_c,
                max_temp_c = self.cfg.max_temp_c,
                vbus_v = j.vbus_v,
                "Motor reported fault bits or overtemperature"
            );
            return Err(SafetyTripReason::MotorFaultOrOvertemp);
        }
        Ok(())
    }

    /// Pure passive damping frame (`kp=0`, legs hold sanitized current q with `kd=damp_kd_leg`, wheels `dq=0, kd=damp_kd_wheel`).
    pub fn passive_damping_frame(&self, proprio: &ProprioFrame) -> MitCmd16 {
        MitCmd16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                let raw_q = proprio.joints[i].q;
                let finite_q = if raw_q.is_finite() { raw_q } else { 0.0 };
                let safe_q = motor_limits_for_flat_index(i)
                    .map(|l| finite_q.clamp(-l.position_max, l.position_max))
                    .unwrap_or(finite_q);
                MitTarget::leg_pd(safe_q, 0.0, self.cfg.damp_kd_leg)
            } else {
                MitTarget::wheel_vel(0.0, self.cfg.damp_kd_wheel)
            }
        }))
    }

    /// Validates `cmd` (clamping per-profile leg bounds without tripping) and dispatches to `hal`.
    /// On safety violation while enabled, immediately sends a passive damping frame and latches the trip reason.
    pub fn filter_and_dispatch(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        now_us: u64,
        leg_bounds: Option<(&[f64; NUM_JOINTS], &[f64; NUM_JOINTS])>,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), SafetyTripReason> {
        if !self.motor_output_enabled {
            return Ok(());
        }
        if let Some(latched) = self.latched_fault {
            let damp = self.passive_damping_frame(proprio);
            let _ = hal.send_mit_verified(&damp);
            return Err(latched);
        }
        if let Err(reason) = self.check_proprio_health(proprio, now_us) {
            if reason.requires_hard_disable() {
                self.trip_into_damp(hal, proprio, reason);
            } else {
                self.trip_into_soft_damp(hal, proprio, reason);
            }
            return Err(reason);
        }
        let mut effective = *cmd;
        if let Some((low, high)) = leg_bounds {
            for (i, t) in effective.0[..WHEEL_START_INDEX].iter_mut().enumerate() {
                if t.kp > 0.0
                    && t.q.is_finite()
                    && low[i].is_finite()
                    && high[i].is_finite()
                    && low[i] <= high[i]
                {
                    t.q = t.q.clamp(low[i], high[i]);
                }
            }
        }
        if let Err(reason) = Self::validate_mit_frame(&effective, None) {
            if reason.requires_hard_disable() {
                self.trip_into_damp(hal, proprio, reason);
            } else {
                self.trip_into_soft_damp(hal, proprio, reason);
            }
            return Err(reason);
        }
        let _ = hal.send_mit_verified(&effective);
        Ok(())
    }

    pub fn is_overvoltage_only_fault(j: &JointFeedback, max_temp_c: f32) -> bool {
        if !j.temp_c.is_finite()
            || j.temp_c > max_temp_c
            || (j.fault_bits == 0 && j.error_bits == 0)
        {
            return false;
        }
        (j.fault_bits & !doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE) == 0
            && (j.error_bits & !COMPRESSED_OVERVOLTAGE_BIT) == 0
    }

    pub fn is_bus_voltage_only_fault(j: &JointFeedback, max_temp_c: f32) -> bool {
        if !j.temp_c.is_finite()
            || j.temp_c > max_temp_c
            || (j.fault_bits == 0 && j.error_bits == 0)
        {
            return false;
        }
        (j.fault_bits & !ROBSTRIDE_FAULT_BUS_VOLTAGE_MASK) == 0
            && (j.error_bits & !COMPRESSED_BUS_VOLTAGE_MASK) == 0
    }

    pub fn enter_cushioned_damp(&mut self, proprio: &ProprioFrame) {
        self.record_soft_damp_fault_snapshot(proprio);
        self.soft_damp_allow_proprio_fault = true;
    }

    /// Dispatches controlled damping frames during protective Damping while guarding against
    /// malformed commands, total CAN blackout, or new cascading hardware faults (escalating to
    /// immediate hard disable when triggered).
    pub fn dispatch_protective_damp(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), SafetyTripReason> {
        if !self.motor_output_enabled {
            return Ok(());
        }
        if let Err(reason) = Self::validate_mit_frame(cmd, None) {
            self.trip_into_damp(hal, proprio, reason);
            return Err(reason);
        }
        if proprio.online_mask() == 0 {
            tracing::warn!(
                imu_online = proprio.imu.online,
                "Total CAN loss (online_mask=0x0000) during protective Damping; escalating to hard disable"
            );
            self.trip_into_damp(hal, proprio, SafetyTripReason::StaleProprioception);
            return Err(SafetyTripReason::StaleProprioception);
        }
        if !self.soft_damp_allow_proprio_fault {
            if let Err(reason) = self.check_proprio_health(proprio, now_us) {
                self.trip_into_damp(hal, proprio, reason);
                return Err(reason);
            }
        } else {
            for (idx, j) in proprio.joints.iter().enumerate() {
                let new_fault_bits = j.fault_bits & !self.soft_damp_fault_bits[idx];
                let new_error_bits = j.error_bits & !self.soft_damp_error_bits[idx];
                let overtemp_now = !j.temp_c.is_finite() || j.temp_c > self.cfg.max_temp_c;
                let new_overtemp =
                    overtemp_now && (self.soft_damp_overtemp_mask & (1u16 << idx)) == 0;
                if new_fault_bits != 0 || new_error_bits != 0 || new_overtemp {
                    let (leg_label, can_id) = flat_index_to_leg_can(idx)
                        .map(|(l, id)| (l.label(), id))
                        .unwrap_or(("?", 0));
                    if !overtemp_now
                        && (new_fault_bits & !ROBSTRIDE_FAULT_BUS_VOLTAGE_MASK) == 0
                        && (new_error_bits & !COMPRESSED_BUS_VOLTAGE_MASK) == 0
                    {
                        self.soft_damp_fault_bits[idx] |= new_fault_bits;
                        self.soft_damp_error_bits[idx] |= new_error_bits;
                        tracing::warn!(
                            joint_idx = idx,
                            leg = leg_label,
                            can_id,
                            error_bits = format_args!("0x{:02x}", j.error_bits),
                            fault_bits = format_args!("0x{:08x}", j.fault_bits),
                            vbus_v = j.vbus_v,
                            "Shared-bus voltage fault during cushioned Damping; keeping passive cushion active"
                        );
                        continue;
                    }
                    tracing::warn!(
                        joint_idx = idx,
                        leg = leg_label,
                        can_id,
                        error_bits = format_args!("0x{:02x}", j.error_bits),
                        fault_bits = format_args!("0x{:08x}", j.fault_bits),
                        temp_c = j.temp_c,
                        vbus_v = j.vbus_v,
                        "New motor fault or overtemperature during cushioned Damping; escalating to hard disable"
                    );
                    self.trip_into_damp(hal, proprio, SafetyTripReason::MotorFaultOrOvertemp);
                    return Err(SafetyTripReason::MotorFaultOrOvertemp);
                }
            }
        }
        let _ = hal.send_mit_verified(cmd);
        Ok(())
    }

    /// Dispatches a gesture MIT frame without tilt or profile-bound trips.
    ///
    /// Command finiteness, zero wheel stiffness, and CAN numeric ranges are still validated
    /// (malformed frames reject without hard-disabling motors), while real proprioception staleness
    /// or sustained hardware faults trip cleanly into cushioned passive damping.
    pub fn dispatch_gesture_frame(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        now_us: u64,
        cmd: &MitCmd16,
    ) -> std::result::Result<(), SafetyTripReason> {
        if !self.motor_output_enabled {
            return Ok(());
        }
        if let Some(latched) = self.latched_fault {
            let damp = self.passive_damping_frame(proprio);
            let _ = hal.send_mit_verified(&damp);
            return Err(latched);
        }
        if let Err(reason) = Self::validate_mit_frame(cmd, None) {
            self.trip_into_damp(hal, proprio, reason);
            return Err(reason);
        }
        if let Err(reason) = self.check_proprio_health(proprio, now_us) {
            if reason.requires_hard_disable() {
                self.trip_into_damp(hal, proprio, reason);
            } else {
                self.trip_into_soft_damp(hal, proprio, reason);
            }
            return Err(reason);
        }
        let _ = hal.send_mit_verified(cmd);
        Ok(())
    }

    fn trip_into_soft_damp(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        reason: SafetyTripReason,
    ) {
        tracing::warn!(
            ?reason,
            online_mask = format_args!("0x{:04x}", proprio.online_mask()),
            imu_online = proprio.imu.online,
            upright_cos = -proprio.imu.projected_gravity[2],
            "SafetyGate soft-tripped; sending passive damping frame (keeping motors enabled for Damping settle)"
        );
        self.rejected_frames += 1;
        self.latched_fault = Some(reason);
        if matches!(reason, SafetyTripReason::MotorFaultOrOvertemp) {
            self.record_soft_damp_fault_snapshot(proprio);
        } else {
            self.soft_damp_fault_bits = [0; NUM_JOINTS];
            self.soft_damp_error_bits = [0; NUM_JOINTS];
            self.soft_damp_overtemp_mask = 0;
        }
        self.soft_damp_allow_proprio_fault = matches!(
            reason,
            SafetyTripReason::StaleProprioception | SafetyTripReason::MotorFaultOrOvertemp
        );
        let damp = self.passive_damping_frame(proprio);
        let _ = hal.send_mit_verified(&damp);
    }

    fn trip_into_damp(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        reason: SafetyTripReason,
    ) {
        tracing::warn!(
            ?reason,
            online_mask = format_args!("0x{:04x}", proprio.online_mask()),
            imu_online = proprio.imu.online,
            upright_cos = -proprio.imu.projected_gravity[2],
            "SafetyGate tripped; sending passive damping frame and disabling motors"
        );
        self.rejected_frames += 1;
        self.latched_fault = Some(reason);
        let damp = self.passive_damping_frame(proprio);
        let _ = hal.send_mit_verified(&damp);
        let _ = hal.disable_motors(false);
        self.motor_output_enabled = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doso_hal::BenchNullHal;

    #[test]
    fn nan_or_wheel_kp_immediately_trips_and_disables_motors() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let proprio = hal.sample_proprio(1_000);

        let mut bad_wheel = MitCmd16::default();
        bad_wheel.0[12].kp = 10.0;
        let err = gate
            .filter_and_dispatch(&mut hal, &proprio, 1_000, None, &bad_wheel)
            .unwrap_err();
        assert_eq!(err, SafetyTripReason::WheelNonZeroStiffness);
        assert!(!gate.motor_output_enabled());
    }

    #[test]
    fn wheel_stand_kd_5_and_damp_kd_3_match_dart_limits() {
        let cfg = SafetyConfig::default();
        assert!((cfg.damp_kd_wheel - 3.0).abs() < 1e-9);
        assert!((cfg.damp_kd_leg - 8.0).abs() < 1e-9);

        let mut hal = BenchNullHal::new(false);
        let gate = SafetyGate::new(cfg);
        let proprio = hal.sample_proprio(1_000);
        let damp = gate.passive_damping_frame(&proprio);
        for i in 0..WHEEL_START_INDEX {
            assert_eq!(damp.0[i].kp, 0.0);
            assert!((damp.0[i].kd - 8.0).abs() < 1e-9);
        }
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            assert_eq!(damp.0[w].kp, 0.0);
            assert_eq!(damp.0[w].dq, 0.0);
            assert!((damp.0[w].kd - 3.0).abs() < 1e-9);
        }

        // RS02 kd_max == 5.0 must accept wheel stand_kd = 5.0 and reject > 5.0
        let mut stand_frame = MitCmd16::default();
        for w in WHEEL_START_INDEX..NUM_JOINTS {
            stand_frame.0[w] = MitTarget::wheel_vel(0.0, 5.0);
        }
        assert!(SafetyGate::validate_mit_frame(&stand_frame, None).is_ok());

        stand_frame.0[WHEEL_START_INDEX].kd = 5.01;
        assert_eq!(
            SafetyGate::validate_mit_frame(&stand_frame, None).unwrap_err(),
            SafetyTripReason::HardwareLimitExceeded
        );
    }

    #[test]
    fn extreme_joint_angles_and_arbitrary_tilt_orientations_never_trip_safety_gate() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let cmd = MitCmd16::default();

        for (idx, q) in [(1, -4.50), (8, -5.95), (11, 6.18), (5, -10.0), (12, 12.0)] {
            for pg in [
                [0.0, 0.0, -1.0],
                [1.0, 0.0, 0.0],
                [0.0, 0.95, 0.0],
                [0.0, 0.0, 1.0],
                [0.999, 0.05, 0.02],
            ] {
                let mut proprio = hal.sample_proprio(1_000);
                proprio.joints[idx].q = q;
                proprio.imu.projected_gravity = pg;
                assert!(
                    gate.filter_and_dispatch(&mut hal, &proprio, 1_000, None, &cmd)
                        .is_ok(),
                    "expected joint {idx} q={q} and gravity {pg:?} not to trip"
                );
                assert!(gate.motor_output_enabled());
                assert!(gate.latched_fault().is_none());
            }
        }
    }

    #[test]
    fn profile_bound_is_clamped_without_trip_while_fatal_fault_still_escalates() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let mut proprio = hal.sample_proprio(1_000);

        let low = [-0.4; NUM_JOINTS];
        let high = [0.4; NUM_JOINTS];
        let mut cmd = MitCmd16::default();
        cmd.0[0] = MitTarget::leg_pd(0.8, 90.0, 6.93);

        // Out-of-profile leg target must be softly clamped & dispatched without tripping or latching fault.
        assert!(gate
            .filter_and_dispatch(&mut hal, &proprio, 1_000, Some((&low, &high)), &cmd)
            .is_ok());
        assert!(gate.motor_output_enabled());
        assert!(gate.latched_fault().is_none());
        let sent = hal.last_cmd();
        assert!((sent.0[0].q - 0.4).abs() < 1e-9);

        // Hard fault / fatal fault still soft-damps then escalates during protective damp
        proprio.joints[0].error_bits = 0x04;
        let damp = gate.passive_damping_frame(&proprio);
        let err = gate
            .filter_and_dispatch(&mut hal, &proprio, 1_000, None, &MitCmd16::default())
            .unwrap_err();
        assert_eq!(err, SafetyTripReason::MotorFaultOrOvertemp);
        assert!(gate.motor_output_enabled());
        assert!(gate
            .dispatch_protective_damp(&mut hal, &proprio, 1_000, &damp)
            .is_ok());
        proprio.joints[1].error_bits = 0x04;
        let esc = gate
            .dispatch_protective_damp(&mut hal, &proprio, 1_000, &damp)
            .unwrap_err();
        assert_eq!(esc, SafetyTripReason::MotorFaultOrOvertemp);
        assert!(!gate.motor_output_enabled());
    }

    #[test]
    fn stale_proprio_and_single_motor_fault_soft_damp_while_new_fatal_fault_escalates() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let cmd = MitCmd16::default();

        // 1. Single stale motor soft-damps cleanly and cushions without hard motor cut.
        let mut proprio = hal.sample_proprio(1_000);
        proprio.joints[2].online = false;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &proprio, 1_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::StaleProprioception
        );
        assert!(gate.motor_output_enabled());
        let damp = gate.passive_damping_frame(&proprio);
        assert!(gate
            .dispatch_protective_damp(&mut hal, &proprio, 1_000, &damp)
            .is_ok());

        // Total CAN blackout (online_mask == 0) during cushioned damp escalates immediately.
        let mut blackout = proprio;
        for j in &mut blackout.joints {
            j.online = false;
        }
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &blackout, 1_000, &damp)
                .unwrap_err(),
            SafetyTripReason::StaleProprioception
        );
        assert!(!gate.motor_output_enabled());

        // 2. Single motor fault soft-damps while same fault persists, then escalates if another motor faults.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut single_fault = hal.sample_proprio(2_000);
        single_fault.joints[0].error_bits = 0x08;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &single_fault, 2_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());
        let damp2 = gate.passive_damping_frame(&single_fault);
        assert!(gate
            .dispatch_protective_damp(&mut hal, &single_fault, 2_000, &damp2)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // A NEW fault on another motor escalates to immediate hard disable.
        single_fault.joints[3].error_bits = 0x02;
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &single_fault, 2_000, &damp2)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(!gate.motor_output_enabled());
    }

    #[test]
    fn bus_overvoltage_cascade_keeps_cushioned_damp_while_non_voltage_fault_escalates() {
        use doso_core::{ROBSTRIDE_FAULT_OVERVOLTAGE, ROBSTRIDE_FAULT_UNDERVOLTAGE};

        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        let cmd = MitCmd16::default();

        // 0. Transient bus underVoltage/overVoltage (< 150ms) does NOT trip and resets cleanly.
        gate.enable_motors(&mut hal).unwrap();
        let mut p_transient = hal.sample_proprio(1_000);
        p_transient.joints[0].fault_bits = ROBSTRIDE_FAULT_UNDERVOLTAGE;
        p_transient.joints[0].error_bits = 0x01;
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_transient, 1_000, None, &cmd)
            .is_ok());
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_transient, 100_000, None, &cmd)
            .is_ok());
        assert!(gate.motor_output_enabled());
        assert!(gate.latched_fault().is_none());

        // Clear transient fault and confirm a fresh spike gets a full new 150ms debounce budget.
        let p_clean = hal.sample_proprio(120_000);
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_clean, 120_000, None, &cmd)
            .is_ok());
        p_transient = hal.sample_proprio(130_000);
        p_transient.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_transient.joints[0].error_bits = 0x40;
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_transient, 130_000, None, &cmd)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // 1. Sustained shared-bus overVoltage (>= 150ms) soft-damps and cascades stay cushioned.
        let mut p = hal.sample_proprio(285_000);
        p.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p.joints[0].error_bits = 0x40;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p, 285_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());

        let damp = gate.passive_damping_frame(&p);
        p.joints[3].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p.joints[3].error_bits = 0x40;
        assert!(gate
            .dispatch_protective_damp(&mut hal, &p, 290_000, &damp)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // Even interleaved clean Type-2 error_bits=0 with Type-21 overVoltage stays cushioned.
        p.joints[8].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p.joints[8].error_bits = 0;
        assert!(gate
            .dispatch_protective_damp(&mut hal, &p, 295_000, &damp)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // 2. Non-voltage fault (threePhaseCurrentFault = 0x02) on another motor escalates to hard disable.
        p.joints[5].error_bits = 0x02;
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &p, 300_000, &damp)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(!gate.motor_output_enabled());

        // 3. Compressed Type-2 magneticEncoderFault (0x08 with fault_bits=0) is NOT bus overVoltage and trips immediately.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p2 = hal.sample_proprio(320_000);
        p2.joints[4].error_bits = 0x08;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p2, 320_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        let damp2 = gate.passive_damping_frame(&p2);
        p2.joints[5].error_bits = 0x08;
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &p2, 325_000, &damp2)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(!gate.motor_output_enabled());

        // 4. Combined overVoltage + overTemperature (bit 0) also trips/escalates immediately to hard disable.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p3 = hal.sample_proprio(500_000);
        p3.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p3.joints[0].error_bits = 0x40;
        assert!(gate
            .filter_and_dispatch(&mut hal, &p3, 500_000, None, &cmd)
            .is_ok());
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p3, 660_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        let damp3 = gate.passive_damping_frame(&p3);
        p3.joints[4].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE | 1;
        p3.joints[4].error_bits = 0x44;
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &p3, 665_000, &damp3)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(!gate.motor_output_enabled());
    }

    #[test]
    fn nan_temp_passive_damp_sanitization_same_motor_escalation_and_gesture_trip() {
        use doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;

        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let cmd = MitCmd16::default();

        // 1. passive_damping_frame sanitizes NaN / Inf / out-of-range joint angles.
        let mut corrupt = hal.sample_proprio(1_000);
        corrupt.joints[0].q = f64::NAN;
        corrupt.joints[1].q = f64::INFINITY;
        corrupt.joints[2].q = -99.0;
        let sanitized = gate.passive_damping_frame(&corrupt);
        assert_eq!(sanitized.0[0].q, 0.0);
        assert_eq!(sanitized.0[1].q, 0.0);
        assert!(SafetyGate::validate_mit_frame(&sanitized, None).is_ok());

        // 2. NaN temperature combined with bus overVoltage is NOT debounced; trips immediately.
        let mut p_nan = hal.sample_proprio(2_000);
        p_nan.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_nan.joints[0].error_bits = 0x40;
        p_nan.joints[0].temp_c = f32::NAN;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p_nan, 2_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );

        // 3. Same motor gaining a new fatal fault bit or overtemp during cushioned damp escalates.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p_same = hal.sample_proprio(10_000);
        p_same.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_same.joints[0].error_bits = 0x40;
        gate.enter_cushioned_damp(&p_same);
        let damp = gate.passive_damping_frame(&p_same);
        assert!(gate
            .dispatch_protective_damp(&mut hal, &p_same, 11_000, &damp)
            .is_ok());
        // Adding bit 1 (threePhaseCurrentFault) to the SAME motor (joint 0) must escalate!
        p_same.joints[0].error_bits |= 0x02;
        assert_eq!(
            gate.dispatch_protective_damp(&mut hal, &p_same, 12_000, &damp)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(!gate.motor_output_enabled());

        // 4. dispatch_gesture_frame trips into cushioned soft damp on sustained hardware fault.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p_gest = hal.sample_proprio(20_000);
        p_gest.joints[4].error_bits = 0x08;
        assert_eq!(
            gate.dispatch_gesture_frame(&mut hal, &p_gest, 20_000, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());
        assert_eq!(
            gate.latched_fault(),
            Some(SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn dispatch_gesture_frame_malformed_damps_and_disables_motors() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let proprio = hal.sample_proprio(10_000);
        let mut active_cmd = MitCmd16::default();
        active_cmd.0[0] = MitTarget::leg_pd(0.1, 80.0, 4.0);
        gate.dispatch_gesture_frame(&mut hal, &proprio, 10_000, &active_cmd)
            .unwrap();

        let mut malformed = active_cmd;
        malformed.0[0].q = f64::NAN;
        assert_eq!(
            gate.dispatch_gesture_frame(&mut hal, &proprio, 15_000, &malformed)
                .unwrap_err(),
            SafetyTripReason::NonFiniteCommand
        );
        assert!(!gate.motor_output_enabled());
        assert_eq!(
            gate.latched_fault(),
            Some(SafetyTripReason::NonFiniteCommand)
        );
        assert_eq!(hal.last_cmd().0[0].kp, 0.0);
        assert_eq!(hal.last_cmd().0[0].kd, gate.config().damp_kd_leg);
    }
}
