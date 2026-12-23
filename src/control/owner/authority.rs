use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Monotonically increasing epoch governing revocable execution authority.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ExecutionEpoch(pub u64);

// Preserve the numeric ExecutionEpoch on legacy status responses.
#[derive(Serialize, Deserialize)]
#[serde(remote = "ExecutionEpoch")]
pub(crate) struct EpochRef(#[serde(with = "crate::decimal")] u64);

/// Provenance attached to an asynchronously proposed control step or review.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProposalOrigin {
    pub session_id: String,
    #[serde(with = "EpochRef")]
    pub epoch: ExecutionEpoch,
    #[serde(with = "crate::decimal")]
    pub generation_id: u64,
    #[serde(with = "crate::decimal")]
    pub turn_id: u64,
}

/// Exclusive foreground controller identity for a desktop session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantOwner {
    Voice,
    Cli,
    Tui,
    Mcp,
    Uplink,
}

/// Opaque identifier of a single acquired execution grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GrantId(pub u64);

/// Handle returned when an execution grant is acquired from [`Authority`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantLease {
    pub id: GrantId,
    pub owner: GrantOwner,
    pub epoch: ExecutionEpoch,
    pub expires_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Grant {
    id: GrantId,
    owner: GrantOwner,
    epoch: ExecutionEpoch,
    expires_at: Option<Instant>,
}

/// Single authoritative arbiter of `ExecutionEpoch` and active execution grants.
#[derive(Debug)]
pub struct Authority {
    epoch: ExecutionEpoch,
    active: bool,
    next_id: u64,
    grant: Option<Grant>,
    // Standalone grant arbiters have no Session. Owner always binds its arbiter.
    binding: Option<super::SurfaceBindingRef>,
    committed: Option<ProposalOrigin>,
}

impl Default for Authority {
    fn default() -> Self {
        Self::new()
    }
}

impl Authority {
    pub fn new() -> Self {
        Self {
            epoch: ExecutionEpoch(1),
            active: true,
            next_id: 1,
            grant: None,
            binding: None,
            committed: None,
        }
    }

    pub fn epoch(&self) -> ExecutionEpoch {
        self.epoch
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn clear_expired_or_stale(&mut self, now: Instant) {
        if let Some(grant) = self.grant
            && (!self.active
                || grant.epoch != self.epoch
                || grant.expires_at.is_some_and(|exp| now >= exp))
        {
            self.grant = None;
        }
    }

    /// Returns the active grant owner as of `now`, clearing any expired lease.
    pub fn owner(&mut self, now: Instant) -> Option<GrantOwner> {
        self.clear_expired_or_stale(now);
        self.grant.map(|g| g.owner)
    }

    pub(super) fn expires_at(&self) -> Option<Instant> {
        self.grant.and_then(|g| g.expires_at)
    }

    /// Non-mutating snapshot of the current owner without updating expiry state.
    pub fn current_owner(&self) -> Option<GrantOwner> {
        self.grant
            .filter(|g| {
                self.active
                    && g.epoch == self.epoch
                    && g.expires_at.is_none_or(|exp| Instant::now() < exp)
            })
            .map(|g| g.owner)
    }

    /// Acquires the single foreground grant if unheld or expired.
    pub fn acquire(
        &mut self,
        owner: GrantOwner,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<GrantLease, GrantOwner> {
        if let Some(holder) = self.owner(now) {
            return Err(holder);
        }
        let id = GrantId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let expires_at = ttl.map(|dur| now + dur);
        let grant = Grant {
            id,
            owner,
            epoch: self.epoch,
            expires_at,
        };
        self.grant = Some(grant);
        Ok(GrantLease {
            id,
            owner,
            epoch: self.epoch,
            expires_at,
        })
    }

    pub(super) fn bind(&mut self, binding: super::SurfaceBindingRef) {
        self.binding = Some(binding);
        self.committed = None;
    }

    pub(super) fn commit(&mut self, origin: ProposalOrigin) {
        self.committed = Some(origin);
    }

    pub(super) fn retire(&mut self) {
        self.committed = None;
    }

    pub(super) fn bound_to(&self, binding: super::SurfaceBindingRef) -> bool {
        self.binding == Some(binding)
    }

    /// Checks whether an asynchronous proposal remains valid under current authority.
    pub fn permits(&self, origin: &ProposalOrigin) -> bool {
        self.active
            && origin.epoch == self.epoch
            && origin.turn_id != 0
            && (self.binding.is_none() || self.committed.as_ref() == Some(origin))
    }

    /// Immediately invalidates any active grant and bumps `ExecutionEpoch`.
    pub fn revoke(&mut self) -> ExecutionEpoch {
        self.epoch = ExecutionEpoch(self.epoch.0.saturating_add(1));
        self.active = false;
        self.retire();
        self.grant = None;
        self.epoch
    }

    /// Re-enables execution authority on explicit reactivation without restoring prior grants.
    pub fn reactivate(&mut self) -> ExecutionEpoch {
        self.active = true;
        self.epoch
    }

    /// Releases the held grant when `id` matches the active grant.
    pub fn release(&mut self, id: GrantId) -> bool {
        if self.grant.is_some_and(|grant| grant.id == id) {
            self.grant = None;
            true
        } else {
            false
        }
    }
}
