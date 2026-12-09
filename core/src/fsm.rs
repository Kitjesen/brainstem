use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum FsmState {
    Grounded = 1,
    Standing = 2,
    Walking = 3,
    Transitioning = 4,
    Damping = 5,
    Recovery = 6,
    External = 7,
}

impl FsmState {
    /// Maps internal FSM state to public `doso.v1.BodyKind` integer wire contract.
    pub const fn to_public_body_kind(self) -> i32 {
        match self {
            Self::Grounded => 1,
            Self::Standing => 2,
            Self::Walking => 3,
            Self::Damping => 5,
            Self::Transitioning | Self::Recovery | Self::External => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum BodyTransitionKind {
    None = 0,
    StandUp = 1,
    SitDown = 2,
    Gesture = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum ControlOwner {
    None = 0,
    Grpc = 1,
    Yunzhuo = 2,
}

#[derive(Debug, Clone)]
pub struct ControlArbiter {
    owner: ControlOwner,
    owner_id: String,
    lease_expires_us: u64,
    last_sequence: u64,
    prev_sequence: u64,
    accepted_count: u64,
    rejected_count: u64,
    lease_timeout_us: u64,
    yunzhuo_timeout_us: u64,
}

impl ControlArbiter {
    pub fn new(lease_timeout_ms: u64) -> Self {
        Self::new_with_timeouts(lease_timeout_ms, lease_timeout_ms)
    }

    pub fn new_with_timeouts(grpc_timeout_ms: u64, yunzhuo_timeout_ms: u64) -> Self {
        Self {
            owner: ControlOwner::None,
            owner_id: String::new(),
            lease_expires_us: 0,
            last_sequence: 0,
            prev_sequence: 0,
            accepted_count: 0,
            rejected_count: 0,
            lease_timeout_us: grpc_timeout_ms.saturating_mul(1000),
            yunzhuo_timeout_us: yunzhuo_timeout_ms.saturating_mul(1000),
        }
    }

    pub fn grpc_lease_duration_ms(&self) -> u32 {
        (self.lease_timeout_us / 1000).min(u32::MAX as u64) as u32
    }

    pub fn owner(&self) -> ControlOwner {
        self.owner
    }

    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub fn grpc_lease_active(&self, now_us: u64) -> bool {
        self.owner == ControlOwner::Grpc && now_us < self.lease_expires_us
    }

    pub fn lease_expires_us(&self) -> u64 {
        self.lease_expires_us
    }

    pub fn lease_remaining_ms(&self, now_us: u64) -> u32 {
        if !self.grpc_lease_active(now_us) {
            return 0;
        }
        ((self.lease_expires_us - now_us) / 1000) as u32
    }

    pub fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    pub fn counts(&self) -> (u64, u64) {
        (self.accepted_count, self.rejected_count)
    }

    /// Physical remote (`YUNZHUO`) unconditionally preempts any software gRPC lease.
    pub fn preempt_yunzhuo(&mut self, now_us: u64) {
        self.owner = ControlOwner::Yunzhuo;
        if self.owner_id != "yunzhuo@hw" {
            self.owner_id.clear();
            self.owner_id.push_str("yunzhuo@hw");
        }
        self.lease_expires_us = now_us.saturating_add(self.yunzhuo_timeout_us);
        self.last_sequence = 0;
        self.prev_sequence = 0;
    }

    pub fn release_yunzhuo(&mut self) {
        if self.owner == ControlOwner::Yunzhuo {
            self.owner = ControlOwner::None;
            self.owner_id.clear();
            self.lease_expires_us = 0;
        }
    }

    pub fn acquire_grpc(&mut self, caller_id: &str, now_us: u64) -> Result<(), &'static str> {
        self.expire_if_needed(now_us);
        if self.owner == ControlOwner::Yunzhuo {
            self.rejected_count += 1;
            return Err("preempted_by_yunzhuo");
        }
        if self.owner == ControlOwner::Grpc && self.owner_id != caller_id {
            self.rejected_count += 1;
            return Err("grpc_lease_held_by_another_principal");
        }
        self.owner = ControlOwner::Grpc;
        self.owner_id = caller_id.to_string();
        self.lease_expires_us = now_us.saturating_add(self.lease_timeout_us);
        self.last_sequence = 0;
        self.prev_sequence = 0;
        self.accepted_count += 1;
        Ok(())
    }

    pub fn renew_grpc(&mut self, caller_id: &str, now_us: u64) -> Result<(), &'static str> {
        self.expire_if_needed(now_us);
        if self.owner != ControlOwner::Grpc || self.owner_id != caller_id {
            self.rejected_count += 1;
            return Err("lease_expired");
        }
        self.lease_expires_us = now_us.saturating_add(self.lease_timeout_us);
        self.accepted_count += 1;
        Ok(())
    }

    pub fn renew_grpc_seq(
        &mut self,
        caller_id: &str,
        seq: u64,
        now_us: u64,
    ) -> Result<(), &'static str> {
        self.expire_if_needed(now_us);
        if self.owner != ControlOwner::Grpc || self.owner_id != caller_id {
            self.rejected_count += 1;
            return Err("lease_missing");
        }
        if seq == 0 || seq == u64::MAX || seq <= self.last_sequence {
            self.rejected_count += 1;
            return Err("sequence_violation");
        }
        self.prev_sequence = self.last_sequence;
        self.last_sequence = seq;
        self.lease_expires_us = now_us.saturating_add(self.lease_timeout_us);
        self.accepted_count += 1;
        Ok(())
    }

    pub fn revert_last_accepted_to_rejected(&mut self) {
        self.last_sequence = self.prev_sequence;
        self.accepted_count = self.accepted_count.saturating_sub(1);
        self.rejected_count += 1;
    }

    pub fn release_grpc(&mut self, caller_id: &str) -> bool {
        if caller_id.is_empty() {
            return false;
        }
        if self.owner == ControlOwner::Grpc && self.owner_id == caller_id {
            self.owner = ControlOwner::None;
            self.owner_id.clear();
            self.lease_expires_us = 0;
            self.last_sequence = 0;
            self.prev_sequence = 0;
            return true;
        }
        false
    }

    pub fn force_revoke(&mut self) {
        if self.owner == ControlOwner::Grpc {
            self.owner = ControlOwner::None;
            self.owner_id.clear();
            self.lease_expires_us = 0;
            self.last_sequence = 0;
            self.prev_sequence = 0;
        }
    }

    pub fn expire_if_needed(&mut self, now_us: u64) -> bool {
        if self.owner != ControlOwner::None && now_us >= self.lease_expires_us {
            self.owner = ControlOwner::None;
            self.owner_id.clear();
            self.lease_expires_us = 0;
            self.last_sequence = 0;
            self.prev_sequence = 0;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renew_grpc_seq_allows_monotonic_packet_drops_and_rejects_replays() {
        let mut arbiter = ControlArbiter::new(350);
        arbiter.acquire_grpc("op-wifi", 10_000).unwrap();

        arbiter.renew_grpc_seq("op-wifi", 10, 50_000).unwrap();
        assert_eq!(arbiter.last_sequence(), 10);

        // Simulated Wi-Fi drop: seq 11 lost, seq 12 arrives and must succeed + renew lease
        arbiter.renew_grpc_seq("op-wifi", 12, 120_000).unwrap();
        assert_eq!(arbiter.last_sequence(), 12);
        assert!(arbiter.grpc_lease_active(400_000));

        // Multi-packet jump must also succeed
        arbiter.renew_grpc_seq("op-wifi", 15, 200_000).unwrap();
        assert_eq!(arbiter.last_sequence(), 15);

        // Zero, duplicate, and stale/replayed sequences must still be rejected
        assert_eq!(
            arbiter.renew_grpc_seq("op-wifi", 0, 210_000).unwrap_err(),
            "sequence_violation"
        );
        assert_eq!(
            arbiter.renew_grpc_seq("op-wifi", 15, 220_000).unwrap_err(),
            "sequence_violation"
        );
        assert_eq!(
            arbiter.renew_grpc_seq("op-wifi", 14, 230_000).unwrap_err(),
            "sequence_violation"
        );
        assert_eq!(arbiter.last_sequence(), 15);
    }

    #[test]
    fn damping_maps_to_public_body_kind_damping() {
        assert_eq!(FsmState::Grounded.to_public_body_kind(), 1);
        assert_eq!(FsmState::Standing.to_public_body_kind(), 2);
        assert_eq!(FsmState::Walking.to_public_body_kind(), 3);
        assert_eq!(FsmState::Transitioning.to_public_body_kind(), 4);
        assert_eq!(FsmState::Recovery.to_public_body_kind(), 4);
        assert_eq!(FsmState::External.to_public_body_kind(), 4);
        assert_eq!(FsmState::Damping.to_public_body_kind(), 5);
    }

    #[test]
    fn independent_grpc_and_yunzhuo_timeouts_and_revert_counts() {
        let mut arbiter = ControlArbiter::new_with_timeouts(1_000, 350);
        assert_eq!(arbiter.grpc_lease_duration_ms(), 1_000);

        arbiter.acquire_grpc("op-1", 10_000).unwrap();
        assert!(arbiter.grpc_lease_active(900_000));
        assert!(!arbiter.grpc_lease_active(1_010_000));

        arbiter.acquire_grpc("op-1", 1_020_000).unwrap();
        arbiter.renew_grpc_seq("op-1", 5, 1_030_000).unwrap();
        let before_accepted = arbiter.accepted_count;
        assert_eq!(arbiter.rejected_count, 0);
        arbiter.revert_last_accepted_to_rejected();
        assert_eq!(arbiter.accepted_count, before_accepted - 1);
        assert_eq!(arbiter.rejected_count, 1);
        assert_eq!(arbiter.last_sequence(), 0);
        // Retrying the same sequence after a transient FsmNotReady revert must succeed.
        arbiter.renew_grpc_seq("op-1", 5, 1_040_000).unwrap();
        assert_eq!(arbiter.last_sequence(), 5);

        arbiter.preempt_yunzhuo(2_000_000);
        assert_eq!(arbiter.owner(), ControlOwner::Yunzhuo);
        assert!(!arbiter.expire_if_needed(2_340_000));
        assert!(arbiter.expire_if_needed(2_350_000));
        assert_eq!(arbiter.owner(), ControlOwner::None);
    }
}
