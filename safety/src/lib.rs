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
/// Consecutive unhealthy frames required before non-voltage motor faults/overtemp trip
/// (10 frames = 50ms at 200Hz, filtering transient 1-9 frame CAN glitches and landing spikes).
pub const DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD: u8 = 10;
/// Grace window (us) after `enable_motors()` for firmware `status_code: 0 -> 2` transition.
pub const DEFAULT_ENABLE_STATUS_GRACE_US: u64 = 150_000;
/// Consecutive `status_code != 2` frames while enabled (outside OV recovery) before tripping.
pub const DEFAULT_UNEXPECTED_DISABLED_STREAK_THRESHOLD: u8 = 6;

const _: () = assert!(
    doso_hal::TYPE21_FAULT_HOLD_US > (DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD as u64) * 5_000,
    "TYPE21_FAULT_HOLD_US must strictly exceed 200Hz motor_fault_streak window"
);

/// Compressed `error_bits` synthetic bit for RobStride Type-21 `overVoltage`.
pub const COMPRESSED_OVERVOLTAGE_BIT: u8 = 1 << 6;
const COMPRESSED_BUS_VOLTAGE_MASK: u8 = (1 << 0) | COMPRESSED_OVERVOLTAGE_BIT;

#[derive(Debug, Clone)]
pub struct SafetyConfig {
    pub allow_motor_enable: bool,
    pub max_proprio_age_us: u64,
    pub bus_voltage_fault_debounce_us: u64,
    pub motor_fault_streak_threshold: u8,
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
            motor_fault_streak_threshold: DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD,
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
    latched_pure_ov_only: bool,
    bus_voltage_fault_since_us: [Option<u64>; NUM_JOINTS],
    motor_fault_streak: [u8; NUM_JOINTS],
    enabled_since_us: Option<u64>,
    unexpected_disabled_streak: [u8; NUM_JOINTS],
    ov_recovering_mask: u16,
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
            latched_pure_ov_only: false,
            bus_voltage_fault_since_us: [None; NUM_JOINTS],
            motor_fault_streak: [0; NUM_JOINTS],
            enabled_since_us: None,
            unexpected_disabled_streak: [0; NUM_JOINTS],
            ov_recovering_mask: 0,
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

    pub fn past_enable_status_grace(&self, now_us: u64) -> bool {
        self.motor_output_enabled
            && self
                .enabled_since_us
                .is_some_and(|since| now_us.saturating_sub(since) >= DEFAULT_ENABLE_STATUS_GRACE_US)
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
        self.motor_fault_streak = [0; NUM_JOINTS];
        self.unexpected_disabled_streak = [0; NUM_JOINTS];
        self.ov_recovering_mask = 0;
    }

    pub fn set_ov_recovering_mask(&mut self, mask: u16) {
        self.ov_recovering_mask = mask;
        for (idx, streak) in self.unexpected_disabled_streak.iter_mut().enumerate() {
            if (mask & (1u16 << idx)) != 0 {
                *streak = 0;
            }
        }
    }

    fn snapshot_is_pure_overvoltage(&self) -> bool {
        if self.soft_damp_overtemp_mask != 0 {
            return false;
        }
        let mut saw_ov = false;
        for idx in 0..NUM_JOINTS {
            let f = self.soft_damp_fault_bits[idx];
            let e = self.soft_damp_error_bits[idx];
            if (f & !doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE) != 0
                || (e & !COMPRESSED_OVERVOLTAGE_BIT) != 0
            {
                return false;
            }
            if (f & doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE) != 0
                || (e & COMPRESSED_OVERVOLTAGE_BIT) != 0
            {
                saw_ov = true;
            }
        }
        saw_ov
    }

    pub fn latched_trip_is_pure_overvoltage(&self) -> bool {
        self.latched_fault == Some(SafetyTripReason::MotorFaultOrOvertemp)
            && self.latched_pure_ov_only
    }

