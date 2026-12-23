//! Protocol-specific framing for realtime and decision exchanges.
pub(super) mod decisions;
pub(super) mod realtime;
pub(super) mod systemone;
pub(super) mod turn;

use super::{
    InteractiveCapabilities, ModelError, NegotiatedSession, PlaybackKey, PlaybackPrecision,
};
use crate::audio::PlaybackPosition;

/// A successful handshake with no declarations grants no optional features.
pub(super) type Setup<'a> = futures::future::BoxFuture<'a, Result<NegotiatedSession, ModelError>>;

/// Internal only. Codecs emit just the fields supported by their dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackReport {
    Playback(PlaybackPosition),
    Truncate(PlaybackPosition),
}

impl PlaybackReport {
    pub fn from_position(
        caps: InteractiveCapabilities,
        key: PlaybackKey,
        position: Option<PlaybackPosition>,
        interrupted: bool,
    ) -> Option<Self> {
        let position = position?;
        if !caps.audio_output
            || position.key != key
            || position.precision == PlaybackPrecision::Unknown
        {
            return None;
        }
        if interrupted && caps.truncate {
            Some(Self::Truncate(position))
        } else if caps.cumulative_ack {
            Some(Self::Playback(position))
        } else {
            None
        }
    }
}
