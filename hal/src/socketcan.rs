use std::collections::{BTreeMap, VecDeque};

use anyhow::{bail, Result};
use doso_core::kinematics::thunder_motor_model_for_can_id;
use doso_core::{
    flat_index_to_leg_can, leg_can_to_flat_index, ImuState, JointFeedback, LegId, MitCmd16,
    MitTarget, ProprioFrame, NUM_JOINTS, ROBSTRIDE_FAULT_OVERVOLTAGE, WHEEL_START_INDEX,
};

use crate::robostride::{
    decode_compressed_error_names, decode_fault_bits_32_names, decode_rs_frame,
    decode_rs_frame_with_model, decode_warning_bits_32_names, fault_bits_to_error_u8, float_to_u16,
    RawCanFrame, RsDataFrame, RsDecodedState, RsEvent, RsKey, RsParamValue, RsRunMode,
    DEFAULT_HOST_ID, POSITION_MAX,
};
use crate::traits::CanBusFrame;

pub const WHEEL_CAN_TIMEOUT_US: u32 = 500_000;
pub const MOTOR_CAN_TIMEOUT_US: u32 = WHEEL_CAN_TIMEOUT_US;
pub const JOINT_STALE_TIMEOUT_US: u64 = 1_000_000;
/// Hold Type-21 (`0x15`) fault bits past the 10-frame (50ms @ 200Hz) SafetyGate streak threshold
/// while staying well under the 150ms bus-voltage debounce window.
pub const TYPE21_FAULT_HOLD_US: u64 = 80_000;
const DISABLE_PENDING_TIMEOUT_US: u64 = 300_000;
/// Patched RS02 (0.2.3.36) / RS04 (0.4.1.38) firmware trips overVoltage at > 64.5V (15ms debounce);
/// gate online re-enable strictly below 62.5V (2.0V hysteresis, clear of 60.0V brake chopper clamp).
pub const OV_REENABLE_VBUS_GATE_V: f32 = 62.5;
/// Maximum age for `vbus_updated_us` to count as fresh real-time bus telemetry during OV gating.
pub const OV_FRESH_VBUS_MAX_AGE_US: u64 = 50_000;
/// Tighten fresh post-clear Vbus telemetry window during online OV recovery.
pub const OV_RECOVERY_FRESH_VBUS_MAX_AGE_US: u64 = 15_000;
/// Delay between single-joint `Type-4(clear_errors=1)` and `set_run_mode(Control) + Type-3(enable)`.
/// Chosen slightly below one 200Hz tick (5ms) so Phase 2 fires deterministically on the next RT tick.
const OV_REENABLE_DELAY_US: u64 = 4_000;
/// Absorb already-in-flight pure `overVoltage` Type-21 frames for 2ms after clear before reporting new faults.
const OV_IN_FLIGHT_ABSORB_US: u64 = 2_000;
/// Interval between `Type-3(enable)` confirmation retries if motor still reports `status_code == 0`.
const OV_ENABLE_CONFIRM_RETRY_US: u64 = 10_000;
/// Maximum total time for single-joint online OV recovery to confirm `status_code == 2` before escalating.
pub const OV_RECOVERY_TIMEOUT_US: u64 = 220_000;
/// Maximum duration of sustained fresh `Vbus >= OV_REENABLE_VBUS_GATE_V` (62.5V) while waiting to re-enable before aborting online recovery.
pub const OV_SUSTAINED_HIGH_VBUS_ABORT_US: u64 = 150_000;
const OV_MAX_ENABLE_RETRIES: u8 = 3;
/// Bound per-leg (per 1 Mbps CAN bus) OV clear/enable sequences emitted in a single 5ms tick:
/// 2 per leg = 8 motors/tick across the 4 independent buses -> all 16 motors recover within 2 ticks (10ms) without starving any bus.
const OV_MAX_ACTIONS_PER_LEG_PER_TICK: usize = 2;
/// Periodic Vbus sweep cadence at idle/normal control (once at boot, then every 2s, or 200ms below 46V / >= 53V).
pub const VBUS_POLL_INTERVAL_US: u64 = 2_000_000;
pub const VBUS_LOW_POLL_INTERVAL_US: u64 = 200_000;
/// Continuous 4-bus parallel Vbus sweep interval (0 = enqueue 1 motor per leg every 200Hz tick -> all 16 motors in 20ms).
pub const VBUS_HIGH_RATE_POLL_INTERVAL_US: u64 = 0;
pub const VBUS_LOW_POLL_THRESHOLD_V: f32 = 46.0;
pub const VBUS_HIGH_POLL_THRESHOLD_V: f32 = 53.0;
pub const MOTORS_PER_LEG: usize = 4;
pub const RX_MMSG_BATCH: usize = 16;
/// Worst-case per-tick maintenance TX count: up to 16 disable retries OR concurrent 16-motor OV recovery
/// (4 parallel `get_vbus` + offline init/report + up to 4 legs * 2 motors/leg * 3-frame Phase-2 sequences) without heap allocation.
pub const MAX_MAINTENANCE_FRAMES_PER_TICK: usize = NUM_JOINTS * 4 + 8;

/// Stack-allocated 4-frame CAN batch for a single leg (`can_id = 1..=4` in order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegCanBatch {
    pub leg: LegId,
    pub frames: [RawCanFrame; MOTORS_PER_LEG],
}

/// Zero-allocation stack buffer holding per-tick CAN maintenance frames emitted by [`SocketCanCore::sample_proprio_step`].
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceFrameBuf {
    frames: [CanBusFrame; MAX_MAINTENANCE_FRAMES_PER_TICK],
    len: usize,
}

impl MaintenanceFrameBuf {
    const EMPTY_FRAME: CanBusFrame = CanBusFrame {
        leg: LegId::Fr,
        frame: RawCanFrame {
            id: 0,
            data: [0; 8],
        },
    };

    #[inline]
    pub const fn new() -> Self {
        Self {
            frames: [Self::EMPTY_FRAME; MAX_MAINTENANCE_FRAMES_PER_TICK],
            len: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, item: CanBusFrame) -> bool {
        if self.len >= MAX_MAINTENANCE_FRAMES_PER_TICK {
            return false;
        }
        self.frames[self.len] = item;
        self.len += 1;
        true
    }

    #[inline]
    pub fn as_slice(&self) -> &[CanBusFrame] {
        &self.frames[..self.len]
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for MaintenanceFrameBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// Encodes and partitions a 16-joint [`MitCmd16`] into 4 leg-grouped batches ordered
/// `[FR, FL, RR, RL]`, where each leg receives `can_id = 1..=4` (`[Hip, Thigh, Calf, Wheel]`)
/// with exact [`RsEvent::Control`] payloads and zero heap allocation.
pub fn partition_mit_cmd_by_leg(cmd: &MitCmd16) -> Result<[LegCanBatch; 4]> {
    let zero_frame = RawCanFrame {
        id: 0,
        data: [0; 8],
    };
    let mut batches = [LegCanBatch {
        leg: LegId::Fr,
        frames: [zero_frame; MOTORS_PER_LEG],
    }; 4];

    for (leg_idx, leg) in LegId::ALL.into_iter().enumerate() {
        let mut leg_frames = [zero_frame; MOTORS_PER_LEG];
        for can_id in 1u8..=4u8 {
            let flat_idx = leg_can_to_flat_index(leg, can_id)
                .ok_or_else(|| anyhow::anyhow!("Missing joint for ({leg:?}, can_id={can_id})"))?;
            let t = &cmd.0[flat_idx];
            leg_frames[(can_id - 1) as usize] = RsEvent::Control {
                can_id,
                torque: t.tau,
                position: t.q,
                velocity: t.dq,
                kp: t.kp,
                kd: t.kd,
            }
            .encode()?;
        }
        batches[leg_idx] = LegCanBatch {
            leg,
            frames: leg_frames,
        };
    }
    Ok(batches)
}

/// Builds the 112-frame Thunder CAN bringup sequence:
/// 1. `disable_all(false)` across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 2. `disable_all(true)` (clear faults) across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 3. `set_run_mode(can_id, RsRunMode::Control)` (`0x7005 = 0`) across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 4. `set_cantimeout_us(can_id, 500_000)` across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 5. `3x set_reporting(can_id, true)` for `can_id = 1..=4` across all 4 legs (48 frames)
pub fn build_can_startup_frames() -> Result<Vec<CanBusFrame>> {
    let mut out = Vec::with_capacity(112);
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::disable(can_id, false).encode()?,
            });
        }
    }
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::disable(can_id, true).encode()?,
            });
        }
    }
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::set_run_mode(can_id, RsRunMode::Control).encode()?,
            });
        }
    }
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::set_cantimeout_us(can_id, MOTOR_CAN_TIMEOUT_US).encode()?,
            });
        }
    }
    for _retry in 0..3 {
        for leg in LegId::ALL {
            for can_id in 1..=4 {
                out.push(CanBusFrame {
                    leg,
                    frame: RsEvent::set_reporting(can_id, true).encode()?,
                });
            }
        }
    }
    Ok(out)
}

/// Builds the 12-frame `RsEvent::SetZero` batch for all leg motors (`can_id = 1..=3` across 4 legs).
pub fn build_leg_set_zero_frames() -> Result<Vec<CanBusFrame>> {
    let mut out = Vec::with_capacity(12);
    for leg in LegId::ALL {
        for can_id in 1..=3 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::SetZero { can_id }.encode()?,
            });
        }
    }
    Ok(out)
}