    pub fn clear_pure_ov_only_flag(&mut self) {
        self.latched_pure_ov_only = false;
    }

    pub fn release_pure_ov_latch_when_grounded(&mut self) -> bool {
        if !self.motor_output_enabled && self.latched_trip_is_pure_overvoltage() {
            self.latched_fault = None;
            self.latched_pure_ov_only = false;
            self.clear_soft_damp_fault_snapshot();
            true
        } else {
            false
        }
    }

    pub fn latch_soft_fault(&mut self, proprio: &ProprioFrame, reason: SafetyTripReason) {
        self.rejected_frames += 1;
        self.latched_fault = Some(reason);
        if matches!(reason, SafetyTripReason::MotorFaultOrOvertemp) {
            self.record_soft_damp_fault_snapshot(proprio);
            self.latched_pure_ov_only = self.snapshot_is_pure_overvoltage();
        } else {
            self.soft_damp_fault_bits = [0; NUM_JOINTS];
            self.soft_damp_error_bits = [0; NUM_JOINTS];
            self.soft_damp_overtemp_mask = 0;
            self.latched_pure_ov_only = false;
        }
        self.soft_damp_allow_proprio_fault = matches!(
            reason,
            SafetyTripReason::StaleProprioception | SafetyTripReason::MotorFaultOrOvertemp
        );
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
        self.latched_pure_ov_only = false;
        self.motor_output_enabled = false;
        self.enabled_since_us = None;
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
        self.latched_pure_ov_only = false;
        self.enabled_since_us = None;
        self.clear_soft_damp_fault_snapshot();
        Ok(())
    }

    pub fn disable_motors(&mut self, hal: &mut dyn HalBackend, clear_errors: bool) -> Result<()> {
        self.motor_output_enabled = false;
        self.enabled_since_us = None;
        if clear_errors {
            self.latched_pure_ov_only = false;
        }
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
        if self.motor_output_enabled {
            self.enabled_since_us.get_or_insert(now_us);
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
                self.motor_fault_streak[idx] = 0;
                if self.motor_output_enabled {
                    let enabled_since = *self.enabled_since_us.get_or_insert(now_us);
                    if (self.ov_recovering_mask & (1u16 << idx)) != 0 || j.status_code == 2 {
                        self.unexpected_disabled_streak[idx] = 0;
                    } else if j.status_code == 1
                        || j.status_code == 3
                        || now_us.saturating_sub(enabled_since) >= DEFAULT_ENABLE_STATUS_GRACE_US
                    {
                        let streak = self.unexpected_disabled_streak[idx].saturating_add(1);
                        self.unexpected_disabled_streak[idx] = streak;
                        if streak >= DEFAULT_UNEXPECTED_DISABLED_STREAK_THRESHOLD {
                            tracing::warn!(
                                joint_idx = idx,
                                leg = leg_label,
                                can_id,
                                status_code = j.status_code,
                                streak,
                                "Enabled motor unexpectedly left Motor mode (status_code != 2)"
                            );
                            return Err(SafetyTripReason::MotorFaultOrOvertemp);
                        }
                    }
                } else {
                    self.unexpected_disabled_streak[idx] = 0;
                }
                continue;
            }
            self.unexpected_disabled_streak[idx] = 0;
            if Self::is_bus_voltage_only_fault(j, self.cfg.max_temp_c) {
                self.motor_fault_streak[idx] = 0;
                let since = *self.bus_voltage_fault_since_us[idx].get_or_insert(now_us);
                let motor_already_offline = self.motor_output_enabled
                    && j.status_code == 0
                    && (self.ov_recovering_mask & (1u16 << idx)) == 0
                    && self.past_enable_status_grace(now_us);
                if !motor_already_offline
                    && now_us.saturating_sub(since) < self.cfg.bus_voltage_fault_debounce_us
                {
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
                let threshold = self.cfg.motor_fault_streak_threshold.max(1);
                let streak = self.motor_fault_streak[idx].saturating_add(1);
                self.motor_fault_streak[idx] = streak;
                if streak < threshold {
                    if streak == 1 {
                        tracing::warn!(
                            joint_idx = idx,
                            leg = leg_label,
                            can_id,
                            error_bits = format_args!("0x{:02x}", j.error_bits),
                            fault_bits = format_args!("0x{:08x}", j.fault_bits),
                            temp_c = j.temp_c,
                            streak,
                            threshold,
                            "Transient motor fault/overtemperature debouncing (not tripping)"
                        );
                    }
                    continue;
                }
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
                "Motor reported sustained fault bits or overtemperature"
            );
            return Err(SafetyTripReason::MotorFaultOrOvertemp);
        }
        Ok(())
    }

