use doso_core::RemotePadState;

use crate::yunzhuo::{SBUS_CENTER, SBUS_HIGH, SBUS_HIGH_THRESHOLD, SBUS_LOW};

pub const YUNZHUO_DEBOUNCE_US: u64 = 100_000;
pub const YUNZHUO_NEUTRAL_GATE_US: u64 = 300_000;
pub const YUNZHUO_DOG_RAMP_DOWN_US: u64 = 400_000;
pub const YUNZHUO_DOG_RAMP_UP_US: u64 = 200_000;
pub const YUNZHUO_WATCHDOG_TIMEOUT_US: u64 = 500_000;
pub const YUNZHUO_STICK_CENTER_DEADZONE: f64 = 0.10;
pub const YUNZHUO_DIRECTION_ARM_DEADZONE: f64 = 0.02;
/// Consecutive healthy serial frames required to confirm `H` falling edge or `RED` E-stop
/// rising edge on YunZhuo SBUS/SUBS links (~21-42ms at 70-140Hz), preventing 1-2 corrupted
/// unchecksummed SBUS frames from false-triggering a motor cut.
pub const YUNZHUO_SAFETY_SWITCH_CONFIRM_FRAMES: u8 = 3;

/// Anti-glitch streak filter for YunZhuo `H` (symmetric falling/rising edge),
/// `RED` (rising edge) switches, and 2-frame debounce on `L1/L2/R1/R2` action buttons.
#[derive(Debug, Clone)]
pub struct SbusSafetySwitchFilter {
    confirm_frames: u8,
    confirmed_h: Option<bool>,
    h_fall_streak: u8,
    h_rise_streak: u8,
    confirmed_red: bool,
    red_rise_streak: u8,
    confirmed_l1: Option<bool>,
    l1_streak: u8,
    confirmed_l2: Option<bool>,
    l2_streak: u8,
    confirmed_r1: Option<bool>,
    r1_streak: u8,
    confirmed_r2: Option<bool>,
    r2_streak: u8,
}

impl Default for SbusSafetySwitchFilter {
    fn default() -> Self {
        Self::new(YUNZHUO_SAFETY_SWITCH_CONFIRM_FRAMES)
    }
}

impl SbusSafetySwitchFilter {
    pub const fn new(confirm_frames: u8) -> Self {
        Self {
            confirm_frames,
            confirmed_h: None,
            h_fall_streak: 0,
            h_rise_streak: 0,
            confirmed_red: false,
            red_rise_streak: 0,
            confirmed_l1: None,
            l1_streak: 0,
            confirmed_l2: None,
            l2_streak: 0,
            confirmed_r1: None,
            r1_streak: 0,
            confirmed_r2: None,
            r2_streak: 0,
        }
    }

    pub fn reset(&mut self) {
        self.confirmed_h = None;
        self.h_fall_streak = 0;
        self.h_rise_streak = 0;
        self.confirmed_red = false;
        self.red_rise_streak = 0;
        self.confirmed_l1 = None;
        self.l1_streak = 0;
        self.confirmed_l2 = None;
        self.l2_streak = 0;
        self.confirmed_r1 = None;
        self.r1_streak = 0;
        self.confirmed_r2 = None;
        self.r2_streak = 0;
    }

    fn debounce_bool(confirmed: &mut Option<bool>, streak: &mut u8, val: &mut bool, threshold: u8) {
        match *confirmed {
            None => {
                *confirmed = Some(*val);
                *streak = 0;
            }
            Some(prev) if *val != prev => {
                *streak = streak.saturating_add(1);
                if *streak < threshold {
                    *val = prev;
                } else {
                    *confirmed = Some(*val);
                    *streak = 0;
                }
            }
            Some(_) => {
                *streak = 0;
            }
        }
    }

    /// Filters a decoded `YunZhuoState` in place, suppressing 1..`(confirm_frames-1)`-frame
    /// transient `H` drops/rises and `RED: false -> true` spikes plus 1-frame `L1/L2/R1/R2` glitches.
    /// Returns `(h_glitch_suppressed, red_glitch_suppressed)`.
    pub fn apply(&mut self, yz: &mut YunZhuoState) -> (bool, bool) {
        let threshold = self.confirm_frames.max(1);
        if !yz.healthy {
            let red_suppressed = yz.red && !self.confirmed_red;
            yz.red = self.confirmed_red;
            if let Some(h) = self.confirmed_h {
                yz.h = h;
            }
            return (false, red_suppressed);
        }

        let mut h_suppressed = false;
        match self.confirmed_h {
            None => {
                self.confirmed_h = Some(yz.h);
                self.h_fall_streak = 0;
                self.h_rise_streak = 0;
            }
            Some(true) if !yz.h => {
                self.h_rise_streak = 0;
                self.h_fall_streak = self.h_fall_streak.saturating_add(1);
                if self.h_fall_streak < threshold {
                    yz.h = true;
                    h_suppressed = true;
                } else {
                    self.confirmed_h = Some(false);
                    self.h_fall_streak = 0;
                }
            }
            Some(false) if yz.h => {
                self.h_fall_streak = 0;
                self.h_rise_streak = self.h_rise_streak.saturating_add(1);
                if self.h_rise_streak < threshold {
                    yz.h = false;
                    h_suppressed = true;
                } else {
                    self.confirmed_h = Some(true);
                    self.h_rise_streak = 0;
                }
            }
            _ => {
                self.confirmed_h = Some(yz.h);
                self.h_fall_streak = 0;
                self.h_rise_streak = 0;
            }
        }

        let mut red_suppressed = false;
        if !self.confirmed_red && yz.red {
            self.red_rise_streak = self.red_rise_streak.saturating_add(1);
            if self.red_rise_streak < threshold {
                yz.red = false;
                red_suppressed = true;
            } else {
                self.confirmed_red = true;
                self.red_rise_streak = 0;
            }
        } else if !yz.red {
            self.confirmed_red = false;
            self.red_rise_streak = 0;
        }

        let btn_threshold = threshold.min(2);
        Self::debounce_bool(
            &mut self.confirmed_l1,
            &mut self.l1_streak,
            &mut yz.l1,
            btn_threshold,
        );
        Self::debounce_bool(
            &mut self.confirmed_l2,
            &mut self.l2_streak,
            &mut yz.l2,
            btn_threshold,
        );
        Self::debounce_bool(
            &mut self.confirmed_r1,
            &mut self.r1_streak,
            &mut yz.r1,
            btn_threshold,
        );
        Self::debounce_bool(
            &mut self.confirmed_r2,
            &mut self.r2_streak,
            &mut yz.r2,
            btn_threshold,
        );

        (h_suppressed, red_suppressed)
    }
}

/// Maps a signed stick input through a deadzone into a bounded command, matching
/// `shapeSignedCommand` in Dart `real_control_dog.dart`.
/// Inputs outside `[-1, 1]` are saturated before mapping so RT sprint scaling stays within profile bounds.
pub fn shape_signed_command(raw: f64, deadzone: f64, min_command: f64, max_command: f64) -> f64 {
    if !raw.is_finite() || !max_command.is_finite() || max_command <= 0.0 {
        return 0.0;
    }
    let magnitude = raw.abs().clamp(0.0, 1.0);
    if magnitude <= deadzone {
        return 0.0;
    }
    let normalized = min_command + (magnitude - deadzone) / (1.0 - deadzone) * (1.0 - min_command);
    let command = normalized * max_command;
    if raw.is_sign_negative() {
        -command
    } else {
        command
    }
}

pub const JS_EVENT_BUTTON: u8 = 0x01;
pub const JS_EVENT_AXIS: u8 = 0x02;
pub const JS_EVENT_INIT: u8 = 0x80;

/// Three-position `CH5` (`G/S`) selector switch on YunZhuo transmitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GSState {
    Up,
    Middle,
    Down,
}

impl GSState {
    pub const fn to_sbus_raw(self) -> u16 {
        match self {
            Self::Up => SBUS_HIGH,
            Self::Middle => SBUS_CENTER,
            Self::Down => SBUS_LOW,
        }
    }

    pub const fn from_sbus_raw(raw: u16) -> Self {
        if raw >= 1362 {
            Self::Up
        } else if raw <= 642 {
            Self::Down
        } else {
            Self::Middle
        }
    }
}

/// Active control domain gated by [`YunZhuoModeStateMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YunZhuoControlMode {
    Dog,
    #[default]
    Neutral,
    Arm,
}

/// Decoded 16-channel YunZhuo frame matching `robo_device_proto/lib/src/yun_zhuo/state.dart`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YunZhuoState {
    pub healthy: bool,
    pub l1: bool,
    pub l2: bool,
    pub r1: bool,
    pub r2: bool,
    pub left_stick: [f64; 2],
    pub right_stick: [f64; 2],
    pub h: bool,
    pub g_s: GSState,
    pub red: bool,
    pub lt: bool,
    pub rt: bool,
    pub knob: f64,
    pub raw_channels: [u16; 16],
}

impl Default for YunZhuoState {
    fn default() -> Self {
        let mut raw_channels = [SBUS_LOW; 16];
        raw_channels[0] = SBUS_CENTER;
        raw_channels[1] = SBUS_CENTER;
        raw_channels[2] = SBUS_CENTER;
        raw_channels[3] = SBUS_CENTER;
        raw_channels[4] = SBUS_CENTER;
        raw_channels[13] = SBUS_CENTER;
        Self {
            healthy: true,
            l1: false,
            l2: false,
            r1: false,
            r2: false,
            left_stick: [0.0, 0.0],
            right_stick: [0.0, 0.0],
            h: false,
            g_s: GSState::Middle,
            red: false,
            lt: false,
            rt: false,
            knob: 0.0,
            raw_channels,
        }
    }
}

impl YunZhuoState {
    pub fn from_channels(channels: &[u16; 16], flags: u8) -> Self {
        // Only SBUS failsafe bit (0x08) marks frame unhealthy; transient frame_lost (0x04) stays active.
        let healthy = (flags & 0x08) == 0;
        Self {
            healthy,
            l1: channels[10] >= SBUS_HIGH_THRESHOLD,
            l2: channels[6] >= SBUS_HIGH_THRESHOLD,
            r1: channels[14] >= SBUS_HIGH_THRESHOLD,
            r2: channels[15] >= SBUS_HIGH_THRESHOLD,
            left_stick: [
                (channels[3] as f64 - SBUS_CENTER as f64) / 720.0,
                (channels[2] as f64 - SBUS_CENTER as f64) / 720.0,
            ],
            right_stick: [
                (channels[0] as f64 - SBUS_CENTER as f64) / 720.0,
                -(channels[1] as f64 - SBUS_CENTER as f64) / 720.0,
            ],
            h: channels[5] >= SBUS_HIGH_THRESHOLD,
            g_s: GSState::from_sbus_raw(channels[4]),
            red: channels[12] >= SBUS_HIGH_THRESHOLD,
            lt: channels[7] >= SBUS_HIGH_THRESHOLD,
            rt: channels[11] >= SBUS_HIGH_THRESHOLD,
            knob: (channels[13] as f64 - SBUS_CENTER as f64) / 720.0,
            raw_channels: *channels,
        }
    }

