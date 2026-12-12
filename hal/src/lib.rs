pub mod bench;
pub mod hipnuc;
pub mod remote_input;
pub mod replay;
pub mod robostride;
pub mod serial_imu;
pub mod socketcan;
pub mod traits;
pub mod yunzhuo;

pub use bench::*;
pub use remote_input::{
    shape_signed_command, GSState, JoystickPadMapper, LinuxJsEvent, SbusSafetySwitchFilter,
    YunZhuoControlMode, YunZhuoModeSnapshot, YunZhuoModeStateMachine, YunZhuoState, JS_EVENT_AXIS,
    JS_EVENT_BUTTON, JS_EVENT_INIT, YUNZHUO_SAFETY_SWITCH_CONFIRM_FRAMES,
};
#[cfg(target_os = "linux")]
pub use remote_input::{LinuxRemoteInputReader, YunZhuoLiveStatus};
pub use replay::*;
#[cfg(target_os = "linux")]
pub use serial_imu::SerialImuReader;
pub use serial_imu::{
    parse_imu_baud, resolve_imu_baud_from_env, ImuSerialState, DEFAULT_IMU_BAUD,
    IMU_STALE_TIMEOUT_US,
};
pub use socketcan::{
    build_all_set_zero_frames, build_can_startup_frames, build_leg_set_zero_frames,
    partition_mit_cmd_by_leg, BenchCanBus, BenchMotorNode, LegCanBatch, MaintenanceFrameBuf,
    RawCanBus, SocketCanCore, MAX_MAINTENANCE_FRAMES_PER_TICK, MOTORS_PER_LEG,
    MOTOR_CAN_TIMEOUT_US, OV_FRESH_VBUS_MAX_AGE_US, OV_RECOVERY_FRESH_VBUS_MAX_AGE_US,
    OV_RECOVERY_TIMEOUT_US, OV_REENABLE_VBUS_GATE_V, OV_SUSTAINED_HIGH_VBUS_ABORT_US,
    RX_MMSG_BATCH, TYPE21_FAULT_HOLD_US, VBUS_HIGH_POLL_THRESHOLD_V, VBUS_LOW_POLL_INTERVAL_US,
    VBUS_LOW_POLL_THRESHOLD_V, VBUS_POLL_INTERVAL_US, WHEEL_CAN_TIMEOUT_US,
};
#[cfg(target_os = "linux")]
pub use socketcan::{SocketCanHal, SocketCanRawBus};
pub use traits::*;
pub use yunzhuo::{YunZhuoStreamDecoder, YunZhuoWireProtocol};