/// Builds the full 48-frame 3-phase whole-robot zero calibration sequence matching Dart `RealJoint.setZero()`:
/// - Phase 0 (16 frames): `Type 6 SetZero` across `FR/FL/RR/RL`, `can_id = 1..=4`
/// - Phase 1 (16 frames): `Type 18 SetParam(zero_sta = 1)` (`0x7029 = 1`, signed `-π..π` range on power-up)
/// - Phase 2 (16 frames): `Type 22 SaveData` (`[1,2,3,4,5,6,7,8]`, persists `zero_sta` & calibration to motor Flash)
pub fn build_all_set_zero_frames() -> Result<Vec<CanBusFrame>> {
    let mut out = Vec::with_capacity(48);
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::set_zero(can_id).encode()?,
            });
        }
    }
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::set_zero_sta(can_id, true).encode()?,
            });
        }
    }
    for leg in LegId::ALL {
        for can_id in 1..=4 {
            out.push(CanBusFrame {
                leg,
                frame: RsEvent::save_data(can_id).encode()?,
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OvJointPhase {
    #[default]
    Idle,
    WaitingVbusClear {
        started_us: u64,
        vbus_epoch_us: u64,
        ready_us: u64,
        last_vbus_poll_us: u64,
        high_vbus_since_us: Option<u64>,
        needs_re_clear: bool,
        re_cleared_once: bool,
    },
    WaitingEnableConfirm {
        started_us: u64,
        enable_sent_us: u64,
        next_retry_us: u64,
        retries_left: u8,
        re_cleared_once: bool,
    },
}

/// Cross-platform deterministic CAN supervisor state machine backing `SocketCanHal` (and testable on Windows).
pub struct SocketCanCore {
    tx_enabled: bool,
    startup_sent: bool,
    motors_enabled: bool,
    disable_pending: bool,
    disable_pending_since_us: Option<u64>,
    disable_clear_errors: bool,
    pending_disable_mask: u16,
    vbus_cursor: usize,
    vbus_parallel_can_cursor: u8,
    vbus_sweep_remaining: usize,
    vbus_next_sweep_us: u64,
    vbus_high_rate: bool,
    offline_report_next_us: [u64; NUM_JOINTS],
    needs_runtime_init: [bool; NUM_JOINTS],
    last_reinit_idx: Option<usize>,
    last_motion_rx_us: [u64; NUM_JOINTS],
    stale_disable_retry_next_us: [u64; NUM_JOINTS],
    fault_last_seen_us: [u64; NUM_JOINTS],
    ov_phase: [OvJointPhase; NUM_JOINTS],
    ov_in_flight_absorb_until_us: [u64; NUM_JOINTS],
    ov_is_silent_drop: [bool; NUM_JOINTS],
    ov_failed_mask: u16,
    ov_action_cursor: usize,
    seq: u64,
    imu: ImuState,
    joints: [JointFeedback; NUM_JOINTS],
    /// Boot-time multi-turn `±2π` unwrap offset (`q_logical = q_motor + boot_q_offset`),
    /// latched once before motor enable when rear legs boot folded in All-Elbow (`E_SIT` / `E_POSE`).
    boot_q_offset: [f64; NUM_JOINTS],
    rear_calf_boot_latched: [bool; 2],
    rear_boot_raw_q: [Option<f64>; 4],
    firmware_versions: [Option<[u8; 4]>; NUM_JOINTS],
    rx_frames: u64,
}

impl SocketCanCore {
    pub fn new(tx_enabled: bool) -> Result<(Self, Vec<CanBusFrame>)> {
        let mut core = Self {
            tx_enabled,
            startup_sent: false,
            motors_enabled: false,
            disable_pending: false,
            disable_pending_since_us: None,
            disable_clear_errors: false,
            pending_disable_mask: 0,
            vbus_cursor: 0,
            vbus_parallel_can_cursor: 0,
            vbus_sweep_remaining: NUM_JOINTS,
            vbus_next_sweep_us: 0,
            vbus_high_rate: false,
            offline_report_next_us: [3_000_000; NUM_JOINTS],
            needs_runtime_init: [false; NUM_JOINTS],
            last_reinit_idx: None,
            last_motion_rx_us: [0; NUM_JOINTS],
            stale_disable_retry_next_us: [0; NUM_JOINTS],
            fault_last_seen_us: [0; NUM_JOINTS],
            ov_phase: [OvJointPhase::Idle; NUM_JOINTS],
            ov_in_flight_absorb_until_us: [0; NUM_JOINTS],
            ov_is_silent_drop: [false; NUM_JOINTS],
            ov_failed_mask: 0,
            ov_action_cursor: 0,
            seq: 0,
            imu: ImuState::default(),
            joints: [JointFeedback::default(); NUM_JOINTS],
            boot_q_offset: [0.0; NUM_JOINTS],
            rear_calf_boot_latched: [false; 2],
            rear_boot_raw_q: [None; 4],
            firmware_versions: [None; NUM_JOINTS],
            rx_frames: 0,
        };
        let startup = core.maybe_take_startup_frames()?;
        Ok((core, startup))
    }

    pub fn tx_enabled(&self) -> bool {
        self.tx_enabled
    }

    pub fn set_vbus_high_rate(&mut self, enabled: bool) {
        self.vbus_high_rate = enabled;
        if enabled {
            self.vbus_next_sweep_us = 0;
        }
    }

    pub fn motors_enabled(&self) -> bool {
        self.motors_enabled
    }

    pub fn disable_pending(&self) -> bool {
        self.disable_pending
    }

    pub fn rx_frames(&self) -> u64 {
        self.rx_frames
    }

    pub fn joints(&self) -> &[JointFeedback; NUM_JOINTS] {
        &self.joints
    }

    pub fn boot_q_offsets(&self) -> &[f64; NUM_JOINTS] {
        &self.boot_q_offset
    }

    /// Dual-sensor thigh+calf boot-time multi-turn `±2π` unwrap for rear calves (`RR=8`, `RL=11`).
    ///
    /// With RobStride `zero_sta = 1`, power-cycling while parked in All-Elbow (`E_SIT`:
    /// `RR_thigh=+2.90, RR_calf=-6.00 -> raw +0.283`, or `E_POSE`: `RR_thigh=+1.92, RR_calf=-4.44 -> raw +1.843`)
    /// wraps rear calf single-turn readings into `(-π, +π]`. Because mechanical stops keep `RR_calf <= 0`
    /// (`RL_calf >= 0`) and `X_SIT`/`X_POSE` always have `|rear_thigh| <= 1.0`, latching `±2π` when
    /// both `|rear_thigh| > 1.25` AND raw calf wraps across zero (`> +0.15` for RR / `< -0.15` for RL)
    /// cleanly restores true multi-turn angle with zero false triggers on X-stance boot.
    fn maybe_latch_rear_calf_boot_unwrap(&mut self, flat_idx: usize, raw_pos: f64) {
        if self.motors_enabled || !raw_pos.is_finite() {
            return;
        }
        const RR_THIGH: usize = 7;
        const RR_CALF: usize = 8;
        const RL_THIGH: usize = 10;
        const RL_CALF: usize = 11;
        const THIGH_MIN_RAD: f64 = 1.25;
        // Allow slight negative/positive wrap across ±2pi (e.g. E_SIT=-6.19 -> raw +0.093, or sagged -6.30 -> -0.017).
        const CALF_WRAP_MARGIN_RAD: f64 = 0.25;

        match flat_idx {
            RR_THIGH => self.rear_boot_raw_q[0] = Some(raw_pos),
            RR_CALF => self.rear_boot_raw_q[1] = Some(raw_pos),
            RL_THIGH => self.rear_boot_raw_q[2] = Some(raw_pos),
            RL_CALF => self.rear_boot_raw_q[3] = Some(raw_pos),
            _ => return,
        }

        if !self.rear_calf_boot_latched[0] {
            if let (Some(th), Some(cf)) = (self.rear_boot_raw_q[0], self.rear_boot_raw_q[1]) {
                self.rear_calf_boot_latched[0] = true;
                if th > THIGH_MIN_RAD && cf > -CALF_WRAP_MARGIN_RAD && cf <= std::f64::consts::PI {
                    self.boot_q_offset[RR_CALF] = -std::f64::consts::TAU;
                    self.joints[RR_CALF].q = cf - std::f64::consts::TAU;
                    tracing::info!(
                        rr_thigh_rad = format_args!("{th:.3}"),
                        rr_calf_raw_rad = format_args!("{cf:.3}"),
                        rr_calf_unwrapped_rad = format_args!("{:.3}", cf - std::f64::consts::TAU),
                        "HAL boot-time All-Elbow multi-turn unwrap latched (-2pi) on RR calf"
                    );
                }
            }
        }

        if !self.rear_calf_boot_latched[1] {
            if let (Some(th), Some(cf)) = (self.rear_boot_raw_q[2], self.rear_boot_raw_q[3]) {
                self.rear_calf_boot_latched[1] = true;
                if th < -THIGH_MIN_RAD && cf < CALF_WRAP_MARGIN_RAD && cf >= -std::f64::consts::PI {
                    self.boot_q_offset[RL_CALF] = std::f64::consts::TAU;
                    self.joints[RL_CALF].q = cf + std::f64::consts::TAU;
                    tracing::info!(
                        rl_thigh_rad = format_args!("{th:.3}"),
                        rl_calf_raw_rad = format_args!("{cf:.3}"),
                        rl_calf_unwrapped_rad = format_args!("{:.3}", cf + std::f64::consts::TAU),
                        "HAL boot-time All-Elbow multi-turn unwrap latched (+2pi) on RL calf"
                    );
                }
            }
        }
    }

    pub fn firmware_versions(&self) -> &[Option<[u8; 4]>; NUM_JOINTS] {
        &self.firmware_versions
    }

    pub fn set_imu(&mut self, imu: ImuState) {
        self.imu = imu;
    }

    pub fn mark_leg_needs_reinit(&mut self, leg: LegId) {
        for can_id in 1..=4 {
            if let Some(flat_idx) = leg_can_to_flat_index(leg, can_id) {
                self.needs_runtime_init[flat_idx] = true;
                self.offline_report_next_us[flat_idx] = 0;
            }
        }
    }

    pub fn restore_last_reinit_if_leg(&mut self, leg: LegId) {
        if let Some(flat_idx) = self.last_reinit_idx {
            if flat_index_to_leg_can(flat_idx).is_some_and(|(l, _)| l == leg) {
                self.needs_runtime_init[flat_idx] = true;
                self.offline_report_next_us[flat_idx] = 0;
            }
        }
    }

    pub fn note_disable_tx_dropped(&mut self, leg: LegId, can_id: u8, clear_errors: bool) {
        if let Some(flat_idx) = leg_can_to_flat_index(leg, can_id) {
            self.pending_disable_mask |= 1u16 << flat_idx;
            self.disable_pending = true;
            if clear_errors {
                self.disable_clear_errors = true;
            }
        }
    }

    fn clear_ov_recovery_state(&mut self) {
        self.ov_phase = [OvJointPhase::Idle; NUM_JOINTS];
        self.ov_in_flight_absorb_until_us = [0; NUM_JOINTS];
        self.ov_is_silent_drop = [false; NUM_JOINTS];
        self.ov_failed_mask = 0;
        self.ov_action_cursor = 0;
    }

    pub fn ov_recovery_active_mask(&self) -> u16 {
        let mut mask = 0u16;
        for (idx, &phase) in self.ov_phase.iter().enumerate() {
            if phase != OvJointPhase::Idle {
                mask |= 1u16 << idx;
            }
        }
        mask
    }

    pub fn take_ov_recovery_failed_mask(&mut self) -> u16 {
        std::mem::take(&mut self.ov_failed_mask)
    }

    fn fresh_bus_vbus_since_bounded(
        &self,
        now_us: u64,
        min_updated_us: u64,
        max_age_us: u64,
    ) -> Option<f32> {
        let mut vals = [0.0_f32; NUM_JOINTS];
        let mut n = 0usize;
        for j in &self.joints {
            if j.online
                && j.vbus_updated_us > min_updated_us
                && now_us.saturating_sub(j.vbus_updated_us) <= max_age_us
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
        } else if n % 2 == 1 {
            Some(vals[n / 2])
        } else {
            Some(0.5 * (vals[n / 2 - 1] + vals[n / 2]))
        }
    }

    fn fresh_bus_vbus_since(&self, now_us: u64, min_updated_us: u64) -> Option<f32> {
        self.fresh_bus_vbus_since_bounded(now_us, min_updated_us, OV_FRESH_VBUS_MAX_AGE_US)
    }

    fn fresh_bus_vbus(&self, now_us: u64) -> Option<f32> {
        self.fresh_bus_vbus_since(now_us, 0)
    }

    pub fn prepare_overvoltage_clear_frames(
        &self,
        flat_idx: usize,
    ) -> Result<Option<(CanBusFrame, CanBusFrame)>> {
        if !self.tx_enabled
            || !self.motors_enabled
            || self.disable_pending
            || flat_idx >= NUM_JOINTS
        {
            return Ok(None);
        }
        let Some((leg, can_id)) = flat_index_to_leg_can(flat_idx) else {
            return Ok(None);
        };
        Ok(Some((
            CanBusFrame {
                leg,
                frame: RsEvent::disable(can_id, true).encode()?,
            },
            CanBusFrame {
                leg,
                frame: RsEvent::get_vbus(can_id).encode()?,
            },
        )))
    }

    pub fn commit_overvoltage_clear_sent(&mut self, flat_idx: usize, now_us: u64) {
        if flat_idx >= NUM_JOINTS {
            return;
        }
        let pre_clear_high_vbus = self
            .fresh_bus_vbus(now_us)
            .is_some_and(|v| v >= OV_REENABLE_VBUS_GATE_V);
        let slot = &mut self.joints[flat_idx];
        slot.fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
        if slot.fault_bits == 0 {
            self.fault_last_seen_us[flat_idx] = 0;
        }
        slot.error_bits &= !(1 << 6);
        self.ov_phase[flat_idx] = OvJointPhase::WaitingVbusClear {
            started_us: now_us,
            vbus_epoch_us: now_us,
            ready_us: now_us.saturating_add(OV_REENABLE_DELAY_US),
            last_vbus_poll_us: now_us,
            high_vbus_since_us: pre_clear_high_vbus.then_some(now_us),
            needs_re_clear: pre_clear_high_vbus,
            re_cleared_once: false,
        };
        self.ov_in_flight_absorb_until_us[flat_idx] = now_us.saturating_add(OV_IN_FLIGHT_ABSORB_US);
        self.ov_is_silent_drop[flat_idx] = false;
        self.ov_failed_mask &= !(1u16 << flat_idx);
    }

    pub fn commit_silent_disable_clear_sent(&mut self, flat_idx: usize, now_us: u64) {
        self.commit_overvoltage_clear_sent(flat_idx, now_us);
        if flat_idx < NUM_JOINTS {
            self.ov_is_silent_drop[flat_idx] = true;
        }
    }

    /// Starts non-blocking single-joint online `overVoltage` recovery: immediately emits
    /// `Type-4(clear_errors=1)` + `get_vbus` for ONLY `(leg, can_id)` and schedules Phase 2
    /// (`set_run_mode(Control)` + `Type-3(enable)`) once fresh Vbus is below 62.5V without touching the other 15 joints.
    pub fn begin_overvoltage_recovery(
        &mut self,
        flat_idx: usize,
        now_us: u64,
    ) -> Result<Vec<CanBusFrame>> {
        let Some((clear_frame, vbus_frame)) = self.prepare_overvoltage_clear_frames(flat_idx)?
        else {
            return Ok(Vec::new());
        };
        self.commit_overvoltage_clear_sent(flat_idx, now_us);
        Ok(vec![clear_frame, vbus_frame])
    }

    /// Same online recovery TX sequence as [`Self::begin_overvoltage_recovery`], marked as a silent
    /// `status_code == 0` drop so failed retries never synthesize pure-OV fault bits.
    pub fn begin_silent_disable_recovery(
        &mut self,
        flat_idx: usize,
        now_us: u64,
    ) -> Result<Vec<CanBusFrame>> {
        let Some((clear_frame, vbus_frame)) = self.prepare_overvoltage_clear_frames(flat_idx)?
        else {
            return Ok(Vec::new());
        };
        self.commit_silent_disable_clear_sent(flat_idx, now_us);
        Ok(vec![clear_frame, vbus_frame])
    }

    pub fn set_tx_enabled(&mut self, enabled: bool) -> Result<Vec<CanBusFrame>> {
        self.tx_enabled = enabled;
        if !enabled {
            self.motors_enabled = false;
            self.disable_pending = false;
            self.disable_pending_since_us = None;
            self.pending_disable_mask = 0;
            self.clear_ov_recovery_state();
            return Ok(Vec::new());
        }
        self.maybe_take_startup_frames()
    }

    fn maybe_take_startup_frames(&mut self) -> Result<Vec<CanBusFrame>> {
        if self.tx_enabled && !self.startup_sent {
            self.startup_sent = true;
            build_can_startup_frames()
        } else {
            Ok(Vec::new())
        }
    }

    pub fn motor_disable_confirmed(&self) -> bool {
        if !self.tx_enabled {
            return true;
        }
        !self.motors_enabled
            && !self.disable_pending
            && self
                .joints
                .iter()
                .filter(|j| j.online)
                .all(|j| j.status_code == 0)
    }

    pub fn ingest_rx_frame(&mut self, leg: LegId, raw: RawCanFrame, now_us: u64) {
        self.rx_frames += 1;
        let Ok(decoded) = decode_rs_frame(raw) else {
            return;
        };
        match decoded {
            RsDecodedState::Motion(m) => {
                if let Some(flat_idx) = leg_can_to_flat_index(leg, m.can_id) {
                    let slot = &mut self.joints[flat_idx];
                    let prev_err = slot.error_bits;
                    if m.error_bits != 0 && m.error_bits != prev_err {
                        let names = decode_compressed_error_names(m.error_bits);
                        tracing::warn!(
                            leg = ?leg,
                            can_id = m.can_id,
                            error_bits = format_args!("0x{:02x}", m.error_bits),
                            faults = ?names,
                            "RobStride motor feedback reported error bits"
                        );
                    }
                    slot.q = m.position + self.boot_q_offset[flat_idx];
                    slot.dq = m.velocity;
                    slot.tau = m.torque;
                    slot.temp_c = m.temperature_c;
                    slot.status_code = m.status_code;
                    if m.error_bits == 0
                        && (m.status_code == 2
                            || (!self.motors_enabled
                                && m.status_code == 0
                                && self.disable_clear_errors))
                        && slot.fault_bits != 0
                        && now_us.saturating_sub(self.fault_last_seen_us[flat_idx])
                            > TYPE21_FAULT_HOLD_US
                    {
                        slot.fault_bits = 0;
                    }
                    slot.error_bits = m.error_bits | fault_bits_to_error_u8(slot.fault_bits);
                    slot.last_seen_us = now_us;
                    slot.online = true;
                    self.last_motion_rx_us[flat_idx] = now_us;
                    self.offline_report_next_us[flat_idx] = 0;
                    if m.error_bits != 0 {
                        // Never auto-reenable a joint reporting hardware compressed errors (overtemp/driver/encoder).
                        if self.ov_phase[flat_idx] != OvJointPhase::Idle {
                            self.ov_failed_mask |= 1u16 << flat_idx;
                        }
                        self.ov_phase[flat_idx] = OvJointPhase::Idle;
                        self.ov_in_flight_absorb_until_us[flat_idx] = 0;
                        self.ov_is_silent_drop[flat_idx] = false;
                    } else if m.status_code == 2
                        && slot.fault_bits == 0
                        && matches!(
                            self.ov_phase[flat_idx],
                            OvJointPhase::WaitingEnableConfirm { enable_sent_us, .. }
                                if now_us > enable_sent_us
                        )
                    {
                        self.ov_phase[flat_idx] = OvJointPhase::Idle;
                        self.ov_in_flight_absorb_until_us[flat_idx] = 0;
                        self.ov_is_silent_drop[flat_idx] = false;
                    }
                    let disable_confirmed = m.status_code == 0
                        && (!self.disable_clear_errors
                            || (m.error_bits == 0 && slot.fault_bits == 0));
                    if disable_confirmed {
                        self.pending_disable_mask &= !(1u16 << flat_idx);
                        self.disable_pending = self.pending_disable_mask != 0;
                        if !self.disable_pending {
                            self.disable_pending_since_us = None;
                        }
                    }
                    self.maybe_latch_rear_calf_boot_unwrap(flat_idx, m.position);
                }
            }
            RsDecodedState::Param {
                can_id,
                key: RsKey::Vbus,
                value,
                ..
            } => {
                if let (Some(flat_idx), Some(v)) =
                    (leg_can_to_flat_index(leg, can_id), value.as_f32())
                {
                    if v.is_finite() {
                        self.joints[flat_idx].vbus_v = v;
                        self.joints[flat_idx].vbus_updated_us = now_us.max(1);
                    }
                }
            }
            RsDecodedState::FirmwareVersion(v) => {
                if let Some(flat_idx) = leg_can_to_flat_index(leg, v.can_id) {
                    self.firmware_versions[flat_idx] = Some(v.version);
                }
            }
            RsDecodedState::FaultFrame {
                can_id,
                fault_bits,
                warning_bits,
                ..
            } => {
                if let Some(flat_idx) = leg_can_to_flat_index(leg, can_id) {
                    let is_pure_ov =
                        fault_bits != 0 && (fault_bits & !ROBSTRIDE_FAULT_OVERVOLTAGE) == 0;
                    if is_pure_ov && now_us <= self.ov_in_flight_absorb_until_us[flat_idx] {
                        // Already-queued in-flight pure overVoltage Type-21 frame from right before
                        // `Type-4(clear_errors=1)` landed: keep joint online without re-dirtying fault_bits.
                        let slot = &mut self.joints[flat_idx];
                        slot.last_seen_us = now_us;
                        slot.online = true;
                        self.offline_report_next_us[flat_idx] = 0;
                        return;
                    }
                    if fault_bits != 0 && !is_pure_ov {
                        if self.ov_phase[flat_idx] != OvJointPhase::Idle {
                            self.ov_failed_mask |= 1u16 << flat_idx;
                        }
                        self.ov_phase[flat_idx] = OvJointPhase::Idle;
                        self.ov_in_flight_absorb_until_us[flat_idx] = 0;
                        self.ov_is_silent_drop[flat_idx] = false;
                    } else if is_pure_ov {
                        match &mut self.ov_phase[flat_idx] {
                            OvJointPhase::WaitingVbusClear { needs_re_clear, .. } => {
                                *needs_re_clear = true;
                            }
                            &mut OvJointPhase::WaitingEnableConfirm {
                                started_us,
                                re_cleared_once,
                                ..
                            } => {
                                if now_us.saturating_sub(started_us) >= OV_RECOVERY_TIMEOUT_US {
                                    self.ov_phase[flat_idx] = OvJointPhase::Idle;
                                    self.ov_in_flight_absorb_until_us[flat_idx] = 0;
                                    self.ov_is_silent_drop[flat_idx] = false;
                                    self.ov_failed_mask |= 1u16 << flat_idx;
                                } else {
                                    self.ov_phase[flat_idx] = OvJointPhase::WaitingVbusClear {
                                        started_us,
                                        vbus_epoch_us: now_us,
                                        ready_us: now_us.saturating_add(OV_REENABLE_DELAY_US),
                                        last_vbus_poll_us: now_us,
                                        high_vbus_since_us: None,
                                        needs_re_clear: true,
                                        re_cleared_once,
                                    };
                                }
                            }
                            OvJointPhase::Idle => {}
                        }
                    }
                    let slot = &mut self.joints[flat_idx];
                    let prev_err = slot.error_bits;
                    let folded = fault_bits_to_error_u8(fault_bits);
                    if (fault_bits != 0 && folded != prev_err) || warning_bits != 0 {
                        let fault_names = decode_fault_bits_32_names(fault_bits);
                        let warning_names = decode_warning_bits_32_names(warning_bits);
                        tracing::warn!(
                            leg = ?leg,
                            can_id,
                            fault_bits = format_args!("0x{fault_bits:08x}"),
                            warning_bits = format_args!("0x{warning_bits:08x}"),
                            faults = ?fault_names,
                            warnings = ?warning_names,
                            "RobStride Type-21 fault/warning frame"
                        );
                    }
                    slot.fault_bits = fault_bits;
                    if fault_bits == 0 {
                        // Clear synthetic Type-21 extension bits (`0x40` overVoltage, `0x80` otherFault)
                        slot.error_bits &= 0x3F;
                    } else {
                        slot.error_bits |= folded;
                    }
                    self.fault_last_seen_us[flat_idx] = if fault_bits != 0 { now_us } else { 0 };
                    slot.last_seen_us = now_us;
                    slot.online = true;
                    self.offline_report_next_us[flat_idx] = 0;
                }
            }
            RsDecodedState::DeviceId(_) | RsDecodedState::Param { .. } => {}
        }
    }

    fn vbus_low_or_high_zone(&self) -> bool {
        self.joints.iter().any(|j| {
            j.online
                && j.vbus_v.is_finite()
                && j.vbus_v > 1.0
                && (j.vbus_v < VBUS_LOW_POLL_THRESHOLD_V || j.vbus_v >= VBUS_HIGH_POLL_THRESHOLD_V)
        })
    }

    /// Updates joint staleness, schedules round-robin / 4-bus parallel `get_vbus` + any unconfirmed disable retries,
    /// and returns `(ProprioFrame, outgoing_maintenance_frames)`.
    pub fn sample_proprio_step(
        &mut self,
        now_us: u64,
        mut on_tx: impl FnMut(CanBusFrame),
    ) -> ProprioFrame {
        self.seq = self.seq.wrapping_add(1);
        self.last_reinit_idx = None;
        for (idx, j) in self.joints.iter_mut().enumerate() {
            if j.last_seen_us == 0
                || now_us < j.last_seen_us
                || now_us.saturating_sub(j.last_seen_us) > JOINT_STALE_TIMEOUT_US
            {
                j.online = false;
                self.needs_runtime_init[idx] = true;
            }
        }

        if self.disable_pending {
            for (idx, j) in self.joints.iter().enumerate() {
                if !j.online {
                    self.pending_disable_mask &= !(1u16 << idx);
                }
            }
            let started_us = *self.disable_pending_since_us.get_or_insert(now_us);
            if self.pending_disable_mask == 0
                || now_us.saturating_sub(started_us) >= DISABLE_PENDING_TIMEOUT_US
            {
                if self.pending_disable_mask != 0 {
                    tracing::warn!(
                        pending_mask = format_args!("0x{:04x}", self.pending_disable_mask),
                        "Clearing stalled disable_pending mask after 300ms timeout"
                    );
                }
                self.pending_disable_mask = 0;
                self.disable_pending = false;
                self.disable_pending_since_us = None;
            }
        }

        if self.tx_enabled {
            // Re-send disable to any joint whose disable confirmation is still pending
            if self.disable_pending {
                for idx in 0..NUM_JOINTS {
                    if (self.pending_disable_mask & (1u16 << idx)) != 0 {
                        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                        if let Ok(frame) =
                            RsEvent::disable(can_id, self.disable_clear_errors).encode()
                        {
                            on_tx(CanBusFrame { leg, frame });
                        }
                    }
                }
            } else {
                let mut leg_vbus_polled = [false; 4];
                if self.vbus_high_rate {
                    // 4 independent CAN buses (FR/FL/RR/RL): poll 1 motor per leg each tick -> all 16 refreshed in 20ms.
                    let can_id = (self.vbus_parallel_can_cursor % 4) + 1;
                    self.vbus_parallel_can_cursor = (self.vbus_parallel_can_cursor + 1) % 4;
                    for leg in LegId::ALL {
                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                            on_tx(CanBusFrame { leg, frame });
                            if leg_can_to_flat_index(leg, can_id)
                                .is_some_and(|fi| self.joints[fi].online)
                            {
                                leg_vbus_polled[leg as usize] = true;
                            }
                        }
                    }
                    self.vbus_sweep_remaining = 0;
                    let interval_us = if self.vbus_low_or_high_zone() {
                        VBUS_LOW_POLL_INTERVAL_US
                    } else {
                        VBUS_POLL_INTERVAL_US
                    };
                    self.vbus_next_sweep_us = now_us.saturating_add(interval_us);
                } else {
                    // Periodic 16-motor get_vbus sweep once at boot, then every 2s (200ms below 46V or >= 53V).
                    if self.vbus_sweep_remaining == 0 && now_us >= self.vbus_next_sweep_us {
                        self.vbus_cursor = 0;
                        self.vbus_sweep_remaining = NUM_JOINTS;
                    }
                    if self.vbus_sweep_remaining > 0 {
                        let idx = self.vbus_cursor % NUM_JOINTS;
                        self.vbus_cursor = (idx + 1) % NUM_JOINTS;
                        self.vbus_sweep_remaining -= 1;
                        if self.vbus_sweep_remaining == 0 {
                            let interval_us = if self.vbus_low_or_high_zone() {
                                VBUS_LOW_POLL_INTERVAL_US
                            } else {
                                VBUS_POLL_INTERVAL_US
                            };
                            self.vbus_next_sweep_us = now_us.saturating_add(interval_us);
                        }
                        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                            on_tx(CanBusFrame { leg, frame });
                        }
                    }
                }
                // Auto-recover active reporting / runtime init for at most 1 offline or reopened-bus joint per tick.
                for idx in 0..NUM_JOINTS {
                    let j = &self.joints[idx];
                    let reinit_online = j.online && self.needs_runtime_init[idx];
                    if (!j.online || reinit_online) && now_us >= self.offline_report_next_us[idx] {
                        let interval_us = if j.last_seen_us > 0 {
                            500_000
                        } else {
                            1_000_000
                        };
                        self.offline_report_next_us[idx] = now_us.saturating_add(interval_us);
                        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                        if self.needs_runtime_init[idx] {
                            if let Ok(frame) =
                                RsEvent::set_run_mode(can_id, RsRunMode::Control).encode()
                            {
                                on_tx(CanBusFrame { leg, frame });
                            }
                            if let Ok(frame) =
                                RsEvent::set_cantimeout_us(can_id, MOTOR_CAN_TIMEOUT_US).encode()
                            {
                                on_tx(CanBusFrame { leg, frame });
                            }
                            if reinit_online {
                                self.needs_runtime_init[idx] = false;
                                self.last_reinit_idx = Some(idx);
                            }
                        }
                        if let Ok(frame) = RsEvent::set_reporting(can_id, true).encode() {
                            on_tx(CanBusFrame { leg, frame });
                        }
                        break;
                    }
                }
                if self.motors_enabled {
                    let mut leg_ov_actions = [0usize; 4];
                    let mut any_ov_active = false;
                    let start = self.ov_action_cursor % NUM_JOINTS;
                    for offset in 0..NUM_JOINTS {
                        let idx = (start + offset) % NUM_JOINTS;
                        let phase = self.ov_phase[idx];
                        if phase == OvJointPhase::Idle {
                            continue;
                        }
                        any_ov_active = true;
                        let j_online = self.joints[idx].online;
                        let j_fault_bits = self.joints[idx].fault_bits;
                        let j_error_bits = self.joints[idx].error_bits;
                        let j_status_code = self.joints[idx].status_code;
                        let non_ov_fault = !j_online
                            || (j_fault_bits & !ROBSTRIDE_FAULT_OVERVOLTAGE) != 0
                            || (j_error_bits & !(1 << 6)) != 0;
                        if non_ov_fault {
                            self.ov_phase[idx] = OvJointPhase::Idle;
                            self.ov_in_flight_absorb_until_us[idx] = 0;
                            self.ov_is_silent_drop[idx] = false;
                            self.ov_failed_mask |= 1u16 << idx;
                            continue;
                        }
                        let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                        let leg_idx = leg as usize;
                        match phase {
                            OvJointPhase::Idle => {}
                            OvJointPhase::WaitingVbusClear {
                                started_us,
                                mut vbus_epoch_us,
                                mut ready_us,
                                mut last_vbus_poll_us,
                                mut high_vbus_since_us,
                                mut needs_re_clear,
                                re_cleared_once,
                            } => {
                                if now_us.saturating_sub(started_us) >= OV_RECOVERY_TIMEOUT_US {
                                    self.ov_phase[idx] = OvJointPhase::Idle;
                                    self.ov_in_flight_absorb_until_us[idx] = 0;
                                    let is_silent = self.ov_is_silent_drop[idx];
                                    self.ov_is_silent_drop[idx] = false;
                                    self.ov_failed_mask |= 1u16 << idx;
                                    if j_status_code == 0 && !is_silent {
                                        self.joints[idx].fault_bits |= ROBSTRIDE_FAULT_OVERVOLTAGE;
                                        self.joints[idx].error_bits |= 1 << 6;
                                    }
                                    continue;
                                }
                                let post_clear_vbus = self.fresh_bus_vbus_since_bounded(
                                    now_us,
                                    vbus_epoch_us,
                                    OV_RECOVERY_FRESH_VBUS_MAX_AGE_US,
                                );
                                let hold_high_vbus = post_clear_vbus
                                    .is_some_and(|v| v >= OV_REENABLE_VBUS_GATE_V)
                                    || (high_vbus_since_us.is_some() && post_clear_vbus.is_none());
                                if hold_high_vbus {
                                    let since = *high_vbus_since_us.get_or_insert(now_us);
                                    needs_re_clear = true;
                                    if now_us.saturating_sub(since)
                                        >= OV_SUSTAINED_HIGH_VBUS_ABORT_US
                                    {
                                        self.ov_phase[idx] = OvJointPhase::Idle;
                                        self.ov_in_flight_absorb_until_us[idx] = 0;
                                        let is_silent = self.ov_is_silent_drop[idx];
                                        self.ov_is_silent_drop[idx] = false;
                                        self.ov_failed_mask |= 1u16 << idx;
                                        if j_status_code == 0 && !is_silent {
                                            self.joints[idx].fault_bits |=
                                                ROBSTRIDE_FAULT_OVERVOLTAGE;
                                            self.joints[idx].error_bits |= 1 << 6;
                                        }
                                        continue;
                                    }
                                    if now_us.saturating_sub(last_vbus_poll_us) >= 5_000
                                        && !leg_vbus_polled[leg_idx]
                                    {
                                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                                            on_tx(CanBusFrame { leg, frame });
                                        }
                                        leg_vbus_polled[leg_idx] = true;
                                        last_vbus_poll_us = now_us;
                                    }
                                    self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                        started_us,
                                        vbus_epoch_us,
                                        ready_us,
                                        last_vbus_poll_us,
                                        high_vbus_since_us,
                                        needs_re_clear,
                                        re_cleared_once,
                                    };
                                } else if post_clear_vbus.is_none() {
                                    // Fail closed: require a fresh post-clear Vbus telemetry reading
                                    // strictly newer than `vbus_epoch_us` within 15ms before re-enabling.
                                    if now_us.saturating_sub(last_vbus_poll_us) >= 5_000
                                        && !leg_vbus_polled[leg_idx]
                                    {
                                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                                            on_tx(CanBusFrame { leg, frame });
                                        }
                                        leg_vbus_polled[leg_idx] = true;
                                        last_vbus_poll_us = now_us;
                                    }
                                    self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                        started_us,
                                        vbus_epoch_us,
                                        ready_us,
                                        last_vbus_poll_us,
                                        high_vbus_since_us,
                                        needs_re_clear,
                                        re_cleared_once,
                                    };
                                } else {
                                    high_vbus_since_us = None;
                                    if now_us >= ready_us
                                        && leg_ov_actions[leg_idx] < OV_MAX_ACTIONS_PER_LEG_PER_TICK
                                    {
                                        leg_ov_actions[leg_idx] += 1;
                                        if needs_re_clear {
                                            if let Ok(frame) =
                                                RsEvent::disable(can_id, true).encode()
                                            {
                                                on_tx(CanBusFrame { leg, frame });
                                            }
                                            if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                                                on_tx(CanBusFrame { leg, frame });
                                                leg_vbus_polled[leg_idx] = true;
                                            }
                                            self.joints[idx].fault_bits &=
                                                !ROBSTRIDE_FAULT_OVERVOLTAGE;
                                            if self.joints[idx].fault_bits == 0 {
                                                self.fault_last_seen_us[idx] = 0;
                                            }
                                            self.joints[idx].error_bits &= !(1 << 6);
                                            needs_re_clear = false;
                                            vbus_epoch_us = now_us;
                                            ready_us = now_us.saturating_add(OV_REENABLE_DELAY_US);
                                            self.ov_in_flight_absorb_until_us[idx] =
                                                now_us.saturating_add(OV_IN_FLIGHT_ABSORB_US);
                                            self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                                started_us,
                                                vbus_epoch_us,
                                                ready_us,
                                                last_vbus_poll_us: now_us,
                                                high_vbus_since_us,
                                                needs_re_clear,
                                                re_cleared_once,
                                            };
                                        } else {
                                            if let Ok(frame) =
                                                RsEvent::set_run_mode(can_id, RsRunMode::Control)
                                                    .encode()
                                            {
                                                on_tx(CanBusFrame { leg, frame });
                                            }
                                            if let Ok(frame) = RsEvent::set_cantimeout_us(
                                                can_id,
                                                MOTOR_CAN_TIMEOUT_US,
                                            )
                                            .encode()
                                            {
                                                on_tx(CanBusFrame { leg, frame });
                                            }
                                            if let Ok(frame) = RsEvent::enable(can_id).encode() {
                                                on_tx(CanBusFrame { leg, frame });
                                            }
                                            self.ov_in_flight_absorb_until_us[idx] = 0;
                                            self.ov_phase[idx] =
                                                OvJointPhase::WaitingEnableConfirm {
                                                    started_us,
                                                    enable_sent_us: now_us,
                                                    next_retry_us: now_us
                                                        .saturating_add(OV_ENABLE_CONFIRM_RETRY_US),
                                                    retries_left: OV_MAX_ENABLE_RETRIES,
                                                    re_cleared_once,
                                                };
                                        }
                                    } else {
                                        self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                            started_us,
                                            vbus_epoch_us,
                                            ready_us,
                                            last_vbus_poll_us,
                                            high_vbus_since_us,
                                            needs_re_clear,
                                            re_cleared_once,
                                        };
                                    }
                                }
                            }
                            OvJointPhase::WaitingEnableConfirm {
                                started_us,
                                enable_sent_us,
                                mut next_retry_us,
                                mut retries_left,
                                re_cleared_once,
                            } => {
                                if j_status_code == 2
                                    && j_error_bits == 0
                                    && j_fault_bits == 0
                                    && self.last_motion_rx_us[idx] > enable_sent_us
                                {
                                    self.ov_phase[idx] = OvJointPhase::Idle;
                                    self.ov_in_flight_absorb_until_us[idx] = 0;
                                    self.ov_is_silent_drop[idx] = false;
                                    continue;
                                }
                                if now_us.saturating_sub(started_us) >= OV_RECOVERY_TIMEOUT_US {
                                    self.ov_phase[idx] = OvJointPhase::Idle;
                                    self.ov_in_flight_absorb_until_us[idx] = 0;
                                    let is_silent = self.ov_is_silent_drop[idx];
                                    self.ov_is_silent_drop[idx] = false;
                                    self.ov_failed_mask |= 1u16 << idx;
                                    if j_status_code == 0 && !is_silent {
                                        self.joints[idx].fault_bits |= ROBSTRIDE_FAULT_OVERVOLTAGE;
                                        self.joints[idx].error_bits |= 1 << 6;
                                    }
                                    continue;
                                }
                                if now_us >= next_retry_us
                                    && leg_ov_actions[leg_idx] < OV_MAX_ACTIONS_PER_LEG_PER_TICK
                                {
                                    let post_clear_vbus = self.fresh_bus_vbus_since_bounded(
                                        now_us,
                                        started_us,
                                        OV_RECOVERY_FRESH_VBUS_MAX_AGE_US,
                                    );
                                    if post_clear_vbus.is_none_or(|v| v >= OV_REENABLE_VBUS_GATE_V)
                                    {
                                        leg_ov_actions[leg_idx] += 1;
                                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                                            on_tx(CanBusFrame { leg, frame });
                                            leg_vbus_polled[leg_idx] = true;
                                        }
                                        let high_now = post_clear_vbus
                                            .is_some_and(|v| v >= OV_REENABLE_VBUS_GATE_V);
                                        self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                            started_us,
                                            vbus_epoch_us: now_us,
                                            ready_us: now_us.saturating_add(OV_REENABLE_DELAY_US),
                                            last_vbus_poll_us: now_us,
                                            high_vbus_since_us: high_now.then_some(now_us),
                                            needs_re_clear: high_now,
                                            re_cleared_once,
                                        };
                                    } else if !re_cleared_once && j_status_code == 0 {
                                        leg_ov_actions[leg_idx] += 1;
                                        if let Ok(frame) = RsEvent::get_vbus(can_id).encode() {
                                            on_tx(CanBusFrame { leg, frame });
                                            leg_vbus_polled[leg_idx] = true;
                                        }
                                        self.ov_phase[idx] = OvJointPhase::WaitingVbusClear {
                                            started_us,
                                            vbus_epoch_us: now_us,
                                            ready_us: now_us.saturating_add(OV_REENABLE_DELAY_US),
                                            last_vbus_poll_us: now_us,
                                            high_vbus_since_us: None,
                                            needs_re_clear: true,
                                            re_cleared_once: true,
                                        };
                                    } else if retries_left > 0 {
                                        leg_ov_actions[leg_idx] += 1;
                                        retries_left -= 1;
                                        next_retry_us =
                                            now_us.saturating_add(OV_ENABLE_CONFIRM_RETRY_US);
                                        if let Ok(frame) = RsEvent::enable(can_id).encode() {
                                            on_tx(CanBusFrame { leg, frame });
                                        }
                                        self.ov_phase[idx] = OvJointPhase::WaitingEnableConfirm {
                                            started_us,
                                            enable_sent_us: now_us,
                                            next_retry_us,
                                            retries_left,
                                            re_cleared_once,
                                        };
                                    } else {
                                        self.ov_phase[idx] = OvJointPhase::Idle;
                                        self.ov_in_flight_absorb_until_us[idx] = 0;
                                        let is_silent = self.ov_is_silent_drop[idx];
                                        self.ov_is_silent_drop[idx] = false;
                                        self.ov_failed_mask |= 1u16 << idx;
                                        if j_status_code == 0 && !is_silent {
                                            self.joints[idx].fault_bits |=
                                                ROBSTRIDE_FAULT_OVERVOLTAGE;
                                            self.joints[idx].error_bits |= 1 << 6;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if any_ov_active {
                        self.ov_action_cursor = (start + 1) % NUM_JOINTS;
                    }
                } else {
                    for idx in 0..NUM_JOINTS {
                        let j = &self.joints[idx];
                        if j.online
                            && j.status_code == 2
                            && now_us >= self.stale_disable_retry_next_us[idx]
                        {
                            self.stale_disable_retry_next_us[idx] = now_us.saturating_add(50_000);
                            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                            if let Ok(frame) = RsEvent::disable(can_id, false).encode() {
                                on_tx(CanBusFrame { leg, frame });
                            }
                        }
                    }
                }
            }
        }

        ProprioFrame {
            sequence: self.seq,
            monotonic_us: now_us,
            imu: self.imu,
            joints: self.joints,
        }
    }

    pub fn enable_motors(&mut self) -> Result<Vec<CanBusFrame>> {
        if self.tx_enabled && !self.motor_disable_confirmed() {
            bail!("Motor enable blocked: previous disable not yet confirmed across online joints");
        }
        if !self.tx_enabled {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(16);
        for leg in LegId::ALL {
            for can_id in 1..=4 {
                out.push(CanBusFrame {
                    leg,
                    frame: RsEvent::enable(can_id).encode()?,
                });
            }
        }
        self.motors_enabled = true;
        self.disable_pending = false;
        self.disable_pending_since_us = None;
        self.pending_disable_mask = 0;
        self.clear_ov_recovery_state();
        Ok(out)
    }

    pub fn set_motors_enabled_state(&mut self, enabled: bool) {
        self.motors_enabled = enabled;
    }

    pub fn disable_motors(&mut self, clear_errors: bool) -> Result<Vec<CanBusFrame>> {
        let was_enabled = self.motors_enabled;
        let was_pending = self.disable_pending;
        self.motors_enabled = false;
        self.clear_ov_recovery_state();
        self.disable_clear_errors = if was_pending {
            self.disable_clear_errors || clear_errors
        } else {
            clear_errors
        };
        let had_fault_mask: u16 = if clear_errors {
            let mut m = 0u16;
            for (idx, j) in self.joints.iter().enumerate() {
                if j.error_bits != 0 || j.fault_bits != 0 {
                    m |= 1u16 << idx;
                }
            }
            m
        } else {
            0
        };
        if clear_errors {
            for j in &mut self.joints {
                j.error_bits = 0;
                j.fault_bits = 0;
            }
            self.fault_last_seen_us = [0; NUM_JOINTS];
        }
        self.stale_disable_retry_next_us = [0; NUM_JOINTS];
        if !self.tx_enabled {
            self.disable_pending = false;
            self.disable_pending_since_us = None;
            self.pending_disable_mask = 0;
            return Ok(Vec::new());
        }

        let mut mask = self.pending_disable_mask;
        for (idx, j) in self.joints.iter().enumerate() {
            let prior_fault = (had_fault_mask & (1u16 << idx)) != 0;
            if j.online && (j.status_code != 0 || was_enabled || prior_fault) {
                mask |= 1u16 << idx;
            }
        }
        self.pending_disable_mask = mask;
        self.disable_pending = mask != 0;
        if !was_pending || mask == 0 {
            self.disable_pending_since_us = None;
        }

        let effective_clear = self.disable_clear_errors;
        let mut out = Vec::with_capacity(16);
        for leg in LegId::ALL {
            for can_id in 1..=4 {
                out.push(CanBusFrame {
                    leg,
                    frame: RsEvent::disable(can_id, effective_clear).encode()?,
                });
            }
        }
        Ok(out)
    }

    fn mask_cmd_for_clearing_joints(&self, cmd: &MitCmd16) -> MitCmd16 {
        let mut out = *cmd;
        for idx in 0..NUM_JOINTS {
            if matches!(self.ov_phase[idx], OvJointPhase::WaitingVbusClear { .. }) {
                if idx < WHEEL_START_INDEX {
                    let q_safe = if self.joints[idx].q.is_finite() {
                        self.joints[idx].q.clamp(-POSITION_MAX, POSITION_MAX)
                    } else {
                        0.0
                    };
                    out.0[idx] = MitTarget::leg_pd(q_safe, 0.0, 0.0);
                } else {
                    out.0[idx] = MitTarget::wheel_vel(0.0, 0.0);
                }
            }
            // Convert logical multi-turn target back to motor encoder frame (`q_motor = q_logical - boot_q_offset`).
            if idx < WHEEL_START_INDEX && self.boot_q_offset[idx] != 0.0 {
                out.0[idx].q = (out.0[idx].q - self.boot_q_offset[idx]).clamp(-POSITION_MAX, POSITION_MAX);
            }
        }
        out
    }

    pub fn encode_mit_cmd(&self, cmd: &MitCmd16) -> Result<Vec<CanBusFrame>> {
        if !self.tx_enabled || self.disable_pending || !self.motors_enabled {
            return Ok(Vec::new());
        }
        let effective = self.mask_cmd_for_clearing_joints(cmd);
        let mut out = Vec::with_capacity(NUM_JOINTS);
        for (idx, t) in effective.0.iter().enumerate() {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            let frame = RsEvent::Control {
                can_id,
                torque: t.tau,
                position: t.q,
                velocity: t.dq,
                kp: t.kp,
                kd: t.kd,
            }
            .encode()?;
            out.push(CanBusFrame { leg, frame });
        }
        Ok(out)
    }

    /// Encodes [`MitCmd16`] into 4 stack-allocated [`LegCanBatch`]es (`FR`, `FL`, `RR`, `RL`,
    /// each `can_id = 1..=4`) when transmission is active, or `Ok(None)` when gated off.
    pub fn encode_mit_cmd_by_leg(&self, cmd: &MitCmd16) -> Result<Option<[LegCanBatch; 4]>> {
        if !self.tx_enabled || self.disable_pending || !self.motors_enabled {
            return Ok(None);
        }
        let effective = self.mask_cmd_for_clearing_joints(cmd);
        partition_mit_cmd_by_leg(&effective).map(Some)
    }

    pub fn calibrate_set_zero(&mut self) -> Result<Vec<CanBusFrame>> {
        if !self.tx_enabled {
            bail!("calibrate_set_zero refused: tx_enabled is false");
        }
        if self.motors_enabled {
            bail!("calibrate_set_zero refused: motors must be disabled before setting zero");
        }
        if !self.motor_disable_confirmed() {
            bail!("calibrate_set_zero refused: motor disable is not confirmed");
        }
        self.boot_q_offset = [0.0; NUM_JOINTS];
        self.rear_calf_boot_latched = [true; 2];
        self.rear_boot_raw_q = [None; 4];
        build_all_set_zero_frames()
    }
}

