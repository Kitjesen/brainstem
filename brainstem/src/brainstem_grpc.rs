use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use doso_brain::{
    BodyHeightState, BrainEngine, BrainStatusSnapshot, HistoryFrameSnapshot, SpeedLimitSnapshot,
    SpeedMode, MAX_SPEED_SCALE, MIN_SPEED_SCALE,
};
use doso_core::{
    BodyTransitionKind, ControlOwner, FsmState, ImuState, JointFeedback, MitCmd16, MitTarget,
    ProprioFrame, WalkCommand, NUM_JOINTS,
};
use doso_sdk::internal::motion_board::rpc;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt as _;
use tonic::{Request, Response, Status};

/// Thread-safe snapshot container for 200Hz proprioception frames without unsafe memory access.
pub struct ProprioSnapshotRing {
    latest: Mutex<Option<ProprioFrame>>,
}

impl ProprioSnapshotRing {
    pub fn new(_initial: ProprioFrame) -> Self {
        Self {
            latest: Mutex::new(None),
        }
    }

    pub fn publish(&self, frame: ProprioFrame) {
        let mut guard = self.latest.lock().unwrap_or_else(|p| p.into_inner());
        *guard = Some(frame);
    }

    pub fn read_latest(&self) -> Option<ProprioFrame> {
        let guard = self.latest.lock().unwrap_or_else(|p| p.into_inner());
        *guard
    }
}

pub const SPEED_SCALE_HEADER: &str = "x-doso-speed-scale";
pub const NORMAL_VX_MAX_HEADER: &str = "x-doso-normal-vx-max";
pub const HIGH_VX_MAX_HEADER: &str = "x-doso-high-vx-max";
pub const EFFECTIVE_VX_MAX_HEADER: &str = "x-doso-effective-vx-max";
pub const EFFECTIVE_VY_MAX_HEADER: &str = "x-doso-effective-vy-max";
pub const EFFECTIVE_YAW_MAX_HEADER: &str = "x-doso-effective-yaw-max";

fn attach_speed_limit_headers(
    meta: &mut tonic::metadata::MetadataMap,
    snap: SpeedLimitSnapshot,
) {
    let entries = [
        (SPEED_SCALE_HEADER, snap.scale),
        (NORMAL_VX_MAX_HEADER, snap.normal_vx_max),
        (HIGH_VX_MAX_HEADER, snap.high_vx_max),
        (EFFECTIVE_VX_MAX_HEADER, snap.effective_vx_max),
        (EFFECTIVE_VY_MAX_HEADER, snap.effective_vy_max),
        (EFFECTIVE_YAW_MAX_HEADER, snap.effective_yaw_max),
    ];
    for (key, value) in entries {
        if value.is_finite() {
            if let Ok(val) = format!("{value:.4}").parse::<tonic::metadata::MetadataValue<_>>() {
                meta.insert(key, val);
            }
        }
    }
}

fn parse_speed_scale_header(
    meta: &tonic::metadata::MetadataMap,
) -> std::result::Result<Option<f64>, Status> {
    let Some(raw) = meta.get(SPEED_SCALE_HEADER) else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .map_err(|_| Status::invalid_argument("Invalid x-doso-speed-scale header encoding"))?
        .trim();
    let parsed: f64 = text
        .parse()
        .map_err(|_| Status::invalid_argument(format!("Invalid x-doso-speed-scale '{text}'")))?;
    if !parsed.is_finite()
        || parsed < MIN_SPEED_SCALE - 1e-4
        || parsed > MAX_SPEED_SCALE + 1e-4
    {
        return Err(Status::invalid_argument(format!(
            "x-doso-speed-scale {parsed} out of range [{MIN_SPEED_SCALE}, {MAX_SPEED_SCALE}]"
        )));
    }
    Ok(Some(parsed.clamp(MIN_SPEED_SCALE, MAX_SPEED_SCALE)))
}

#[derive(Debug, Clone)]
pub struct CachedReadState {
    pub generation: u64,
    pub status: BrainStatusSnapshot,
    pub speed_limit: SpeedLimitSnapshot,
    pub body_height: BodyHeightState,
}

pub struct SharedBrain {
    pub engine: Mutex<BrainEngine>,
    pub boot_instant: Instant,
    proprio_ring: ProprioSnapshotRing,
    read_cache: RwLock<CachedReadState>,
    read_cache_gen: AtomicU64,
    last_rt_tick_us: AtomicU64,
    deferred_ov_reported_mask: AtomicU16,
    rt_started: AtomicBool,
    rt_exited: AtomicBool,
    shutting_down: AtomicBool,
}