    #[inline]
    pub fn sticks_centered(&self, deadzone: f64) -> bool {
        self.left_stick[0].abs() < deadzone
            && self.left_stick[1].abs() < deadzone
            && self.right_stick[0].abs() < deadzone
            && self.right_stick[1].abs() < deadzone
    }

    #[inline]
    pub fn speed_scale(&self) -> f64 {
        // CH7 (LT) 0.5x slow mode disabled; preserve RT 1.5x boost.
        if self.rt {
            1.5
        } else {
            1.0
        }
    }
}

/// Snapshot produced by [`YunZhuoModeStateMachine::update`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YunZhuoModeSnapshot {
    pub mode: YunZhuoControlMode,
    pub dog_drive_scale: f64,
    pub speed_scale: f64,
    pub neutral_gate_ready: bool,
    pub mode_changed: bool,
    pub direction_armed: bool,
    pub standup_triggered: bool,
    pub sitdown_triggered: bool,
    pub damp_triggered: bool,
    pub pad: RemotePadState,
}

/// Latched toggle-switch edge detector matching `enabledButtonChanges` in `real_controller.dart`:
/// records baseline when `H` becomes active without firing, then fires on any subsequent edge.
#[derive(Debug, Clone, Copy, Default)]
struct EnabledSwitchEdge {
    baseline: Option<bool>,
}

impl EnabledSwitchEdge {
    fn reset(&mut self) {
        self.baseline = None;
    }

    fn update(&mut self, h_enabled: bool, current: bool) -> bool {
        if !h_enabled {
            self.baseline = None;
            return false;
        }
        let prev = self.baseline;
        self.baseline = Some(current);
        matches!(prev, Some(p) if p != current)
    }
}

/// Portable YunZhuo `CH5/G_S` mode gate, ramp generator, deadzone armer, and button edge detector
/// matching `yunzhuo_control_mode.dart` + `real_controller.dart`.
pub struct YunZhuoModeStateMachine {
    pub debounce_us: u64,
    pub neutral_gate_us: u64,
    pub dog_ramp_down_us: u64,
    pub dog_ramp_up_us: u64,
    pub watchdog_timeout_us: u64,
    pub stick_deadzone: f64,
    pub arm_deadzone: f64,

    arm_admitted: bool,
    ch5_gates_dog_drive: bool,
    mode: YunZhuoControlMode,
    mode_before_neutral: Option<YunZhuoControlMode>,
    candidate: Option<GSState>,
    candidate_since_us: Option<u64>,
    neutral_centered_since_us: Option<u64>,
    neutral_gate_ready: bool,
    last_update_us: Option<u64>,

    ramp_start: f64,
    ramp_target: f64,
    ramp_started_us: Option<u64>,
    ramp_duration_us: u64,

    direction_armed: bool,
    l1_edge: EnabledSwitchEdge,
    l2_edge: EnabledSwitchEdge,
    r1_edge: EnabledSwitchEdge,
    r2_edge: EnabledSwitchEdge,
}

impl Default for YunZhuoModeStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl YunZhuoModeStateMachine {
    pub fn new() -> Self {
        Self {
            debounce_us: YUNZHUO_DEBOUNCE_US,
            neutral_gate_us: YUNZHUO_NEUTRAL_GATE_US,
            dog_ramp_down_us: YUNZHUO_DOG_RAMP_DOWN_US,
            dog_ramp_up_us: YUNZHUO_DOG_RAMP_UP_US,
            watchdog_timeout_us: YUNZHUO_WATCHDOG_TIMEOUT_US,
            stick_deadzone: YUNZHUO_STICK_CENTER_DEADZONE,
            arm_deadzone: YUNZHUO_DIRECTION_ARM_DEADZONE,
            arm_admitted: true,
            // Match legacy Dart `real_controller.dart`: CH5 (`G/S`) does not lock out dog
            // motion unless explicitly enabled for arm-equipped dual-domain robots.
            ch5_gates_dog_drive: false,
            mode: YunZhuoControlMode::Neutral,
            mode_before_neutral: None,
            candidate: None,
            candidate_since_us: None,
            neutral_centered_since_us: None,
            neutral_gate_ready: false,
            last_update_us: None,
            ramp_start: 0.0,
            ramp_target: 0.0,
            ramp_started_us: None,
            ramp_duration_us: 0,
            direction_armed: false,
            l1_edge: EnabledSwitchEdge::default(),
            l2_edge: EnabledSwitchEdge::default(),
            r1_edge: EnabledSwitchEdge::default(),
            r2_edge: EnabledSwitchEdge::default(),
        }
    }

    pub fn with_ch5_mode_gate(mut self, enabled: bool) -> Self {
        self.ch5_gates_dog_drive = enabled;
        self
    }

    pub fn set_ch5_mode_gate(&mut self, enabled: bool) {
        self.ch5_gates_dog_drive = enabled;
    }

    pub fn ch5_gates_dog_drive(&self) -> bool {
        self.ch5_gates_dog_drive
    }

    pub fn mode(&self) -> YunZhuoControlMode {
        self.mode
    }

    pub fn neutral_gate_ready(&self) -> bool {
        self.neutral_gate_ready
    }

    pub fn direction_armed(&self) -> bool {
        self.direction_armed
    }

    pub fn set_arm_admitted(&mut self, admitted: bool) {
        self.arm_admitted = admitted;
    }

    /// Disarms stick direction output and clears edge baselines (e.g. when motors are disabled).
    pub fn disarm_directions(&mut self) {
        self.direction_armed = false;
        self.l1_edge.reset();
        self.l2_edge.reset();
        self.r1_edge.reset();
        self.r2_edge.reset();
    }

    /// Resets all mode/ramp/button history to safe `Neutral` on input loss or watchdog expiry.
    pub fn reset_for_input_loss(&mut self) {
        self.mode = YunZhuoControlMode::Neutral;
        self.mode_before_neutral = None;
        self.candidate = None;
        self.candidate_since_us = None;
        self.neutral_centered_since_us = None;
        self.neutral_gate_ready = false;
        self.last_update_us = None;
        self.ramp_start = 0.0;
        self.ramp_target = 0.0;
        self.ramp_started_us = None;
        self.ramp_duration_us = 0;
        self.direction_armed = false;
        self.l1_edge.reset();
        self.l2_edge.reset();
        self.r1_edge.reset();
        self.r2_edge.reset();
    }

    /// Checks 150ms frame-loss watchdog at `now_us`; returns `true` if link timed out and reset.
    pub fn check_watchdog(&mut self, now_us: u64) -> bool {
        let Some(prev_us) = self.last_update_us else {
            return true;
        };
        if now_us < prev_us || now_us.saturating_sub(prev_us) > self.watchdog_timeout_us {
            self.reset_for_input_loss();
            return true;
        }
        false
    }

    pub fn scale_at(&self, now_us: u64) -> f64 {
        let Some(started_us) = self.ramp_started_us else {
            return self.ramp_target;
        };
        if self.ramp_duration_us == 0 {
            return self.ramp_target;
        }
        if now_us < started_us {
            return if self.ramp_target == 0.0 {
                0.0
            } else {
                self.ramp_start
            };
        }
        let elapsed_us = now_us - started_us;
        if elapsed_us == 0 {
            return self.ramp_start;
        }
        if elapsed_us >= self.ramp_duration_us {
            return self.ramp_target;
        }
        let t = (elapsed_us as f64) / (self.ramp_duration_us as f64);
        self.ramp_start + (self.ramp_target - self.ramp_start) * t
    }

    fn set_ramp(&mut self, now_us: u64, target: f64, duration_us: u64) {
        let current = self.scale_at(now_us);
        self.ramp_start = if duration_us == 0 { target } else { current };
        self.ramp_target = target;
        self.ramp_started_us = Some(now_us);
        self.ramp_duration_us = duration_us;
    }

    fn dog_exit_ramp_active(&self, now_us: u64) -> bool {
        let Some(started_us) = self.ramp_started_us else {
            return false;
        };
        if self.ramp_target != 0.0
            || self.ramp_duration_us != self.dog_ramp_down_us
            || self.ramp_duration_us == 0
        {
            return false;
        }
        now_us >= started_us && (now_us - started_us) < self.ramp_duration_us
    }

    pub fn update(&mut self, state: &YunZhuoState, now_us: u64) -> YunZhuoModeSnapshot {
        self.update_with_enable(state, now_us, false)
    }