/// Low-level single-bus extended-frame CAN interface used by hardware diagnostics (`scan`, `set-id`, `ping`, `param`).
pub trait RawCanBus: Send {
    fn iface_name(&self) -> &str;
    fn send(&mut self, frame: RawCanFrame) -> Result<()>;
    fn recv_nonblocking(&mut self) -> Result<Option<RawCanFrame>>;
}

/// Simulated motor entry inside [`BenchCanBus`] for offline/CI testing of `scan`, `set-id`, `ping`, `param`, `set-zero`.
#[derive(Debug, Clone)]
pub struct BenchMotorNode {
    pub can_id: u8,
    pub mcu_id: [u8; 8],
    pub firmware_version: [u8; 4],
    pub position: f64,
    pub velocity: f64,
    pub torque: f64,
    pub temp_c: f32,
    pub vbus_v: f32,
    pub status_code: u8,
    pub error_bits: u8,
    pub reporting_enabled: bool,
    pub saved_to_flash: bool,
    pub params: BTreeMap<u16, RsParamValue>,
}

impl BenchMotorNode {
    pub fn default_thunder(leg_idx: u8, can_id: u8) -> Self {
        let is_wheel = can_id == 4;
        let mut params = BTreeMap::new();
        params.insert(RsKey::RunMode as u16, RsParamValue::U8(0));
        params.insert(RsKey::Vbus as u16, RsParamValue::F32(50.4));
        params.insert(RsKey::Iqf as u16, RsParamValue::F32(0.12));
        params.insert(
            RsKey::LimitCur as u16,
            RsParamValue::F32(if is_wheel { 16.0 } else { 90.0 }),
        );
        params.insert(RsKey::EpscanTime as u16, RsParamValue::U16(1));
        params.insert(
            RsKey::CanTimeout as u16,
            RsParamValue::U32(if is_wheel { 10_000 } else { 0 }),
        );
        params.insert(RsKey::ZeroSta as u16, RsParamValue::U8(1));
        params.insert(RsKey::Damper as u16, RsParamValue::U8(0));
        params.insert(RsKey::AddOffset as u16, RsParamValue::F32(0.0));
        params.insert(RsKey::AlveolousOpen as u16, RsParamValue::U8(0));
        params.insert(RsKey::IqTest as u16, RsParamValue::U8(0));
        params.insert(RsKey::DccSet as u16, RsParamValue::F32(10.0));
        Self {
            can_id,
            mcu_id: [0xD0, 0x50, 0x00, 0x01, leg_idx, can_id, 0xA0, 0x01 + can_id],
            firmware_version: if is_wheel {
                [0, 2, 3, 32]
            } else {
                [0, 4, 1, 29]
            },
            position: 0.0,
            velocity: 0.0,
            torque: 0.0,
            temp_c: 28.0,
            vbus_v: 50.4,
            status_code: 0,
            error_bits: 0,
            reporting_enabled: false,
            saved_to_flash: false,
            params,
        }
    }