impl SharedBrain {
    pub fn new(engine: BrainEngine) -> Self {
        let initial = *engine.latest_proprio();
        let initial_cache = CachedReadState {
            generation: 0,
            status: engine.status_snapshot(0),
            speed_limit: engine.speed_limit_snapshot(),
            body_height: engine.body_height_status(),
        };
        Self {
            engine: Mutex::new(engine),
            boot_instant: Instant::now(),
            proprio_ring: ProprioSnapshotRing::new(initial),
            read_cache: RwLock::new(initial_cache),
            read_cache_gen: AtomicU64::new(0),
            last_rt_tick_us: AtomicU64::new(0),
            deferred_ov_reported_mask: AtomicU16::new(0),
            rt_started: AtomicBool::new(false),
            rt_exited: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub fn next_read_cache_gen(&self) -> u64 {
        self.read_cache_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn update_read_cache_if_newer(
        &self,
        generation: u64,
        status: BrainStatusSnapshot,
        speed_limit: SpeedLimitSnapshot,
        body_height: BodyHeightState,
    ) {
        let mut guard = self.read_cache.write().unwrap_or_else(|p| p.into_inner());
        if generation >= guard.generation {
            *guard = CachedReadState {
                generation,
                status,
                speed_limit,
                body_height,
            };
        }
    }

    pub fn update_read_cache(
        &self,
        status: BrainStatusSnapshot,
        speed_limit: SpeedLimitSnapshot,
        body_height: BodyHeightState,
    ) {
        let generation = self.next_read_cache_gen();
        self.update_read_cache_if_newer(generation, status, speed_limit, body_height);
    }

    pub fn publish_read_cache_from_guard(&self, guard: &BrainEngine, now_us: u64) {
        let generation = self.next_read_cache_gen();
        self.update_read_cache_if_newer(
            generation,
            guard.status_snapshot(now_us),
            guard.speed_limit_snapshot(),
            guard.body_height_status(),
        );
    }

    pub fn read_status_lockfree(&self, now_us: u64) -> BrainStatusSnapshot {
        let mut st = self
            .read_cache
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .status
            .clone();
        if matches!(st.source_owner, ControlOwner::Grpc | ControlOwner::Yunzhuo) {
            if now_us < st.grpc_lease_expires_us {
                st.grpc_lease_active = st.source_owner == ControlOwner::Grpc;
                st.lease_remaining_ms =
                    ((st.grpc_lease_expires_us - now_us) / 1_000).min(u32::MAX as u64) as u32;
            } else {
                st.grpc_lease_active = false;
                st.lease_remaining_ms = 0;
                st.source_owner = ControlOwner::None;
                st.source_owner_id.clear();
                st.last_accepted_sequence = 0;
            }
        }
        st
    }

    pub fn read_speed_limit_lockfree(&self) -> SpeedLimitSnapshot {
        self.read_cache
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .speed_limit
    }

    pub fn read_speed_mode_lockfree(&self) -> SpeedMode {
        self.read_speed_limit_lockfree().mode
    }

    pub fn read_body_height_lockfree(&self) -> BodyHeightState {
        self.read_cache
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .body_height
    }

    pub fn now_us(&self) -> u64 {
        self.boot_instant.elapsed().as_micros() as u64
    }

    pub fn lock_engine(&self) -> std::sync::MutexGuard<'_, BrainEngine> {
        self.engine.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn publish_proprio(&self, frame: ProprioFrame) {
        self.proprio_ring.publish(frame);
    }

    pub fn publish_deferred_overvoltage_mask(&self, mask: u16) {
        self.deferred_ov_reported_mask
            .store(mask, Ordering::Release);
    }

    pub fn deferred_overvoltage_reported_mask(&self) -> u16 {
        self.deferred_ov_reported_mask.load(Ordering::Acquire)
    }

    pub fn latest_proprio_nonblocking(&self) -> Option<ProprioFrame> {
        self.proprio_ring.read_latest()
    }

    pub fn latest_proprio_lockfree(&self) -> ProprioFrame {
        if let Some(snap) = self.proprio_ring.read_latest() {
            if snap.sequence > 0 {
                return snap;
            }
        }
        *self.lock_engine().latest_proprio()
    }

    pub fn mark_rt_tick(&self, now_us: u64) {
        self.last_rt_tick_us.store(now_us, Ordering::Release);
        self.rt_started.store(true, Ordering::Release);
    }

    pub fn mark_rt_exited(&self) {
        self.rt_exited.store(true, Ordering::Release);
    }

    pub fn is_rt_exited(&self) -> bool {
        self.rt_exited.load(Ordering::Acquire)
    }

    pub fn is_rt_alive(&self, max_stale_us: u64) -> bool {
        if self.rt_exited.load(Ordering::Acquire) {
            return false;
        }
        if !self.rt_started.load(Ordering::Acquire) {
            return true;
        }
        let last = self.last_rt_tick_us.load(Ordering::Acquire);
        self.now_us().saturating_sub(last) <= max_stale_us
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }
}

pub struct BrainstemGrpcServer {
    pub shared: Arc<SharedBrain>,
}

type RpcStream<T> = ReceiverStream<std::result::Result<T, Status>>;

fn map_cms_kind(state: FsmState) -> i32 {
    match state {
        FsmState::Grounded => rpc::CmsStateKind::Grounded as i32,
        FsmState::Standing => rpc::CmsStateKind::Standing as i32,
        FsmState::Walking => rpc::CmsStateKind::Walking as i32,
        FsmState::Damping => rpc::CmsStateKind::Damping as i32,
        FsmState::Transitioning | FsmState::Recovery | FsmState::External => {
            rpc::CmsStateKind::Transitioning as i32
        }
    }
}

fn control_status_from_snapshot(st: BrainStatusSnapshot, last_decision: i32) -> rpc::ControlStatus {
    rpc::ControlStatus {
        fsm: Some(rpc::CmsState {
            kind: map_cms_kind(st.fsm_state),
            transition: st.transition as i32,
            gesture_name: st.gesture_name,
        }),
        motor_output_enabled: st.motor_output_enabled,
        owner: st.source_owner as i32,
        critical_motor_fault: st.critical_motor_fault,
        grpc_lease_active: st.grpc_lease_active,
        lease_remaining_ms: st.lease_remaining_ms,
        last_accepted_sequence: st.last_accepted_sequence,
        last_decision,
        ready_for_walk: st.fsm_state == FsmState::Standing
            || st.fsm_state == FsmState::Walking
            || (st.fsm_state == FsmState::Transitioning
                && st.transition == BodyTransitionKind::Gesture),
        owner_id: st.source_owner_id,
        accepted_count: st.accepted_count,
        rejected_count: st.rejected_count,
    }
}

fn control_status_from_guard(
    guard: &BrainEngine,
    now_us: u64,
    last_decision: i32,
) -> rpc::ControlStatus {
    control_status_from_snapshot(guard.status_snapshot(now_us), last_decision)
}

fn build_control_status(shared: &SharedBrain) -> rpc::ControlStatus {
    let now = shared.now_us();
    control_status_from_snapshot(
        shared.read_status_lockfree(now),
        rpc::CommandRejectReason::None as i32,
    )
}

fn history_to_rpc(h: &HistoryFrameSnapshot, st: &BrainStatusSnapshot) -> rpc::History {
    let cmd_data = if st.fsm_state == FsmState::Damping {
        rpc::command::Data::Damp(())
    } else if st.transition == BodyTransitionKind::StandUp {
        rpc::command::Data::StandUp(())
    } else if st.transition == BodyTransitionKind::SitDown {
        rpc::command::Data::SitDown(())
    } else if st.fsm_state == FsmState::Walking || !h.walk_cmd.is_zero() {
        rpc::command::Data::Walk(rpc::Vector3 {
            x: h.walk_cmd.vx,
            y: h.walk_cmd.vy,
            z: h.walk_cmd.yaw,
        })
    } else {
        rpc::command::Data::Idle(())
    };
    let secs = (h.monotonic_us / 1_000_000) as i64;
    let nanos = ((h.monotonic_us % 1_000_000) * 1_000) as i32;
    rpc::History {
        gyroscope: Some(rpc::Vector3 {
            x: h.gyro_rad_s[0],
            y: h.gyro_rad_s[1],
            z: h.gyro_rad_s[2],
        }),
        projected_gravity: Some(rpc::Vector3 {
            x: h.projected_gravity[0],
            y: h.projected_gravity[1],
            z: h.projected_gravity[2],
        }),
        command: Some(rpc::Command {
            data: Some(cmd_data),
        }),
        joint_position: Some(rpc::Matrix4 {
            values: h.joint_pos.0.to_vec(),
        }),
        joint_velocity: Some(rpc::Matrix4 {
            values: h.joint_vel.0.to_vec(),
        }),
        action: Some(rpc::Matrix4 {
            values: h.action.0.to_vec(),
        }),
        next_action: Some(rpc::Matrix4 {
            values: h.next_action.0.to_vec(),
        }),
        timestamp: Some(prost_types::Duration {
            seconds: secs,
            nanos,
        }),
        kp: Some(rpc::Matrix4 {
            values: h.kp.0.to_vec(),
        }),
        kd: Some(rpc::Matrix4 {
            values: h.kd.0.to_vec(),
        }),
        observation: h.observation.clone(),
    }
}

fn build_profile_info(guard: &BrainEngine) -> rpc::ProfileInfo {
    let available = guard.policies.locomotion_names();
    let current = guard.policies.active_name().to_string();
    let mut descriptions = Vec::with_capacity(available.len());
    let mut current_description = String::new();
    for name in &available {
        let desc = guard
            .policies
            .get(name)
            .map(|p| p.graph.manifest().description.clone())
            .unwrap_or_default();
        if name == &current {
            current_description = desc.clone();
        }
        descriptions.push(desc);
    }

    let mut caps = Vec::new();
    let mut active_mode_id = current.clone();
    let mut sorted_slots: Vec<(&String, &String)> = guard.policies.slots().iter().collect();
    sorted_slots.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut active_mode_matched = false;
    for (slot, target) in sorted_slots {
        let Some(pkg) = guard.policies.get(target) else {
            continue;
        };
        if pkg.graph.manifest().kind != doso_policy::PolicyKind::Locomotion {
            continue;
        }
        if !active_mode_matched && target == &current {
            active_mode_id = slot.clone();
            active_mode_matched = true;
        }
        let bh = pkg
            .graph
            .manifest()
            .capabilities
            .body_height
            .as_ref()
            .map(|b| rpc::BodyHeightCapability {
                default_height_m: b.default_m,
                min_height_m: b.min_m,
                max_height_m: b.max_m,
                rate_mps: b.rate_mps,
            });
        let kind = if bh.is_some() {
            rpc::RobotModeKind::BodyHeightProfile as i32
        } else {
            rpc::RobotModeKind::LocomotionProfile as i32
        };
        caps.push(rpc::RobotModeCapability {
            id: slot.clone(),
            kind,
            availability: rpc::RobotModeAvailability::Available as i32,
            profile_id: target.clone(),
            unavailable_reason: String::new(),
            body_height: bh,
        });
    }

    if guard.recovery.policy_name().is_some() {
        let rec = guard.recovery_status();
        caps.push(rpc::RobotModeCapability {
            id: "recovery".into(),
            kind: rpc::RobotModeKind::RecoveryAction as i32,
            availability: rec.availability,
            profile_id: String::new(),
            unavailable_reason: rec.unavailable_reason,
            body_height: None,
        });
    }

    rpc::ProfileInfo {
        current,
        available,
        descriptions,
        current_description,
        mode_capabilities: caps,
        active_mode_id,
    }
}

#[tonic::async_trait]
impl rpc::robot_control_server::RobotControl for BrainstemGrpcServer {
    type ListenHistoryStream = RpcStream<rpc::History>;
    type ListenCmsStateStream = RpcStream<rpc::CmsState>;
    type ListenImuStream = RpcStream<rpc::Imu>;
    type ListenJointStream = RpcStream<rpc::Joint>;

    async fn enable(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .enable_motors_at(now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared
            .publish_deferred_overvoltage_mask(guard.deferred_overvoltage_reported_mask());
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn disable(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .safe_sit_and_disable("grpc_disable")
            .map_err(|e| Status::internal(e.to_string()))?;
        self.shared
            .publish_deferred_overvoltage_mask(guard.deferred_overvoltage_reported_mask());
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn walk(&self, req: Request<rpc::Vector3>) -> std::result::Result<Response<()>, Status> {
        const LEGACY_WALK_CALLER_ID: &str = "legacy-walk@grpc";
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let v = req.into_inner();
        if !v.x.is_finite() || !v.y.is_finite() || !v.z.is_finite() {
            return Ok(Response::new(()));
        }
        let mut guard = self.shared.lock_engine();
        let now = self.shared.now_us();
        if guard.arbiter.owner() == doso_core::ControlOwner::Yunzhuo {
            return Ok(Response::new(()));
        }
        let is_zero_stop = v.x == 0.0 && v.y == 0.0 && v.z == 0.0;
        if !is_zero_stop {
            guard.arbiter.expire_if_needed(now);
            match guard.arbiter.owner() {
                doso_core::ControlOwner::None => {
                    let _ = guard.arbiter.acquire_grpc(LEGACY_WALK_CALLER_ID, now);
                }
                doso_core::ControlOwner::Grpc
                    if guard.arbiter.owner_id() == LEGACY_WALK_CALLER_ID =>
                {
                    let _ = guard.arbiter.renew_grpc(LEGACY_WALK_CALLER_ID, now);
                }
                doso_core::ControlOwner::Grpc => {
                    self.shared.publish_read_cache_from_guard(&guard, now);
                    return Err(Status::failed_precondition(
                        "control lease held by another gRPC client",
                    ));
                }
                doso_core::ControlOwner::Yunzhuo => {
                    return Ok(Response::new(()));
                }
            }
        }
        let _ = guard.set_walk_velocity(WalkCommand {
            vx: v.x.clamp(-5.0, 5.0),
            vy: v.y.clamp(-5.0, 5.0),
            yaw: v.z.clamp(-12.5, 12.5),
        });
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn walk_checked(
        &self,
        req: Request<rpc::WalkRequest>,
    ) -> std::result::Result<Response<rpc::CommandAck>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        if let Some(ref d) = inner.direction {
            if !d.x.is_finite() || !d.y.is_finite() || !d.z.is_finite() {
                let reason = rpc::CommandRejectReason::InvalidVector as i32;
                let status = control_status_from_guard(&guard, now, reason);
                return Ok(Response::new(rpc::CommandAck {
                    accepted: false,
                    reason,
                    sequence: inner.sequence,
                    status: Some(status),
                }));
            }
        }
        let caller = if inner.token.is_empty() {
            "local-grpc@bsrl1"
        } else {
            inner.token.as_str()
        };
        if let Err(err) = guard.arbiter.renew_grpc_seq(caller, inner.sequence, now) {
            let reason = if err.to_string().contains("sequence_violation") {
                rpc::CommandRejectReason::RateLimited as i32
            } else if guard.arbiter.owner() == doso_core::ControlOwner::Yunzhuo {
                rpc::CommandRejectReason::Preempted as i32
            } else {
                rpc::CommandRejectReason::LeaseMissing as i32
            };
            let status = control_status_from_guard(&guard, now, reason);
            self.shared.publish_read_cache_from_guard(&guard, now);
            return Ok(Response::new(rpc::CommandAck {
                accepted: false,
                reason,
                sequence: inner.sequence,
                status: Some(status),
            }));
        }
        if let Some(d) = inner.direction {
            if guard
                .set_walk_velocity(WalkCommand {
                    vx: d.x.clamp(-5.0, 5.0),
                    vy: d.y.clamp(-5.0, 5.0),
                    yaw: d.z.clamp(-12.5, 12.5),
                })
                .is_err()
            {
                guard.arbiter.revert_last_accepted_to_rejected();
                let reason = rpc::CommandRejectReason::FsmNotReady as i32;
                let status = control_status_from_guard(&guard, now, reason);
                self.shared.publish_read_cache_from_guard(&guard, now);
                return Ok(Response::new(rpc::CommandAck {
                    accepted: false,
                    reason,
                    sequence: inner.sequence,
                    status: Some(status),
                }));
            }
        }
        let reason = rpc::CommandRejectReason::None as i32;
        let status = control_status_from_guard(&guard, now, reason);
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(rpc::CommandAck {
            accepted: true,
            reason,
            sequence: inner.sequence,
            status: Some(status),
        }))
    }

    async fn acquire_control(
        &self,
        req: Request<rpc::AcquireControlRequest>,
    ) -> std::result::Result<Response<rpc::ControlLease>, Status> {
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let caller = if inner.client_id.is_empty() {
            "local-grpc@bsrl1"
        } else {
            inner.client_id.as_str()
        };
        let accepted = guard.arbiter.acquire_grpc(caller, now).is_ok();
        let reason = if accepted {
            rpc::CommandRejectReason::None as i32
        } else {
            rpc::CommandRejectReason::ControlBusy as i32
        };
        let status = control_status_from_guard(&guard, now, reason);
        let lease_duration_ms = guard.arbiter.grpc_lease_duration_ms();
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(rpc::ControlLease {
            accepted,
            token: if accepted {
                caller.to_string()
            } else {
                String::new()
            },
            lease_duration_ms,
            reason,
            status: Some(status),
        }))
    }

    async fn renew_control_lease(
        &self,
        req: Request<rpc::ControlLeaseRequest>,
    ) -> std::result::Result<Response<rpc::ControlLease>, Status> {
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let caller = if inner.token.is_empty() {
            "local-grpc@bsrl1"
        } else {
            inner.token.as_str()
        };
        let accepted = guard.arbiter.renew_grpc(caller, now).is_ok();
        let reason = if accepted {
            rpc::CommandRejectReason::None as i32
        } else {
            rpc::CommandRejectReason::LeaseExpired as i32
        };
        let status = control_status_from_guard(&guard, now, reason);
        let lease_duration_ms = guard.arbiter.grpc_lease_duration_ms();
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(rpc::ControlLease {
            accepted,
            token: if accepted {
                caller.to_string()
            } else {
                String::new()
            },
            lease_duration_ms,
            reason,
            status: Some(status),
        }))
    }

    async fn release_control(
        &self,
        req: Request<rpc::ControlLeaseRequest>,
    ) -> std::result::Result<Response<rpc::ControlStatus>, Status> {
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let caller = if inner.token.is_empty() {
            "local-grpc@bsrl1"
        } else {
            inner.token.as_str()
        };
        if guard.arbiter.release_grpc(caller) {
            let _ = guard.set_walk_velocity(WalkCommand::default());
        }
        let status = control_status_from_guard(&guard, now, rpc::CommandRejectReason::None as i32);
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(status))
    }

    async fn stand_up(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .stand_up_at(now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn sit_down(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .sit_down()
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn damp(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard.damp().map_err(|e| Status::aborted(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn set_speed_mode(
        &self,
        req: Request<rpc::SpeedModeRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        let scale_opt = parse_speed_scale_header(req.metadata())?;
        let raw = req.into_inner().mode;
        let mode = match rpc::SpeedMode::try_from(raw) {
            Ok(rpc::SpeedMode::Normal) => SpeedMode::Normal,
            Ok(rpc::SpeedMode::High) => SpeedMode::High,
            Err(_) => return Err(Status::invalid_argument(format!("Unknown SpeedMode {raw}"))),
        };
        let now = self.shared.now_us();
        let snap = {
            let mut guard = self.shared.lock_engine();
            guard.set_speed_mode(mode);
            if let Some(scale) = scale_opt {
                guard.set_speed_scale(scale);
            }
            let snap = guard.speed_limit_snapshot();
            self.shared.publish_read_cache_from_guard(&guard, now);
            snap
        };
        let mut resp = Response::new(());
        attach_speed_limit_headers(resp.metadata_mut(), snap);
        Ok(resp)
    }

    async fn get_speed_mode(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::SpeedModeRequest>, Status> {
        let snap = self.shared.read_speed_limit_lockfree();
        let mode = match snap.mode {
            SpeedMode::Normal => rpc::SpeedMode::Normal as i32,
            SpeedMode::High => rpc::SpeedMode::High as i32,
        };
        let mut resp = Response::new(rpc::SpeedModeRequest { mode });
        attach_speed_limit_headers(resp.metadata_mut(), snap);
        Ok(resp)
    }

    async fn tick(&self, _: Request<()>) -> std::result::Result<Response<rpc::History>, Status> {
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        if guard.hal.name().starts_with("socketcan") {
            return Err(Status::failed_precondition(
                "tick is disallowed on physical socketcan backend",
            ));
        }
        let snap = guard.tick_sim(now);
        let st = guard.status_snapshot(now);
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(history_to_rpc(&snap, &st)))
    }

    async fn step(&self, req: Request<rpc::SimState>) -> std::result::Result<Response<()>, Status> {
        let sim = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        if guard.hal.name().starts_with("socketcan") {
            return Err(Status::failed_precondition(
                "step is disallowed on physical socketcan backend",
            ));
        }

        let gyro = sim.gyroscope.map(|g| [g.x, g.y, g.z]).unwrap_or([0.0; 3]);
        let quat = sim
            .quaternion
            .map(|q| [q.w, q.x, q.y, q.z])
            .unwrap_or([1.0, 0.0, 0.0, 0.0]);
        if !gyro.iter().all(|v| v.is_finite()) || !quat.iter().all(|v| v.is_finite()) {
            return Err(Status::invalid_argument("non-finite SimState IMU values"));
        }

        let mut pos = [0.0; NUM_JOINTS];
        if let Some(jp) = sim.joint_position {
            if jp.values.len() != NUM_JOINTS || !jp.values.iter().all(|v| v.is_finite()) {
                return Err(Status::invalid_argument(
                    "SimState.joint_position must contain 16 finite values",
                ));
            }
            pos.copy_from_slice(&jp.values);
        }

        let mut vel = [0.0; NUM_JOINTS];
        if let Some(jv) = sim.joint_velocity {
            if jv.values.len() != NUM_JOINTS || !jv.values.iter().all(|v| v.is_finite()) {
                return Err(Status::invalid_argument(
                    "SimState.joint_velocity must contain 16 finite values",
                ));
            }
            vel.copy_from_slice(&jv.values);
        }

        let ts_us = sim
            .timestamp
            .and_then(|d| {
                if d.seconds >= 0 && d.nanos >= 0 {
                    Some(
                        (d.seconds as u64)
                            .saturating_mul(1_000_000)
                            .saturating_add((d.nanos as u64) / 1_000),
                    )
                } else {
                    None
                }
            })
            .unwrap_or(now);

        let projected_gravity =
            doso_hal::hipnuc::rotate_unit_neg_z_by_quat(quat[0], quat[1], quat[2], quat[3]);
        let next_seq = guard.latest_proprio().sequence.wrapping_add(1);
        let status_code = if guard.safety.motor_output_enabled() {
            2
        } else {
            0
        };
        let joints = std::array::from_fn(|i| JointFeedback {
            q: pos[i],
            dq: vel[i],
            tau: 0.0,
            temp_c: 25.0,
            status_code,
            error_bits: 0,
            fault_bits: 0,
            vbus_v: 50.0,
            vbus_updated_us: ts_us,
            last_seen_us: ts_us,
            online: true,
        });

        guard.inject_sim_state(ProprioFrame {
            sequence: next_seq,
            monotonic_us: ts_us,
            imu: ImuState {
                gyro_rad_s: gyro,
                accel_m_s2: [0.0, 0.0, 9.80665],
                quat_wxyz: quat,
                projected_gravity,
                timestamp_us: ts_us,
                online: true,
            },
            joints,
        });
        let latest = *guard.latest_proprio();
        self.shared.publish_read_cache_from_guard(&guard, now);
        drop(guard);
        self.shared.publish_proprio(latest);
        Ok(Response::new(()))
    }

    async fn get_start_time(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<prost_types::Timestamp>, Status> {
        Ok(Response::new(prost_types::Timestamp {
            seconds: 0,
            nanos: 0,
        }))
    }

    async fn get_cms_state(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::CmsState>, Status> {
        let now = self.shared.now_us();
        let st = self.shared.read_status_lockfree(now);
        Ok(Response::new(rpc::CmsState {
            kind: map_cms_kind(st.fsm_state),
            transition: st.transition as i32,
            gesture_name: st.gesture_name,
        }))
    }

    async fn get_control_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::ControlStatus>, Status> {
        Ok(Response::new(build_control_status(&self.shared)))
    }

    async fn listen_history(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenHistoryStream>, Status> {
        let (tx, rx) = mpsc::channel(32);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let mut last_seq = 0u64;
            loop {
                if tx.is_closed() || shared.is_shutting_down() {
                    break;
                }
                let raw = {
                    let now = shared.now_us();
                    let guard = shared.lock_engine();
                    let seq = guard.history_seq();
                    if seq != last_seq {
                        last_seq = seq;
                        guard
                            .latest_history()
                            .cloned()
                            .map(|h| (h, guard.status_snapshot(now)))
                    } else {
                        None
                    }
                };
                if let Some((h, st)) = raw {
                    let history = history_to_rpc(&h, &st);
                    if tx.send(Ok(history)).await.is_err() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn listen_cms_state(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenCmsStateStream>, Status> {
        let (tx, rx) = mpsc::channel(16);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let mut last = (-1, -1, String::new());
            loop {
                if tx.is_closed() || shared.is_shutting_down() {
                    break;
                }
                let msg = {
                    let now = shared.now_us();
                    let st = shared.read_status_lockfree(now);
                    rpc::CmsState {
                        kind: map_cms_kind(st.fsm_state),
                        transition: st.transition as i32,
                        gesture_name: st.gesture_name,
                    }
                };
                let key = (msg.kind, msg.transition, msg.gesture_name.clone());
                if key != last {
                    last = key;
                    if tx.send(Ok(msg)).await.is_err() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn listen_imu(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenImuStream>, Status> {
        let (tx, rx) = mpsc::channel(32);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            loop {
                if tx.is_closed() || shared.is_shutting_down() {
                    break;
                }
                let p = shared.latest_proprio_lockfree();
                let secs = (p.monotonic_us / 1_000_000) as i64;
                let nanos = ((p.monotonic_us % 1_000_000) * 1_000) as i32;
                let msg = rpc::Imu {
                    gyroscope: Some(rpc::Vector3 {
                        x: p.imu.gyro_rad_s[0],
                        y: p.imu.gyro_rad_s[1],
                        z: p.imu.gyro_rad_s[2],
                    }),
                    quaternion: Some(rpc::Quaternion {
                        w: p.imu.quat_wxyz[0],
                        x: p.imu.quat_wxyz[1],
                        y: p.imu.quat_wxyz[2],
                        z: p.imu.quat_wxyz[3],
                    }),
                    linear_acceleration: Some(rpc::Vector3 {
                        x: p.imu.accel_m_s2[0],
                        y: p.imu.accel_m_s2[1],
                        z: p.imu.accel_m_s2[2],
                    }),
                    timestamp: Some(prost_types::Duration {
                        seconds: secs,
                        nanos,
                    }),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn listen_joint(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenJointStream>, Status> {
        let (tx, rx) = mpsc::channel(32);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            loop {
                if tx.is_closed() || shared.is_shutting_down() {
                    break;
                }
                let p = shared.latest_proprio_lockfree();
                let secs = (p.monotonic_us / 1_000_000) as i64;
                let nanos = ((p.monotonic_us % 1_000_000) * 1_000) as i32;
                let msg = rpc::Joint {
                    data: Some(rpc::joint::Data::AllJoints(rpc::AllJoints {
                        position: Some(rpc::Matrix4 {
                            values: p.joints.iter().map(|j| j.q).collect(),
                        }),
                        velocity: Some(rpc::Matrix4 {
                            values: p.joints.iter().map(|j| j.dq).collect(),
                        }),
                        torque: Some(rpc::Matrix4 {
                            values: p.joints.iter().map(|j| j.tau).collect(),
                        }),
                        status: Some(rpc::Matrix4Int32 {
                            values: p.joints.iter().map(|j| j.status_code as u32).collect(),
                        }),
                    })),
                    timestamp: Some(prost_types::Duration {
                        seconds: secs,
                        nanos,
                    }),
                };
                if tx.send(Ok(msg)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn get_params(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::Params>, Status> {
        Ok(Response::new(build_params(&self.shared)))
    }

    async fn switch_profile(
        &self,
        req: Request<rpc::ProfileRequest>,
    ) -> std::result::Result<Response<rpc::ProfileInfo>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let target = req.into_inner().name;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .switch_profile(&target)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(build_profile_info(&guard)))
    }

    async fn set_body_height(
        &self,
        req: Request<rpc::BodyHeightCommand>,
    ) -> std::result::Result<Response<rpc::BodyHeightStatus>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let h = req.into_inner().height_m;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let st = guard
            .set_body_height(h)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(rpc::BodyHeightStatus {
            supported: st.supported,
            current_height_m: st.current_height_m,
            target_height_m: st.target_height_m,
            min_height_m: st.min_height_m,
            max_height_m: st.max_height_m,
            rate_mps: st.rate_mps,
        }))
    }

    async fn get_body_height_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::BodyHeightStatus>, Status> {
        let st = self.shared.read_body_height_lockfree();
        Ok(Response::new(rpc::BodyHeightStatus {
            supported: st.supported,
            current_height_m: st.current_height_m,
            target_height_m: st.target_height_m,
            min_height_m: st.min_height_m,
            max_height_m: st.max_height_m,
            rate_mps: st.rate_mps,
        }))
    }

    async fn get_profile(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::ProfileInfo>, Status> {
        let guard = self.shared.lock_engine();
        Ok(Response::new(build_profile_info(&guard)))
    }

    async fn play_gesture(
        &self,
        req: Request<rpc::GestureRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let name = req.into_inner().name;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .play_gesture(&name)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn list_gestures(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::GestureList>, Status> {
        Ok(Response::new(build_gesture_list(&self.shared)))
    }

    async fn get_voltage(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::Voltage>, Status> {
        Ok(Response::new(build_voltage(&self.shared)))
    }

    async fn get_motor_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::MotorStatusResponse>, Status> {
        Ok(Response::new(build_motor_status(&self.shared)))
    }

    async fn clear_motor_fault(
        &self,
        _: Request<rpc::ClearFaultRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .clear_motor_fault()
            .map_err(|e| Status::internal(e.to_string()))?;
        self.shared
            .publish_deferred_overvoltage_mask(guard.deferred_overvoltage_reported_mask());
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(()))
    }

    async fn set_zero(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        if is_set_zero_disabled_by_env(std::env::var("THUNDER_ALLOW_SET_ZERO").ok().as_deref()) {
            return Err(Status::permission_denied(
                "set_zero disabled by THUNDER_ALLOW_SET_ZERO",
            ));
        }
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            let now = shared.now_us();
            let mut guard = shared.lock_engine();
            let res = guard.calibrate_set_zero();
            if res.is_ok() {
                shared.publish_read_cache_from_guard(&guard, now);
            }
            res
        })
        .await
        .map_err(|e| Status::internal(format!("set_zero worker join failed: {e}")))?
        .map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(Response::new(()))
    }
}

// ─── RobotExternalControl Server ──────────────────────────────────────────────

fn ext_status(guard: &BrainEngine, include_tok: bool) -> rpc::ExternalStatus {
    rpc::ExternalStatus {
        selected: guard.external.active,
        active: guard.external.active,
        session_id: guard.external.session_id.clone(),
        session_token: if include_tok {
            guard.external.session_token.clone()
        } else {
            String::new()
        },
        motor_output_enabled: guard.safety.motor_output_enabled(),
        last_sequence: guard.external.last_sequence,
        reason: if guard.external.active {
            "external_active".into()
        } else {
            "builtin".into()
        },
        motor_disable_confirmed: guard.hal.motor_disable_confirmed(),
        client_id: "external@sdk".into(),
        input_window: 1,
        joint_count: 16,
    }
}

#[tonic::async_trait]
impl rpc::robot_external_control_server::RobotExternalControl for BrainstemGrpcServer {
    type ControlStream = RpcStream<rpc::ExternalStatus>;

    async fn enter(
        &self,
        req: Request<rpc::ExternalEnterRequest>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let sid = if !inner.request_id.is_empty() {
            inner.request_id
        } else if !inner.client_id.is_empty() {
            inner.client_id
        } else {
            format!("ext-{now:x}")
        };
        guard
            .external_enter(&sid, now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(ext_status(&guard, true)))
    }

    async fn enable(
        &self,
        req: Request<rpc::ExternalSession>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .verify_external_token(&tok)
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        guard
            .external_enable_motors_at(now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(ext_status(&guard, false)))
    }

    async fn disable(
        &self,
        req: Request<rpc::ExternalSession>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .verify_external_token(&tok)
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        guard
            .safe_sit_and_disable("external_disable")
            .map_err(|e| Status::internal(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(ext_status(&guard, false)))
    }

    async fn heartbeat(
        &self,
        req: Request<rpc::ExternalSession>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .verify_external_token_at(&tok, now)
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        guard.external.expires_us = now + 500_000;
        Ok(Response::new(ext_status(&guard, false)))
    }

    async fn exit(
        &self,
        req: Request<rpc::ExternalSession>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        if guard.external.active {
            guard
                .verify_external_token(&tok)
                .map_err(|e| Status::permission_denied(e.to_string()))?;
        }
        let _ = guard.external_exit();
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(ext_status(&guard, false)))
    }

    async fn get_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::ExternalStatus>, Status> {
        let guard = self.shared.lock_engine();
        Ok(Response::new(ext_status(&guard, false)))
    }

    async fn control(
        &self,
        req: Request<tonic::Streaming<rpc::ExternalFrame>>,
    ) -> std::result::Result<Response<Self::ControlStream>, Status> {
        let mut inbound = req.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            while let Some(Ok(frame)) = inbound.next().await {
                let res = {
                    let now = shared.now_us();
                    let mut guard = shared.lock_engine();
                    if let Err(err) = guard.verify_external_token_at(&frame.session_token, now) {
                        Err(Status::permission_denied(err.to_string()))
                    } else {
                        if frame.targets.len() == NUM_JOINTS {
                            let mut targets = [MitTarget::zero(); NUM_JOINTS];
                            for (i, t) in frame.targets.iter().enumerate() {
                                targets[i] = MitTarget {
                                    q: t.q,
                                    dq: t.dq,
                                    kp: t.kp,
                                    kd: t.kd,
                                    tau: t.tau,
                                };
                            }
                            if let Err(err) =
                                guard.external_submit_frame(frame.sequence, MitCmd16(targets), now)
                            {
                                Err(Status::invalid_argument(err.to_string()))
                            } else {
                                Ok(ext_status(&guard, false))
                            }
                        } else if frame.targets.is_empty() {
                            if guard.external.active {
                                guard.external.expires_us = now + 500_000;
                            }
                            Ok(ext_status(&guard, false))
                        } else {
                            Err(Status::invalid_argument(format!(
                                "Expected {NUM_JOINTS} joint targets or 0 heartbeat targets, got {}",
                                frame.targets.len()
                            )))
                        }
                    }
                };
                let stop = res.is_err();
                if tx.send(res).await.is_err() || stop {
                    break;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

// ─── RobotRecovery Server ─────────────────────────────────────────────────────

fn to_rpc_rec_status(s: doso_brain::RecoverySnapshot, include_tok: bool) -> rpc::RecoveryStatus {
    rpc::RecoveryStatus {
        availability: s.availability,
        phase: s.phase,
        operation_id: s.operation_id,
        unavailable_reason: s.unavailable_reason,
        selected: s.selected,
        session_token: if include_tok {
            s.session_token
        } else {
            String::new()
        },
        motor_disable_confirmed: s.motor_disable_confirmed,
    }
}

#[tonic::async_trait]
impl rpc::robot_recovery_server::RobotRecovery for BrainstemGrpcServer {
    async fn enter(
        &self,
        req: Request<rpc::RecoveryStartRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryStatus>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        let _ = guard
            .recovery_enter(&inner.operation_id, now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(to_rpc_rec_status(
            guard.recovery_status(),
            true,
        )))
    }

    async fn enable(
        &self,
        req: Request<rpc::RecoverySessionRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryStatus>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .recovery_enable_motors(&tok, now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(to_rpc_rec_status(
            guard.recovery_status(),
            false,
        )))
    }

    async fn heartbeat(
        &self,
        req: Request<rpc::RecoverySessionRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryStatus>, Status> {
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .recovery
            .heartbeat(&tok, now)
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(Response::new(to_rpc_rec_status(
            guard.recovery_status(),
            false,
        )))
    }

    async fn exit(
        &self,
        req: Request<rpc::RecoverySessionRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryStatus>, Status> {
        let tok = req.into_inner().session_token;
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .recovery_exit(&tok)
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(to_rpc_rec_status(
            guard.recovery_status(),
            false,
        )))
    }

    async fn get_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::RecoveryStatus>, Status> {
        let guard = self.shared.lock_engine();
        Ok(Response::new(to_rpc_rec_status(
            guard.recovery_status(),
            false,
        )))
    }

    async fn start(
        &self,
        req: Request<rpc::RecoveryStartRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryActionReply>, Status> {
        if self.shared.is_shutting_down() {
            return Err(Status::unavailable("shutting down"));
        }
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        if !guard.safety.motor_output_enabled() {
            return Ok(Response::new(rpc::RecoveryActionReply {
                operation_id: inner.operation_id,
                decision: rpc::RecoveryActionDecision::Rejected as i32,
                phase: guard.recovery.phase() as i32,
                reason: "Recovery requires motors to be enabled before Start".into(),
            }));
        }
        let Some(rec_name) = guard.recovery.policy_name().map(str::to_owned) else {
            return Err(Status::failed_precondition("Recovery policy not loaded"));
        };
        let start_res = {
            let BrainEngine {
                recovery, policies, ..
            } = &mut *guard;
            let Some(pkg) = policies.get_mut(&rec_name) else {
                return Err(Status::failed_precondition("Recovery package missing"));
            };
            recovery.start(&inner.session_token, &inner.operation_id, pkg, now)
        };
        match start_res {
            Ok(()) => {
                self.shared.publish_read_cache_from_guard(&guard, now);
                Ok(Response::new(rpc::RecoveryActionReply {
                    operation_id: inner.operation_id,
                    decision: rpc::RecoveryActionDecision::Accepted as i32,
                    phase: rpc::RecoveryPhase::Recovering as i32,
                    reason: String::new(),
                }))
            }
            Err(e) => Ok(Response::new(rpc::RecoveryActionReply {
                operation_id: inner.operation_id,
                decision: rpc::RecoveryActionDecision::Rejected as i32,
                phase: guard.recovery.phase() as i32,
                reason: e.to_string(),
            })),
        }
    }

    async fn cancel(
        &self,
        req: Request<rpc::RecoveryCancelRequest>,
    ) -> std::result::Result<Response<rpc::RecoveryActionReply>, Status> {
        let inner = req.into_inner();
        let now = self.shared.now_us();
        let mut guard = self.shared.lock_engine();
        guard
            .recovery_cancel(&inner.session_token)
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        self.shared.publish_read_cache_from_guard(&guard, now);
        Ok(Response::new(rpc::RecoveryActionReply {
            operation_id: inner.operation_id,
            decision: rpc::RecoveryActionDecision::Accepted as i32,
            phase: rpc::RecoveryPhase::Failed as i32,
            reason: "cancelled".into(),
        }))
    }
}

// ─── Read-Only Local Status Server (:13146 compat for doso-cloud-link) ───────

/// Read-only `brainstem.api.v1.RobotControl` server bound to loopback (`127.0.0.1:13146`).
/// Serves `GetControlStatus` (and read-only status queries) while rejecting every mutating RPC
/// with `Status::permission_denied`.
pub struct LocalStatusGrpcServer {
    pub shared: Arc<SharedBrain>,
}

fn build_params(shared: &SharedBrain) -> rpc::Params {
    let guard = shared.lock_engine();
    let stand_pose = guard
        .policies
        .active()
        .map(|p| p.graph.manifest().kinematics.standing_pose.to_vec())
        .unwrap_or_else(|| vec![0.0; NUM_JOINTS]);
    rpc::Params {
        robot: Some(rpc::RobotModel {
            r#type: rpc::RobotType::Han as i32,
            initial_joint_position: Some(rpc::Matrix4 { values: stand_pose }),
            initial_joint_velocity: Some(rpc::Matrix4 {
                values: vec![0.0; NUM_JOINTS],
            }),
        }),
    }
}

fn build_gesture_list(shared: &SharedBrain) -> rpc::GestureList {
    let guard = shared.lock_engine();
    let gestures = guard
        .gestures
        .listed_clips()
        .into_iter()
        .map(|c| rpc::GestureInfo {
            name: c.name.clone(),
            description: c.description.clone(),
            duration_ms: c.duration_ms(),
        })
        .collect();
    rpc::GestureList { gestures }
}

fn build_voltage(shared: &SharedBrain) -> rpc::Voltage {
    let values = shared
        .latest_proprio_lockfree()
        .joints
        .iter()
        .map(|j| j.vbus_v as f64)
        .collect();
    rpc::Voltage { values }
}

fn build_motor_status(shared: &SharedBrain) -> rpc::MotorStatusResponse {
    let deferred_ov_mask = shared.deferred_overvoltage_reported_mask();
    let motors = shared
        .latest_proprio_lockfree()
        .joints
        .iter()
        .enumerate()
        .map(|(idx, j)| {
            let mut err = j.error_bits | doso_hal::robostride::fault_bits_to_error_u8(j.fault_bits);
            if (deferred_ov_mask & (1u16 << idx)) != 0 {
                err |= doso_safety::COMPRESSED_OVERVOLTAGE_BIT;
            }
            rpc::MotorState {
                id: idx as u32,
                online: j.online,
                status_code: j.status_code as u32,
                temperature: j.temp_c as f64,
                voltage: j.vbus_v as f64,
                position: j.q,
                velocity: j.dq,
                torque: j.tau,
                errors: if err == 0 {
                    Vec::new()
                } else {
                    vec![err as u32]
                },
            }
        })
        .collect();
    rpc::MotorStatusResponse { motors }
}

fn readonly_denied() -> Status {
    Status::permission_denied("local status endpoint (:13146) is read-only")
}

#[tonic::async_trait]
impl rpc::robot_control_server::RobotControl for LocalStatusGrpcServer {
    type ListenHistoryStream = RpcStream<rpc::History>;
    type ListenCmsStateStream = RpcStream<rpc::CmsState>;
    type ListenImuStream = RpcStream<rpc::Imu>;
    type ListenJointStream = RpcStream<rpc::Joint>;

    async fn enable(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn disable(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn walk(&self, _: Request<rpc::Vector3>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn walk_checked(
        &self,
        _: Request<rpc::WalkRequest>,
    ) -> std::result::Result<Response<rpc::CommandAck>, Status> {
        Err(readonly_denied())
    }

    async fn acquire_control(
        &self,
        _: Request<rpc::AcquireControlRequest>,
    ) -> std::result::Result<Response<rpc::ControlLease>, Status> {
        Err(readonly_denied())
    }

    async fn renew_control_lease(
        &self,
        _: Request<rpc::ControlLeaseRequest>,
    ) -> std::result::Result<Response<rpc::ControlLease>, Status> {
        Err(readonly_denied())
    }

    async fn release_control(
        &self,
        _: Request<rpc::ControlLeaseRequest>,
    ) -> std::result::Result<Response<rpc::ControlStatus>, Status> {
        Err(readonly_denied())
    }

    async fn stand_up(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn sit_down(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn damp(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn set_speed_mode(
        &self,
        _: Request<rpc::SpeedModeRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn get_speed_mode(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::SpeedModeRequest>, Status> {
        let snap = self.shared.read_speed_limit_lockfree();
        let mode = match snap.mode {
            SpeedMode::Normal => rpc::SpeedMode::Normal as i32,
            SpeedMode::High => rpc::SpeedMode::High as i32,
        };
        let mut resp = Response::new(rpc::SpeedModeRequest { mode });
        attach_speed_limit_headers(resp.metadata_mut(), snap);
        Ok(resp)
    }

    async fn tick(&self, _: Request<()>) -> std::result::Result<Response<rpc::History>, Status> {
        Err(readonly_denied())
    }

    async fn step(&self, _: Request<rpc::SimState>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn get_start_time(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<prost_types::Timestamp>, Status> {
        Ok(Response::new(prost_types::Timestamp {
            seconds: 0,
            nanos: 0,
        }))
    }

    async fn get_cms_state(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::CmsState>, Status> {
        let now = self.shared.now_us();
        let st = self.shared.read_status_lockfree(now);
        Ok(Response::new(rpc::CmsState {
            kind: map_cms_kind(st.fsm_state),
            transition: st.transition as i32,
            gesture_name: st.gesture_name,
        }))
    }

    async fn get_control_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::ControlStatus>, Status> {
        Ok(Response::new(build_control_status(&self.shared)))
    }

    async fn listen_history(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenHistoryStream>, Status> {
        Err(readonly_denied())
    }

    async fn listen_cms_state(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenCmsStateStream>, Status> {
        Err(readonly_denied())
    }

    async fn listen_imu(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenImuStream>, Status> {
        Err(readonly_denied())
    }

    async fn listen_joint(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<Self::ListenJointStream>, Status> {
        Err(readonly_denied())
    }

    async fn get_params(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::Params>, Status> {
        Ok(Response::new(build_params(&self.shared)))
    }

    async fn switch_profile(
        &self,
        _: Request<rpc::ProfileRequest>,
    ) -> std::result::Result<Response<rpc::ProfileInfo>, Status> {
        Err(readonly_denied())
    }

    async fn set_body_height(
        &self,
        _: Request<rpc::BodyHeightCommand>,
    ) -> std::result::Result<Response<rpc::BodyHeightStatus>, Status> {
        Err(readonly_denied())
    }

    async fn get_body_height_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::BodyHeightStatus>, Status> {
        let st = self.shared.read_body_height_lockfree();
        Ok(Response::new(rpc::BodyHeightStatus {
            supported: st.supported,
            current_height_m: st.current_height_m,
            target_height_m: st.target_height_m,
            min_height_m: st.min_height_m,
            max_height_m: st.max_height_m,
            rate_mps: st.rate_mps,
        }))
    }

    async fn get_profile(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::ProfileInfo>, Status> {
        let guard = self.shared.lock_engine();
        Ok(Response::new(build_profile_info(&guard)))
    }

    async fn play_gesture(
        &self,
        _: Request<rpc::GestureRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn list_gestures(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::GestureList>, Status> {
        Ok(Response::new(build_gesture_list(&self.shared)))
    }

    async fn get_voltage(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::Voltage>, Status> {
        Ok(Response::new(build_voltage(&self.shared)))
    }

    async fn get_motor_status(
        &self,
        _: Request<()>,
    ) -> std::result::Result<Response<rpc::MotorStatusResponse>, Status> {
        Ok(Response::new(build_motor_status(&self.shared)))
    }

    async fn clear_motor_fault(
        &self,
        _: Request<rpc::ClearFaultRequest>,
    ) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }

    async fn set_zero(&self, _: Request<()>) -> std::result::Result<Response<()>, Status> {
        Err(readonly_denied())
    }
}

fn is_set_zero_disabled_by_env(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("false" | "0" | "no" | "off")
    )
}

#[cfg(test)]
mod tests {
    use super::is_set_zero_disabled_by_env;

    #[test]
    fn set_zero_env_allows_by_default_and_honors_explicit_opt_out() {
        assert!(!is_set_zero_disabled_by_env(None));
        assert!(!is_set_zero_disabled_by_env(Some("")));
        assert!(!is_set_zero_disabled_by_env(Some("true")));
        assert!(!is_set_zero_disabled_by_env(Some("1")));
        assert!(is_set_zero_disabled_by_env(Some("false")));
        assert!(is_set_zero_disabled_by_env(Some("FALSE")));
        assert!(is_set_zero_disabled_by_env(Some(" 0 ")));
        assert!(is_set_zero_disabled_by_env(Some("no")));
        assert!(is_set_zero_disabled_by_env(Some("off")));
    }
}