    /// Evaluates one YunZhuo frame while optionally allowing sticks and L1/L2/R1 buttons when
    /// motors were enabled externally (e.g. via App gRPC `EnableMotors` while physical `H` is low).
    /// Neutral center arming (`direction_armed < 0.02`) and button edge baselines still apply.
    pub fn update_with_enable(
        &mut self,
        state: &YunZhuoState,
        now_us: u64,
        externally_enabled: bool,
    ) -> YunZhuoModeSnapshot {
        if let Some(prev_us) = self.last_update_us {
            if now_us < prev_us || now_us.saturating_sub(prev_us) > self.watchdog_timeout_us {
                self.reset_for_input_loss();
            }
        }
        if !state.healthy {
            let was_non_neutral = self.mode != YunZhuoControlMode::Neutral;
            self.reset_for_input_loss();
            return YunZhuoModeSnapshot {
                mode: YunZhuoControlMode::Neutral,
                dog_drive_scale: 0.0,
                speed_scale: 1.0,
                neutral_gate_ready: false,
                mode_changed: was_non_neutral,
                direction_armed: false,
                standup_triggered: false,
                sitdown_triggered: false,
                damp_triggered: false,
                pad: RemotePadState {
                    active: false,
                    timestamp_us: now_us,
                    ..RemotePadState::default()
                },
            };
        }

        self.last_update_us = Some(now_us);
        let mut changed = false;
        let detent = state.g_s;

        if self.candidate != Some(detent) {
            self.candidate = Some(detent);
            self.candidate_since_us = Some(now_us);
        }

        let centered = state.sticks_centered(self.stick_deadzone);
        if detent == GSState::Middle && centered {
            if self.neutral_centered_since_us.is_none() {
                self.neutral_centered_since_us = Some(now_us);
            }
        } else if detent == GSState::Middle {
            self.neutral_centered_since_us = None;
            if self.neutral_gate_ready {
                self.mode_before_neutral = None;
            }
            self.neutral_gate_ready = false;
        } else {
            self.neutral_centered_since_us = None;
            if self.neutral_gate_ready && !centered {
                self.neutral_gate_ready = false;
                self.mode_before_neutral = None;
            }
        }

        // Immediate Neutral drop without debounce if leaving Arm!
        if self.mode == YunZhuoControlMode::Arm && detent != GSState::Down {
            self.mode_before_neutral = Some(YunZhuoControlMode::Arm);
            self.mode = YunZhuoControlMode::Neutral;
            self.neutral_gate_ready = false;
            self.set_ramp(now_us, 0.0, 0);
            changed = true;
        }

        let candidate_stable = self
            .candidate_since_us
            .is_some_and(|since| now_us >= since && (now_us - since) >= self.debounce_us);

        if candidate_stable {
            match detent {
                GSState::Middle => {
                    if self.mode != YunZhuoControlMode::Neutral {
                        let old_mode = self.mode;
                        self.mode_before_neutral = Some(old_mode);
                        self.mode = YunZhuoControlMode::Neutral;
                        self.neutral_gate_ready = false;
                        if old_mode == YunZhuoControlMode::Dog {
                            self.set_ramp(now_us, 0.0, self.dog_ramp_down_us);
                        } else {
                            self.set_ramp(now_us, 0.0, 0);
                        }
                        changed = true;
                    }
                    if let Some(centered_since) = self.neutral_centered_since_us {
                        if now_us.saturating_sub(centered_since) >= self.neutral_gate_us {
                            self.neutral_gate_ready = true;
                        }
                    }
                }
                GSState::Up => {
                    if self.mode == YunZhuoControlMode::Neutral {
                        let cancelling_dog_exit = self.mode_before_neutral
                            == Some(YunZhuoControlMode::Dog)
                            && !self.neutral_gate_ready
                            && self.dog_exit_ramp_active(now_us);
                        let selecting_after_gate = self.neutral_gate_ready;
                        if selecting_after_gate {
                            self.neutral_gate_ready = false;
                            self.mode_before_neutral = None;
                        }
                        if (selecting_after_gate && centered) || cancelling_dog_exit {
                            self.mode = YunZhuoControlMode::Dog;
                            self.mode_before_neutral = None;
                            self.set_ramp(now_us, 1.0, self.dog_ramp_up_us);
                            changed = true;
                        }
                    } else if self.mode == YunZhuoControlMode::Arm {
                        self.mode_before_neutral = Some(YunZhuoControlMode::Arm);
                        self.mode = YunZhuoControlMode::Neutral;
                        self.neutral_gate_ready = false;
                        self.set_ramp(now_us, 0.0, 0);
                        changed = true;
                    }
                }
                GSState::Down => {
                    if self.mode == YunZhuoControlMode::Neutral && self.neutral_gate_ready {
                        self.neutral_gate_ready = false;
                        self.mode_before_neutral = None;
                        if centered && self.arm_admitted {
                            self.mode = YunZhuoControlMode::Arm;
                            self.mode_before_neutral = None;
                            self.set_ramp(now_us, 0.0, 0);
                            changed = true;
                        }
                    } else if self.mode == YunZhuoControlMode::Dog {
                        self.mode_before_neutral = Some(YunZhuoControlMode::Dog);
                        self.mode = YunZhuoControlMode::Neutral;
                        self.neutral_gate_ready = false;
                        self.set_ramp(now_us, 0.0, self.dog_ramp_down_us);
                        changed = true;
                    }
                }
            }
        }

        let dog_drive_scale = self.scale_at(now_us).clamp(0.0, 1.0);
        let effective_drive_scale = if self.ch5_gates_dog_drive {
            dog_drive_scale
        } else {
            1.0
        };
        let speed_scale = state.speed_scale();

        // Sticks drive immediately whenever hardware H is high OR motors are already enabled
        // externally (e.g. via App gRPC), without locking behind a strict 0.02 stick-center gate.
        let control_enabled = state.h || externally_enabled;
        let (lx_out, ly_out, rx_out, ry_out) = if !control_enabled {
            self.direction_armed = false;
            (0.0, 0.0, 0.0, 0.0)
        } else {
            self.direction_armed = true;
            let raw_lx = state.left_stick[0] * speed_scale;
            let raw_ly = state.left_stick[1] * speed_scale;
            let raw_yaw = (state.knob + state.right_stick[0]).clamp(-1.0, 1.0);
            if effective_drive_scale > 0.0 {
                (
                    raw_lx * effective_drive_scale,
                    raw_ly * effective_drive_scale,
                    raw_yaw * effective_drive_scale,
                    state.right_stick[1] * effective_drive_scale,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            }
        };

        // Edge-triggered button detection (L1 standup, L2 sitdown, R1 standup) when control is active.
        // Matches legacy Dart `thunder/lib/src/real_control_dog.dart`:
        // - R1 requests safe StandUp (never Damp/motor cut)
        // - Red button (CH13) is the sole hardware E-stop (`damp_btn` / `damp_triggered`)
        let dog_buttons_allowed =
            control_enabled && (!self.ch5_gates_dog_drive || self.mode != YunZhuoControlMode::Arm);
        let standup_triggered = self.l1_edge.update(dog_buttons_allowed, state.l1);
        let sitdown_triggered = self.l2_edge.update(dog_buttons_allowed, state.l2);
        let r1_triggered = self.r1_edge.update(dog_buttons_allowed, state.r1);
        let r2_triggered = self.r2_edge.update(dog_buttons_allowed, state.r2);
        let damp_triggered = state.red;

        let pad = RemotePadState {
            active: true,
            lx: lx_out,
            ly: ly_out,
            rx: rx_out,
            ry: ry_out,
            l1: standup_triggered,
            l2: sitdown_triggered,
            r1: r1_triggered,
            r2: r2_triggered,
            lt: state.lt,
            damp_btn: state.red,
            h_enabled: Some(state.h),
            timestamp_us: now_us,
        };

        YunZhuoModeSnapshot {
            mode: self.mode,
            dog_drive_scale,
            speed_scale,
            neutral_gate_ready: self.neutral_gate_ready,
            mode_changed: changed,
            direction_armed: self.direction_armed,
            standup_triggered,
            sitdown_triggered,
            damp_triggered,
            pad,
        }
    }
}

/// Raw 8-byte Linux `/dev/input/js*` `struct js_event`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxJsEvent {
    pub time: u32,
    pub value: i16,
    pub event_type: u8,
    pub number: u8,
}

impl LinuxJsEvent {
    pub const SIZE: usize = 8;

    pub const fn from_le_bytes(b: &[u8; 8]) -> Self {
        Self {
            time: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            value: i16::from_le_bytes([b[4], b[5]]),
            event_type: b[6],
            number: b[7],
        }
    }

    pub const fn is_button(&self) -> bool {
        (self.event_type & JS_EVENT_BUTTON) != 0
    }

    pub const fn is_axis(&self) -> bool {
        (self.event_type & JS_EVENT_AXIS) != 0
    }

    pub const fn is_init(&self) -> bool {
        (self.event_type & JS_EVENT_INIT) != 0
    }
}

/// Stateful mapper from Linux `/dev/input/js*` events (Xbox / NC500 standard XInput layout)
/// to [`RemotePadState`], matching `xbox_controller.dart`.
pub struct JoystickPadMapper {
    pub deadzone: f64,
    axes: [f64; 16],
    buttons: [bool; 16],
    connected: bool,
    last_event_us: u64,
}

impl Default for JoystickPadMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl JoystickPadMapper {
    pub fn new() -> Self {
        let mut axes = [0.0; 16];
        // Triggers rest at -1.0 before pressed
        axes[2] = -1.0;
        axes[5] = -1.0;
        Self {
            deadzone: 0.08,
            axes,
            buttons: [false; 16],
            connected: false,
            last_event_us: 0,
        }
    }

    pub fn mark_connected(&mut self, now_us: u64) {
        self.connected = true;
        self.last_event_us = now_us;
        self.axes = [0.0; 16];
        self.axes[2] = -1.0;
        self.axes[5] = -1.0;
        self.buttons = [false; 16];
    }

    pub fn mark_disconnected(&mut self) {
        self.connected = false;
        self.axes = [0.0; 16];
        self.axes[2] = -1.0;
        self.axes[5] = -1.0;
        self.buttons = [false; 16];
    }

    pub fn apply_event(&mut self, ev: LinuxJsEvent, now_us: u64) {
        self.connected = true;
        self.last_event_us = now_us;
        let idx = ev.number as usize;
        if ev.is_axis() && idx < self.axes.len() {
            self.axes[idx] = (ev.value as f64 / 32767.0).clamp(-1.0, 1.0);
        } else if ev.is_button() && !ev.is_init() && idx < self.buttons.len() {
            self.buttons[idx] = ev.value != 0;
        }
    }