    fn motion_frame(&self, mode: u8, host_id: u8) -> RawCanFrame {
        let model =
            thunder_motor_model_for_can_id(self.can_id).unwrap_or(doso_core::MotorModel::Rs04);
        let limits = model.limits();
        let pos_u16 = float_to_u16(self.position, -POSITION_MAX, POSITION_MAX);
        let vel_u16 = float_to_u16(self.velocity, -limits.velocity_max, limits.velocity_max);
        let tau_u16 = float_to_u16(self.torque, -limits.torque_max, limits.torque_max);
        let temp_u16 = (self.temp_c * 10.0).round().clamp(0.0, 65535.0) as u16;
        let mut data1 = [0u8; 8];
        data1[0..2].copy_from_slice(&pos_u16.to_be_bytes());
        data1[2..4].copy_from_slice(&vel_u16.to_be_bytes());
        data1[4..6].copy_from_slice(&tau_u16.to_be_bytes());
        data1[6..8].copy_from_slice(&temp_u16.to_be_bytes());
        let data2 = ((self.status_code as u16 & 0x03) << 14)
            | ((self.error_bits as u16 & 0x3F) << 8)
            | (self.can_id as u16);
        RsDataFrame {
            mode,
            data2,
            can_id: host_id,
            data1,
        }
        .to_can_frame()
    }
}

/// Deterministic in-memory RobStride CAN bus responder for benchtop dry runs and CI unit tests.
pub struct BenchCanBus {
    iface: String,
    pub motors: Vec<BenchMotorNode>,
    rx_queue: VecDeque<RawCanFrame>,
}

impl BenchCanBus {
    pub fn new(iface: impl Into<String>, motors: Vec<BenchMotorNode>) -> Self {
        Self {
            iface: iface.into(),
            motors,
            rx_queue: VecDeque::new(),
        }
    }

    pub fn thunder_leg(iface: impl Into<String>, leg_idx: u8) -> Self {
        let motors = (1..=4)
            .map(|id| BenchMotorNode::default_thunder(leg_idx, id))
            .collect();
        Self::new(iface, motors)
    }

    /// Enqueues one active report frame (`mode 0x18`) from every motor with active reporting enabled.
    pub fn emit_active_reports(&mut self) {
        for m in &self.motors {
            if m.reporting_enabled {
                self.rx_queue
                    .push_back(m.motion_frame(0x18, DEFAULT_HOST_ID));
            }
        }
    }
}

impl RawCanBus for BenchCanBus {
    fn iface_name(&self) -> &str {
        &self.iface
    }

    fn send(&mut self, frame: RawCanFrame) -> Result<()> {
        let df = RsDataFrame::from_can_frame(frame);
        let host_id = (df.data2 & 0xFF) as u8;
        let Some(motor) = self.motors.iter_mut().find(|m| m.can_id == df.can_id) else {
            return Ok(());
        };
        match df.mode {
            0x00 => {
                self.rx_queue.push_back(
                    RsDataFrame {
                        mode: 0x00,
                        data2: motor.can_id as u16,
                        can_id: 0xFE,
                        data1: motor.mcu_id,
                    }
                    .to_can_frame(),
                );
            }
            0x03 => {
                motor.status_code = 2;
                self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
            }
            0x04 => {
                if df.data1[0] == 0x00 && df.data1[1] == 0xC4 {
                    // Type 26: GetVersion
                    let mut data1 = [0u8; 8];
                    data1[0] = 0x00;
                    data1[1] = 0xC4;
                    data1[2] = 0x56;
                    data1[3..7].copy_from_slice(&motor.firmware_version);
                    let data2 = ((motor.status_code as u16 & 0x03) << 14)
                        | ((motor.error_bits as u16 & 0x3F) << 8)
                        | (motor.can_id as u16);
                    self.rx_queue.push_back(
                        RsDataFrame {
                            mode: 0x02,
                            data2,
                            can_id: host_id,
                            data1,
                        }
                        .to_can_frame(),
                    );
                } else {
                    motor.status_code = 0;
                    if df.data1[0] != 0 {
                        motor.error_bits = 0;
                    }
                    self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
                }
            }
            0x06 => {
                if df.data1[0] == 1 {
                    motor.position = 0.0;
                }
                self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
            }
            0x07 => {
                let new_id = ((df.data2 >> 8) & 0xFF) as u8;
                motor.can_id = new_id;
                self.rx_queue.push_back(
                    RsDataFrame {
                        mode: 0x00,
                        data2: motor.can_id as u16,
                        can_id: 0xFE,
                        data1: motor.mcu_id,
                    }
                    .to_can_frame(),
                );
            }
            0x11 => {
                let key_raw = u16::from_le_bytes([df.data1[0], df.data1[1]]);
                if let Some(key) = RsKey::from_u16(key_raw) {
                    let val =
                        match key {
                            RsKey::MechPos => RsParamValue::F32(motor.position as f32),
                            RsKey::MechVel => RsParamValue::F32(motor.velocity as f32),
                            RsKey::Vbus => RsParamValue::F32(motor.vbus_v),
                            _ => motor.params.get(&key_raw).copied().unwrap_or(
                                match key.value_type() {
                                    crate::robostride::RsParamType::U8 => RsParamValue::U8(0),
                                    crate::robostride::RsParamType::U16 => RsParamValue::U16(0),
                                    crate::robostride::RsParamType::U32 => RsParamValue::U32(0),
                                    crate::robostride::RsParamType::F32 => RsParamValue::F32(0.0),
                                },
                            ),
                        };
                    let mut data1 = [0u8; 8];
                    data1[0..2].copy_from_slice(&key_raw.to_le_bytes());
                    let mut vb = [0u8; 4];
                    val.write_le_bytes(&mut vb);
                    data1[4..8].copy_from_slice(&vb);
                    self.rx_queue.push_back(
                        RsDataFrame {
                            mode: 0x11,
                            data2: motor.can_id as u16,
                            can_id: host_id,
                            data1,
                        }
                        .to_can_frame(),
                    );
                }
            }
            0x12 => {
                let key_raw = u16::from_le_bytes([df.data1[0], df.data1[1]]);
                if let Some(key) = RsKey::from_u16(key_raw) {
                    let val =
                        key.decode_value([df.data1[4], df.data1[5], df.data1[6], df.data1[7]]);
                    motor.params.insert(key_raw, val);
                }
                self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
            }
            0x16 => {
                if df.data1 == [1, 2, 3, 4, 5, 6, 7, 8] {
                    motor.saved_to_flash = true;
                }
                self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
            }
            0x18 => {
                if df.data1[0..6] == [1, 2, 3, 4, 5, 6] {
                    motor.reporting_enabled = df.data1[6] != 0;
                    if motor.reporting_enabled {
                        self.rx_queue.push_back(motor.motion_frame(0x18, host_id));
                    }
                }
            }
            0x01 => {
                let _ = decode_rs_frame_with_model(frame, None);
                self.rx_queue.push_back(motor.motion_frame(0x02, host_id));
            }
            _ => {}
        }
        Ok(())
    }

    fn recv_nonblocking(&mut self) -> Result<Option<RawCanFrame>> {
        if self.rx_queue.is_empty() {
            self.emit_active_reports();
        }
        Ok(self.rx_queue.pop_front())
    }
}

#[cfg(target_os = "linux")]
mod linux_hal {
    use std::os::unix::fs::MetadataExt;
    use std::thread;
    use std::time::Duration;

    use anyhow::{bail, Result};
    use doso_core::{LegId, MitCmd16, ProprioFrame, RemotePadState};

    use crate::remote_input::LinuxRemoteInputReader;
    use crate::robostride::RawCanFrame;
    use crate::serial_imu::{resolve_imu_baud_from_env, SerialImuReader, DEFAULT_IMU_BAUD};
    use crate::traits::{CanBusFrame, HalBackend, HalDiagnostics};

