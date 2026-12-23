//! Owner-managed committed context, independent of the optional session event stream.
use crate::models::brain::UsageScope;
use std::time::Duration;

pub mod projection;
pub mod session;

pub use projection::{ContextHandover, HttpProjection, LiveContext, TaskOutcome};
pub use session::{Objective, PinnedAnchor, SessionContext, TaskRecord};

/// Only a live occupancy limit or connection end can request a socket drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetAction {
    Keep,
    LocalEviction,
    RebuildPrompt,
    DrainConnection,
}

impl BudgetAction {
    pub fn local(evicted: bool) -> Self {
        if evicted {
            Self::LocalEviction
        } else {
            Self::Keep
        }
    }

    pub fn per_request(replay_bytes: usize, high_water: usize) -> Self {
        if replay_bytes >= high_water {
            Self::RebuildPrompt
        } else {
            Self::Keep
        }
    }

    pub fn live(scope: UsageScope, used: u64, limit: Option<u64>) -> Self {
        if scope == UsageScope::Live && limit.is_some_and(|max| used >= max) {
            Self::DrainConnection
        } else {
            Self::Keep
        }
    }

    pub fn connection_lifetime(age: Duration, limit: Option<Duration>, go_away: bool) -> Self {
        if go_away || limit.is_some_and(|max| age >= max) {
            Self::DrainConnection
        } else {
            Self::Keep
        }
    }

    pub fn requires_socket_rotation(self) -> bool {
        self == Self::DrainConnection
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_live_occupancy_or_connection_end_requests_a_socket_drain() {
        use BudgetAction::*;
        assert_eq!(BudgetAction::local(true), LocalEviction);
        assert_eq!(BudgetAction::per_request(99, 100), Keep);
        assert_eq!(BudgetAction::per_request(100, 100), RebuildPrompt);
        assert!(!RebuildPrompt.requires_socket_rotation());
        for scope in [
            UsageScope::PerRequest,
            UsageScope::Cumulative,
            UsageScope::Unknown,
        ] {
            assert_eq!(BudgetAction::live(scope, 999, Some(100)), Keep);
        }
        assert_eq!(BudgetAction::live(UsageScope::Live, 999, None), Keep);
        assert_eq!(
            BudgetAction::live(UsageScope::Live, 100, Some(100)),
            DrainConnection
        );
        let limit = Duration::from_secs(30);
        assert_eq!(BudgetAction::connection_lifetime(limit, None, false), Keep);
        assert_eq!(
            BudgetAction::connection_lifetime(limit, Some(limit), false),
            DrainConnection
        );
        assert_eq!(
            BudgetAction::connection_lifetime(Duration::ZERO, None, true),
            DrainConnection
        );
    }
}