    pub fn sample(&self, now_us: u64) -> RemotePadState {
        if !self.connected {
            return RemotePadState {
                timestamp_us: now_us,
                ..RemotePadState::default()
            };
        }
        let dz = |v: f64| if v.abs() < self.deadzone { 0.0 } else { v };
        let lt = (self.axes[2] + 1.0) * 0.5;
        let rt = (self.axes[5] + 1.0) * 0.5;
        let scale = if rt > 0.3 { 1.5 } else { 1.0 };
        let lx = (dz(self.axes[0]) * scale).clamp(-1.0, 1.0);
        let ly = (-dz(self.axes[1]) * scale).clamp(-1.0, 1.0);
        let rx = (dz(self.axes[3]) * scale).clamp(-1.0, 1.0);
        let ry = (-dz(self.axes[4]) * scale).clamp(-1.0, 1.0);

        RemotePadState {
            active: true,
            lx,
            ly,
            rx,
            ry,
            l1: self.buttons[0] || self.buttons[4],
            l2: self.buttons[2],
            r1: self.buttons[5],
            r2: self.buttons[7],
            lt: lt > 0.3,
            damp_btn: self.buttons[1],
            h_enabled: None,
            timestamp_us: now_us,
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_reader {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use doso_core::RemotePadState;

    use crate::yunzhuo::{
        decode_standard_sbus_frame, YunZhuoStreamDecoder, YunZhuoWireProtocol,
        STANDARD_SBUS_FRAME_SIZE, SUBS_SYNC,
    };

    use super::{
        GSState, JoystickPadMapper, LinuxJsEvent, SbusSafetySwitchFilter, YunZhuoModeStateMachine,
        YunZhuoState, YUNZHUO_WATCHDOG_TIMEOUT_US,
    };

    const PROBE_SWITCH_TIMEOUT: Duration = Duration::from_millis(450);
    const SERIAL_SILENCE_REOPEN_TIMEOUT: Duration = Duration::from_millis(2_000);
    /// Brief settle window between closing a USB-UART fd and reopening it so CH340/CH341
    /// firmware does not hit EP0 STALL (`-32` / `EIO`) on back-to-back close/open cycles.
    const SERIAL_REOPEN_COOLDOWN: Duration = Duration::from_millis(150);
    /// Consecutive `EIO` (`os error 5`) open failures before issuing `USBDEVFS_RESET` (~1.5s).
    const EIO_STREAK_FOR_USB_RESET: u32 = 3;
    /// Minimum spacing between automatic `USBDEVFS_RESET` attempts on the same serial port.
    const USB_RESET_COOLDOWN: Duration = Duration::from_secs(8);
    /// Settle duration after `USBDEVFS_RESET` while the kernel re-enumerates `ttyUSB*`.
    const POST_USB_RESET_SETTLE: Duration = Duration::from_millis(350);
    /// Linux `<linux/usbdevice_fs.h>` `_IO('U', 20)` ioctl number (identical on x86_64/aarch64).
    const USBDEVFS_RESET: libc::c_ulong = 0x5514;

    #[derive(Debug, Clone)]
    struct UsbEioResetTracker {
        eio_streak: u32,
        last_reset_at: Option<Instant>,
        threshold: u32,
        cooldown: Duration,
    }

    impl UsbEioResetTracker {
        fn new(threshold: u32, cooldown: Duration) -> Self {
            Self {
                eio_streak: 0,
                last_reset_at: None,
                threshold: threshold.max(1),
                cooldown,
            }
        }

        fn reset_streak(&mut self) {
            self.eio_streak = 0;
        }

        fn is_usb_stall_errno(errno: Option<i32>) -> bool {
            matches!(
                errno,
                Some(libc::EIO) | Some(libc::EPIPE) | Some(libc::ETIMEDOUT)
            )
        }

        fn record_open_error(&mut self, errno: Option<i32>, now: Instant) -> bool {
            if !Self::is_usb_stall_errno(errno) {
                self.eio_streak = 0;
                return false;
            }
            self.eio_streak = self.eio_streak.saturating_add(1);
            if self.eio_streak < self.threshold {
                return false;
            }
            if let Some(prev) = self.last_reset_at {
                if now.saturating_duration_since(prev) < self.cooldown {
                    return false;
                }
            }
            self.last_reset_at = Some(now);
            self.eio_streak = 0;
            true
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct UsbBusDev {
        busnum: u32,
        devnum: u32,
        vendor: String,
        product: String,
    }

    impl UsbBusDev {
        fn dev_node_path(&self) -> String {
            format!("/dev/bus/usb/{:03}/{:03}", self.busnum, self.devnum)
        }
    }

    /// Walks up from a TTY sysfs `device` directory to locate the owning USB leaf device
    /// (requiring `busnum`, `devnum`, `idVendor`, and `idProduct` so root hubs are never matched).
    fn find_usb_bus_dev_in_sysfs(start_dir: &Path) -> Option<UsbBusDev> {
        let mut cur: Option<&Path> = Some(start_dir);
        for _ in 0..8 {
            let dir = cur?;
            let bus_path = dir.join("busnum");
            let dev_path = dir.join("devnum");
            let vid_path = dir.join("idVendor");
            let pid_path = dir.join("idProduct");
            if bus_path.is_file() && dev_path.is_file() && vid_path.is_file() && pid_path.is_file()
            {
                let busnum = std::fs::read_to_string(&bus_path)
                    .ok()?
                    .trim()
                    .parse::<u32>()
                    .ok()?;
                let devnum = std::fs::read_to_string(&dev_path)
                    .ok()?
                    .trim()
                    .parse::<u32>()
                    .ok()?;
                let vendor = std::fs::read_to_string(&vid_path).ok()?.trim().to_string();
                let product = std::fs::read_to_string(&pid_path).ok()?.trim().to_string();
                // Reject USB root hubs (1d6b:*) and invalid bus/dev numbers.
                if (1..=999).contains(&busnum)
                    && (1..=999).contains(&devnum)
                    && !vendor.is_empty()
                    && !product.is_empty()
                    && !vendor.eq_ignore_ascii_case("1d6b")
                {
                    return Some(UsbBusDev {
                        busnum,
                        devnum,
                        vendor,
                        product,
                    });
                }
                return None;
            }
            cur = dir.parent();
        }
        None
    }

    fn resolve_tty_usb_bus_dev(port_path: &str) -> Option<UsbBusDev> {
        let canonical = std::fs::canonicalize(port_path).ok()?;
        let tty_name = canonical.file_name()?.to_str()?;
        if !tty_name.starts_with("ttyUSB") && !tty_name.starts_with("ttyACM") {
            return None;
        }
        let sys_device = std::fs::canonicalize(format!("/sys/class/tty/{tty_name}/device")).ok()?;
        find_usb_bus_dev_in_sysfs(&sys_device)
    }

    fn try_usb_reset_tty_device(port_path: &str) -> std::io::Result<String> {
        let usb = resolve_tty_usb_bus_dev(port_path).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("cannot resolve USB bus/dev for {port_path}"),
            )
        })?;
        let dev_node = usb.dev_node_path();
        let c_path = CString::new(dev_node.as_str()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "USB path contains NUL")
        })?;
        unsafe {
            let fd = libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let rc = libc::ioctl(fd, USBDEVFS_RESET as _, 0 as libc::c_int);
            let err = if rc < 0 {
                Some(std::io::Error::last_os_error())
            } else {
                None
            };
            libc::close(fd);
            if let Some(e) = err {
                return Err(e);
            }
        }
        Ok(format!("{dev_node} ({}:{})", usb.vendor, usb.product))
    }