    use super::{
        MaintenanceFrameBuf, SocketCanCore, MAX_MAINTENANCE_FRAMES_PER_TICK, MOTORS_PER_LEG,
        RX_MMSG_BATCH,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LinuxCanFrame {
        can_id: u32,
        len: u8,
        pad: u8,
        res0: u8,
        len8_dlc: u8,
        data: [u8; 8],
    }

    impl LinuxCanFrame {
        const ZERO: Self = Self {
            can_id: 0,
            len: 0,
            pad: 0,
            res0: 0,
            len8_dlc: 0,
            data: [0; 8],
        };
    }

    const _: () = assert!(std::mem::size_of::<LinuxCanFrame>() == 16);

    /// Native Linux SocketCAN (`can0..can3`) backend with Hipnuc Hi91 serial IMU,
    /// YunZhuo / Linux `/dev/input/js*` remote input, round-robin Vbus polling, and verified disable.
    pub struct SocketCanHal {
        ifnames: [String; 4],
        fds: [i32; 4],
        reopen_needed: [bool; 4],
        reopen_next_us: [u64; 4],
        reopen_count: u64,
        core: SocketCanCore,
        imu_reader: Option<SerialImuReader>,
        remote_reader: Option<LinuxRemoteInputReader>,
        tx_frames: u64,
        tx_dropped: u64,
        rx_err_counts: [u64; 4],
    }

    impl SocketCanHal {
        const AF_CAN: i32 = 29;
        const SOCK_RAW: i32 = 3;
        const CAN_RAW: i32 = 1;
        const SOL_CAN_RAW: i32 = 101;
        const CAN_RAW_ERR_FILTER: i32 = 2;
        const CAN_ERR_CRTL: u32 = 0x0000_0004;
        const CAN_ERR_BUSOFF: u32 = 0x0000_0040;
        const CAN_ERR_RESTARTED: u32 = 0x0000_0100;
        const CAN_EFF_FLAG: u32 = 0x8000_0000;
        const CAN_RTR_FLAG: u32 = 0x4000_0000;
        const CAN_ERR_FLAG: u32 = 0x2000_0000;
        const CAN_EFF_MASK: u32 = 0x1FFF_FFFF;
        const MAX_RX_BATCHES_PER_LEG: usize = 8;
        const CAN_REOPEN_BACKOFF_US: u64 = 500_000;
        const CAN_STARTUP_OPEN_RETRIES: usize = 20;
        const CAN_STARTUP_OPEN_RETRY_MS: u64 = 250;

        const fn is_can_iface_down_errno(errno: Option<i32>) -> bool {
            matches!(
                errno,
                Some(libc::ENETDOWN | libc::ENODEV | libc::ENXIO | libc::EBADF | libc::EIO)
            )
        }

        fn open_one_with_startup_retry(ifname: &str) -> Result<i32> {
            let mut last_err = None;
            for attempt in 0..Self::CAN_STARTUP_OPEN_RETRIES {
                match Self::open_one(ifname) {
                    Ok(fd) => return Ok(fd),
                    Err(err) => {
                        if attempt == 0 {
                            tracing::warn!(
                                ifname,
                                error = %err,
                                "SocketCAN interface not ready at startup; retrying up to 5s"
                            );
                        }
                        last_err = Some(err);
                        if attempt + 1 < Self::CAN_STARTUP_OPEN_RETRIES {
                            thread::sleep(Duration::from_millis(Self::CAN_STARTUP_OPEN_RETRY_MS));
                        }
                    }
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("open_one({ifname}) failed")))
        }

        fn same_tty_device(a: &str, b: &str) -> bool {
            if a == b {
                return true;
            }
            if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
                return ma.dev() == mb.dev() && ma.ino() == mb.ino();
            }
            false
        }

        /// Opens `FR/FL/RR/RL` SocketCAN interfaces (`["can0", "can2", "can1", "can3"]` on RDK S100),
        /// executes CAN startup sequence if `tx_enabled`, and wires optional IMU & remote input readers.
        pub fn open(ifaces_fr_fl_rr_rl: [&str; 4], tx_enabled: bool) -> Result<Self> {
            let mut fds = [-1i32; 4];
            for (i, ifname) in ifaces_fr_fl_rr_rl.iter().enumerate() {
                if let Err(err) = Self::open_one_with_startup_retry(ifname).map(|fd| fds[i] = fd) {
                    for &opened in &fds[..i] {
                        if opened >= 0 {
                            unsafe { libc::close(opened) };
                        }
                    }
                    return Err(err);
                }
            }

            let (imu_port, imu_reader) = match Self::init_optional_imu() {
                Ok(res) => res,
                Err(err) => {
                    for &fd in &fds {
                        if fd >= 0 {
                            unsafe { libc::close(fd) };
                        }
                    }
                    return Err(err);
                }
            };
            let remote_reader = Self::init_optional_remote(&imu_port);

            let (core, startup_frames) = SocketCanCore::new(tx_enabled)?;
            let mut hal = Self {
                ifnames: std::array::from_fn(|i| ifaces_fr_fl_rr_rl[i].to_string()),
                fds,
                reopen_needed: [false; 4],
                reopen_next_us: [0; 4],
                reopen_count: 0,
                core,
                imu_reader,
                remote_reader,
                tx_frames: 0,
                tx_dropped: 0,
                rx_err_counts: [0; 4],
            };
            hal.send_startup_batch(&startup_frames);
            Ok(hal)
        }

        fn init_optional_imu() -> Result<(String, Option<SerialImuReader>)> {
            let imu_required = std::env::var("DOSO_IMU_REQUIRED")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let port = std::env::var("DOSO_IMU_PORT")
                .ok()
                .or_else(|| std::env::var("THUNDER_IMU_PORT").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/dev/imu".to_string());

            let baud = match resolve_imu_baud_from_env() {
                Ok(b) => b,
                Err(e) => {
                    if imu_required {
                        return Err(e);
                    }
                    eprintln!("doso-hal: invalid DOSO_IMU_BAUD ({e}); falling back to 921600");
                    DEFAULT_IMU_BAUD
                }
            };

            match SerialImuReader::open_with_retry(&port, baud, imu_required) {
                Ok(r) => Ok((port, Some(r))),
                Err(e) => {
                    if imu_required {
                        Err(e)
                    } else {
                        eprintln!("doso-hal: IMU serial unavailable on {port}@{baud}: {e}");
                        Ok((port, None))
                    }
                }
            }
        }

        fn init_optional_remote(imu_port: &str) -> Option<LinuxRemoteInputReader> {
            let disabled = std::env::var("DOSO_REMOTE_DISABLED")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            if disabled {
                return None;
            }
            let mut serial_port = std::env::var("DOSO_REMOTE_PORT")
                .ok()
                .or_else(|| std::env::var("THUNDER_YUNZHUO_PORT").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| Some("/dev/yunzhuo".to_string()));
            if let Some(ref remote_port) = serial_port {
                if Self::same_tty_device(imu_port, remote_port) {
                    tracing::error!(
                        imu_port,
                        remote_port = %remote_port,
                        "Refusing YunZhuo serial open: symlink collides with IMU TTY device"
                    );
                    serial_port = None;
                }
            }
            let js_dev = std::env::var("DOSO_JOYSTICK_DEV")
                .ok()
                .or_else(|| std::env::var("THUNDER_XBOX_DEVICE").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/dev/input/js0".to_string());
            Some(LinuxRemoteInputReader::spawn(serial_port, js_dev))
        }

        fn send_startup_batch(&mut self, frames: &[CanBusFrame]) {
            if frames.is_empty() {
                return;
            }
            // Pace batches slightly across the 100-frame sequence so hardware CAN TX queues never drop
            for (idx, item) in frames.iter().enumerate() {
                if !self.send_raw_retry_transient(item.leg, item.frame) {
                    tracing::warn!(
                        leg = ?item.leg,
                        frame_idx = idx,
                        "SocketCAN startup frame dropped after transient TX retries"
                    );
                }
                if idx == 15 || idx == 31 || idx == 47 || idx == 51 || idx == 67 || idx == 83 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }

        fn open_one(ifname: &str) -> Result<i32> {
            unsafe {
                let fd = libc::socket(
                    Self::AF_CAN,
                    Self::SOCK_RAW | libc::SOCK_CLOEXEC,
                    Self::CAN_RAW,
                );
                if fd < 0 {
                    bail!(
                        "socket(AF_CAN) failed for {ifname}: {}",
                        std::io::Error::last_os_error()
                    );
                }
                #[repr(C)]
                struct Ifreq {
                    ifr_name: [u8; 16],
                    ifr_ifindex: i32,
                    _pad: [u8; 20],
                }
                let mut ifr = Ifreq {
                    ifr_name: [0; 16],
                    ifr_ifindex: 0,
                    _pad: [0; 20],
                };
                let bytes = ifname.as_bytes();
                let n = bytes.len().min(15);
                ifr.ifr_name[..n].copy_from_slice(&bytes[..n]);
                if libc::ioctl(fd, 0x8933 as _, &mut ifr) < 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("ioctl(SIOCGIFINDEX) failed for {ifname}: {err}");
                }
                #[repr(C)]
                struct IfreqFlags {
                    ifr_name: [u8; 16],
                    ifr_flags: i16,
                    _pad: [u8; 22],
                }
                let mut ifr_flags = IfreqFlags {
                    ifr_name: ifr.ifr_name,
                    ifr_flags: 0,
                    _pad: [0; 22],
                };
                if libc::ioctl(fd, 0x8913 as _, &mut ifr_flags) < 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("ioctl(SIOCGIFFLAGS) failed for {ifname}: {err}");
                }
                if (ifr_flags.ifr_flags & (libc::IFF_UP as i16)) == 0 {
                    libc::close(fd);
                    bail!("SocketCAN interface {ifname} is not UP (IFF_UP clear)");
                }
                #[repr(C)]
                struct SockaddrCan {
                    can_family: u16,
                    can_ifindex: i32,
                    rx_id: u32,
                    tx_id: u32,
                }
                let addr = SockaddrCan {
                    can_family: Self::AF_CAN as u16,
                    can_ifindex: ifr.ifr_ifindex,
                    rx_id: 0,
                    tx_id: 0,
                };
                if libc::bind(
                    fd,
                    (&addr as *const SockaddrCan).cast::<libc::sockaddr>(),
                    std::mem::size_of::<SockaddrCan>() as libc::socklen_t,
                ) < 0
                {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("bind(AF_CAN) failed for {ifname}: {err}");
                }
                let err_mask: u32 =
                    Self::CAN_ERR_BUSOFF | Self::CAN_ERR_CRTL | Self::CAN_ERR_RESTARTED;
                if libc::setsockopt(
                    fd,
                    Self::SOL_CAN_RAW,
                    Self::CAN_RAW_ERR_FILTER,
                    (&err_mask as *const u32).cast(),
                    std::mem::size_of::<u32>() as libc::socklen_t,
                ) < 0
                {
                    tracing::warn!(
                        ifname,
                        error = %std::io::Error::last_os_error(),
                        "setsockopt(CAN_RAW_ERR_FILTER) failed on SocketCAN socket"
                    );
                }
                let buf_sz: i32 = 262_144;
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&buf_sz as *const i32).cast(),
                    std::mem::size_of::<i32>() as libc::socklen_t,
                ) < 0
                {
                    tracing::warn!(
                        ifname,
                        error = %std::io::Error::last_os_error(),
                        "setsockopt(SO_RCVBUF) failed on SocketCAN socket"
                    );
                }
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&buf_sz as *const i32).cast(),
                    std::mem::size_of::<i32>() as libc::socklen_t,
                ) < 0
                {
                    tracing::warn!(
                        ifname,
                        error = %std::io::Error::last_os_error(),
                        "setsockopt(SO_SNDBUF) failed on SocketCAN socket"
                    );
                }
                Ok(fd)
            }
        }

        fn poll_rx(&mut self, now_us: u64) {
            let frame_sz = std::mem::size_of::<LinuxCanFrame>();
            for (leg_idx, &fd) in self.fds.iter().enumerate() {
                if fd < 0 {
                    continue;
                }
                let leg = LegId::from_index(leg_idx).unwrap();
                for _batch in 0..Self::MAX_RX_BATCHES_PER_LEG {
                    let mut cfs = [LinuxCanFrame::ZERO; RX_MMSG_BATCH];
                    let mut iovecs: [libc::iovec; RX_MMSG_BATCH] = unsafe { std::mem::zeroed() };
                    let mut hdrs: [libc::mmsghdr; RX_MMSG_BATCH] = unsafe { std::mem::zeroed() };

                    for ((cf_slot, iov_slot), hdr_slot) in
                        cfs.iter_mut().zip(iovecs.iter_mut()).zip(hdrs.iter_mut())
                    {
                        iov_slot.iov_base = (cf_slot as *mut LinuxCanFrame).cast::<libc::c_void>();
                        iov_slot.iov_len = frame_sz;
                        hdr_slot.msg_hdr.msg_iov = iov_slot as *mut libc::iovec;
                        hdr_slot.msg_hdr.msg_iovlen = 1;
                    }

                    let count = unsafe {
                        libc::recvmmsg(
                            fd,
                            hdrs.as_mut_ptr(),
                            RX_MMSG_BATCH as libc::c_uint,
                            libc::MSG_DONTWAIT,
                            std::ptr::null_mut(),
                        )
                    };
                    if count < 0 {
                        let err = std::io::Error::last_os_error();
                        let errno = err.raw_os_error();
                        if errno != Some(libc::EAGAIN)
                            && errno != Some(libc::EWOULDBLOCK)
                            && errno != Some(libc::EINTR)
                        {
                            if Self::is_can_iface_down_errno(errno) {
                                self.reopen_needed[leg_idx] = true;
                            }
                            self.rx_err_counts[leg_idx] =
                                self.rx_err_counts[leg_idx].saturating_add(1);
                            let err_n = self.rx_err_counts[leg_idx];
                            if err_n == 1 || err_n.is_multiple_of(200) {
                                tracing::warn!(
                                    ?leg,
                                    err_count = err_n,
                                    error = %err,
                                    "SocketCAN recvmmsg error"
                                );
                            }
                        }
                        break;
                    }
                    if count == 0 {
                        break;
                    }
                    let received = (count as usize).min(RX_MMSG_BATCH);
                    for (cf, hdr) in cfs[..received].iter().zip(hdrs[..received].iter()) {
                        if (hdr.msg_len as usize) < frame_sz {
                            continue;
                        }
                        if (cf.can_id & Self::CAN_ERR_FLAG) != 0 {
                            if (cf.can_id & Self::CAN_ERR_RESTARTED) != 0 {
                                self.core.mark_leg_needs_reinit(leg);
                                tracing::info!(
                                    ?leg,
                                    can_id = format_args!("0x{:08x}", cf.can_id),
                                    "SocketCAN controller restarted; scheduling motor runtime reinit"
                                );
                            }
                            if (cf.can_id & Self::CAN_ERR_BUSOFF) != 0 {
                                self.core.mark_leg_needs_reinit(leg);
                                tracing::error!(
                                    ?leg,
                                    can_id = format_args!("0x{:08x}", cf.can_id),
                                    "SocketCAN bus-off error frame received; awaiting kernel restart-ms recovery"
                                );
                            } else if (cf.can_id & Self::CAN_ERR_CRTL) != 0 {
                                self.rx_err_counts[leg_idx] =
                                    self.rx_err_counts[leg_idx].saturating_add(1);
                                let err_n = self.rx_err_counts[leg_idx];
                                if err_n == 1 || err_n.is_multiple_of(100) {
                                    tracing::warn!(
                                        ?leg,
                                        can_id = format_args!("0x{:08x}", cf.can_id),
                                        ctrl_err = cf.data[1],
                                        err_count = err_n,
                                        "SocketCAN controller error frame received"
                                    );
                                }
                            }
                            continue;
                        }
                        if (cf.can_id & Self::CAN_EFF_FLAG) == 0
                            || (cf.can_id & Self::CAN_RTR_FLAG) != 0
                            || cf.len != 8
                        {
                            continue;
                        }
                        let raw = RawCanFrame {
                            id: cf.can_id & Self::CAN_EFF_MASK,
                            data: cf.data,
                        };
                        self.core.ingest_rx_frame(leg, raw, now_us);
                    }
                    if received < RX_MMSG_BATCH {
                        break;
                    }
                }
            }
        }

        fn send_batch_leg(&mut self, leg: LegId, frames: &[RawCanFrame]) {
            if frames.is_empty() || !self.core.tx_enabled() {
                return;
            }
            let fd = self.fds[leg as usize];
            if fd < 0 {
                self.tx_dropped += frames.len() as u64;
                return;
            }

            let frame_sz = std::mem::size_of::<LinuxCanFrame>();
            for chunk in frames.chunks(MOTORS_PER_LEG) {
                let batch_len = chunk.len();
                let mut cfs = [LinuxCanFrame::ZERO; MOTORS_PER_LEG];
                let mut iovecs: [libc::iovec; MOTORS_PER_LEG] = unsafe { std::mem::zeroed() };
                let mut hdrs: [libc::mmsghdr; MOTORS_PER_LEG] = unsafe { std::mem::zeroed() };

                for ((cf_slot, iov_slot), (hdr_slot, raw)) in cfs[..batch_len]
                    .iter_mut()
                    .zip(iovecs[..batch_len].iter_mut())
                    .zip(hdrs[..batch_len].iter_mut().zip(chunk.iter()))
                {
                    *cf_slot = LinuxCanFrame {
                        can_id: raw.id | Self::CAN_EFF_FLAG,
                        len: 8,
                        pad: 0,
                        res0: 0,
                        len8_dlc: 0,
                        data: raw.data,
                    };
                    iov_slot.iov_base = (cf_slot as *mut LinuxCanFrame).cast::<libc::c_void>();
                    iov_slot.iov_len = frame_sz;
                    hdr_slot.msg_hdr.msg_iov = iov_slot as *mut libc::iovec;
                    hdr_slot.msg_hdr.msg_iovlen = 1;
                }

                let mut offset = 0usize;
                let mut transient_failures = 0usize;
                let mut last_errno = None;
                let max_iters = batch_len.saturating_add(4);
                for _iter in 0..max_iters {
                    if offset >= batch_len {
                        break;
                    }
                    let rc = unsafe {
                        libc::sendmmsg(
                            fd,
                            hdrs[offset..batch_len].as_mut_ptr(),
                            (batch_len - offset) as libc::c_uint,
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if rc > 0 {
                        let chunk_sent = (rc as usize).min(batch_len - offset);
                        self.tx_frames += chunk_sent as u64;
                        offset += chunk_sent;
                        last_errno = None;
                    } else {
                        let err = std::io::Error::last_os_error();
                        let code = err.raw_os_error();
                        let transient = code == Some(libc::EAGAIN)
                            || code == Some(libc::EWOULDBLOCK)
                            || code == Some(libc::ENOBUFS)
                            || code == Some(libc::EINTR);
                        if Self::is_can_iface_down_errno(code) {
                            self.reopen_needed[leg as usize] = true;
                        }
                        last_errno = Some(err);
                        transient_failures += 1;
                        if !transient || transient_failures >= 3 {
                            break;
                        }
                    }
                }
                let dropped = batch_len.saturating_sub(offset);
                self.tx_dropped += dropped as u64;
                if dropped > 0
                    && (self.tx_dropped == dropped as u64 || self.tx_dropped.is_multiple_of(50))
                {
                    tracing::warn!(
                        ?leg,
                        dropped,
                        total_dropped = self.tx_dropped,
                        errno = ?last_errno,
                        "SocketCAN sendmmsg dropped TX frames"
                    );
                }
            }
        }

        fn send_raw_retry_bounded(
            &mut self,
            leg: LegId,
            raw: RawCanFrame,
            max_attempts: usize,
            backoff: Duration,
        ) -> bool {
            if !self.core.tx_enabled() {
                return false;
            }
            let fd = self.fds[leg as usize];
            if fd < 0 {
                self.tx_dropped += 1;
                return false;
            }
            let cf = LinuxCanFrame {
                can_id: raw.id | Self::CAN_EFF_FLAG,
                len: 8,
                pad: 0,
                res0: 0,
                len8_dlc: 0,
                data: raw.data,
            };
            let attempts = max_attempts.max(1);
            for attempt in 0..attempts {
                let written = unsafe {
                    libc::send(
                        fd,
                        (&cf as *const LinuxCanFrame).cast(),
                        std::mem::size_of::<LinuxCanFrame>(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if written == std::mem::size_of::<LinuxCanFrame>() as isize {
                    self.tx_frames += 1;
                    return true;
                }
                let errno = std::io::Error::last_os_error().raw_os_error();
                if Self::is_can_iface_down_errno(errno) {
                    self.reopen_needed[leg as usize] = true;
                }
                let transient = errno == Some(libc::EAGAIN)
                    || errno == Some(libc::EWOULDBLOCK)
                    || errno == Some(libc::ENOBUFS)
                    || errno == Some(libc::EINTR);
                if attempt + 1 < attempts && transient {
                    thread::sleep(backoff);
                    continue;
                }
                self.tx_dropped += 1;
                return false;
            }
            self.tx_dropped += 1;
            false
        }

        fn send_raw_rt_nonblocking(
            &mut self,
            leg: LegId,
            raw: RawCanFrame,
            max_attempts: usize,
        ) -> bool {
            if !self.core.tx_enabled() {
                return false;
            }
            let fd = self.fds[leg as usize];
            if fd < 0 {
                self.tx_dropped += 1;
                return false;
            }
            let cf = LinuxCanFrame {
                can_id: raw.id | Self::CAN_EFF_FLAG,
                len: 8,
                pad: 0,
                res0: 0,
                len8_dlc: 0,
                data: raw.data,
            };
            let attempts = max_attempts.max(1);
            for attempt in 0..attempts {
                let written = unsafe {
                    libc::send(
                        fd,
                        (&cf as *const LinuxCanFrame).cast(),
                        std::mem::size_of::<LinuxCanFrame>(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if written == std::mem::size_of::<LinuxCanFrame>() as isize {
                    self.tx_frames += 1;
                    return true;
                }
                let errno = std::io::Error::last_os_error().raw_os_error();
                if Self::is_can_iface_down_errno(errno) {
                    self.reopen_needed[leg as usize] = true;
                }
                let transient = errno == Some(libc::EAGAIN)
                    || errno == Some(libc::EWOULDBLOCK)
                    || errno == Some(libc::ENOBUFS)
                    || errno == Some(libc::EINTR);
                if attempt + 1 < attempts && transient {
                    std::hint::spin_loop();
                    continue;
                }
                self.tx_dropped += 1;
                return false;
            }
            self.tx_dropped += 1;
            false
        }

        fn send_raw_retry_transient(&mut self, leg: LegId, raw: RawCanFrame) -> bool {
            self.send_raw_retry_bounded(leg, raw, 10, Duration::from_millis(1))
        }

        fn maybe_reopen_failed_sockets(&mut self, now_us: u64) {
            for leg_idx in 0..4 {
                if !self.reopen_needed[leg_idx] || now_us < self.reopen_next_us[leg_idx] {
                    continue;
                }
                self.reopen_next_us[leg_idx] = now_us.saturating_add(Self::CAN_REOPEN_BACKOFF_US);
                let old_fd = self.fds[leg_idx];
                if old_fd >= 0 {
                    unsafe {
                        libc::close(old_fd);
                    }
                    self.fds[leg_idx] = -1;
                }
                let ifname = &self.ifnames[leg_idx];
                match Self::open_one(ifname) {
                    Ok(new_fd) => {
                        self.fds[leg_idx] = new_fd;
                        self.reopen_needed[leg_idx] = false;
                        self.rx_err_counts[leg_idx] = 0;
                        self.reopen_count = self.reopen_count.saturating_add(1);
                        let leg = LegId::from_index(leg_idx).unwrap();
                        self.core.mark_leg_needs_reinit(leg);
                        tracing::info!(
                            ?leg,
                            ifname = %ifname,
                            reopen_count = self.reopen_count,
                            "SocketCAN interface reopened successfully; reinitializing motors on bus"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            leg = ?LegId::from_index(leg_idx),
                            ifname = %ifname,
                            error = %err,
                            "SocketCAN reopen attempt failed; will retry"
                        );
                    }
                }
            }
        }

        fn recover_joint_online(
            &mut self,
            flat_idx: usize,
            now_us: u64,
            silent_drop: bool,
        ) -> Result<bool> {
            let Some((clear_frame, vbus_frame)) =
                self.core.prepare_overvoltage_clear_frames(flat_idx)?
            else {
                return Ok(false);
            };
            let clear_sent = self.send_raw_rt_nonblocking(clear_frame.leg, clear_frame.frame, 3);
            if !clear_sent {
                tracing::warn!(
                    leg = ?clear_frame.leg,
                    flat_idx,
                    silent_drop,
                    "SocketCAN single-joint Type-4 clear frame dropped after transient TX retries"
                );
                return Ok(false);
            }
            if !self.send_raw_rt_nonblocking(vbus_frame.leg, vbus_frame.frame, 2) {
                tracing::warn!(
                    leg = ?vbus_frame.leg,
                    flat_idx,
                    silent_drop,
                    "SocketCAN single-joint get_vbus probe dropped after transient TX retries"
                );
            }
            if silent_drop {
                self.core.commit_silent_disable_clear_sent(flat_idx, now_us);
            } else {
                self.core.commit_overvoltage_clear_sent(flat_idx, now_us);
            }
            Ok(true)
        }
    }

    impl Drop for SocketCanHal {
        fn drop(&mut self) {
            for &fd in &self.fds {
                if fd >= 0 {
                    unsafe {
                        libc::close(fd);
                    }
                }
            }
        }
    }

    impl HalBackend for SocketCanHal {
        fn name(&self) -> &'static str {
            "socketcan-rdk-s100"
        }

        fn sample_proprio(&mut self, now_us: u64) -> ProprioFrame {
            self.maybe_reopen_failed_sockets(now_us);
            self.poll_rx(now_us);
            if let Some(ref imu_reader) = self.imu_reader {
                self.core.set_imu(imu_reader.sample(now_us));
            }
            let mut maintenance = MaintenanceFrameBuf::new();
            let frame = self.core.sample_proprio_step(now_us, |cb| {
                if !maintenance.push(cb) {
                    tracing::warn!(
                        leg = ?cb.leg,
                        cap = MAX_MAINTENANCE_FRAMES_PER_TICK,
                        "SocketCAN MaintenanceFrameBuf overflowed; dropping maintenance frame"
                    );
                }
            });
            for item in maintenance.as_slice() {
                if !self.send_raw_rt_nonblocking(item.leg, item.frame, 2) {
                    self.core.restore_last_reinit_if_leg(item.leg);
                    tracing::warn!(
                        leg = ?item.leg,
                        "SocketCAN maintenance TX frame dropped after bounded retries"
                    );
                }
            }
            frame
        }

        fn sample_remote(&mut self, now_us: u64) -> RemotePadState {
            if let Some(ref reader) = self.remote_reader {
                reader.sample(now_us)
            } else {
                RemotePadState::default()
            }
        }

        fn set_tx_enabled(&mut self, enabled: bool) {
            if let Ok(startup) = self.core.set_tx_enabled(enabled) {
                self.send_startup_batch(&startup);
            }
        }

        fn tx_enabled(&self) -> bool {
            self.core.tx_enabled()
        }

        fn enable_motors(&mut self) -> Result<()> {
            let frames = self.core.enable_motors()?;
            for item in frames {
                if !self.send_raw_rt_nonblocking(item.leg, item.frame, 6) {
                    tracing::warn!(
                        leg = ?item.leg,
                        "SocketCAN motor enable frame dropped after transient TX retries; reverting enable"
                    );
                    let _ = self.disable_motors(false);
                    bail!("Failed transmitting Enable frame on {:?}", item.leg);
                }
            }
            if let Some(ref reader) = self.remote_reader {
                reader.set_motors_enabled(true);
            }
            Ok(())
        }

        fn disable_motors(&mut self, clear_errors: bool) -> Result<()> {
            if let Some(ref reader) = self.remote_reader {
                reader.set_motors_enabled(false);
            }
            let frames = self.core.disable_motors(clear_errors)?;
            for (idx, item) in frames.into_iter().enumerate() {
                let can_id = ((idx % MOTORS_PER_LEG) as u8) + 1;
                if !self.send_raw_rt_nonblocking(item.leg, item.frame, 3) {
                    self.core
                        .note_disable_tx_dropped(item.leg, can_id, clear_errors);
                    tracing::warn!(
                        leg = ?item.leg,
                        can_id,
                        clear_errors,
                        "SocketCAN motor disable frame dropped after transient TX retries"
                    );
                }
            }
            Ok(())
        }

        fn send_mit_verified(&mut self, cmd: &MitCmd16) -> Result<()> {
            if let Some(batches) = self.core.encode_mit_cmd_by_leg(cmd)? {
                for batch in &batches {
                    self.send_batch_leg(batch.leg, &batch.frames);
                }
            }
            Ok(())
        }

        fn calibrate_set_zero(&mut self) -> Result<()> {
            let frames = self.core.calibrate_set_zero()?;
            for (idx, item) in frames.iter().enumerate() {
                // 3-phase 48-frame write (`16 SetZero`, `16 zero_sta=1`, `16 SaveData`):
                // let CAN TX drain 2ms between phases matching Dart `RealJoint.setZero()`.
                if idx == 16 || idx == 32 {
                    thread::sleep(Duration::from_millis(2));
                }
                if !self.send_raw_retry_transient(item.leg, item.frame) {
                    bail!(
                        "calibrate_set_zero aborted at frame {idx}/{}: SocketCAN write failed on {:?}",
                        frames.len(),
                        item.leg
                    );
                }
            }
            Ok(())
        }

        fn motor_disable_confirmed(&self) -> bool {
            self.core.motor_disable_confirmed()
        }

        fn set_vbus_high_rate(&mut self, enabled: bool) {
            self.core.set_vbus_high_rate(enabled);
        }

        fn recover_overvoltage_joint(&mut self, flat_idx: usize, now_us: u64) -> Result<bool> {
            self.recover_joint_online(flat_idx, now_us, false)
        }

        fn recover_silent_disable_joint(&mut self, flat_idx: usize, now_us: u64) -> Result<bool> {
            self.recover_joint_online(flat_idx, now_us, true)
        }

        fn ov_recovery_active_mask(&self) -> u16 {
            self.core.ov_recovery_active_mask()
        }

        fn take_ov_recovery_failed_mask(&mut self) -> u16 {
            self.core.take_ov_recovery_failed_mask()
        }

        fn diagnostics(&self) -> HalDiagnostics {
            HalDiagnostics {
                backend_name: self.name(),
                tx_enabled: self.core.tx_enabled(),
                tx_frames: self.tx_frames,
                rx_frames: self.core.rx_frames(),
                tx_dropped: self.tx_dropped,
            }
        }
    }
    /// Single-interface raw Linux SocketCAN bus for `doso-cli hw scan / set-id / ping / param`.
    pub struct SocketCanRawBus {
        iface: String,
        fd: i32,
    }

    impl SocketCanRawBus {
        pub fn open(ifname: &str) -> Result<Self> {
            let fd = SocketCanHal::open_one(ifname)?;
            Ok(Self {
                iface: ifname.to_string(),
                fd,
            })
        }
    }

    impl Drop for SocketCanRawBus {
        fn drop(&mut self) {
            if self.fd >= 0 {
                unsafe {
                    libc::close(self.fd);
                }
            }
        }
    }

    impl super::RawCanBus for SocketCanRawBus {
        fn iface_name(&self) -> &str {
            &self.iface
        }

        fn send(&mut self, raw: RawCanFrame) -> Result<()> {
            let cf = LinuxCanFrame {
                can_id: raw.id | SocketCanHal::CAN_EFF_FLAG,
                len: 8,
                pad: 0,
                res0: 0,
                len8_dlc: 0,
                data: raw.data,
            };
            let mut last_err = None;
            for attempt in 0..10 {
                let written = unsafe {
                    libc::send(
                        self.fd,
                        (&cf as *const LinuxCanFrame).cast(),
                        std::mem::size_of::<LinuxCanFrame>(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if written == std::mem::size_of::<LinuxCanFrame>() as isize {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                let errno = err.raw_os_error();
                let transient = errno == Some(libc::EAGAIN)
                    || errno == Some(libc::EWOULDBLOCK)
                    || errno == Some(libc::ENOBUFS)
                    || errno == Some(libc::EINTR);
                last_err = Some(err);
                if attempt < 9 && transient {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                break;
            }
            bail!(
                "SocketCAN send failed on {}: {}",
                self.iface,
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "unknown TX error".to_string())
            )
        }

        fn recv_nonblocking(&mut self) -> Result<Option<RawCanFrame>> {
            loop {
                let mut cf = LinuxCanFrame {
                    can_id: 0,
                    len: 0,
                    pad: 0,
                    res0: 0,
                    len8_dlc: 0,
                    data: [0; 8],
                };
                let n = unsafe {
                    libc::recv(
                        self.fd,
                        (&mut cf as *mut LinuxCanFrame).cast(),
                        std::mem::size_of::<LinuxCanFrame>(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    let errno = err.raw_os_error();
                    if errno == Some(libc::EAGAIN)
                        || errno == Some(libc::EWOULDBLOCK)
                        || errno == Some(libc::EINTR)
                    {
                        return Ok(None);
                    }
                    bail!("SocketCAN recv failed on {}: {err}", self.iface);
                }
                if (n as usize) < std::mem::size_of::<LinuxCanFrame>() {
                    return Ok(None);
                }
                if (cf.can_id & SocketCanHal::CAN_EFF_FLAG) == 0
                    || (cf.can_id & (SocketCanHal::CAN_RTR_FLAG | SocketCanHal::CAN_ERR_FLAG)) != 0
                    || cf.len != 8
                {
                    continue;
                }
                return Ok(Some(RawCanFrame {
                    id: cf.can_id & SocketCanHal::CAN_EFF_MASK,
                    data: cf.data,
                }));
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_hal::{SocketCanHal, SocketCanRawBus};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vbus_high_rate_toggles_continuous_sweep_and_restores_idle_cadence() {
        let (mut core, _) = SocketCanCore::new(true).unwrap();
        // Drain the boot sweep across 16 steps (200 Hz = 5_000 us/step).
        for step in 0..NUM_JOINTS {
            let mut count = 0;
            core.sample_proprio_step((step as u64) * 5_000, |_| count += 1);
            assert_eq!(count, 1, "boot sweep step {step} should emit 1 get_vbus");
        }
        // Normal idle mode stays silent immediately after boot sweep completes.
        let mut idle_count = 0;
        core.sample_proprio_step(16 * 5_000, |_| idle_count += 1);
        assert_eq!(idle_count, 0);

        // Enabling high-rate mode polls all 4 CAN buses in parallel (4 frames/tick -> 16 motors in 20ms).
        core.set_vbus_high_rate(true);
        for step in 17..25 {
            let mut frames = Vec::new();
            core.sample_proprio_step((step as u64) * 5_000, |f| frames.push(f));
            assert_eq!(
                frames.len(),
                LegId::ALL.len(),
                "high-rate vbus step {step} must poll 1 motor per leg across all 4 buses"
            );
            for (leg, frame) in LegId::ALL.iter().zip(frames.iter()) {
                assert_eq!(frame.leg, *leg);
            }
        }

        // Disabling high rate returns immediately to idle 2s interval.
        core.set_vbus_high_rate(false);
        let last_us = 25 * 5_000;
        let mut drained = 0;
        core.sample_proprio_step(last_us, |_| drained += 1);
        assert_eq!(
            drained, 0,
            "disabling high-rate vbus must return to idle silence"
        );
        let mut before_2s = 0;
        core.sample_proprio_step(last_us + VBUS_POLL_INTERVAL_US - 50_000, |_| before_2s += 1);
        assert_eq!(before_2s, 0);
    }

    #[test]
    fn low_vbus_polls_at_200ms_and_offline_joint_triggers_reporting_recovery() {
        let (mut core, _) = SocketCanCore::new(true).unwrap();

        // Bring all 16 motors online with low bus voltage (< 46.0V)
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                10_000,
            );
        }
        let mut vbus_bytes = [0u8; 8];
        vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
        vbus_bytes[4..8].copy_from_slice(&44.0_f32.to_le_bytes());
        core.ingest_rx_frame(
            LegId::Fr,
            RsDataFrame {
                mode: 0x11,
                data2: 1,
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame(),
            10_000,
        );

        // Drain initial 16-motor boot vbus sweep while keeping heartbeats alive
        for step in 0..16u64 {
            let ts = 15_000 + step * 5_000;
            for idx in 0..NUM_JOINTS {
                let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                core.ingest_rx_frame(
                    leg,
                    RsDataFrame {
                        mode: 0x18,
                        data2: can_id as u16,
                        can_id: DEFAULT_HOST_ID,
                        data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                    }
                    .to_can_frame(),
                    ts,
                );
            }
            core.sample_proprio_step(ts, |_| {});
        }
        let boot_end_us = 15_000 + 15 * 5_000;

        // Before 200ms: no vbus poll
        let mut early = 0;
        core.sample_proprio_step(boot_end_us + VBUS_LOW_POLL_INTERVAL_US - 10_000, |_| {
            early += 1
        });
        assert_eq!(early, 0);

        // At 200ms: next low-vbus sweep begins
        let mut at_200ms = Vec::new();
        core.sample_proprio_step(boot_end_us + VBUS_LOW_POLL_INTERVAL_US, |f| {
            at_200ms.push(f)
        });
        assert_eq!(at_200ms.len(), 1);
        assert_eq!(at_200ms[0].frame, RsEvent::get_vbus(1).encode().unwrap());

        // Refresh 15 joints past 350ms gap while joint 0 (FR hip) stays silent -> triggers set_reporting recovery
        let stale_check_us =
            boot_end_us + VBUS_LOW_POLL_INTERVAL_US + JOINT_STALE_TIMEOUT_US + 1_000;
        for idx in 1..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                stale_check_us,
            );
        }
        // Finish any remaining vbus steps first so only recovery is observed cleanly, or assert recovery frame present
        let mut maint = Vec::new();
        let p = core.sample_proprio_step(stale_check_us, |f| maint.push(f));
        assert!(!p.joints[0].online);
        let expected_rec = RsEvent::set_reporting(1, true).encode().unwrap();
        assert!(
            maint
                .iter()
                .any(|f| f.leg == LegId::Fr && f.frame == expected_rec),
            "stale joint 0 must emit set_reporting recovery frame"
        );
        // Throttled for 500ms: immediate next tick does not spam recovery
        let mut maint2 = Vec::new();
        core.sample_proprio_step(stale_check_us + 5_000, |f| maint2.push(f));
        assert!(!maint2
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == expected_rec));
    }

    #[test]
    fn offline_wheel_recovery_emits_control_mode_and_can_timeout() {
        let (mut core, _) = SocketCanCore::new(true).unwrap();
        // Mark joints online initially, then let wheel idx 12 (FR, can_id=4) go offline.
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                10_000,
            );
        }
        for step in 0..NUM_JOINTS as u64 {
            core.sample_proprio_step(15_000 + step * 5_000, |_| {});
        }
        let wheel_idx = leg_can_to_flat_index(LegId::Fr, 4).unwrap();
        let recover_us = 15_000 + 2_000_000;
        for idx in 0..NUM_JOINTS {
            if idx == wheel_idx {
                continue;
            }
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                recover_us,
            );
        }
        let mut maint = Vec::new();
        core.sample_proprio_step(recover_us, |f| maint.push(f));
        let exp_mode = RsEvent::set_run_mode(4, RsRunMode::Control)
            .encode()
            .unwrap();
        let exp_timeout = RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US)
            .encode()
            .unwrap();
        let exp_report = RsEvent::set_reporting(4, true).encode().unwrap();
        assert!(maint
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_mode));
        assert!(maint
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_timeout));
        assert!(maint
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_report));
    }

    #[test]
    fn partial_enable_revert_disable_keeps_pending_until_confirmed() {
        let (mut core, _) = SocketCanCore::new(true).unwrap();
        // Bring all 16 joints online with status_code = 0 (disabled).
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                10_000,
            );
        }
        assert!(core.motor_disable_confirmed());

        // Simulate enable_motors() succeeded in core, then a CAN TX drop triggers immediate disable_motors(false)
        // before any joint has echoed status_code == 2.
        let _enable_frames = core.enable_motors().unwrap();
        assert!(core.motors_enabled());
        let disable_frames = core.disable_motors(false).unwrap();
        assert_eq!(disable_frames.len(), NUM_JOINTS);
        assert!(!core.motors_enabled());
        assert!(
            core.disable_pending(),
            "reverting partial enable must keep disable_pending=true across online joints"
        );
        assert!(!core.motor_disable_confirmed());

        // Next tick must retry disable frames until motors confirm status_code == 0.
        let mut retry_tx = Vec::new();
        core.sample_proprio_step(15_000, |f| retry_tx.push(f));
        assert_eq!(retry_tx.len(), NUM_JOINTS);
    }

    #[test]
    fn single_motor_overvoltage_recovery_clears_and_reenables_without_disturbing_other_joints() {
        let (mut core, _) = SocketCanCore::new(true).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(
                leg,
                RsDataFrame {
                    mode: 0x18,
                    data2: can_id as u16,
                    can_id: DEFAULT_HOST_ID,
                    data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x2C],
                }
                .to_can_frame(),
                10_000,
            );
        }
        let _ = core.enable_motors().unwrap();

        // Simulate RL thigh (flat_idx = 10, leg = Rl, can_id = 2) reporting Type-21 overVoltage.
        let rl_thigh_idx = leg_can_to_flat_index(LegId::Rl, 2).unwrap();
        let mut ov_data = [0u8; 8];
        ov_data[0..4].copy_from_slice(&ROBSTRIDE_FAULT_OVERVOLTAGE.to_le_bytes());
        let ov_frame = RsDataFrame {
            mode: 0x15,
            data2: 2u16,
            can_id: DEFAULT_HOST_ID,
            data1: ov_data,
        }
        .to_can_frame();
        core.ingest_rx_frame(LegId::Rl, ov_frame, 20_000);
        assert_eq!(
            core.joints()[rl_thigh_idx].fault_bits,
            ROBSTRIDE_FAULT_OVERVOLTAGE
        );
        assert_eq!(core.joints()[rl_thigh_idx].error_bits, 0x40);

        // Phase 1 (t=20ms): emits ONLY Type-4(clear=1) + get_vbus for (Rl, can_id=2).
        let phase1 = core
            .begin_overvoltage_recovery(rl_thigh_idx, 20_000)
            .unwrap();
        assert_eq!(phase1.len(), 2);
        assert!(phase1.iter().all(|f| f.leg == LegId::Rl));
        assert_eq!(phase1[0].frame, RsEvent::disable(2, true).encode().unwrap());
        assert_eq!(phase1[1].frame, RsEvent::get_vbus(2).encode().unwrap());
        assert_eq!(core.joints()[rl_thigh_idx].fault_bits, 0);
        assert_eq!(core.joints()[rl_thigh_idx].error_bits, 0);

        // An in-flight Type-21 overVoltage arriving 2ms later is absorbed without re-dirtying fault_bits.
        core.ingest_rx_frame(LegId::Rl, ov_frame, 22_000);
        assert_eq!(core.joints()[rl_thigh_idx].fault_bits, 0);

        // Post-clear Vbus reply (< 62.5V) arrives in response to Phase 1 get_vbus(2).
        let mut vbus_bytes = [0u8; 8];
        vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
        vbus_bytes[4..8].copy_from_slice(&54.0_f32.to_le_bytes());
        let vbus_ok = RsDataFrame {
            mode: 0x11,
            data2: 2u16,
            can_id: DEFAULT_HOST_ID,
            data1: vbus_bytes,
        }
        .to_can_frame();
        core.ingest_rx_frame(LegId::Rl, vbus_ok, 22_500);

        // Phase 2 (t=25ms, next 200Hz tick): emits set_run_mode(Control) + enable(2) ONLY on Rl.
        let mut maint = Vec::new();
        core.sample_proprio_step(25_000, |f| maint.push(f));
        let exp_mode = RsEvent::set_run_mode(2, RsRunMode::Control)
            .encode()
            .unwrap();
        let exp_en = RsEvent::enable(2).encode().unwrap();
        assert!(maint
            .iter()
            .any(|f| f.leg == LegId::Rl && f.frame == exp_mode));
        assert!(maint
            .iter()
            .any(|f| f.leg == LegId::Rl && f.frame == exp_en));
        // Other legs never receive disable/enable during single-joint recovery.
        assert!(!maint
            .iter()
            .any(|f| f.leg != LegId::Rl && f.frame == exp_en));

        // Disabling motors cancels any pending single-joint re-enable so it can never fire after disable.
        let _ = core
            .begin_overvoltage_recovery(rl_thigh_idx, 30_000)
            .unwrap();
        let _ = core.disable_motors(false).unwrap();
        let mut after_disable = Vec::new();
        core.sample_proprio_step(40_000, |f| after_disable.push(f));
        assert!(!after_disable.iter().any(|f| f.frame == exp_en));
    }

    #[test]
    fn high_vbus_above_53v_polls_at_200ms_and_ov_gate_blocks_reenable_until_below_59_5v() {
        let make_vbus = |can_id: u8, v: f32| {
            let mut vbus_bytes = [0u8; 8];
            vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
            vbus_bytes[4..8].copy_from_slice(&v.to_le_bytes());
            RsDataFrame {
                mode: 0x11,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame()
        };
        let make_motion = |can_id: u8, status_code: u16| {
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04],
            }
            .to_can_frame()
        };

        let (mut core, _) = SocketCanCore::new(true).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0), 10_000);
        }
        core.ingest_rx_frame(LegId::Fr, make_vbus(1, 54.0), 10_000);
        for step in 0..NUM_JOINTS as u64 {
            core.sample_proprio_step(15_000 + step * 5_000, |_| {});
        }
        let boot_end_us = 15_000 + 15 * 5_000;
        let mut early = 0;
        core.sample_proprio_step(boot_end_us + VBUS_LOW_POLL_INTERVAL_US - 5_000, |_| {
            early += 1;
        });
        assert_eq!(early, 0);
        let mut at_200ms = Vec::new();
        core.sample_proprio_step(boot_end_us + VBUS_LOW_POLL_INTERVAL_US, |f| {
            at_200ms.push(f)
        });
        assert_eq!(at_200ms.len(), 1);

        // Enable motors and test WaitingVbusClear >= 62.5V blocking Enable + re-clear on drop.
        let _ = core.enable_motors().unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2), 300_000);
        }
        let rl_thigh_idx = leg_can_to_flat_index(LegId::Rl, 2).unwrap();
        let mut ov_data = [0u8; 8];
        ov_data[0..4].copy_from_slice(&ROBSTRIDE_FAULT_OVERVOLTAGE.to_le_bytes());
        let ov_frame = RsDataFrame {
            mode: 0x15,
            data2: 2u16,
            can_id: DEFAULT_HOST_ID,
            data1: ov_data,
        }
        .to_can_frame();
        core.ingest_rx_frame(LegId::Rl, ov_frame, 305_000);
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 63.2), 305_000);
        let _ = core
            .begin_overvoltage_recovery(rl_thigh_idx, 305_000)
            .unwrap();
        assert_eq!(core.ov_recovery_active_mask(), 1u16 << rl_thigh_idx);

        // At +5ms and +15ms with Vbus >= 62.5V (even if Vbus goes temporarily un-updated), Enable MUST NOT be emitted!
        let exp_en = RsEvent::enable(2).encode().unwrap();
        let exp_clear = RsEvent::disable(2, true).encode().unwrap();
        let mut tx1 = Vec::new();
        core.sample_proprio_step(310_000, |f| tx1.push(f));
        assert!(!tx1.iter().any(|f| f.frame == exp_en));

        // Now Vbus drops below 62.5V -> first emits re-clear Type-4(clear=1), advancing vbus_epoch_us!
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 57.5), 315_000);
        let mut tx2 = Vec::new();
        core.sample_proprio_step(315_000, |f| tx2.push(f));
        assert!(
            tx2.iter()
                .any(|f| f.leg == LegId::Rl && f.frame == exp_clear),
            "dropping below 62.5V after high-Vbus hold must re-issue Type-4(clear=1)"
        );
        assert!(!tx2.iter().any(|f| f.frame == exp_en));

        // Fail closed at 320_000 before post-re-clear Vbus telemetry arrives.
        let mut tx_wait = Vec::new();
        core.sample_proprio_step(320_000, |f| tx_wait.push(f));
        assert!(
            !tx_wait.iter().any(|f| f.frame == exp_en),
            "must wait for post-re-clear Vbus telemetry strictly newer than re-clear timestamp"
        );

        // Once post-re-clear Vbus < 62.5V arrives, Phase 2 emits Enable and awaits post-enable status_code=2!
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 57.5), 320_500);
        let mut tx3 = Vec::new();
        core.sample_proprio_step(321_000, |f| tx3.push(f));
        assert!(
            tx3.iter().any(|f| f.leg == LegId::Rl && f.frame == exp_en),
            "after re-clear settles < 62.5V with fresh Vbus, Phase 2 must emit Enable"
        );
        assert_eq!(core.ov_recovery_active_mask(), 1u16 << rl_thigh_idx);

        // Confirm status_code=2 immediately completes WaitingEnableConfirm and clears active mask!
        core.ingest_rx_frame(LegId::Rl, make_motion(2, 2), 322_000);
        assert_eq!(core.ov_recovery_active_mask(), 0);
        assert_eq!(core.take_ov_recovery_failed_mask(), 0);

        // Sustained >= 62.5V must NOT abort early at 36ms, and once past OV_SUSTAINED_HIGH_VBUS_ABORT_US
        // must abort online recovery, set failed mask, and restore OV bits when status_code=0.
        core.ingest_rx_frame(LegId::Rl, ov_frame, 400_000);
        core.ingest_rx_frame(LegId::Rl, make_motion(2, 0), 400_000);
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 63.5), 400_000);
        let _ = core
            .begin_overvoltage_recovery(rl_thigh_idx, 400_000)
            .unwrap();
        core.sample_proprio_step(405_000, |_| {});
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 63.8), 436_000);
        core.sample_proprio_step(436_000, |_| {});
        assert_eq!(core.ov_recovery_active_mask(), 1u16 << rl_thigh_idx);
        assert_eq!(core.take_ov_recovery_failed_mask(), 0);

        let abort_ts = 400_000 + OV_SUSTAINED_HIGH_VBUS_ABORT_US + 5_000;
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 63.8), abort_ts);
        core.sample_proprio_step(abort_ts, |_| {});
        assert_eq!(core.ov_recovery_active_mask(), 0);
        assert_eq!(core.take_ov_recovery_failed_mask(), 1u16 << rl_thigh_idx);
        assert_ne!(
            core.joints()[rl_thigh_idx].fault_bits & ROBSTRIDE_FAULT_OVERVOLTAGE,
            0
        );
    }

    #[test]
    fn fresh_bus_vbus_rejects_single_biased_adc_and_silent_drop_timeout_does_not_stamp_ov() {
        let make_vbus = |can_id: u8, vbus_v: f32| {
            let mut vbus_bytes = [0u8; 8];
            vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
            vbus_bytes[4..8].copy_from_slice(&vbus_v.to_le_bytes());
            RsDataFrame {
                mode: 0x11,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame()
        };
        let make_motion = |can_id: u8, status_code: u16| {
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04],
            }
            .to_can_frame()
        };

        let (mut core, _) = SocketCanCore::new(true).unwrap();
        let _ = core.enable_motors().unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2), 100_000);
            core.ingest_rx_frame(leg, make_vbus(can_id, 58.8), 100_000);
        }
        // 15 motors at 58.8V fresh + 1 motor with ADC bias outlier (62.7V >= 62.5V) AFTER clear:
        // post-clear median stays 58.8V so WaitingVbusClear must emit Enable cleanly.
        let rl_thigh_idx = leg_can_to_flat_index(LegId::Rl, 2).unwrap();
        let _ = core
            .begin_overvoltage_recovery(rl_thigh_idx, 105_000)
            .unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            let v = if idx == rl_thigh_idx { 62.7 } else { 58.8 };
            core.ingest_rx_frame(leg, make_vbus(can_id, v), 107_000);
        }
        let exp_en = RsEvent::enable(2).encode().unwrap();
        let mut tx = Vec::new();
        core.sample_proprio_step(115_000, |f| tx.push(f));
        assert!(
            tx.iter().any(|f| f.leg == LegId::Rl && f.frame == exp_en),
            "single ADC outlier among post-clear replies must not block 14S full-charge OV re-enable"
        );
        core.ingest_rx_frame(LegId::Rl, make_motion(2, 2), 116_000);
        assert_eq!(core.ov_recovery_active_mask(), 0);

        // If >= 3 fresh joints all surge >= 62.8V (true bus spike), WaitingVbusClear MUST block Enable.
        core.ingest_rx_frame(LegId::Fr, make_vbus(1, 62.9), 200_000);
        core.ingest_rx_frame(LegId::Fr, make_vbus(2, 63.0), 200_000);
        core.ingest_rx_frame(LegId::Fr, make_vbus(3, 63.1), 200_000);
        let fr_hip_idx = leg_can_to_flat_index(LegId::Fr, 1).unwrap();
        let _ = core
            .begin_overvoltage_recovery(fr_hip_idx, 200_000)
            .unwrap();
        let mut tx_blocked = Vec::new();
        core.sample_proprio_step(206_000, |f| tx_blocked.push(f));
        assert!(!tx_blocked
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == RsEvent::enable(1).encode().unwrap()));

        // Silent disable timeout must set ov_failed_mask WITHOUT stamping ROBSTRIDE_FAULT_OVERVOLTAGE.
        let rr_knee_idx = leg_can_to_flat_index(LegId::Rr, 3).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_vbus(can_id, 54.0), 300_000);
        }
        core.ingest_rx_frame(LegId::Rr, make_motion(3, 0), 300_000);
        let _ = core
            .begin_silent_disable_recovery(rr_knee_idx, 300_000)
            .unwrap();
        core.sample_proprio_step(300_000 + OV_RECOVERY_TIMEOUT_US + 1_000, |_| {});
        assert_ne!(
            core.take_ov_recovery_failed_mask() & (1u16 << rr_knee_idx),
            0
        );
        assert_eq!(
            core.joints()[rr_knee_idx].fault_bits & ROBSTRIDE_FAULT_OVERVOLTAGE,
            0,
            "silent disable timeout must not fabricate overVoltage fault bits"
        );

        // mark_leg_needs_reinit schedules Control + cantimeout + reporting when offline joints recover.
        let mut t = 400_000 + JOINT_STALE_TIMEOUT_US;
        core.sample_proprio_step(t, |_| {}); // all offline
        core.mark_leg_needs_reinit(LegId::Fr);
        let mut recovery_tx = Vec::new();
        for _ in 0..NUM_JOINTS {
            t += 5_000;
            core.sample_proprio_step(t, |f| recovery_tx.push(f));
        }
        assert!(recovery_tx.iter().any(|f| f.leg == LegId::Fr
            && f.frame
                == RsEvent::set_run_mode(4, RsRunMode::Control)
                    .encode()
                    .unwrap()));
        assert!(recovery_tx.iter().any(|f| f.leg == LegId::Fr
            && f.frame
                == RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US)
                    .encode()
                    .unwrap()));
    }

    #[test]
    fn ov_vbus_gate_ignores_pre_clear_samples_fails_closed_on_none_and_preserves_disabled_faults() {
        let make_vbus = |can_id: u8, vbus_v: f32| {
            let mut vbus_bytes = [0u8; 8];
            vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
            vbus_bytes[4..8].copy_from_slice(&vbus_v.to_le_bytes());
            RsDataFrame {
                mode: 0x11,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame()
        };
        let make_motion = |can_id: u8, status_code: u16, err_bits: u16| {
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | ((err_bits & 0x3F) << 8) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04],
            }
            .to_can_frame()
        };

        let (mut core, _) = SocketCanCore::new(true).unwrap();
        let _ = core.enable_motors().unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2, 0), 100_000);
            core.ingest_rx_frame(leg, make_vbus(can_id, 58.8), 100_000);
        }

        // P0-4a: 15 pre-clear 58.8V samples + 1 post-clear 63.5V surge MUST NOT be outvoted by pre-clear samples.
        let rl_thigh_idx = leg_can_to_flat_index(LegId::Rl, 2).unwrap();
        let _ = core
            .begin_overvoltage_recovery(rl_thigh_idx, 105_000)
            .unwrap();
        let exp_en = RsEvent::enable(2).encode().unwrap();
        let exp_get_vbus = RsEvent::get_vbus(2).encode().unwrap();

        // P0-4b: With ZERO post-clear Vbus reply yet, WaitingVbusClear MUST fail closed and re-poll get_vbus.
        let mut tx_none = Vec::new();
        core.sample_proprio_step(110_000, |f| tx_none.push(f));
        assert!(
            !tx_none.iter().any(|f| f.frame == exp_en),
            "WaitingVbusClear must fail closed when no post-clear Vbus has arrived"
        );
        assert!(
            tx_none
                .iter()
                .any(|f| f.leg == LegId::Rl && f.frame == exp_get_vbus),
            "WaitingVbusClear must re-poll get_vbus while post-clear Vbus is missing"
        );

        // Single post-clear 63.5V sample arrives -> MUST block Enable despite 15 pre-clear 58.8V readings.
        core.ingest_rx_frame(LegId::Rl, make_vbus(2, 63.5), 112_000);
        let mut tx_surge = Vec::new();
        core.sample_proprio_step(115_000, |f| tx_surge.push(f));
        assert!(
            !tx_surge.iter().any(|f| f.frame == exp_en),
            "15 pre-clear 58.8V samples must not outvote a post-clear 63.5V surge"
        );

        // P1-2: While disabled (status_code=0), Type-21 fault_bits must NOT auto-erase past TYPE21_FAULT_HOLD_US,
        // and disable_motors(true) must NOT confirm disable while error_bits != 0.
        let _ = core.disable_motors(false).unwrap();
        let mut ov_data = [0u8; 8];
        ov_data[0..4].copy_from_slice(&ROBSTRIDE_FAULT_OVERVOLTAGE.to_le_bytes());
        let ov_frame = RsDataFrame {
            mode: 0x15,
            data2: 2u16,
            can_id: DEFAULT_HOST_ID,
            data1: ov_data,
        }
        .to_can_frame();
        core.ingest_rx_frame(LegId::Rl, ov_frame, 200_000);
        core.ingest_rx_frame(
            LegId::Rl,
            make_motion(2, 0, 0),
            200_000 + TYPE21_FAULT_HOLD_US + 20_000,
        );
        assert_eq!(
            core.joints()[rl_thigh_idx].fault_bits,
            ROBSTRIDE_FAULT_OVERVOLTAGE,
            "disabled-mode status_code=0 must not silently erase latched Type-21 fault_bits"
        );

        let _ = core.disable_motors(true).unwrap();
        core.ingest_rx_frame(LegId::Rl, make_motion(2, 0, 0x08), 320_000);
        assert!(
            core.disable_pending(),
            "disable_clear_errors must stay pending while motor still reports non-zero error_bits"
        );

        // P1-3: Fast socket reopen (< 1s while joints remain online) still dispatches runtime reinit.
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0, 0), 330_000);
        }
        assert!(!core.disable_pending());
        core.mark_leg_needs_reinit(LegId::Fr);
        let mut reinit_tx = Vec::new();
        for step in 0..4u64 {
            core.sample_proprio_step(335_000 + step * 5_000, |f| reinit_tx.push(f));
        }
        assert!(reinit_tx.iter().any(|f| f.leg == LegId::Fr
            && f.frame
                == RsEvent::set_run_mode(4, RsRunMode::Control)
                    .encode()
                    .unwrap()));
        assert!(reinit_tx.iter().any(|f| f.leg == LegId::Fr
            && f.frame
                == RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US)
                    .encode()
                    .unwrap()));
    }

    #[test]
    fn ov_recovery_requires_post_enable_motion_rx_cycles_reclear_once_and_preserves_dropped_disable(
    ) {
        let make_vbus = |can_id: u8, vbus_v: f32| {
            let mut vbus_bytes = [0u8; 8];
            vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
            vbus_bytes[4..8].copy_from_slice(&vbus_v.to_le_bytes());
            RsDataFrame {
                mode: 0x11,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame()
        };
        let make_motion = |can_id: u8, status_code: u16, err_bits: u16| {
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | ((err_bits & 0x3F) << 8) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04],
            }
            .to_can_frame()
        };

        let (mut core, _) = SocketCanCore::new(true).unwrap();
        let _ = core.enable_motors().unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2, 0), 100_000);
            core.ingest_rx_frame(leg, make_vbus(can_id, 54.0), 100_000);
        }

        // Start OV recovery on Fr knee (can_id = 3, flat_idx = 2).
        let fr_knee_idx = leg_can_to_flat_index(LegId::Fr, 3).unwrap();
        let _ = core
            .begin_overvoltage_recovery(fr_knee_idx, 105_000)
            .unwrap();
        core.ingest_rx_frame(LegId::Fr, make_vbus(3, 54.0), 108_000);

        // At 110_000, Phase 2 emits set_run_mode + set_cantimeout_us(3, 500_000) + enable(3) -> WaitingEnableConfirm(enable_sent_us=110_000).
        // Because cached motion RX was at 100_000 (<= 110_000), stale status_code==2 MUST NOT complete recovery!
        let exp_timeout3 = RsEvent::set_cantimeout_us(3, MOTOR_CAN_TIMEOUT_US)
            .encode()
            .unwrap();
        let exp_en3 = RsEvent::enable(3).encode().unwrap();
        let exp_clear3 = RsEvent::disable(3, true).encode().unwrap();
        let mut tx_en = Vec::new();
        core.sample_proprio_step(110_000, |f| tx_en.push(f));
        assert!(tx_en
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_timeout3));
        assert!(tx_en
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_en3));
        assert_eq!(
            core.ov_recovery_active_mask() & (1u16 << fr_knee_idx),
            1u16 << fr_knee_idx,
            "stale pre-enable status_code==2 must not complete WaitingEnableConfirm"
        );

        // Motor still reports status_code==0 at retry interval (120_000): cycles ONCE through re-clear!
        core.ingest_rx_frame(LegId::Fr, make_motion(3, 0, 0), 118_000);
        core.ingest_rx_frame(LegId::Fr, make_vbus(3, 54.0), 119_000);
        let exp_get_vbus3 = RsEvent::get_vbus(3).encode().unwrap();
        let mut tx_reclear_trig = Vec::new();
        core.sample_proprio_step(120_000, |f| tx_reclear_trig.push(f));
        assert!(tx_reclear_trig
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_get_vbus3));

        core.ingest_rx_frame(LegId::Fr, make_vbus(3, 54.0), 122_000);
        let mut tx_reclear_emit = Vec::new();
        core.sample_proprio_step(125_000, |f| tx_reclear_emit.push(f));
        assert!(tx_reclear_emit
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_clear3));

        core.ingest_rx_frame(LegId::Fr, make_vbus(3, 54.0), 128_000);
        let mut tx_reenable2 = Vec::new();
        core.sample_proprio_step(130_000, |f| tx_reenable2.push(f));
        assert!(tx_reenable2
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_en3));

        // Fresh post-enable Motion RX (status_code == 2 at 132_000 > 130_000) completes cleanly.
        core.ingest_rx_frame(LegId::Fr, make_motion(3, 2, 0), 132_000);
        assert_eq!(core.ov_recovery_active_mask() & (1u16 << fr_knee_idx), 0);

        // note_disable_tx_dropped preserves pending disable and clear_errors across dropped CAN TX.
        let _ = core.disable_motors(false).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0, 0), 200_000);
        }
        assert!(core.motor_disable_confirmed());
        core.note_disable_tx_dropped(LegId::Fr, 3, true);
        assert!(core.disable_pending());
        assert!(!core.motor_disable_confirmed());
        let mut retry_dis = Vec::new();
        core.sample_proprio_step(205_000, |f| retry_dis.push(f));
        assert!(retry_dis
            .iter()
            .any(|f| f.leg == LegId::Fr && f.frame == exp_clear3));
        core.ingest_rx_frame(LegId::Fr, make_motion(3, 0, 0), 207_000);
        assert!(core.motor_disable_confirmed());

        // Leg runtime reinit + restore_last_reinit_if_leg sends leg canTimeout and recovers from TX drops.
        core.mark_leg_needs_reinit(LegId::Fr);
        let mut tx_reinit = Vec::new();
        core.sample_proprio_step(210_000, |f| tx_reinit.push(f));
        assert!(tx_reinit.iter().any(|f| f.leg == LegId::Fr
            && f.frame
                == RsEvent::set_cantimeout_us(1, MOTOR_CAN_TIMEOUT_US)
                    .encode()
                    .unwrap()));
        core.restore_last_reinit_if_leg(LegId::Fr);
        assert!(core.needs_runtime_init[0]);
    }

    #[test]
    fn boot_time_all_elbow_rear_calf_unwrap_restores_e_sit_and_e_pose_and_skips_x_stance() {
        let make_motion_pos = |can_id: u8, pos_rad: f64, status_code: u16| {
            let pos_u16 = float_to_u16(pos_rad, -POSITION_MAX, POSITION_MAX);
            let mut data1 = [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04];
            data1[0..2].copy_from_slice(&pos_u16.to_be_bytes());
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1,
            }
            .to_can_frame()
        };

        // 1. Power-on while parked in E_SIT (RR_thigh=+2.90, RR_calf=-6.00 -> raw +0.2832;
        //    RL_thigh=-2.90, RL_calf=+6.00 -> raw -0.2832).
        let (mut core, _) = SocketCanCore::new(true).unwrap();
        let rr_raw = -6.00 + std::f64::consts::TAU;
        let rl_raw = 6.00 - std::f64::consts::TAU;
        core.ingest_rx_frame(LegId::Rr, make_motion_pos(2, 2.90, 0), 10_000);
        core.ingest_rx_frame(LegId::Rr, make_motion_pos(3, rr_raw, 0), 10_000);
        core.ingest_rx_frame(LegId::Rl, make_motion_pos(2, -2.90, 0), 10_000);
        core.ingest_rx_frame(LegId::Rl, make_motion_pos(3, rl_raw, 0), 10_000);

        assert!((core.joints()[8].q - (-6.00)).abs() < 2e-3);
        assert!((core.joints()[11].q - 6.00).abs() < 2e-3);
        assert!((core.boot_q_offsets()[8] + std::f64::consts::TAU).abs() < 1e-9);
        assert!((core.boot_q_offsets()[11] - std::f64::consts::TAU).abs() < 1e-9);

        // TX transforms logical E_POSE (-4.44 / +4.44) back to motor frame (+1.843 / -1.843).
        let _ = core.enable_motors().unwrap();
        let mut cmd = MitCmd16::default();
        cmd.0[8] = MitTarget::leg_pd(-4.44, 120.0, 8.0);
        cmd.0[11] = MitTarget::leg_pd(4.44, 120.0, 8.0);
        let frames = core.encode_mit_cmd(&cmd).unwrap();
        let rr_tx = frames.iter().find(|f| f.leg == LegId::Rr && (f.frame.id & 0xFF) == 3).unwrap();
        let rl_tx = frames.iter().find(|f| f.leg == LegId::Rl && (f.frame.id & 0xFF) == 3).unwrap();
        let rr_pos_u16 = u16::from_be_bytes([rr_tx.frame.data[0], rr_tx.frame.data[1]]);
        let rl_pos_u16 = u16::from_be_bytes([rl_tx.frame.data[0], rl_tx.frame.data[1]]);
        let rr_tx_rad = (rr_pos_u16 as f64 / 65535.0) * (2.0 * POSITION_MAX) - POSITION_MAX;
        let rl_tx_rad = (rl_pos_u16 as f64 / 65535.0) * (2.0 * POSITION_MAX) - POSITION_MAX;
        assert!((rr_tx_rad - (-4.44 + std::f64::consts::TAU)).abs() < 2e-3);
        assert!((rl_tx_rad - (4.44 - std::f64::consts::TAU)).abs() < 2e-3);

        // SetZero clears boot unwrap offset cleanly.
        let _ = core.disable_motors(false).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion_pos(can_id, 0.0, 0), 20_000);
        }
        let _ = core.calibrate_set_zero().unwrap();
        assert_eq!(core.boot_q_offsets()[8], 0.0);
        assert_eq!(core.boot_q_offsets()[11], 0.0);

        // 2. Power-on in X_SIT ([0; 12]) even with slight calf bump (+0.20 rad) must NOT unwrap!
        let (mut core_x, _) = SocketCanCore::new(true).unwrap();
        core_x.ingest_rx_frame(LegId::Rr, make_motion_pos(2, 0.05, 0), 10_000);
        core_x.ingest_rx_frame(LegId::Rr, make_motion_pos(3, 0.20, 0), 10_000);
        core_x.ingest_rx_frame(LegId::Rl, make_motion_pos(2, -0.05, 0), 10_000);
        core_x.ingest_rx_frame(LegId::Rl, make_motion_pos(3, -0.20, 0), 10_000);
        assert_eq!(core_x.boot_q_offsets()[8], 0.0);
        assert_eq!(core_x.boot_q_offsets()[11], 0.0);
        assert!((core_x.joints()[8].q - 0.20).abs() < 2e-3);
    }

    #[test]
    fn all_16_motors_simultaneous_overvoltage_recover_without_starvation_or_buffer_overflow() {
        let make_vbus = |can_id: u8, vbus_v: f32| {
            let mut vbus_bytes = [0u8; 8];
            vbus_bytes[0..2].copy_from_slice(&(RsKey::Vbus as u16).to_le_bytes());
            vbus_bytes[4..8].copy_from_slice(&vbus_v.to_le_bytes());
            RsDataFrame {
                mode: 0x11,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: vbus_bytes,
            }
            .to_can_frame()
        };
        let make_motion = |can_id: u8, status_code: u16| {
            RsDataFrame {
                mode: 0x02,
                data2: (status_code << 14) | u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: [0x80, 0x00, 0x80, 0x00, 0x80, 0x00, 0x01, 0x04],
            }
            .to_can_frame()
        };
        let make_ov = |can_id: u8| {
            let mut ov_data = [0u8; 8];
            ov_data[0..4].copy_from_slice(&ROBSTRIDE_FAULT_OVERVOLTAGE.to_le_bytes());
            RsDataFrame {
                mode: 0x15,
                data2: u16::from(can_id),
                can_id: DEFAULT_HOST_ID,
                data1: ov_data,
            }
            .to_can_frame()
        };

        let (mut core, _) = SocketCanCore::new(true).unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0), 10_000);
            core.ingest_rx_frame(leg, make_vbus(can_id, 54.0), 10_000);
        }
        let _ = core.enable_motors().unwrap();
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2), 20_000);
        }
        core.set_vbus_high_rate(true);

        // Wave 1: All 16 motors trip pure overVoltage simultaneously and settle < 62.5V right after clear.
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0), 100_000);
            core.ingest_rx_frame(leg, make_ov(can_id), 100_000);
            let tx = core.begin_overvoltage_recovery(idx, 100_000).unwrap();
            assert_eq!(tx.len(), 2);
        }
        assert_eq!(core.ov_recovery_active_mask(), 0xffff);
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_vbus(can_id, 57.0), 103_000);
        }

        // Tick 1 (105ms): 2 motors per leg across all 4 CAN buses (8 motors total) emit Enable with 0 buffer overflow.
        let mut buf1 = MaintenanceFrameBuf::new();
        core.sample_proprio_step(105_000, |f| {
            assert!(
                buf1.push(f),
                "MaintenanceFrameBuf overflowed during 16-motor OV Tick 1"
            );
        });
        let mut enabled_mask_1 = 0u16;
        let mut per_leg_1 = [0usize; 4];
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            let en = RsEvent::enable(can_id).encode().unwrap();
            if buf1
                .as_slice()
                .iter()
                .any(|f| f.leg == leg && f.frame == en)
            {
                enabled_mask_1 |= 1u16 << idx;
                per_leg_1[leg as usize] += 1;
            }
        }
        assert_eq!(enabled_mask_1.count_ones(), 8);
        assert_eq!(per_leg_1, [2, 2, 2, 2]);

        // Tick 2 (110ms): remaining 8 motors (including highest indices 10..15) emit Enable in parallel.
        let mut buf2 = MaintenanceFrameBuf::new();
        core.sample_proprio_step(110_000, |f| {
            assert!(
                buf2.push(f),
                "MaintenanceFrameBuf overflowed during 16-motor OV Tick 2"
            );
        });
        let mut enabled_mask_2 = 0u16;
        let mut per_leg_2 = [0usize; 4];
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            let en = RsEvent::enable(can_id).encode().unwrap();
            if buf2
                .as_slice()
                .iter()
                .any(|f| f.leg == leg && f.frame == en)
            {
                enabled_mask_2 |= 1u16 << idx;
                per_leg_2[leg as usize] += 1;
            }
        }
        assert_eq!(enabled_mask_2.count_ones(), 8);
        assert_eq!(per_leg_2, [2, 2, 2, 2]);
        assert_eq!(enabled_mask_1 | enabled_mask_2, 0xffff);
        assert_eq!(enabled_mask_1 & enabled_mask_2, 0);

        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 2), 112_000);
        }
        assert_eq!(core.ov_recovery_active_mask(), 0);
        assert_eq!(core.take_ov_recovery_failed_mask(), 0);

        // Wave 2 (bleeder decay): 16-motor OV with >= 62.5V held for 60ms (< 150ms), then dropping to 57.2V.
        for idx in 0..NUM_JOINTS {
            let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
            core.ingest_rx_frame(leg, make_motion(can_id, 0), 200_000);
            core.ingest_rx_frame(leg, make_vbus(can_id, 63.6), 200_000);
            core.ingest_rx_frame(leg, make_ov(can_id), 200_000);
            let _ = core.begin_overvoltage_recovery(idx, 200_000).unwrap();
        }
        let all_en_frames: Vec<_> = (1..=4u8)
            .map(|cid| RsEvent::enable(cid).encode().unwrap())
            .collect();
        for step in 1..=12u64 {
            let t = 200_000 + step * 5_000; // 205ms..260ms
            if step % 2 == 1 {
                for idx in 0..NUM_JOINTS {
                    let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                    core.ingest_rx_frame(leg, make_vbus(can_id, 63.4), t - 1_000);
                }
            }
            let mut hold_buf = MaintenanceFrameBuf::new();
            core.sample_proprio_step(t, |f| {
                assert!(
                    hold_buf.push(f),
                    "MaintenanceFrameBuf overflowed during 60ms high-Vbus hold at t={t}"
                );
            });
            assert!(
                !hold_buf
                    .as_slice()
                    .iter()
                    .any(|f| all_en_frames.contains(&f.frame)),
                "Enable must never be emitted while Vbus >= 62.5V at t={t}"
            );
            assert_eq!(core.ov_recovery_active_mask(), 0xffff);
            assert_eq!(core.take_ov_recovery_failed_mask(), 0);
        }

        // Bus voltage drops < 62.5V at 265ms -> all 16 re-clear and re-enable within 30ms.
        let mut all_reenabled_mask = 0u16;
        for step in 0..6u64 {
            let t = 265_000 + step * 5_000;
            for idx in 0..NUM_JOINTS {
                let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                core.ingest_rx_frame(leg, make_vbus(can_id, 57.2), t - 1_000);
            }
            let mut rec_buf = MaintenanceFrameBuf::new();
            core.sample_proprio_step(t, |f| {
                assert!(
                    rec_buf.push(f),
                    "MaintenanceFrameBuf overflowed after Vbus drop at t={t}"
                );
            });
            for idx in 0..NUM_JOINTS {
                let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                let en = RsEvent::enable(can_id).encode().unwrap();
                if rec_buf
                    .as_slice()
                    .iter()
                    .any(|f| f.leg == leg && f.frame == en)
                {
                    all_reenabled_mask |= 1u16 << idx;
                    core.ingest_rx_frame(leg, make_motion(can_id, 2), t + 2_000);
                }
            }
        }
        assert_eq!(
            all_reenabled_mask, 0xffff,
            "all 16 motors must re-clear and re-enable after bleeder decay"
        );
        assert_eq!(core.ov_recovery_active_mask(), 0);
        assert_eq!(core.take_ov_recovery_failed_mask(), 0);
    }
}
