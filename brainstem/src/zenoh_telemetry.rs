//! Direct 200Hz Zenoh Express/Drop/SHM telemetry broadcaster for `doso-brainstem`.
//!
//! Runs on the async Tokio runtime (never blocking the `SCHED_FIFO` 200Hz RT loop) and publishes
//! pure unframed `doso.v1.ImuSample` and `doso.v1.JointSample` Protobuf payloads directly onto
//! `{prefix}/obs/imu` and `{prefix}/obs/joints`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use doso_core::{ProprioFrame, NUM_JOINTS};
use doso_sdk::rpc as doso;
use doso_zenoh::ZenohTelemetryPublisher;
use tokio::sync::oneshot;

use crate::brainstem_grpc::SharedBrain;

fn elapsed_duration(monotonic_us: u64) -> prost_types::Duration {
    prost_types::Duration {
        seconds: (monotonic_us / 1_000_000) as i64,
        nanos: ((monotonic_us % 1_000_000) * 1_000) as i32,
    }
}

pub fn proprio_to_imu_sample(p: &ProprioFrame) -> doso::ImuSample {
    doso::ImuSample {
        angular_velocity_rad_s: Some(doso::Vector3 {
            x: p.imu.gyro_rad_s[0],
            y: p.imu.gyro_rad_s[1],
            z: p.imu.gyro_rad_s[2],
        }),
        orientation_world_to_body: Some(doso::Quaternion {
            w: p.imu.quat_wxyz[0],
            x: p.imu.quat_wxyz[1],
            y: p.imu.quat_wxyz[2],
            z: p.imu.quat_wxyz[3],
        }),
        linear_acceleration_m_s2: Some(doso::Vector3 {
            x: p.imu.accel_m_s2[0],
            y: p.imu.accel_m_s2[1],
            z: p.imu.accel_m_s2[2],
        }),
        source_elapsed: Some(elapsed_duration(p.monotonic_us)),
    }
}

pub fn proprio_to_joint_sample(p: &ProprioFrame) -> doso::JointSample {
    let mut joints = Vec::with_capacity(NUM_JOINTS);
    for (i, j) in p.joints.iter().enumerate() {
        joints.push(doso::JointState {
            id: i as u32,
            position_rad: j.q,
            velocity_rad_s: j.dq,
            torque_nm: j.tau,
            status_code: u32::from(j.status_code),
        });
    }
    doso::JointSample {
        joints,
        source_elapsed: Some(elapsed_duration(p.monotonic_us)),
    }
}

/// Spawn an async 200Hz telemetry broadcaster pushing raw Protobuf `ImuSample` and `JointSample`
/// directly onto `{prefix}/obs/imu` and `{prefix}/obs/joints` via `Priority::RealTime + Drop + Express`.
pub async fn spawn_zenoh_telemetry_broadcaster(
    shared: Arc<SharedBrain>,
    session: &doso_zenoh::zenoh::Session,
    prefix: &str,
    period: Duration,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<tokio::task::JoinHandle<()>> {
    let publisher = ZenohTelemetryPublisher::declare(session, prefix).await?;
    let handle = tokio::spawn(async move {
        let mut ticks = tokio::time::interval(period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_seq: Option<u64> = None;
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                _ = ticks.tick() => {
                    let proprio = {
                        let guard = shared
                            .engine
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *guard.latest_proprio()
                    };
                    if last_seq == Some(proprio.sequence) && proprio.sequence > 0 {
                        continue;
                    }
                    last_seq = Some(proprio.sequence);
                    let imu = proprio_to_imu_sample(&proprio);
                    let joints = proprio_to_joint_sample(&proprio);
                    let _ = publisher.publish_imu(&imu).await;
                    let _ = publisher.publish_joints(&joints).await;
                }
            }
        }
    });
    Ok(handle)
}