    fn is_joint_currently_faulted(&self, j: &JointFeedback) -> bool {
        !j.online
            || j.error_bits != 0
            || j.fault_bits != 0
            || !j.temp_c.is_finite()
            || j.temp_c > self.cfg.max_temp_c
    }

    fn sanitized_joint_q(proprio: &ProprioFrame, idx: usize) -> f64 {
        let raw_q = proprio.joints[idx].q;
        let finite_q = if raw_q.is_finite() { raw_q } else { 0.0 };
        motor_limits_for_flat_index(idx)
            .map(|l| finite_q.clamp(-l.position_max, l.position_max))
            .unwrap_or(finite_q)
    }

    /// Pure passive damping frame (`kp=0`, legs hold sanitized current q with `kd=damp_kd_leg`, wheels `dq=0, kd=damp_kd_wheel`).
    pub fn passive_damping_frame(&self, proprio: &ProprioFrame) -> MitCmd16 {
        MitCmd16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                MitTarget::leg_pd(
                    Self::sanitized_joint_q(proprio, i),
                    0.0,
                    self.cfg.damp_kd_leg,
                )
            } else {
                MitTarget::wheel_vel(0.0, self.cfg.damp_kd_wheel)
            }
        }))
    }

    /// Protective hold frame for the soft-trip handoff tick: keeps healthy online legs at their
    /// current position with active `cmd` stiffness (preventing sudden `kp=0` free-fall while
    /// BrainEngine transitions into controlled `SitDown`), gates any faulted/offline/overtemp leg
    /// joint to passive damping (`kp=0, kd=damp_kd_leg`), and brakes wheels gently (`dq=0`).
    pub fn soft_hold_frame(&self, proprio: &ProprioFrame, cmd: &MitCmd16) -> MitCmd16 {
        MitCmd16(std::array::from_fn(|i| {
            if i < WHEEL_START_INDEX {
                let safe_q = Self::sanitized_joint_q(proprio, i);
                if self.is_joint_currently_faulted(&proprio.joints[i]) {
                    MitTarget::leg_pd(safe_q, 0.0, self.cfg.damp_kd_leg)
                } else {
                    let limits = motor_limits_for_flat_index(i);
                    let kp_max = limits.map(|l| l.kp_max).unwrap_or(500.0);
                    let kd_max = limits.map(|l| l.kd_max).unwrap_or(100.0);
                    let hold_kp = if cmd.0[i].kp.is_finite() {
                        cmd.0[i].kp.clamp(0.0, kp_max)
                    } else {
                        0.0
                    };
                    let hold_kd = if cmd.0[i].kd.is_finite() {
                        cmd.0[i].kd.max(self.cfg.damp_kd_leg).clamp(0.0, kd_max)
                    } else {
                        self.cfg.damp_kd_leg.clamp(0.0, kd_max)
                    };
                    MitTarget::leg_pd(safe_q, hold_kp, hold_kd)
                }
            } else {
                MitTarget::wheel_vel(0.0, self.cfg.damp_kd_wheel)
            }
        }))
    }

    /// Validates `cmd` (clamping per-profile leg bounds without tripping) and dispatches to `hal`.
    /// On command-integrity violation (`NaN`/wheel `kp`/hardware limit), immediately hard-disables.
    /// On sustained proprioception fault, latches fault and dispatches a protective hold frame
    /// (never slamming healthy legs to `kp=0`) so BrainEngine can smoothly execute controlled `SitDown`.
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
                self.trip_into_soft_damp(hal, proprio, Some(&effective), reason);
            }
            return Err(reason);
        }
        if let Err(reason) = self.check_proprio_health(proprio, now_us) {
            if reason.requires_hard_disable() {
                self.trip_into_damp(hal, proprio, reason);
            } else {
                self.trip_into_soft_damp(hal, proprio, Some(&effective), reason);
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

    /// Gates any currently faulted/offline/overtemp joint in `effective` to passive damping
    /// while logging newly observed fault/overtemp transitions once (never hard-cutting healthy
    /// joints mid-descent).
    fn gate_faulted_joints_and_log(
        &mut self,
        proprio: &ProprioFrame,
        effective: &mut MitCmd16,
        context_label: &str,
    ) {
        for (idx, j) in proprio.joints.iter().enumerate() {
            let overtemp_now = !j.temp_c.is_finite() || j.temp_c > self.cfg.max_temp_c;
            let new_fault_bits = j.fault_bits & !self.soft_damp_fault_bits[idx];
            let new_error_bits = j.error_bits & !self.soft_damp_error_bits[idx];
            let new_overtemp = overtemp_now && (self.soft_damp_overtemp_mask & (1u16 << idx)) == 0;
            if new_fault_bits != 0 || new_error_bits != 0 || new_overtemp {
                let (leg_label, can_id) = flat_index_to_leg_can(idx)
                    .map(|(l, id)| (l.label(), id))
                    .unwrap_or(("?", 0));
                self.soft_damp_fault_bits[idx] |= j.fault_bits;
                self.soft_damp_error_bits[idx] |= j.error_bits;
                if overtemp_now {
                    self.soft_damp_overtemp_mask |= 1u16 << idx;
                }
                if !self.snapshot_is_pure_overvoltage() {
                    self.latched_pure_ov_only = false;
                }
                tracing::warn!(
                    joint_idx = idx,
                    leg = leg_label,
                    can_id,
                    error_bits = format_args!("0x{:02x}", j.error_bits),
                    fault_bits = format_args!("0x{:08x}", j.fault_bits),
                    temp_c = j.temp_c,
                    vbus_v = j.vbus_v,
                    context = context_label,
                    "Fault/overtemperature observed during controlled descent; gating joint to passive damp without hard motor cut"
                );
            }
            if self.is_joint_currently_faulted(j) {
                if idx < WHEEL_START_INDEX {
                    effective.0[idx] = MitTarget::leg_pd(
                        Self::sanitized_joint_q(proprio, idx),
                        0.0,
                        self.cfg.damp_kd_leg,
                    );
                } else {
                    effective.0[idx] = MitTarget::wheel_vel(0.0, self.cfg.damp_kd_wheel);
                }
            }
        }
    }

    /// Dispatches controlled emergency `SitDown` frames while a recoverable safety fault is latched.
    /// Healthy joints execute the smooth `SitDown` trajectory onto the floor while any faulted,
    /// offline, or overheated joint is gated safely to passive damping. Only malformed MIT frames
    /// or total CAN blackout (`online_mask == 0`) escalate to immediate hard disable.
    pub fn dispatch_controlled_fault_sit(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        _now_us: u64,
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
                "Total CAN loss (online_mask=0x0000) during controlled fault SitDown; escalating to hard disable"
            );
            self.trip_into_damp(hal, proprio, SafetyTripReason::StaleProprioception);
            return Err(SafetyTripReason::StaleProprioception);
        }
        self.soft_damp_allow_proprio_fault = true;
        let mut effective = *cmd;
        self.gate_faulted_joints_and_log(proprio, &mut effective, "controlled_fault_sit");
        let _ = hal.send_mit_verified(&effective);
        Ok(())
    }

    /// Dispatches controlled damping frames during protective Damping while guarding against
    /// malformed commands and total CAN blackout. Secondary motor faults or overtemperature
    /// during descent gate ONLY the affected joint to passive damping without cutting healthy
    /// joints to zero torque mid-fall.
    pub fn dispatch_protective_damp(
        &mut self,
        hal: &mut dyn HalBackend,
        proprio: &ProprioFrame,
        _now_us: u64,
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
            self.record_soft_damp_fault_snapshot(proprio);
            self.soft_damp_allow_proprio_fault = true;
        }
        let mut effective = *cmd;
        self.gate_faulted_joints_and_log(proprio, &mut effective, "protective_damp");
        let _ = hal.send_mit_verified(&effective);
        Ok(())
    }

    /// Dispatches a gesture MIT frame without tilt or profile-bound trips.
    ///
    /// Command finiteness, zero wheel stiffness, and CAN numeric ranges are still validated
    /// (malformed frames hard-disable), while real proprioception staleness or sustained hardware
    /// faults soft-trip into protective hold so BrainEngine can smoothly execute controlled `SitDown`.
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
                self.trip_into_soft_damp(hal, proprio, Some(cmd), reason);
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
        cmd_opt: Option<&MitCmd16>,
        reason: SafetyTripReason,
    ) {
        if proprio.online_mask() == 0 {
            self.trip_into_damp(hal, proprio, reason);
            return;
        }
        tracing::warn!(
            ?reason,
            online_mask = format_args!("0x{:04x}", proprio.online_mask()),
            imu_online = proprio.imu.online,
            upright_cos = -proprio.imu.projected_gravity[2],
            "SafetyGate soft-tripped; holding healthy joints safely for controlled SitDown / Damping"
        );
        self.rejected_frames += 1;
        self.latched_fault = Some(reason);
        if matches!(reason, SafetyTripReason::MotorFaultOrOvertemp) {
            self.record_soft_damp_fault_snapshot(proprio);
            self.latched_pure_ov_only = self.snapshot_is_pure_overvoltage();
        } else {
            self.soft_damp_fault_bits = [0; NUM_JOINTS];
            self.soft_damp_error_bits = [0; NUM_JOINTS];
            self.soft_damp_overtemp_mask = 0;
            self.latched_pure_ov_only = false;
        }
        self.soft_damp_allow_proprio_fault = matches!(
            reason,
            SafetyTripReason::StaleProprioception | SafetyTripReason::MotorFaultOrOvertemp
        );
        let hold = cmd_opt
            .map(|c| self.soft_hold_frame(proprio, c))
            .unwrap_or_else(|| self.passive_damping_frame(proprio));
        let _ = hal.send_mit_verified(&hold);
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
        self.latched_pure_ov_only = false;
        let damp = self.passive_damping_frame(proprio);
        let _ = hal.send_mit_verified(&damp);
        let _ = hal.disable_motors(false);
        self.motor_output_enabled = false;
        self.enabled_since_us = None;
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
    fn profile_bound_clamping_streak_debounce_and_no_midfall_hard_cut() {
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
        for i in 0..WHEEL_START_INDEX {
            cmd.0[i] = MitTarget::leg_pd(0.2, 90.0, 6.93);
        }
        cmd.0[0] = MitTarget::leg_pd(0.8, 90.0, 6.93);

        // Out-of-profile leg target must be softly clamped & dispatched without tripping or latching fault.
        assert!(gate
            .filter_and_dispatch(&mut hal, &proprio, 1_000, Some((&low, &high)), &cmd)
            .is_ok());
        assert!(gate.motor_output_enabled());
        assert!(gate.latched_fault().is_none());
        let sent = hal.last_cmd();
        assert!((sent.0[0].q - 0.4).abs() < 1e-9);

        // 1-9 frame transient non-voltage fault is debounced (no false trip on CAN glitch).
        proprio.joints[0].error_bits = 0x04;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &proprio,
                    1_000 + u64::from(step) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        assert!(gate.latched_fault().is_none());

        // Clearing on the next tick resets the streak cleanly.
        proprio.joints[0].error_bits = 0;
        assert!(gate
            .filter_and_dispatch(&mut hal, &proprio, 60_000, None, &cmd)
            .is_ok());

        // 10 consecutive frames with fault trips into protective hold (healthy legs KEEP kp, faulted joint gets kp=0).
        proprio.joints[0].error_bits = 0x04;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &proprio,
                    60_000 + u64::from(step) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        let err = gate
            .filter_and_dispatch(&mut hal, &proprio, 110_000, None, &cmd)
            .unwrap_err();
        assert_eq!(err, SafetyTripReason::MotorFaultOrOvertemp);
        assert!(gate.motor_output_enabled());
        let hold = hal.last_cmd();
        assert_eq!(hold.0[0].kp, 0.0, "faulted joint must be gated to kp=0");
        assert_eq!(hold.0[0].kd, gate.config().damp_kd_leg);
        assert_eq!(
            hold.0[1].kp, 90.0,
            "healthy leg joints must keep active kp on soft-trip tick (no free-fall slam)"
        );

        // Secondary motor fault during protective damp or controlled fault SitDown NEVER hard-cuts healthy joints;
        // it only gates the newly faulted joint to passive damp.
        proprio.joints[1].error_bits = 0x04;
        assert!(gate
            .dispatch_controlled_fault_sit(&mut hal, &proprio, 36_000, &cmd)
            .is_ok());
        assert!(gate.motor_output_enabled());
        let sit_cmd = hal.last_cmd();
        assert_eq!(sit_cmd.0[0].kp, 0.0);
        assert_eq!(sit_cmd.0[1].kp, 0.0);
        assert_eq!(sit_cmd.0[2].kp, 90.0);

        let damp = gate.passive_damping_frame(&proprio);
        proprio.joints[2].error_bits = 0x10;
        assert!(gate
            .dispatch_protective_damp(&mut hal, &proprio, 41_000, &damp)
            .is_ok());
        assert!(gate.motor_output_enabled());
    }

    #[test]
    fn stale_proprio_and_single_motor_fault_stay_cushioned_while_blackout_hard_disables() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let cmd = MitCmd16::default();

        // 1. Single stale motor soft-trips cleanly and cushions without hard motor cut.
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

        // Total CAN blackout (online_mask == 0) during cushioned damp or fault sit escalates immediately.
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

        // 2. Sustained motor fault soft-trips after 10 frames; secondary fault on another motor stays cushioned (no mid-fall slam).
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut single_fault = hal.sample_proprio(2_000);
        single_fault.joints[0].error_bits = 0x08;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &single_fault,
                    2_000 + u64::from(step - 1) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &single_fault, 52_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());
        let damp2 = gate.passive_damping_frame(&single_fault);
        assert!(gate
            .dispatch_protective_damp(&mut hal, &single_fault, 17_000, &damp2)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // Secondary fault on another motor during descent keeps cushioning active (gates affected joint only).
        single_fault.joints[3].error_bits = 0x02;
        assert!(gate
            .dispatch_protective_damp(&mut hal, &single_fault, 22_000, &damp2)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // Malformed NaN command during controlled fault sit STILL hard-disables immediately.
        let mut bad = cmd;
        bad.0[0].q = f64::NAN;
        assert_eq!(
            gate.dispatch_controlled_fault_sit(&mut hal, &single_fault, 27_000, &bad)
                .unwrap_err(),
            SafetyTripReason::NonFiniteCommand
        );
        assert!(!gate.motor_output_enabled());
    }

    #[test]
    fn bus_overvoltage_debounce_and_cascade_never_hard_cut_mid_descent() {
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

        // 1. Sustained shared-bus overVoltage (>= 150ms) soft-trips and cascades stay cushioned.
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

        // Even secondary non-voltage fault during descent gates that joint instead of cutting healthy legs mid-air.
        p.joints[5].error_bits = 0x02;
        assert!(gate
            .dispatch_protective_damp(&mut hal, &p, 300_000, &damp)
            .is_ok());
        assert!(gate.motor_output_enabled());

        // 2. Compressed Type-2 magneticEncoderFault (0x08 with fault_bits=0) is NOT bus overVoltage;
        //    it uses 10-frame streak debounce (not 150ms bus-voltage window).
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p2 = hal.sample_proprio(320_000);
        p2.joints[4].error_bits = 0x08;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &p2,
                    320_000 + u64::from(step - 1) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p2, 370_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());
    }

    #[test]
    fn nan_temp_passive_damp_sanitization_and_gesture_streak_trip() {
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

        // 2. NaN temperature combined with bus overVoltage uses 10-frame streak (not 150ms bus debounce).
        let mut p_nan = hal.sample_proprio(2_000);
        p_nan.joints[0].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_nan.joints[0].error_bits = 0x40;
        p_nan.joints[0].temp_c = f32::NAN;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &p_nan,
                    2_000 + u64::from(step - 1) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p_nan, 52_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        assert!(gate.motor_output_enabled());

        // 3. dispatch_gesture_frame soft-trips after 10 consecutive fault frames while keeping motors enabled.
        gate.clear_fault(&mut hal).unwrap();
        gate.enable_motors(&mut hal).unwrap();
        let mut p_gest = hal.sample_proprio(20_000);
        p_gest.joints[4].error_bits = 0x08;
        for step in 1..DEFAULT_MOTOR_FAULT_STREAK_THRESHOLD {
            assert!(gate
                .dispatch_gesture_frame(
                    &mut hal,
                    &p_gest,
                    20_000 + u64::from(step - 1) * 5_000,
                    &cmd
                )
                .is_ok());
        }
        assert_eq!(
            gate.dispatch_gesture_frame(&mut hal, &p_gest, 70_000, &cmd)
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

    #[test]
    fn unexpected_status_code_drop_trips_past_enable_grace_and_stays_latched() {
        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let mut cmd = MitCmd16::default();
        for i in 0..WHEEL_START_INDEX {
            cmd.0[i] = MitTarget::leg_pd(0.0, 90.0, 6.93);
        }

        // Within 150ms enable grace: status_code=0 (still enabling) does not trip.
        let mut p_zero = hal.sample_proprio(1_000);
        for j in &mut p_zero.joints {
            j.status_code = 0;
        }
        for step in 0..20u64 {
            assert!(gate
                .filter_and_dispatch(&mut hal, &p_zero, 1_000 + step * 5_000, None, &cmd)
                .is_ok());
        }

        // During active online OV recovery on joint 3, status_code=0 on joint 3 is suppressed.
        gate.set_ov_recovering_mask(1u16 << 3);
        let mut p_mix = hal.sample_proprio(200_000);
        p_mix.joints[3].status_code = 0;
        for step in 0..10u64 {
            assert!(gate
                .filter_and_dispatch(&mut hal, &p_mix, 200_000 + step * 5_000, None, &cmd)
                .is_ok());
        }

        // Outside OV recovery & past 150ms grace: 6 consecutive frames of status_code=0 trips!
        gate.set_ov_recovering_mask(0);
        for step in 1..DEFAULT_UNEXPECTED_DISABLED_STREAK_THRESHOLD {
            assert!(gate
                .filter_and_dispatch(
                    &mut hal,
                    &p_mix,
                    300_000 + u64::from(step - 1) * 5_000,
                    None,
                    &cmd
                )
                .is_ok());
        }
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p_mix, 330_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
        // Silent status_code=0 drop has no OV bit, so it must NOT be treated as pure-OV auto-releasable!
        assert!(!gate.latched_trip_is_pure_overvoltage());
        gate.disable_motors(&mut hal, false).unwrap();
        assert!(!gate.release_pure_ov_latch_when_grounded());
        assert_eq!(
            gate.latched_fault(),
            Some(SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn pure_overvoltage_latch_releases_only_when_grounded_and_without_non_ov_fault() {
        use doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;

        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let mut p_ov = hal.sample_proprio(1_000);
        p_ov.joints[2].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_ov.joints[2].error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        gate.latch_soft_fault(&p_ov, SafetyTripReason::MotorFaultOrOvertemp);
        assert!(gate.latched_trip_is_pure_overvoltage());
        // Cannot release while motors are still enabled.
        assert!(!gate.release_pure_ov_latch_when_grounded());

        // Disabling with clear_errors=false preserves pure-OV latch until cleanup confirms & releases it.
        gate.disable_motors(&mut hal, false).unwrap();
        assert!(gate.latched_trip_is_pure_overvoltage());
        assert!(gate.release_pure_ov_latch_when_grounded());
        assert!(gate.latched_fault().is_none());

        // Non-OV fault (or mixed fault during descent) NEVER releases via release_pure_ov_latch_when_grounded!
        gate.enable_motors(&mut hal).unwrap();
        gate.latch_soft_fault(&p_ov, SafetyTripReason::MotorFaultOrOvertemp);
        let mut p_mixed = hal.sample_proprio(10_000);
        p_mixed.joints[5].error_bits = 0x10; // stallOverload
        let damp = gate.passive_damping_frame(&p_mixed);
        gate.dispatch_controlled_fault_sit(&mut hal, &p_mixed, 10_000, &damp)
            .unwrap();
        gate.disable_motors(&mut hal, false).unwrap();
        assert!(!gate.latched_trip_is_pure_overvoltage());
        assert!(!gate.release_pure_ov_latch_when_grounded());
        assert_eq!(
            gate.latched_fault(),
            Some(SafetyTripReason::MotorFaultOrOvertemp)
        );
    }

    #[test]
    fn bus_voltage_fault_with_offline_status_code_zero_bypasses_150ms_debounce() {
        use doso_core::ROBSTRIDE_FAULT_OVERVOLTAGE;

        let mut hal = BenchNullHal::new(true);
        let mut gate = SafetyGate::new(SafetyConfig {
            allow_motor_enable: true,
            ..SafetyConfig::default()
        });
        gate.enable_motors(&mut hal).unwrap();
        let cmd = MitCmd16::default();

        // Advance past 150ms enable status grace with healthy motors.
        let p_ok = hal.sample_proprio(1_000);
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_ok, 1_000, None, &cmd)
            .is_ok());
        let p_ok2 = hal.sample_proprio(200_000);
        assert!(gate
            .filter_and_dispatch(&mut hal, &p_ok2, 200_000, None, &cmd)
            .is_ok());

        // Motor with overVoltage + status_code == 0 (already dropped offline outside OV recovery)
        // must trip immediately on frame 1 instead of debouncing for 150ms.
        let mut p_dropped = hal.sample_proprio(205_000);
        p_dropped.joints[2].fault_bits = ROBSTRIDE_FAULT_OVERVOLTAGE;
        p_dropped.joints[2].error_bits = COMPRESSED_OVERVOLTAGE_BIT;
        p_dropped.joints[2].status_code = 0;
        assert_eq!(
            gate.filter_and_dispatch(&mut hal, &p_dropped, 205_000, None, &cmd)
                .unwrap_err(),
            SafetyTripReason::MotorFaultOrOvertemp
        );
    }
}
