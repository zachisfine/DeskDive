//! Passive nonblocking audio tap shared between voice backends and operator recording.
//! Zero lock or allocation when no recording subscriber is active.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{self, Receiver, SyncSender},
};

pub const TAP_MIC_RATE_HZ: u32 = 16_000;
pub const TAP_PLAYBACK_RATE_HZ: u32 = 24_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapSource {
    Mic16k,
    Playback24k,
}

pub struct AudioTapFrame {
    pub source: TapSource,
    pub timestamp_ns: u64,
    pub samples: Vec<i16>,
    _slot: Option<Slot>,
}

impl std::fmt::Debug for AudioTapFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioTapFrame")
            .field("source", &self.source)
            .field("samples", &self.samples.len())
            .finish_non_exhaustive()
    }
}

impl Clone for AudioTapFrame {
    fn clone(&self) -> Self {
        Self {
            source: self.source,
            timestamp_ns: self.timestamp_ns,
            samples: self.samples.clone(),
            _slot: None,
        }
    }
}

impl PartialEq for AudioTapFrame {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
            && self.timestamp_ns == other.timestamp_ns
            && self.samples == other.samples
    }
}

impl Eq for AudioTapFrame {}

#[derive(Debug)]
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

struct Subscription {
    tx: SyncSender<AudioTapFrame>,
    available: Arc<AtomicUsize>,
}

/// Single-subscriber nonblocking PCM observer. Hardware callbacks never block
/// or allocate when inactive, and drop excess frames if the recorder lags.
pub struct AudioTap {
    active: AtomicBool,
    sender: RwLock<Option<Subscription>>,
    dropped: AtomicU64,
}

impl Default for AudioTap {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(false),
            sender: RwLock::new(None),
            dropped: AtomicU64::new(0),
        }
    }
}

impl AudioTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Capacity counts original frames until dropped, including packets the
    /// mixer has received but queued for a future playback timestamp.
    pub fn subscribe(&self, capacity: usize) -> Receiver<AudioTapFrame> {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(capacity);
        *self.sender.write().unwrap() = Some(Subscription {
            tx,
            available: Arc::new(AtomicUsize::new(capacity)),
        });
        self.active.store(true, Ordering::Release);
        rx
    }

    pub fn unsubscribe(&self) {
        self.active.store(false, Ordering::Release);
        *self.sender.write().unwrap() = None;
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn try_push_mic(&self, timestamp_ns: u64, samples: &[i16]) {
        self.try_push(TapSource::Mic16k, timestamp_ns, samples);
    }

    pub fn try_push_playback(&self, timestamp_ns: u64, samples: &[i16]) {
        self.try_push(TapSource::Playback24k, timestamp_ns, samples);
    }

    fn try_push(&self, source: TapSource, timestamp_ns: u64, samples: &[i16]) {
        if samples.is_empty() || !self.active.load(Ordering::Acquire) {
            return;
        }
        let Ok(guard) = self.sender.try_read() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(Subscription { tx, available }) = guard.as_ref() else {
            return;
        };
        // Avoid `fetch_update` (deprecated on newer stable) and `try_update` (post-1.89 MSRV).
        let mut current = available.load(Ordering::Relaxed);
        let acquired = loop {
            let Some(next) = current.checked_sub(1) else {
                break false;
            };
            match available.compare_exchange_weak(
                current,
                next,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(actual) => current = actual,
            }
        };
        if !acquired {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if tx
            .try_send(AudioTapFrame {
                source,
                timestamp_ns,
                samples: samples.to_vec(),
                _slot: Some(Slot(available.clone())),
            })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_original_frames_hold_slots_in_their_own_subscription() {
        let tap = AudioTap::default();
        let old = tap.subscribe(1);
        tap.try_push_mic(0, &[1]);
        let rx = tap.subscribe(1);
        tap.try_push_mic(1, &[2]);
        let frame = rx.try_recv().unwrap();
        let copy = frame.clone();

        drop(old);
        tap.try_push_playback(2, &[3]);
        assert_eq!(tap.dropped_frames(), 1);
        drop(frame);
        tap.try_push_playback(3, &[4]);
        assert_eq!(rx.try_recv().unwrap().timestamp_ns, 3);
        assert_eq!(copy.samples, [2]);
    }
}
