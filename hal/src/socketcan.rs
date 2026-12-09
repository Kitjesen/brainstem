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
pub const JOINT_STALE_TIMEOUT_US: u64 = 1_000_000;
const TYPE21_FAULT_HOLD_US: u64 = 40_000;
const DISABLE_PENDING_TIMEOUT_US: u64 = 300_000;
/// Delay between single-joint `Type-4(clear_errors=1)` and `set_run_mode(Control) + Type-3(enable)`.
/// Chosen slightly below one 200Hz tick (5ms) so Phase 2 fires deterministically on the next RT tick.
const OV_REENABLE_DELAY_US: u64 = 4_000;
/// Absorb already-in-flight pure `overVoltage` Type-21 frames during the brief clear->enable handoff.
const OV_IN_FLIGHT_ABSORB_US: u64 = 8_000;
/// If the recovered joint is still reporting `status_code == 0` with zero errors after 20ms, emit one confirmation `enable`.
const OV_VERIFY_CONFIRM_RETRY_US: u64 = 20_000;
/// Periodic Vbus sweep cadence at idle/normal control (once at boot, then every 2s, or 200ms below 46V).
pub const VBUS_POLL_INTERVAL_US: u64 = 2_000_000;
pub const VBUS_LOW_POLL_INTERVAL_US: u64 = 200_000;
/// Jump-only continuous Vbus sweep interval (0 = enqueue next motor each 200 Hz tick, 12.5 Hz/motor = 200 Hz bus sample).
pub const VBUS_HIGH_RATE_POLL_INTERVAL_US: u64 = 0;
pub const VBUS_LOW_POLL_THRESHOLD_V: f32 = 46.0;
pub const MOTORS_PER_LEG: usize = 4;
pub const RX_MMSG_BATCH: usize = 16;
/// Worst-case per-tick maintenance TX count: up to 16 disable retries, OR 1 round-robin `get_vbus` + up to 3 offline init/report frames + up to 4 single-joint OV re-enable sequences (<= 16 frames total).
pub const MAX_MAINTENANCE_FRAMES_PER_TICK: usize = NUM_JOINTS + 4;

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

