use anyhow::Result;
use doso_core::{LegId, MitCmd16, ProprioFrame, RemotePadState};

use crate::robostride::RawCanFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanBusFrame {
    pub leg: LegId,
    pub frame: RawCanFrame,
}

#[derive(Debug, Clone, Default)]
pub struct HalDiagnostics {
    pub backend_name: &'static str,
    pub tx_enabled: bool,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub tx_dropped: u64,
}

/// Strictly decoupled hardware interface. Neither `doso-brain` nor `doso-policy` ever sees CAN/serial FDs.
pub trait HalBackend: Send {
    fn name(&self) -> &'static str;

    /// Read latest proprioception snapshot (`ImuState` + 16 `JointFeedback`). Zero heap allocation.
    fn sample_proprio(&mut self, now_us: u64) -> ProprioFrame;

    /// Read latest physical remote state (if present).
    fn sample_remote(&mut self, now_us: u64) -> RemotePadState;

    /// Toggle hardware transmission gate (false = 100% read-only shadow listener mode on real dog!).
    fn set_tx_enabled(&mut self, enabled: bool);

    fn tx_enabled(&self) -> bool;

    fn enable_motors(&mut self) -> Result<()>;

    fn disable_motors(&mut self, clear_errors: bool) -> Result<()>;

    /// Send 16-joint MIT targets (only invoked by `doso-safety::SafetyGate`!).
    fn send_mit_verified(&mut self, cmd: &MitCmd16) -> Result<()>;

    fn calibrate_set_zero(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("set_zero unsupported on this backend")
    }

    fn motor_disable_confirmed(&self) -> bool {
        true
    }

    /// Toggle high-cadence DC bus voltage sweeps (enabled only during jump execution or OV recovery).
    fn set_vbus_high_rate(&mut self, _enabled: bool) {}

    /// Initiates a non-blocking, single-joint online `overVoltage` clear + re-enable sequence
    /// (`Type-4 clear_errors=1` immediately, followed by `set_run_mode(Control)` + `Type-3 enable`
    /// after fresh Vbus drops below 62.5V) without disturbing the other 15 joints.
    /// Returns `Ok(true)` if the backend supports and queued online recovery for `flat_idx`.
    fn recover_overvoltage_joint(&mut self, _flat_idx: usize, _now_us: u64) -> Result<bool> {
        Ok(false)
    }

    /// Initiates bounded online recovery for a joint that silently dropped to `status_code == 0`
    /// with zero fault/error bits (possible dropped `Type-21` overVoltage or transient `canTimeout`).
    fn recover_silent_disable_joint(&mut self, flat_idx: usize, now_us: u64) -> Result<bool> {
        self.recover_overvoltage_joint(flat_idx, now_us)
    }

    /// Bitmask of joints currently mid online `overVoltage` recovery (waiting for Vbus drop or `status_code == 2` confirm).
    fn ov_recovery_active_mask(&self) -> u16 {
        0
    }

    /// Bitmask of joints whose online `overVoltage` recovery failed or timed out without confirming `status_code == 2` (clears on read).
    fn take_ov_recovery_failed_mask(&mut self) -> u16 {
        0
    }

    fn diagnostics(&self) -> HalDiagnostics;
}