    fn fd_dev_ino(fd: i32) -> Option<(u64, u64)> {
        if fd < 0 {
            return None;
        }
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0 {
                #[allow(clippy::unnecessary_cast)]
                return Some((st.st_dev as u64, st.st_ino as u64));
            }
        }
        None
    }

    fn path_dev_ino(path: &str) -> Option<(u64, u64)> {
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SerialMode {
        Subs115200_8N1,
        Sbus100000_8E2,
    }

    impl SerialMode {
        fn toggle(self) -> Self {
            match self {
                Self::Subs115200_8N1 => Self::Sbus100000_8E2,
                Self::Sbus100000_8E2 => Self::Subs115200_8N1,
            }
        }

        fn label(self) -> &'static str {
            match self {
                Self::Subs115200_8N1 => "SUBS 115200 8N1",
                Self::Sbus100000_8E2 => "SBUS 100000 8E2",
            }
        }
    }

    struct SerialProtocolProbe {
        mode: SerialMode,
        locked: bool,
        first_unmatched_rx: Option<Instant>,
        subs_decoder: YunZhuoStreamDecoder,
        sbus_buf: Vec<u8>,
    }

    impl SerialProtocolProbe {
        fn new(initial_mode: SerialMode) -> Self {
            Self {
                mode: initial_mode,
                locked: false,
                first_unmatched_rx: None,
                subs_decoder: YunZhuoStreamDecoder::default(),
                sbus_buf: Vec::with_capacity(128),
            }
        }

        fn reset_for_mode(&mut self, mode: SerialMode) {
            self.mode = mode;
            self.locked = false;
            self.first_unmatched_rx = None;
            self.subs_decoder.reset();
            self.sbus_buf.clear();
        }

        fn decode_sbus100k_from_buf(
            &mut self,
            mut on_frame: impl FnMut(&[u16; 16], u8, YunZhuoWireProtocol),
        ) -> bool {
            let mut decoded = false;
            while self.sbus_buf.len() >= STANDARD_SBUS_FRAME_SIZE {
                if !self.locked && self.sbus_buf.len() < 2 * STANDARD_SBUS_FRAME_SIZE {
                    break;
                }
                if self.sbus_buf[0] != SUBS_SYNC {
                    self.sbus_buf.remove(0);
                    continue;
                }
                let mut raw1 = [0u8; STANDARD_SBUS_FRAME_SIZE];
                raw1.copy_from_slice(&self.sbus_buf[..STANDARD_SBUS_FRAME_SIZE]);
                if !self.locked {
                    let mut raw2 = [0u8; STANDARD_SBUS_FRAME_SIZE];
                    raw2.copy_from_slice(
                        &self.sbus_buf[STANDARD_SBUS_FRAME_SIZE..2 * STANDARD_SBUS_FRAME_SIZE],
                    );
                    if let (Some((ch1, fl1)), Some((ch2, fl2))) = (
                        decode_standard_sbus_frame(&raw1),
                        decode_standard_sbus_frame(&raw2),
                    ) {
                        self.sbus_buf.drain(..2 * STANDARD_SBUS_FRAME_SIZE);
                        self.locked = true;
                        on_frame(&ch1, fl1, YunZhuoWireProtocol::Sbus100k8E2);
                        on_frame(&ch2, fl2, YunZhuoWireProtocol::Sbus100k8E2);
                        decoded = true;
                        continue;
                    }
                    self.sbus_buf.remove(0);
                    continue;
                }
                if let Some((channels, flags)) = decode_standard_sbus_frame(&raw1) {
                    self.sbus_buf.drain(..STANDARD_SBUS_FRAME_SIZE);
                    on_frame(&channels, flags, YunZhuoWireProtocol::Sbus100k8E2);
                    decoded = true;
                } else {
                    self.locked = false;
                    self.sbus_buf.remove(0);
                }
            }
            if self.sbus_buf.len() > 256 {
                self.sbus_buf.clear();
            }
            decoded
        }

        fn feed(
            &mut self,
            chunk: &[u8],
            now: Instant,
            mut on_frame: impl FnMut(&[u16; 16], u8, YunZhuoWireProtocol),
        ) -> Option<SerialMode> {
            let mut decoded_any = false;
            let was_locked = self.locked;
            match self.mode {
                SerialMode::Subs115200_8N1 => {
                    self.subs_decoder
                        .push_and_decode(chunk, |channels, flags, proto| {
                            decoded_any = true;
                            on_frame(&channels, flags, proto);
                        });
                }
                SerialMode::Sbus100000_8E2 => {
                    self.sbus_buf.extend_from_slice(chunk);
                    decoded_any = self.decode_sbus100k_from_buf(&mut on_frame);
                }
            }

            if decoded_any {
                self.first_unmatched_rx = None;
                self.locked = true;
                if !was_locked {
                    tracing::info!(
                        protocol = self.mode.label(),
                        "Yunzhuo serial protocol locked"
                    );
                }
                return None;
            }

            if !chunk.is_empty() {
                let start = *self.first_unmatched_rx.get_or_insert(now);
                if now.saturating_duration_since(start) >= PROBE_SWITCH_TIMEOUT {
                    let next_mode = self.mode.toggle();
                    tracing::info!(
                        from = self.mode.label(),
                        to = next_mode.label(),
                        "No valid remote frames within 450ms; switching serial protocol"
                    );
                    self.reset_for_mode(next_mode);
                    return Some(next_mode);
                }
            }
            None
        }
    }

    /// Diagnostic snapshot of the YunZhuo serial link and decoded interlock states.
    #[derive(Debug, Clone)]
    pub struct YunZhuoLiveStatus {
        pub serial_open: bool,
        pub protocol: Option<YunZhuoWireProtocol>,
        pub frames_rx: u64,
        pub healthy: bool,
        pub h: bool,
        pub ch5: GSState,
        pub knob: f64,
        pub direction_armed: bool,
        pub last_error: Option<String>,
    }

    impl Default for YunZhuoLiveStatus {
        fn default() -> Self {
            Self {
                serial_open: false,
                protocol: None,
                frames_rx: 0,
                healthy: false,
                h: false,
                ch5: GSState::Middle,
                knob: 0.0,
                direction_armed: false,
                last_error: None,
            }
        }
    }

    struct SharedRemoteSlot {
        boot: Instant,
        yunzhuo_machine: YunZhuoModeStateMachine,
        safety_switch_filter: SbusSafetySwitchFilter,
        yunzhuo_pad: RemotePadState,
        yunzhuo_last_rx: Option<Instant>,
        externally_enabled: bool,
        pending_l1: bool,
        pending_l2: bool,
        pending_r1: bool,
        pending_r2: bool,
        js_mapper: JoystickPadMapper,
        live_status: YunZhuoLiveStatus,
        receiving_logged: bool,
        unhealthy_warned: bool,
        unarmed_warned: bool,
        prev_aux_high: Option<u16>,
    }

    /// Combined Linux background reader for YunZhuo SBUS/SUBS serial (`DOSO_REMOTE_PORT`, e.g. `/dev/yunzhuo`)
    /// and Linux `/dev/input/js*` joystick with automatic `/dev/input/js0` hotplug discovery.
    pub struct LinuxRemoteInputReader {
        shared: Arc<Mutex<SharedRemoteSlot>>,
        stop_flag: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl LinuxRemoteInputReader {
        pub fn spawn(serial_port: Option<String>, preferred_js_dev: String) -> Self {
            let boot = Instant::now();
            let shared = Arc::new(Mutex::new(SharedRemoteSlot {
                boot,
                yunzhuo_machine: YunZhuoModeStateMachine::new(),
                safety_switch_filter: SbusSafetySwitchFilter::default(),
                yunzhuo_pad: RemotePadState::default(),
                yunzhuo_last_rx: None,
                externally_enabled: false,
                pending_l1: false,
                pending_l2: false,
                pending_r1: false,
                pending_r2: false,
                js_mapper: JoystickPadMapper::new(),
                live_status: YunZhuoLiveStatus::default(),
                receiving_logged: false,
                unhealthy_warned: false,
                unarmed_warned: false,
                prev_aux_high: None,
            }));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let worker_shared = Arc::clone(&shared);
            let worker_stop = Arc::clone(&stop_flag);

            let handle = match thread::Builder::new().name("doso-remote-rx".into()).spawn(
                move || {
                    Self::reader_loop(serial_port, preferred_js_dev, worker_shared, worker_stop);
                },
            ) {
                Ok(h) => Some(h),
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to spawn doso-remote-rx reader thread");
                    None
                }
            };

            Self {
                shared,
                stop_flag,
                handle,
            }
        }

        pub fn live_status(&self) -> YunZhuoLiveStatus {
            self.shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .live_status
                .clone()
        }

        /// Mirrors current HAL motor-enable state into the YunZhuo reader so sticks and L1/L2/R1
        /// work seamlessly when motors are enabled via App gRPC while physical `H` remains low.
        pub fn set_motors_enabled(&self, enabled: bool) {
            let mut guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            if guard.externally_enabled == enabled {
                return;
            }
            guard.externally_enabled = enabled;
            if !enabled && !guard.live_status.h {
                guard.yunzhuo_machine.disarm_directions();
                guard.yunzhuo_pad.lx = 0.0;
                guard.yunzhuo_pad.ly = 0.0;
                guard.yunzhuo_pad.rx = 0.0;
                guard.yunzhuo_pad.ry = 0.0;
                guard.pending_l1 = false;
                guard.pending_l2 = false;
                guard.pending_r1 = false;
                guard.pending_r2 = false;
                guard.unarmed_warned = false;
                guard.live_status.direction_armed = false;
            }
        }

        pub fn sample(&self, now_us: u64) -> RemotePadState {
            let mut expired_age_ms: Option<u64> = None;
            let result = {
                let mut guard = self.shared.lock().unwrap_or_else(|p| p.into_inner());
                let now_inst = Instant::now();
                let rel_us = now_inst.saturating_duration_since(guard.boot).as_micros() as u64;

                if let Some(last_rx) = guard.yunzhuo_last_rx {
                    let age_us = now_inst.saturating_duration_since(last_rx).as_micros() as u64;
                    if age_us <= YUNZHUO_WATCHDOG_TIMEOUT_US && guard.yunzhuo_pad.active {
                        let mut out = guard.yunzhuo_pad;
                        if guard.yunzhuo_machine.ch5_gates_dog_drive() {
                            let scale = guard.yunzhuo_machine.scale_at(rel_us).clamp(0.0, 1.0);
                            if guard.yunzhuo_machine.mode() != super::YunZhuoControlMode::Dog
                                && scale == 0.0
                            {
                                out.lx = 0.0;
                                out.ly = 0.0;
                                out.rx = 0.0;
                                out.ry = 0.0;
                            }
                        }
                        out.l1 = std::mem::replace(&mut guard.pending_l1, false);
                        out.l2 = std::mem::replace(&mut guard.pending_l2, false);
                        out.r1 = std::mem::replace(&mut guard.pending_r1, false);
                        out.r2 = std::mem::replace(&mut guard.pending_r2, false);
                        out.timestamp_us = now_us.saturating_sub(age_us);
                        return out;
                    }
                    expired_age_ms = Some(age_us / 1000);
                    guard.yunzhuo_machine.reset_for_input_loss();
                    guard.safety_switch_filter.reset();
                    guard.yunzhuo_pad = RemotePadState::default();
                    guard.yunzhuo_last_rx = None;
                    guard.pending_l1 = false;
                    guard.pending_l2 = false;
                    guard.pending_r1 = false;
                    guard.pending_r2 = false;
                    guard.receiving_logged = false;
                    guard.unarmed_warned = false;
                    guard.live_status.healthy = false;
                    guard.live_status.direction_armed = false;
                }

                guard.js_mapper.sample(now_us)
            };
            if let Some(age_ms) = expired_age_ms {
                tracing::warn!(
                    age_ms,
                    timeout_ms = YUNZHUO_WATCHDOG_TIMEOUT_US / 1000,
                    "YunZhuo input watchdog expired without healthy frame; resetting input"
                );
            }
            result
        }

        fn configure_yunzhuo_serial(fd: i32, mode: SerialMode) -> std::io::Result<()> {
            unsafe {
                let mut tty: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut tty) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::cfmakeraw(&mut tty);
                tty.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CS8;
                tty.c_cflag &= !(libc::PARODD | libc::CRTSCTS);
                match mode {
                    SerialMode::Subs115200_8N1 => {
                        if libc::cfsetispeed(&mut tty, libc::B115200) != 0
                            || libc::cfsetospeed(&mut tty, libc::B115200) != 0
                        {
                            return Err(std::io::Error::last_os_error());
                        }
                        tty.c_cflag &= !(libc::CSTOPB | libc::PARENB);
                    }
                    SerialMode::Sbus100000_8E2 => {
                        tty.c_cflag |= libc::PARENB | libc::CSTOPB;
                    }
                }
                // With O_NONBLOCK, VMIN=1 ensures an empty TTY buffer returns EAGAIN instead of 0
                // (VMIN=0 causes Linux n_tty read() to return 0 on empty buffer, mimicking EOF).
                tty.c_cc[libc::VMIN] = 1;
                tty.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(fd, libc::TCSANOW, &tty) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if mode == SerialMode::Sbus100000_8E2 {
                    let mut tty2: libc::termios2 = std::mem::zeroed();
                    if libc::ioctl(fd, libc::TCGETS2 as _, &mut tty2) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    tty2.c_cflag &= !libc::CBAUD;
                    tty2.c_cflag |= libc::BOTHER;
                    tty2.c_ispeed = 100_000;
                    tty2.c_ospeed = 100_000;
                    if libc::ioctl(fd, libc::TCSETS2 as _, &tty2) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                libc::tcflush(fd, libc::TCIFLUSH);
                Ok(())
            }
        }

        fn open_yunzhuo_serial(port_path: &str, mode: SerialMode) -> std::io::Result<i32> {
            let c_path = CString::new(port_path).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "serial path contains NUL")
            })?;
            unsafe {
                let fd = libc::open(
                    c_path.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                );
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Err(err) = Self::configure_yunzhuo_serial(fd, mode) {
                    libc::close(fd);
                    return Err(err);
                }
                // Assert DTR matching Dart SerialPortController(dtr: true)
                let dtr_bits: libc::c_int = libc::TIOCM_DTR;
                let _ = libc::ioctl(fd, libc::TIOCMBIS as _, &dtr_bits);
                Ok(fd)
            }
        }

        fn try_open_joystick(preferred: &str) -> (i32, Option<String>) {
            let mut candidates = vec![preferred.to_string()];
            if preferred != "/dev/input/js0" {
                candidates.push("/dev/input/js0".to_string());
            }
            if let Ok(entries) = std::fs::read_dir("/dev/input") {
                let mut extra: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name.starts_with("js") {
                            Some(e.path().to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    })
                    .collect();
                extra.sort();
                for p in extra {
                    if !candidates.contains(&p) {
                        candidates.push(p);
                    }
                }
            }
            for path in candidates {
                if !Path::new(&path).exists() {
                    continue;
                }
                let Ok(c_path) = CString::new(path.as_str()) else {
                    continue;
                };
                let fd = unsafe {
                    libc::open(
                        c_path.as_ptr(),
                        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if fd >= 0 {
                    return (fd, Some(path));
                }
            }
            (-1, None)
        }

        fn close_serial_and_log(
            serial_fd: &mut i32,
            port_label: &str,
            reason: &str,
            shared: &Arc<Mutex<SharedRemoteSlot>>,
        ) {
            if *serial_fd >= 0 {
                unsafe { libc::close(*serial_fd) };
                *serial_fd = -1;
            }
            tracing::warn!(
                port = port_label,
                reason,
                "YunZhuo serial port disconnected; waiting to reopen"
            );
            {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.safety_switch_filter.reset();
                guard.yunzhuo_pad.lx = 0.0;
                guard.yunzhuo_pad.ly = 0.0;
                guard.yunzhuo_pad.rx = 0.0;
                guard.yunzhuo_pad.ry = 0.0;
                guard.pending_l1 = false;
                guard.pending_l2 = false;
                guard.pending_r1 = false;
                guard.pending_r2 = false;
                guard.live_status.serial_open = false;
                guard.live_status.protocol = None;
                guard.live_status.last_error = Some(reason.to_string());
                guard.receiving_logged = false;
            }
        }

        fn reader_loop(
            serial_port: Option<String>,
            preferred_js_dev: String,
            shared: Arc<Mutex<SharedRemoteSlot>>,
            stop: Arc<AtomicBool>,
        ) {
            tracing::info!(
                serial_port = serial_port.as_deref().unwrap_or("none"),
                joystick = %preferred_js_dev,
                "YunZhuo/joystick remote reader started"
            );
            let mut serial_fd: i32 = -1;
            let mut js_fd: i32 = -1;
            let mut preferred_mode = SerialMode::Subs115200_8N1;
            let mut probe = SerialProtocolProbe::new(preferred_mode);
            let mut last_hotplug_scan = Instant::now() - Duration::from_secs(1);
            let mut last_serial_err: Option<String> = None;
            let mut last_serial_rx_on_fd: Option<Instant> = None;
            let mut last_serial_close: Option<Instant> = None;
            let mut usb_eio_tracker =
                UsbEioResetTracker::new(EIO_STREAK_FOR_USB_RESET, USB_RESET_COOLDOWN);

            let mut serial_buf = [0u8; 512];
            let mut js_buf = [0u8; LinuxJsEvent::SIZE * 32];

            while !stop.load(Ordering::Relaxed) {
                if last_hotplug_scan.elapsed() >= Duration::from_millis(500) {
                    last_hotplug_scan = Instant::now();
                    if serial_fd >= 0 {
                        if let Some(ref port) = serial_port {
                            let inode_changed = fd_dev_ino(serial_fd)
                                .is_some_and(|cur_id| path_dev_ino(port) != Some(cur_id));
                            let silent_after_rx = last_serial_rx_on_fd
                                .is_some_and(|t| t.elapsed() >= SERIAL_SILENCE_REOPEN_TIMEOUT);
                            if inode_changed || silent_after_rx {
                                let reason = if inode_changed {
                                    "TTY device node changed/removed"
                                } else {
                                    "serial stream silent >2s after active RX"
                                };
                                last_serial_rx_on_fd = None;
                                last_serial_close = Some(Instant::now());
                                Self::close_serial_and_log(&mut serial_fd, port, reason, &shared);
                            }
                        }
                    }
                    let reopen_ready = last_serial_close
                        .is_none_or(|closed_at| closed_at.elapsed() >= SERIAL_REOPEN_COOLDOWN);
                    if serial_fd < 0 && reopen_ready {
                        if let Some(ref port) = serial_port {
                            if !Path::new(port).exists() {
                                usb_eio_tracker.reset_streak();
                                let msg = format!("{port} not found");
                                if last_serial_err.as_deref() != Some(msg.as_str()) {
                                    tracing::warn!(
                                        port = %port,
                                        "YunZhuo serial device not found; waiting for udev/hotplug"
                                    );
                                    last_serial_err = Some(msg.clone());
                                    {
                                        let mut guard =
                                            shared.lock().unwrap_or_else(|p| p.into_inner());
                                        guard.live_status.serial_open = false;
                                        guard.live_status.last_error = Some(msg);
                                    }
                                }
                            } else {
                                match Self::open_yunzhuo_serial(port, preferred_mode) {
                                    Ok(fd) => {
                                        serial_fd = fd;
                                        last_serial_rx_on_fd = None;
                                        last_serial_close = None;
                                        usb_eio_tracker.reset_streak();
                                        probe.reset_for_mode(preferred_mode);
                                        last_serial_err = None;
                                        tracing::info!(
                                            port = %port,
                                            mode = preferred_mode.label(),
                                            "YunZhuo serial port opened (DTR asserted)"
                                        );
                                        {
                                            let mut guard =
                                                shared.lock().unwrap_or_else(|p| p.into_inner());
                                            guard.live_status.serial_open = true;
                                            guard.live_status.protocol = None;
                                            guard.live_status.last_error = None;
                                            guard.receiving_logged = false;
                                            guard.unhealthy_warned = false;
                                        }
                                    }
                                    Err(err) => {
                                        let errno = err.raw_os_error();
                                        let msg = format!("open failed: {err}");
                                        if last_serial_err.as_deref() != Some(msg.as_str()) {
                                            tracing::warn!(
                                                port = %port,
                                                mode = preferred_mode.label(),
                                                error = %err,
                                                "Failed to open YunZhuo serial port (check dialout permissions or udev rule)"
                                            );
                                            last_serial_err = Some(msg.clone());
                                            {
                                                let mut guard = shared
                                                    .lock()
                                                    .unwrap_or_else(|p| p.into_inner());
                                                guard.live_status.serial_open = false;
                                                guard.live_status.last_error = Some(msg);
                                            }
                                        }
                                        if usb_eio_tracker.record_open_error(errno, Instant::now())
                                        {
                                            match try_usb_reset_tty_device(port) {
                                                Ok(usb_desc) => {
                                                    tracing::warn!(
                                                        port = %port,
                                                        usb = %usb_desc,
                                                        "YunZhuo serial hit consecutive EIO (USB EP0 stall); issued USBDEVFS_RESET for software self-recovery"
                                                    );
                                                    last_serial_err = None;
                                                    let settle_start = Instant::now();
                                                    while !stop.load(Ordering::Relaxed)
                                                        && settle_start.elapsed()
                                                            < POST_USB_RESET_SETTLE
                                                    {
                                                        thread::sleep(Duration::from_millis(25));
                                                    }
                                                }
                                                Err(reset_err) => {
                                                    tracing::warn!(
                                                        port = %port,
                                                        error = %reset_err,
                                                        "YunZhuo USBDEVFS_RESET failed (grant dialout write access on /dev/bus/usb via setup-udev.sh)"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if js_fd < 0 {
                        let (opened_fd, opened_path) = Self::try_open_joystick(&preferred_js_dev);
                        js_fd = opened_fd;
                        if js_fd >= 0 {
                            tracing::info!(
                                device = opened_path.as_deref().unwrap_or(&preferred_js_dev),
                                "Linux joystick connected"
                            );
                            {
                                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                                let rel_us = guard.boot.elapsed().as_micros() as u64;
                                guard.js_mapper.mark_connected(rel_us);
                            }
                        }
                    }
                }

                if serial_fd < 0 && js_fd < 0 {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }

                let mut pfds = [
                    libc::pollfd {
                        fd: serial_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: js_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let _ = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 5) };

                if serial_fd >= 0 {
                    let port_label = serial_port.as_deref().unwrap_or("/dev/yunzhuo");
                    if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        last_serial_rx_on_fd = None;
                        last_serial_close = Some(Instant::now());
                        Self::close_serial_and_log(
                            &mut serial_fd,
                            port_label,
                            "poll hangup/error",
                            &shared,
                        );
                    } else if (pfds[0].revents & libc::POLLIN) != 0 {
                        loop {
                            let n = unsafe {
                                libc::read(
                                    serial_fd,
                                    serial_buf.as_mut_ptr().cast(),
                                    serial_buf.len(),
                                )
                            };
                            if n > 0 {
                                let chunk = &serial_buf[..n as usize];
                                let now_inst = Instant::now();
                                last_serial_rx_on_fd = Some(now_inst);
                                let next_mode =
                                    probe.feed(chunk, now_inst, |channels, flags, proto| {
                                        Self::apply_yunzhuo_channels(
                                            &shared, port_label, proto, now_inst, channels, flags,
                                        );
                                    });
                                if probe.locked {
                                    preferred_mode = probe.mode;
                                }
                                if let Some(target_mode) = next_mode {
                                    if let Err(err) =
                                        Self::configure_yunzhuo_serial(serial_fd, target_mode)
                                    {
                                        preferred_mode = SerialMode::Subs115200_8N1;
                                        last_serial_rx_on_fd = None;
                                        last_serial_close = Some(Instant::now());
                                        Self::close_serial_and_log(
                                            &mut serial_fd,
                                            port_label,
                                            &format!(
                                                "reconfigure {} failed: {err}",
                                                target_mode.label()
                                            ),
                                            &shared,
                                        );
                                        break;
                                    }
                                    preferred_mode = target_mode;
                                }
                            } else if n == 0 {
                                last_serial_rx_on_fd = None;
                                last_serial_close = Some(Instant::now());
                                Self::close_serial_and_log(
                                    &mut serial_fd,
                                    port_label,
                                    "serial EOF",
                                    &shared,
                                );
                                break;
                            } else {
                                let err = std::io::Error::last_os_error();
                                let errno = err.raw_os_error();
                                if errno == Some(libc::EAGAIN)
                                    || errno == Some(libc::EWOULDBLOCK)
                                    || errno == Some(libc::EINTR)
                                {
                                    break;
                                }
                                last_serial_rx_on_fd = None;
                                last_serial_close = Some(Instant::now());
                                Self::close_serial_and_log(
                                    &mut serial_fd,
                                    port_label,
                                    &format!("read error: {err}"),
                                    &shared,
                                );
                                break;
                            }
                        }
                    }
                }

                if js_fd >= 0 {
                    if (pfds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        Self::disconnect_js(&mut js_fd, &shared);
                    } else if (pfds[1].revents & libc::POLLIN) != 0 {
                        loop {
                            let n = unsafe {
                                libc::read(js_fd, js_buf.as_mut_ptr().cast(), js_buf.len())
                            };
                            if n >= LinuxJsEvent::SIZE as isize {
                                let count = (n as usize) / LinuxJsEvent::SIZE;
                                {
                                    let mut guard =
                                        shared.lock().unwrap_or_else(|p| p.into_inner());
                                    let rel_us = guard.boot.elapsed().as_micros() as u64;
                                    for i in 0..count {
                                        let off = i * LinuxJsEvent::SIZE;
                                        let mut raw8 = [0u8; 8];
                                        raw8.copy_from_slice(&js_buf[off..off + 8]);
                                        guard.js_mapper.apply_event(
                                            LinuxJsEvent::from_le_bytes(&raw8),
                                            rel_us,
                                        );
                                    }
                                }
                            } else if n == 0 {
                                Self::disconnect_js(&mut js_fd, &shared);
                                break;
                            } else if n < 0 {
                                let errno = std::io::Error::last_os_error().raw_os_error();
                                if errno == Some(libc::EAGAIN)
                                    || errno == Some(libc::EWOULDBLOCK)
                                    || errno == Some(libc::EINTR)
                                {
                                    break;
                                }
                                Self::disconnect_js(&mut js_fd, &shared);
                                break;
                            } else {
                                break;
                            }
                        }
                    }
                }
            }

            if serial_fd >= 0 {
                unsafe { libc::close(serial_fd) };
            }
            if js_fd >= 0 {
                unsafe { libc::close(js_fd) };
            }
        }

        fn apply_yunzhuo_channels(
            shared: &Arc<Mutex<SharedRemoteSlot>>,
            port_label: &str,
            protocol: YunZhuoWireProtocol,
            now_inst: Instant,
            channels: &[u16; 16],
            flags: u8,
        ) {
            let mut log_glitch = (false, false);
            let mut log_frame_lost = false;
            let mut log_link_active: Option<(bool, GSState, f64, bool)> = None;
            let mut log_unarmed: Option<([f64; 2], f64, f64)> = None;
            let mut log_r1: Option<(u16, bool)> = None;
            let mut log_r2: Option<(u16, bool)> = None;
            let mut log_aux_diff: Option<(u16, u16)> = None;
            let mut log_failsafe = false;
            {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                let rel_us = now_inst.saturating_duration_since(guard.boot).as_micros() as u64;
                let mut yz = YunZhuoState::from_channels(channels, flags);
                let (h_suppressed, red_suppressed) = guard.safety_switch_filter.apply(&mut yz);
                if h_suppressed || red_suppressed {
                    log_glitch = (h_suppressed, red_suppressed);
                }
                guard.live_status.protocol = Some(protocol);
                guard.live_status.frames_rx = guard.live_status.frames_rx.saturating_add(1);
                guard.live_status.healthy = yz.healthy;

                if yz.healthy {
                    if (flags & 0x04) != 0 {
                        log_frame_lost = true;
                    }
                    let externally_enabled = guard.externally_enabled;
                    let control_enabled = yz.h || externally_enabled;
                    let snap =
                        guard
                            .yunzhuo_machine
                            .update_with_enable(&yz, rel_us, externally_enabled);
                    guard.yunzhuo_pad = snap.pad;
                    guard.live_status.h = yz.h;
                    guard.live_status.ch5 = yz.g_s;
                    guard.live_status.knob = yz.knob;
                    guard.live_status.direction_armed = snap.direction_armed;
                    if !guard.receiving_logged || guard.unhealthy_warned {
                        log_link_active = Some((yz.h, yz.g_s, yz.knob, snap.direction_armed));
                        guard.receiving_logged = true;
                        guard.unhealthy_warned = false;
                    }
                    if control_enabled && !snap.direction_armed {
                        let stick_moved = yz.left_stick[0].abs() > 0.10
                            || yz.left_stick[1].abs() > 0.10
                            || yz.right_stick[0].abs() > 0.10
                            || yz.knob.abs() >= 0.02;
                        if stick_moved && !guard.unarmed_warned {
                            log_unarmed = Some((yz.left_stick, yz.right_stick[0], yz.knob));
                            guard.unarmed_warned = true;
                        }
                    } else if snap.direction_armed {
                        guard.unarmed_warned = false;
                    }
                    if (flags & 0x04) == 0 {
                        guard.yunzhuo_last_rx = Some(now_inst);
                    }
                    if snap.standup_triggered {
                        guard.pending_l1 = true;
                    }
                    if snap.sitdown_triggered {
                        guard.pending_l2 = true;
                    }
                    if snap.pad.r1 {
                        guard.pending_r1 = true;
                        log_r1 = Some((yz.raw_channels[14], yz.r1));
                    }
                    if snap.pad.r2 {
                        guard.pending_r2 = true;
                        log_r2 = Some((yz.raw_channels[15], yz.r2));
                    }
                    let mut aux_mask = 0u16;
                    for (idx, &raw) in yz.raw_channels.iter().enumerate().skip(4) {
                        if idx != 13 && raw >= 1362 {
                            aux_mask |= 1u16 << idx;
                        }
                    }
                    if let Some(prev_mask) = guard.prev_aux_high {
                        let diff = prev_mask ^ aux_mask;
                        if diff != 0 {
                            log_aux_diff = Some((diff, aux_mask));
                        }
                    }
                    guard.prev_aux_high = Some(aux_mask);
                } else {
                    // On SBUS hardware failsafe (0x08), zero stick velocities immediately so the
                    // robot never drives blindly, while leaving `yunzhuo_last_rx` untouched so a
                    // transient dip can recover and sustained loss expires at the 500ms watchdog.
                    guard.yunzhuo_pad.lx = 0.0;
                    guard.yunzhuo_pad.ly = 0.0;
                    guard.yunzhuo_pad.rx = 0.0;
                    guard.yunzhuo_pad.ry = 0.0;
                    if !guard.unhealthy_warned {
                        log_failsafe = true;
                        guard.unhealthy_warned = true;
                    }
                }
            }

            // Emit tracing logs strictly outside `shared.lock()` so slow stderr/journald I/O
            // cannot stall the 200Hz RT thread's `sample()` call.
            if log_glitch.0 || log_glitch.1 {
                tracing::warn!(
                    port = port_label,
                    protocol = protocol.as_str(),
                    h_suppressed = log_glitch.0,
                    red_suppressed = log_glitch.1,
                    ch5_h = channels[5],
                    ch12_red = channels[12],
                    "Suppressed transient YunZhuo H/RED glitch (awaiting 3 consecutive frames)"
                );
            }
            if log_frame_lost {
                tracing::debug!(
                    port = port_label,
                    protocol = protocol.as_str(),
                    flags = format_args!("0x{:02x}", flags),
                    "YunZhuo RF frame_lost bit set (keeping link active)"
                );
            }
            if let Some((h, ch5, knob, armed)) = log_link_active {
                tracing::info!(
                    port = port_label,
                    protocol = protocol.as_str(),
                    h,
                    ?ch5,
                    knob = format_args!("{:.3}", knob),
                    armed,
                    "YunZhuo serial link active"
                );
            }
            if let Some((left_stick, rx, knob)) = log_unarmed {
                tracing::warn!(
                    lx = format_args!("{:.3}", left_stick[0]),
                    ly = format_args!("{:.3}", left_stick[1]),
                    rx = format_args!("{:.3}", rx),
                    knob = format_args!("{:.3}", knob),
                    "YunZhuo sticks blocked waiting for neutral center arming (|lx|,|ly|,|knob+0.5*rx| < 0.02)"
                );
            }
            if let Some((ch14, r1)) = log_r1 {
                tracing::info!(ch14, r1, "YunZhuo R1 edge queued");
            }
            if let Some((ch15, r2)) = log_r2 {
                tracing::info!(ch15, r2, "YunZhuo R2 edge queued");
            }
            if let Some((diff, aux_mask)) = log_aux_diff {
                for (idx, &raw) in channels.iter().enumerate().skip(4) {
                    if idx != 13 && (diff & (1u16 << idx)) != 0 {
                        tracing::info!(
                            ch = idx,
                            raw,
                            high = (aux_mask & (1u16 << idx)) != 0,
                            "YunZhuo aux channel toggled"
                        );
                    }
                }
            }
            if log_failsafe {
                tracing::warn!(
                    port = port_label,
                    protocol = protocol.as_str(),
                    flags = format_args!("0x{:02x}", flags),
                    "YunZhuo RF frame failsafe (0x08); zeroing sticks (500ms watchdog active)"
                );
            }
        }

        fn disconnect_js(js_fd: &mut i32, shared: &Arc<Mutex<SharedRemoteSlot>>) {
            if *js_fd >= 0 {
                unsafe { libc::close(*js_fd) };
                *js_fd = -1;
            }
            tracing::warn!("Linux joystick disconnected");
            {
                let mut guard = shared.lock().unwrap_or_else(|p| p.into_inner());
                guard.js_mapper.mark_disconnected();
            }
        }
    }

    impl Drop for LinuxRemoteInputReader {
        fn drop(&mut self) {
            self.stop_flag.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::ffi::CStr;

        #[test]
        fn yunzhuo_serial_vmin1_returns_eagain_instead_of_eof_on_empty_tty() {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0, "posix_openpt failed");
                assert_eq!(libc::grantpt(master), 0, "grantpt failed");
                assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
                let mut name_buf = [0 as libc::c_char; 128];
                assert_eq!(
                    libc::ptsname_r(master, name_buf.as_mut_ptr(), name_buf.len()),
                    0,
                    "ptsname_r failed"
                );
                let slave_path = CStr::from_ptr(name_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned();

                let fd = LinuxRemoteInputReader::open_yunzhuo_serial(
                    &slave_path,
                    SerialMode::Subs115200_8N1,
                )
                .expect("open_yunzhuo_serial failed on PTY");

                let mut tty: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(fd, &mut tty), 0);
                assert_eq!(tty.c_cc[libc::VMIN], 1);
                assert_eq!(tty.c_cc[libc::VTIME], 0);

                let mut buf = [0u8; 32];
                let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
                assert_eq!(n, -1, "empty O_NONBLOCK+VMIN=1 tty must not return 0 (EOF)");
                let errno = std::io::Error::last_os_error().raw_os_error();
                assert!(
                    errno == Some(libc::EAGAIN) || errno == Some(libc::EWOULDBLOCK),
                    "expected EAGAIN/EWOULDBLOCK, got {errno:?}"
                );

                libc::close(fd);
                libc::close(master);
            }
        }

        #[test]
        fn yunzhuo_serial_100k_8e2_configures_pty_termios2() {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0, "posix_openpt failed");
                assert_eq!(libc::grantpt(master), 0, "grantpt failed");
                assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
                let mut name_buf = [0 as libc::c_char; 128];
                assert_eq!(
                    libc::ptsname_r(master, name_buf.as_mut_ptr(), name_buf.len()),
                    0,
                    "ptsname_r failed"
                );
                let slave_path = CStr::from_ptr(name_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned();

                let fd = LinuxRemoteInputReader::open_yunzhuo_serial(
                    &slave_path,
                    SerialMode::Sbus100000_8E2,
                )
                .expect("open_yunzhuo_serial(100k 8E2) failed on PTY");

                let mut tty2: libc::termios2 = std::mem::zeroed();
                assert_eq!(libc::ioctl(fd, libc::TCGETS2 as _, &mut tty2), 0);
                assert_eq!(tty2.c_cflag & libc::CSIZE, libc::CS8, "expected CS8");
                assert_eq!(tty2.c_ispeed, 100_000, "expected c_ispeed=100000");
                assert_eq!(tty2.c_ospeed, 100_000, "expected c_ospeed=100000");
                assert_eq!(tty2.c_cc[libc::VMIN], 1);
                assert_eq!(tty2.c_cc[libc::VTIME], 0);

                libc::close(fd);
                libc::close(master);
            }
        }

        fn build_test_sbus25_frame(
            channels: &[u16; 16],
            flags: u8,
        ) -> [u8; STANDARD_SBUS_FRAME_SIZE] {
            let mut frame = [0u8; STANDARD_SBUS_FRAME_SIZE];
            frame[0] = SUBS_SYNC;
            for (ch_idx, &val) in channels.iter().enumerate() {
                let v = (val & 0x07FF) as u32;
                let bit_offset = ch_idx * 11;
                let byte_offset = 1 + (bit_offset >> 3);
                let shift = bit_offset & 7;
                let mut packed = v << shift;
                frame[byte_offset] |= (packed & 0xFF) as u8;
                packed >>= 8;
                frame[byte_offset + 1] |= (packed & 0xFF) as u8;
                if byte_offset + 2 < 23 {
                    packed >>= 8;
                    frame[byte_offset + 2] |= (packed & 0xFF) as u8;
                }
            }
            frame[23] = flags;
            frame[24] = 0x00;
            frame
        }

        #[test]
        fn serial_protocol_probe_switches_between_subs_and_sbus_on_unmatched_rx() {
            let mut probe = SerialProtocolProbe::new(SerialMode::Subs115200_8N1);
            let t0 = Instant::now();
            let garbage = [0x1Fu8, 0xD2, 0xA3, 0x1E, 0x00];
            let mut frames = Vec::new();

            assert_eq!(
                probe.feed(&garbage, t0, |ch, fl, p| frames.push((*ch, fl, p))),
                None
            );
            assert_eq!(probe.mode, SerialMode::Subs115200_8N1);

            let t1 = t0 + PROBE_SWITCH_TIMEOUT;
            assert_eq!(
                probe.feed(&garbage, t1, |ch, fl, p| frames.push((*ch, fl, p))),
                Some(SerialMode::Sbus100000_8E2)
            );
            assert_eq!(probe.mode, SerialMode::Sbus100000_8E2);
            assert!(!probe.locked);

            let expected = [1024u16; 16];
            let sbus_frame = build_test_sbus25_frame(&expected, 0x00);
            assert_eq!(
                probe.feed(&sbus_frame, t1 + Duration::from_millis(20), |ch, fl, p| {
                    frames.push((*ch, fl, p))
                }),
                None
            );
            assert!(
                !probe.locked,
                "single 25B SBUS frame must not lock before 2 consecutive aligned frames"
            );
            assert!(frames.is_empty());

            assert_eq!(
                probe.feed(&sbus_frame, t1 + Duration::from_millis(34), |ch, fl, p| {
                    frames.push((*ch, fl, p))
                }),
                None
            );
            assert!(probe.locked);
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].0, expected);
            assert_eq!(frames[0].2, YunZhuoWireProtocol::Sbus100k8E2);
            assert_eq!(frames[1].0, expected);
            assert_eq!(frames[1].2, YunZhuoWireProtocol::Sbus100k8E2);

            let t2 = t1 + Duration::from_millis(40);
            assert_eq!(
                probe.feed(&garbage, t2, |ch, fl, p| frames.push((*ch, fl, p))),
                None
            );
            assert_eq!(
                probe.feed(&garbage, t2 + PROBE_SWITCH_TIMEOUT, |ch, fl, p| {
                    frames.push((*ch, fl, p))
                }),
                Some(SerialMode::Subs115200_8N1)
            );
            assert_eq!(probe.mode, SerialMode::Subs115200_8N1);
        }

        #[test]
        fn single_rf_frame_lost_packet_does_not_kill_active_link_before_150ms_watchdog() {
            let t0 = Instant::now();
            let shared = Arc::new(Mutex::new(SharedRemoteSlot {
                boot: t0,
                yunzhuo_machine: YunZhuoModeStateMachine::default(),
                safety_switch_filter: SbusSafetySwitchFilter::default(),
                yunzhuo_pad: RemotePadState::default(),
                yunzhuo_last_rx: None,
                externally_enabled: false,
                pending_l1: false,
                pending_l2: false,
                pending_r1: false,
                pending_r2: false,
                receiving_logged: false,
                unhealthy_warned: false,
                unarmed_warned: false,
                prev_aux_high: None,
                live_status: YunZhuoLiveStatus::default(),
                js_mapper: JoystickPadMapper::new(),
            }));
            let mut ch = [1002u16; 16];
            ch[2] = crate::yunzhuo::SBUS_HIGH; // full forward ly
            ch[5] = crate::yunzhuo::SBUS_HIGH; // H = on

            // Healthy frame activates YunZhuo link with non-zero stick command
            LinuxRemoteInputReader::apply_yunzhuo_channels(
                &shared,
                "/dev/yunzhuo",
                YunZhuoWireProtocol::Subs35,
                t0 + Duration::from_millis(20),
                &ch,
                0x00,
            );
            {
                let g = shared.lock().unwrap();
                assert!(g.yunzhuo_pad.active);
                assert!(g.yunzhuo_pad.ly.abs() > 0.5);
                assert_eq!(g.yunzhuo_pad.h_enabled, Some(true));
                assert_eq!(g.yunzhuo_last_rx, Some(t0 + Duration::from_millis(20)));
            }

            // Single 2.4GHz RF frame_lost (0x04) packet keeps link active WITHOUT refreshing yunzhuo_last_rx
            LinuxRemoteInputReader::apply_yunzhuo_channels(
                &shared,
                "/dev/yunzhuo",
                YunZhuoWireProtocol::Subs35,
                t0 + Duration::from_millis(34),
                &ch,
                0x04,
            );
            {
                let g = shared.lock().unwrap();
                assert!(
                    g.yunzhuo_pad.active,
                    "single frame_lost packet must keep active link healthy"
                );
                assert_eq!(
                    g.yunzhuo_last_rx,
                    Some(t0 + Duration::from_millis(20)),
                    "frame_lost (0x04) must NOT extend yunzhuo_last_rx watchdog timestamp"
                );
            }

            // Failsafe (0x08) packet zeroes stick velocities immediately without advancing or wiping yunzhuo_last_rx
            LinuxRemoteInputReader::apply_yunzhuo_channels(
                &shared,
                "/dev/yunzhuo",
                YunZhuoWireProtocol::Subs35,
                t0 + Duration::from_millis(54),
                &ch,
                0x08,
            );
            {
                let g = shared.lock().unwrap();
                assert!(
                    g.yunzhuo_pad.active,
                    "single failsafe packet must not immediately drop active link"
                );
                assert_eq!(g.yunzhuo_pad.lx, 0.0);
                assert_eq!(g.yunzhuo_pad.ly, 0.0);
                assert_eq!(g.yunzhuo_pad.rx, 0.0);
                assert_eq!(g.yunzhuo_pad.ry, 0.0);
                assert_eq!(
                    g.yunzhuo_last_rx,
                    Some(t0 + Duration::from_millis(20)),
                    "failsafe frame must neither advance nor wipe yunzhuo_last_rx"
                );
            }
        }

        #[test]
        fn sbus_reader_filters_1_to_2_frame_h_and_red_glitches_and_confirms_on_3rd() {
            let t0 = Instant::now();
            let shared = Arc::new(Mutex::new(SharedRemoteSlot {
                boot: t0,
                yunzhuo_machine: YunZhuoModeStateMachine::default(),
                safety_switch_filter: SbusSafetySwitchFilter::default(),
                yunzhuo_pad: RemotePadState::default(),
                yunzhuo_last_rx: None,
                externally_enabled: false,
                pending_l1: false,
                pending_l2: false,
                pending_r1: false,
                pending_r2: false,
                receiving_logged: false,
                unhealthy_warned: false,
                unarmed_warned: false,
                prev_aux_high: None,
                live_status: YunZhuoLiveStatus::default(),
                js_mapper: JoystickPadMapper::new(),
            }));
            let mut ch_on = [1002u16; 16];
            ch_on[5] = crate::yunzhuo::SBUS_HIGH; // H = true
            ch_on[12] = crate::yunzhuo::SBUS_LOW; // RED = false

            LinuxRemoteInputReader::apply_yunzhuo_channels(
                &shared,
                "/dev/yunzhuo",
                YunZhuoWireProtocol::Sbus100k8E2,
                t0 + Duration::from_millis(14),
                &ch_on,
                0x00,
            );
            assert_eq!(shared.lock().unwrap().yunzhuo_pad.h_enabled, Some(true));
            assert!(!shared.lock().unwrap().yunzhuo_pad.damp_btn);

            // 2 corrupted frames with H=false and RED=true must be suppressed!
            let mut ch_glitch = ch_on;
            ch_glitch[5] = crate::yunzhuo::SBUS_LOW;
            ch_glitch[12] = crate::yunzhuo::SBUS_HIGH;
            for step in 1..=2u64 {
                LinuxRemoteInputReader::apply_yunzhuo_channels(
                    &shared,
                    "/dev/yunzhuo",
                    YunZhuoWireProtocol::Sbus100k8E2,
                    t0 + Duration::from_millis(14 * (step + 1)),
                    &ch_glitch,
                    0x00,
                );
                let g = shared.lock().unwrap();
                assert_eq!(
                    g.yunzhuo_pad.h_enabled,
                    Some(true),
                    "glitch frame {step} must NOT drop H"
                );
                assert!(
                    !g.yunzhuo_pad.damp_btn,
                    "glitch frame {step} must NOT fire RED E-stop"
                );
            }

            // 3rd consecutive genuine frame confirms both H=false and RED=true!
            LinuxRemoteInputReader::apply_yunzhuo_channels(
                &shared,
                "/dev/yunzhuo",
                YunZhuoWireProtocol::Sbus100k8E2,
                t0 + Duration::from_millis(56),
                &ch_glitch,
                0x00,
            );
            {
                let g = shared.lock().unwrap();
                assert_eq!(g.yunzhuo_pad.h_enabled, Some(false));
                assert!(g.yunzhuo_pad.damp_btn);
            }
        }

        #[test]
        fn usb_eio_reset_tracker_requires_streak_and_respects_cooldown() {
            let t0 = Instant::now();
            let mut tracker = UsbEioResetTracker::new(3, Duration::from_secs(8));

            assert!(!tracker.record_open_error(Some(libc::EIO), t0));
            assert!(!tracker.record_open_error(Some(libc::EIO), t0 + Duration::from_millis(500)));
            assert!(
                tracker.record_open_error(Some(libc::EIO), t0 + Duration::from_secs(1)),
                "3rd consecutive EIO must trigger USBDEVFS_RESET"
            );

            // Within 8s cooldown, even 3 more EIOs must not spam resets.
            for step in 1..=4 {
                assert!(!tracker.record_open_error(
                    Some(libc::EIO),
                    t0 + Duration::from_secs(1) + Duration::from_millis(step * 500)
                ));
            }

            // Non-stall error (e.g. ENOENT / EACCES) resets the streak.
            assert!(!tracker.record_open_error(Some(libc::ENOENT), t0 + Duration::from_secs(10)));
            assert!(!tracker.record_open_error(Some(libc::EIO), t0 + Duration::from_secs(11)));
            assert!(!tracker.record_open_error(Some(libc::EIO), t0 + Duration::from_secs(12)));
            assert!(
                tracker.record_open_error(Some(libc::EIO), t0 + Duration::from_secs(13)),
                "after cooldown + fresh 3-EIO streak, reset fires again"
            );
        }

        #[test]
        fn find_usb_bus_dev_in_sysfs_walks_up_and_skips_root_hubs() {
            let unique = format!(
                "doso_sysfs_test_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let root = std::env::temp_dir().join(unique);
            let iface = root.join("usb1/1-2/1-2.1/1-2.1:1.0/ttyUSB1");
            let dev = root.join("usb1/1-2/1-2.1");
            let root_hub = root.join("usb1");
            std::fs::create_dir_all(&iface).unwrap();

            // Root hub (1d6b:0002) must be rejected when leaf device has no busnum/devnum yet.
            std::fs::write(root_hub.join("busnum"), "1\n").unwrap();
            std::fs::write(root_hub.join("devnum"), "1\n").unwrap();
            std::fs::write(root_hub.join("idVendor"), "1d6b\n").unwrap();
            std::fs::write(root_hub.join("idProduct"), "0002\n").unwrap();
            assert_eq!(find_usb_bus_dev_in_sysfs(&iface), None);

            // Leaf CH340 device (1a86:7523) on bus 1, dev 16 resolves cleanly.
            std::fs::write(dev.join("busnum"), "1\n").unwrap();
            std::fs::write(dev.join("devnum"), "16\n").unwrap();
            std::fs::write(dev.join("idVendor"), "1a86\n").unwrap();
            std::fs::write(dev.join("idProduct"), "7523\n").unwrap();
            let resolved = find_usb_bus_dev_in_sysfs(&iface).expect("CH340 sysfs node");
            assert_eq!(resolved.busnum, 1);
            assert_eq!(resolved.devnum, 16);
            assert_eq!(resolved.vendor, "1a86");
            assert_eq!(resolved.product, "7523");
            assert_eq!(resolved.dev_node_path(), "/dev/bus/usb/001/016");

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_reader::{LinuxRemoteInputReader, YunZhuoLiveStatus};