/// Builds the 100-frame Thunder CAN bringup sequence:
/// 1. `disable_all(false)` across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 2. `disable_all(true)` (clear faults) across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 3. `set_run_mode(can_id, RsRunMode::Control)` (`0x7005 = 0`) across `FR/FL/RR/RL` `can_id = 1..=4` (16 frames)
/// 4. `set_cantimeout_us(4, 500_000)` on all 4 legs' wheel motors `can_id = 4` (4 frames)
/// 5. `3x set_reporting(can_id, true)` for `can_id = 1..=4` across all 4 legs (48 frames)
pub fn build_can_startup_frames() -> Result<Vec<CanBusFrame>> {
    let mut out = Vec::with_capacity(100);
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
        out.push(CanBusFrame {
            leg,
            frame: RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US).encode()?,
        });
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
    vbus_sweep_remaining: usize,
    vbus_next_sweep_us: u64,
    vbus_high_rate: bool,
    offline_report_next_us: [u64; NUM_JOINTS],
    needs_runtime_init: [bool; NUM_JOINTS],
    stale_disable_retry_next_us: [u64; NUM_JOINTS],
    fault_last_seen_us: [u64; NUM_JOINTS],
    ov_reenable_due_us: [Option<u64>; NUM_JOINTS],
    ov_confirm_enable_due_us: [Option<u64>; NUM_JOINTS],
    ov_in_flight_absorb_until_us: [u64; NUM_JOINTS],
    seq: u64,
    imu: ImuState,
    joints: [JointFeedback; NUM_JOINTS],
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
            vbus_sweep_remaining: NUM_JOINTS,
            vbus_next_sweep_us: 0,
            vbus_high_rate: false,
            offline_report_next_us: [3_000_000; NUM_JOINTS],
            needs_runtime_init: [false; NUM_JOINTS],
            stale_disable_retry_next_us: [0; NUM_JOINTS],
            fault_last_seen_us: [0; NUM_JOINTS],
            ov_reenable_due_us: [None; NUM_JOINTS],
            ov_confirm_enable_due_us: [None; NUM_JOINTS],
            ov_in_flight_absorb_until_us: [0; NUM_JOINTS],
            seq: 0,
            imu: ImuState::default(),
            joints: [JointFeedback::default(); NUM_JOINTS],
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

    pub fn firmware_versions(&self) -> &[Option<[u8; 4]>; NUM_JOINTS] {
        &self.firmware_versions
    }

    pub fn set_imu(&mut self, imu: ImuState) {
        self.imu = imu;
    }

    fn clear_ov_recovery_state(&mut self) {
        self.ov_reenable_due_us = [None; NUM_JOINTS];
        self.ov_confirm_enable_due_us = [None; NUM_JOINTS];
        self.ov_in_flight_absorb_until_us = [0; NUM_JOINTS];
    }

    /// Starts non-blocking single-joint online `overVoltage` recovery: immediately emits
    /// `Type-4(clear_errors=1)` + `get_vbus` for ONLY `(leg, can_id)` and schedules Phase 2
    /// (`set_run_mode(Control)` + `Type-3(enable)`) on the next 200Hz tick without touching the other 15 joints.
    pub fn begin_overvoltage_recovery(
        &mut self,
        flat_idx: usize,
        now_us: u64,
    ) -> Result<Vec<CanBusFrame>> {
        if !self.tx_enabled
            || !self.motors_enabled
            || self.disable_pending
            || flat_idx >= NUM_JOINTS
        {
            return Ok(Vec::new());
        }
        let Some((leg, can_id)) = flat_index_to_leg_can(flat_idx) else {
            return Ok(Vec::new());
        };
        let slot = &mut self.joints[flat_idx];
        slot.fault_bits &= !ROBSTRIDE_FAULT_OVERVOLTAGE;
        if slot.fault_bits == 0 {
            self.fault_last_seen_us[flat_idx] = 0;
        }
        slot.error_bits &= !(1 << 6);
        self.ov_reenable_due_us[flat_idx] = Some(now_us.saturating_add(OV_REENABLE_DELAY_US));
        self.ov_confirm_enable_due_us[flat_idx] = None;
        self.ov_in_flight_absorb_until_us[flat_idx] = now_us.saturating_add(OV_IN_FLIGHT_ABSORB_US);

        Ok(vec![
            CanBusFrame {
                leg,
                frame: RsEvent::disable(can_id, true).encode()?,
            },
            CanBusFrame {
                leg,
                frame: RsEvent::get_vbus(can_id).encode()?,
            },
        ])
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
                    slot.q = m.position;
                    slot.dq = m.velocity;
                    slot.tau = m.torque;
                    slot.temp_c = m.temperature_c;
                    slot.status_code = m.status_code;
                    if m.error_bits == 0
                        && ((!self.motors_enabled && m.status_code == 0) || m.status_code == 2)
                        && slot.fault_bits != 0
                        && now_us.saturating_sub(self.fault_last_seen_us[flat_idx])
                            > TYPE21_FAULT_HOLD_US
                    {
                        slot.fault_bits = 0;
                    }
                    slot.error_bits = m.error_bits | fault_bits_to_error_u8(slot.fault_bits);
                    slot.last_seen_us = now_us;
                    slot.online = true;
                    self.needs_runtime_init[flat_idx] = false;
                    self.offline_report_next_us[flat_idx] = 0;
                    if m.error_bits != 0 {
                        // Never auto-reenable a joint reporting hardware compressed errors (overtemp/driver/encoder).
                        self.ov_reenable_due_us[flat_idx] = None;
                        self.ov_confirm_enable_due_us[flat_idx] = None;
                        self.ov_in_flight_absorb_until_us[flat_idx] = 0;
                    } else if m.status_code == 2 && slot.fault_bits == 0 {
                        self.ov_confirm_enable_due_us[flat_idx] = None;
                    }
                    if m.status_code == 0 {
                        self.pending_disable_mask &= !(1u16 << flat_idx);
                        self.disable_pending = self.pending_disable_mask != 0;
                        if !self.disable_pending {
                            self.disable_pending_since_us = None;
                        }
                    }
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
                        self.needs_runtime_init[flat_idx] = false;
                        self.offline_report_next_us[flat_idx] = 0;
                        return;
                    }
                    if fault_bits != 0 && !is_pure_ov {
                        self.ov_reenable_due_us[flat_idx] = None;
                        self.ov_confirm_enable_due_us[flat_idx] = None;
                        self.ov_in_flight_absorb_until_us[flat_idx] = 0;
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
                    self.needs_runtime_init[flat_idx] = false;
                    self.offline_report_next_us[flat_idx] = 0;
                }
            }
            RsDecodedState::DeviceId(_) | RsDecodedState::Param { .. } => {}
        }
    }

    /// Updates joint staleness, schedules round-robin `get_vbus` + any unconfirmed disable retries,
    /// and returns `(ProprioFrame, outgoing_maintenance_frames)`.
    pub fn sample_proprio_step(
        &mut self,
        now_us: u64,
        mut on_tx: impl FnMut(CanBusFrame),
    ) -> ProprioFrame {
        self.seq = self.seq.wrapping_add(1);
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
                // Periodic 16-motor get_vbus sweep once at boot, then every 2s (1s below 46V).
                if self.vbus_sweep_remaining == 0 && now_us >= self.vbus_next_sweep_us {
                    self.vbus_cursor = 0;
                    self.vbus_sweep_remaining = NUM_JOINTS;
                }
                if self.vbus_sweep_remaining > 0 {
                    let idx = self.vbus_cursor % NUM_JOINTS;
                    self.vbus_cursor = (idx + 1) % NUM_JOINTS;
                    self.vbus_sweep_remaining -= 1;
                    if self.vbus_sweep_remaining == 0 {
                        let any_low_vbus = self.joints.iter().any(|j| {
                            j.online
                                && j.vbus_v.is_finite()
                                && j.vbus_v > 1.0
                                && j.vbus_v < VBUS_LOW_POLL_THRESHOLD_V
                        });
                        let interval_us = if self.vbus_high_rate {
                            VBUS_HIGH_RATE_POLL_INTERVAL_US
                        } else if any_low_vbus {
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
                // Auto-recover active reporting for at most 1 offline joint per tick (500ms if seen before, 1s if powered on after boot)
                for idx in 0..NUM_JOINTS {
                    let j = &self.joints[idx];
                    if !j.online && now_us >= self.offline_report_next_us[idx] {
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
                            if can_id == 4 {
                                if let Ok(frame) =
                                    RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US).encode()
                                {
                                    on_tx(CanBusFrame { leg, frame });
                                }
                            }
                        }
                        if let Ok(frame) = RsEvent::set_reporting(can_id, true).encode() {
                            on_tx(CanBusFrame { leg, frame });
                        }
                        break;
                    }
                }
                if self.motors_enabled {
                    let mut ov_reenables_emitted = 0usize;
                    for idx in 0..NUM_JOINTS {
                        if let Some(due) = self.ov_reenable_due_us[idx] {
                            if now_us >= due && ov_reenables_emitted < 4 {
                                self.ov_reenable_due_us[idx] = None;
                                let j = &self.joints[idx];
                                let non_ov_fault = (j.fault_bits & !ROBSTRIDE_FAULT_OVERVOLTAGE)
                                    != 0
                                    || (j.error_bits & !(1 << 6)) != 0;
                                if j.online && !non_ov_fault {
                                    ov_reenables_emitted += 1;
                                    let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                                    if let Ok(frame) =
                                        RsEvent::set_run_mode(can_id, RsRunMode::Control).encode()
                                    {
                                        on_tx(CanBusFrame { leg, frame });
                                    }
                                    if can_id == 4 {
                                        if let Ok(frame) =
                                            RsEvent::set_cantimeout_us(4, WHEEL_CAN_TIMEOUT_US)
                                                .encode()
                                        {
                                            on_tx(CanBusFrame { leg, frame });
                                        }
                                    }
                                    if let Ok(frame) = RsEvent::enable(can_id).encode() {
                                        on_tx(CanBusFrame { leg, frame });
                                    }
                                    self.ov_confirm_enable_due_us[idx] =
                                        Some(now_us.saturating_add(OV_VERIFY_CONFIRM_RETRY_US));
                                }
                            }
                        } else if let Some(confirm_due) = self.ov_confirm_enable_due_us[idx] {
                            if now_us >= confirm_due {
                                self.ov_confirm_enable_due_us[idx] = None;
                                let j = &self.joints[idx];
                                if j.online
                                    && j.status_code == 0
                                    && j.error_bits == 0
                                    && j.fault_bits == 0
                                {
                                    let (leg, can_id) = flat_index_to_leg_can(idx).unwrap();
                                    if let Ok(frame) = RsEvent::enable(can_id).encode() {
                                        on_tx(CanBusFrame { leg, frame });
                                    }
                                }
                            }
                        }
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
            if self.ov_reenable_due_us[idx].is_some() {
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
    use std::thread;
    use std::time::Duration;

    use anyhow::{bail, Result};
    use doso_core::{LegId, MitCmd16, ProprioFrame, RemotePadState};

    use crate::remote_input::LinuxRemoteInputReader;
    use crate::robostride::RawCanFrame;
    use crate::serial_imu::{resolve_imu_baud_from_env, SerialImuReader, DEFAULT_IMU_BAUD};
    use crate::traits::{CanBusFrame, HalBackend, HalDiagnostics};

    use super::{MaintenanceFrameBuf, SocketCanCore, MOTORS_PER_LEG, RX_MMSG_BATCH};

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
        fds: [i32; 4],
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
        const CAN_EFF_FLAG: u32 = 0x8000_0000;
        const CAN_RTR_FLAG: u32 = 0x4000_0000;
        const CAN_ERR_FLAG: u32 = 0x2000_0000;
        const CAN_EFF_MASK: u32 = 0x1FFF_FFFF;
        const MAX_RX_BATCHES_PER_LEG: usize = 8;

        /// Opens `FR/FL/RR/RL` SocketCAN interfaces (`["can0", "can2", "can1", "can3"]` on RDK S100),
        /// executes CAN startup sequence if `tx_enabled`, and wires optional IMU & remote input readers.
        pub fn open(ifaces_fr_fl_rr_rl: [&str; 4], tx_enabled: bool) -> Result<Self> {
            let mut fds = [-1i32; 4];
            for (i, ifname) in ifaces_fr_fl_rr_rl.iter().enumerate() {
                if let Err(err) = Self::open_one(ifname).map(|fd| fds[i] = fd) {
                    for &opened in &fds[..i] {
                        if opened >= 0 {
                            unsafe { libc::close(opened) };
                        }
                    }
                    return Err(err);
                }
            }

            let imu_reader = match Self::init_optional_imu() {
                Ok(reader) => reader,
                Err(err) => {
                    for &fd in &fds {
                        if fd >= 0 {
                            unsafe { libc::close(fd) };
                        }
                    }
                    return Err(err);
                }
            };
            let remote_reader = Self::init_optional_remote();

            let (core, startup_frames) = SocketCanCore::new(tx_enabled)?;
            let mut hal = Self {
                fds,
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

        fn init_optional_imu() -> Result<Option<SerialImuReader>> {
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
                Ok(r) => Ok(Some(r)),
                Err(e) => {
                    if imu_required {
                        Err(e)
                    } else {
                        eprintln!("doso-hal: IMU serial unavailable on {port}@{baud}: {e}");
                        Ok(None)
                    }
                }
            }
        }

        fn init_optional_remote() -> Option<LinuxRemoteInputReader> {
            let disabled = std::env::var("DOSO_REMOTE_DISABLED")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);
            if disabled {
                return None;
            }
            let serial_port = std::env::var("DOSO_REMOTE_PORT")
                .ok()
                .or_else(|| std::env::var("THUNDER_YUNZHUO_PORT").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| Some("/dev/yunzhuo".to_string()));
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
                if libc::ioctl(fd, 0x8933, &mut ifr) < 0 {
                    let err = std::io::Error::last_os_error();
                    libc::close(fd);
                    bail!("ioctl(SIOCGIFINDEX) failed for {ifname}: {err}");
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
                        if (cf.can_id & Self::CAN_EFF_FLAG) == 0
                            || (cf.can_id & (Self::CAN_RTR_FLAG | Self::CAN_ERR_FLAG)) != 0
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
                let mut last_errno = None;
                for _attempt in 0..3 {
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
                        last_errno = Some(err);
                        if !transient {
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

        fn send_raw_checked(&mut self, leg: LegId, raw: RawCanFrame) -> bool {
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
                true
            } else {
                self.tx_dropped += 1;
                false
            }
        }

        fn send_raw(&mut self, leg: LegId, raw: RawCanFrame) {
            let _ = self.send_raw_checked(leg, raw);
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

        fn send_raw_retry_transient(&mut self, leg: LegId, raw: RawCanFrame) -> bool {
            self.send_raw_retry_bounded(leg, raw, 10, Duration::from_millis(1))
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
            self.poll_rx(now_us);
            if let Some(ref imu_reader) = self.imu_reader {
                self.core.set_imu(imu_reader.sample(now_us));
            }
            let mut maintenance = MaintenanceFrameBuf::new();
            let frame = self.core.sample_proprio_step(now_us, |cb| {
                let _ = maintenance.push(cb);
            });
            for item in maintenance.as_slice() {
                self.send_raw(item.leg, item.frame);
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
                if !self.send_raw_retry_bounded(item.leg, item.frame, 3, Duration::from_micros(200))
                {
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
            for item in frames {
                if !self.send_raw_retry_bounded(item.leg, item.frame, 3, Duration::from_micros(200))
                {
                    tracing::warn!(
                        leg = ?item.leg,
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
            let frames = self.core.begin_overvoltage_recovery(flat_idx, now_us)?;
            if frames.is_empty() {
                return Ok(false);
            }
            let mut any_sent = false;
            for item in frames {
                if self.send_raw_retry_bounded(item.leg, item.frame, 2, Duration::from_micros(150))
                {
                    any_sent = true;
                } else {
                    tracing::warn!(
                        leg = ?item.leg,
                        flat_idx,
                        "SocketCAN single-joint overVoltage clear frame dropped after transient TX retries"
                    );
                }
            }
            Ok(any_sent)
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

        // Enabling jump-only high rate resumes immediate continuous sweeps across full 16-motor cycles.
        core.set_vbus_high_rate(true);
        for step in 17..55 {
            let mut count = 0;
            core.sample_proprio_step((step as u64) * 5_000, |_| count += 1);
            assert_eq!(
                count, 1,
                "high-rate vbus step {step} must keep polling continuously"
            );
        }

        // Disabling high rate finishes the current 16-motor sweep and restores the 2s interval.
        core.set_vbus_high_rate(false);
        let mut drained = false;
        let mut last_us = 0;
        for step in 55..80 {
            let now_us = (step as u64) * 5_000;
            let mut count = 0;
            core.sample_proprio_step(now_us, |_| count += 1);
            if count == 0 {
                drained = true;
                last_us = now_us;
                break;
            }
        }
        assert!(
            drained,
            "disabling high-rate vbus must return to idle silence"
        );
        let mut before_2s = 0;
        core.sample_proprio_step(last_us + VBUS_POLL_INTERVAL_US - 10_000, |_| before_2s += 1);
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
}
