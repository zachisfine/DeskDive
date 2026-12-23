use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{RefusalCode, SurfaceBindingRef};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(25);
pub const CONTROL_LOSS_TIMEOUT: Duration = Duration::from_millis(75);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    pub binding: SurfaceBindingRef,
    #[serde(with = "crate::decimal")]
    pub nonce: u64,
}

/// Poll independently of capture and gesture queues. Control loss requires
/// revocation and local release. A late heartbeat cannot restore the binding.
pub struct ControlWatchdog {
    last_sent: Instant,
    last_contact: Instant,
    challenge: Health,
    acknowledged: u64,
}

impl ControlWatchdog {
    pub fn new(binding: SurfaceBindingRef, now: Instant) -> Self {
        Self {
            last_sent: now,
            last_contact: now,
            challenge: Health { binding, nonce: 0 },
            acknowledged: 0,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.last_contact + CONTROL_LOSS_TIMEOUT
    }

    pub fn control_lost(&self, now: Instant) -> bool {
        now.duration_since(self.last_contact) >= CONTROL_LOSS_TIMEOUT
    }

    pub fn poll(&mut self, now: Instant) -> Result<Option<Health>, RefusalCode> {
        if self.control_lost(now) {
            return Err(RefusalCode::SurfaceRevoked);
        }
        if now.duration_since(self.last_sent) < HEARTBEAT_INTERVAL {
            return Ok(None);
        }
        self.last_sent = now;
        self.challenge.nonce += 1;
        Ok(Some(self.challenge))
    }

    /// Runtime side. Only an outstanding challenge can extend control.
    pub fn respond(&mut self, reply: Health, now: Instant) -> Result<(), RefusalCode> {
        if reply.nonce > self.challenge.nonce {
            return Err(RefusalCode::StaleContext);
        }
        self.echo(reply, now).map(|_| ())
    }

    /// Adapter side. A separate local watchdog detects a lost runtime even
    /// when no gesture is in flight.
    pub fn echo(&mut self, challenge: Health, now: Instant) -> Result<Health, RefusalCode> {
        if self.control_lost(now) || challenge.binding != self.challenge.binding {
            return Err(RefusalCode::SurfaceRevoked);
        }
        if challenge.nonce <= self.acknowledged {
            return Err(RefusalCode::StaleContext);
        }
        self.acknowledged = challenge.nonce;
        self.last_contact = now;
        Ok(challenge)
    }
}
