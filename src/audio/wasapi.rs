//! Keep WASAPI's native microphone layout, even for four-channel arrays.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use cpal::{Error, ErrorKind, SupportedStreamConfig, SupportedStreamConfigRange};
use tokio::sync::mpsc;

use super::{
    AudioError, AudioTap, CaptureEvent, Pcm, TAP_MIC_RATE_HZ, VoiceDeviceState, microphone,
};

type Frames = mpsc::Sender<Result<Pcm, AudioError>>;

pub(super) async fn capture(
    tx: Frames,
    tap: Option<Arc<AudioTap>>,
    state: Arc<Mutex<VoiceDeviceState>>,
) {
    supervise(
        &tx,
        |events, stalled| {
            let tx = tx.clone();
            let tap = tap.clone();
            async move {
                tokio::task::spawn_blocking(move || microphone(tx, events, tap, stalled))
                    .await
                    .map_err(|e| Error::with_message(ErrorKind::Other, e.to_string()))?
            }
        },
        move |next| {
            *state.lock().unwrap_or_else(|e| e.into_inner()) = next.clone();
            let (state, attempt) = match next {
                VoiceDeviceState::Healthy => ("healthy", None),
                VoiceDeviceState::Recovering { attempt } => ("recovering", Some(attempt)),
                VoiceDeviceState::Degraded { .. } => ("degraded", None),
            };
            tracing::info!(state, attempt, "microphone_state_changed");
        },
    )
    .await;
}

async fn supervise<S, F: Future<Output = Result<S, Error>>>(
    tx: &Frames,
    mut open: impl FnMut(mpsc::Sender<CaptureEvent>, bool) -> F,
    mut changed: impl FnMut(VoiceDeviceState),
) {
    const BACKOFF_MS: [u64; 5] = [100, 200, 400, 800, 1600];
    let mut attempt = 0;
    let mut started = false;
    let mut stalled = false;
    loop {
        // Separate channels keep a stale stream's errors out of its replacement.
        let (notify, mut events) = mpsc::channel(2);
        let result = tokio::select! {
            biased;
            _ = tx.closed() => return,
            result = open(notify, stalled) => result,
        };
        let error = match result {
            Err(error) => error,
            Ok(_stream) => {
                started = true;
                let mut awaiting_packet = true;
                loop {
                    let event = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        event = events.recv() => event,
                        // #110: play() may succeed but never call the data
                        // callback. Even a packet of zeros proves it is running.
                        _ = tokio::time::sleep(Duration::from_secs(2)), if awaiting_packet => {
                            stalled = true;
                            break Error::with_message(ErrorKind::StreamInvalidated,
                                "WASAPI microphone started but delivered no PCM");
                        }
                    };
                    match event {
                        Some(Err(error)) => break error,
                        None => break ErrorKind::StreamInvalidated.into(),
                        Some(Ok(())) if awaiting_packet => {
                            awaiting_packet = false;
                            stalled = false;
                            attempt = 0;
                            changed(VoiceDeviceState::Healthy);
                        }
                        Some(Ok(())) => {}
                    }
                }
            }
        };
        // CPAL maps AUDCLNT_E_DEVICE_INVALIDATED to DeviceNotAvailable and
        // reports a change of the default capture endpoint as StreamInvalidated.
        if matches!(
            error.kind(),
            ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated | ErrorKind::DeviceBusy
        ) && let Some(&delay) = BACKOFF_MS.get(attempt)
        {
            attempt += 1;
            changed(VoiceDeviceState::Recovering {
                attempt: attempt as u8,
            });
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(Duration::from_millis(delay)) => continue,
            }
        }
        let reason = error.to_string();
        changed(VoiceDeviceState::Degraded {
            reason: reason.clone(),
        });
        let failure = if started {
            AudioError::Capture(reason)
        } else {
            AudioError::Unavailable(reason)
        };
        let _ = tx.send(Err(failure)).await;
        return;
    }
}

pub(super) fn negotiate<S, I: IntoIterator<Item = SupportedStreamConfigRange>>(
    default: Result<SupportedStreamConfig, Error>,
    supported: impl FnOnce() -> Result<I, Error>,
    stalled: bool,
    mut open: impl FnMut(SupportedStreamConfig) -> Result<S, Error>,
) -> Result<S, Error> {
    let native = default.as_ref().ok().copied();
    let rejected = |error: &Error| {
        matches!(
            error.kind(),
            ErrorKind::UnsupportedConfig | ErrorKind::InvalidInput
        ) || (error.kind() == ErrorKind::BackendError && native.is_some_and(|c| c.channels() > 2))
    };
    // On a stalled array try the other advertised layouts/formats first.
    // Keep the native layout as a candidate even on four-channel-only devices.
    let fallback = match default {
        Ok(config) if stalled && config.channels() > 2 => Ok(config),
        default => match default.and_then(&mut open) {
            Err(error) if rejected(&error) => Err(error),
            result => return result,
        },
    };
    let mut ranges: Vec<_> = supported()?.into_iter().collect();
    ranges.sort_unstable_by(|a, b| b.cmp_default_heuristics(a));
    for range in ranges {
        let config = range
            .try_with_sample_rate(TAP_MIC_RATE_HZ)
            .or_else(|| range.try_with_standard_sample_rate())
            .unwrap_or_else(|| range.with_max_sample_rate());
        if native.is_some_and(|c| {
            c.config() == config.config() && c.sample_format() == config.sample_format()
        }) {
            continue;
        }
        match open(config) {
            Err(error) if rejected(&error) => continue,
            result => return result,
        }
    }
    fallback.and_then(open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SampleFormat;
    use std::future::ready;

    #[tokio::test(start_paused = true)]
    async fn fresh_supervisor_reports_healthy_on_the_first_packet() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut states = Vec::new();
        let task = supervise(
            &tx,
            |events, _| {
                events.try_send(Ok(())).unwrap();
                tx.try_send(Ok(vec![42])).unwrap();
                ready(Ok(events))
            },
            |state| states.push(state),
        );
        tokio::join!(task, async {
            assert_eq!(rx.recv().await.unwrap().unwrap(), [42]);
            drop(rx);
        });
        assert_eq!(states, [VoiceDeviceState::Healthy]);
    }

    #[tokio::test(start_paused = true)]
    async fn array_that_opens_without_packets_retries_an_advertised_format() {
        let (tx, mut rx) = mpsc::channel(1);
        let native = SupportedStreamConfig::new(4, 48_000, Default::default(), SampleFormat::F32);
        let other = SupportedStreamConfigRange::new(
            4,
            48_000,
            48_000,
            Default::default(),
            SampleFormat::I16,
        );
        let mut formats = Vec::new();
        let task = supervise(
            &tx,
            |events, stalled| {
                let config = negotiate(Ok(native), || Ok([other]), stalled, Ok).unwrap();
                formats.push(config.sample_format());
                if config.sample_format() == SampleFormat::I16 {
                    events.try_send(Ok(())).unwrap();
                    tx.try_send(Ok(vec![0; 320])).unwrap();
                }
                ready(Ok(events))
            },
            |_| {},
        );
        let user = async {
            assert_eq!(rx.recv().await.unwrap().unwrap(), [0; 320]);
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(rx);
        };
        tokio::join!(task, user);
        assert_eq!(formats, [SampleFormat::F32, SampleFormat::I16]);
    }

    #[tokio::test(start_paused = true)]
    async fn invalidation_reopens_without_reporting_a_transient_error() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut states = Vec::new();
        let mut opens = 0;
        let task = supervise(
            &tx,
            |events, _| {
                opens += 1;
                match opens {
                    1 => events
                        .try_send(Err(ErrorKind::DeviceNotAvailable.into()))
                        .unwrap(),
                    2 => return ready(Err(ErrorKind::DeviceBusy.into())),
                    _ => {
                        events.try_send(Ok(())).unwrap();
                        tx.try_send(Ok(vec![42])).unwrap();
                    }
                }
                ready(Ok(events))
            },
            |state| states.push(state),
        );
        let user = async {
            assert_eq!(rx.recv().await.unwrap().unwrap(), [42]);
            drop(rx);
        };
        tokio::join!(task, user);
        assert_eq!(
            states,
            [
                VoiceDeviceState::Recovering { attempt: 1 },
                VoiceDeviceState::Recovering { attempt: 2 },
                VoiceDeviceState::Healthy,
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_invalidation_before_first_packet_exhausts_the_budget() {
        let (tx, mut rx) = mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let mut states = Vec::new();
        supervise(
            &tx,
            |events, _| {
                let error = Error::with_message(ErrorKind::StreamInvalidated, "endpoint lost");
                events.try_send(Err(error)).unwrap();
                ready(Ok(events))
            },
            |state| {
                assert!(states.len() < 6);
                states.push(state);
            },
        )
        .await;
        assert_eq!(start.elapsed(), Duration::from_millis(3_100));
        assert!(
            matches!(states.last(), Some(VoiceDeviceState::Degraded { reason }) if reason == "endpoint lost")
        );
        assert!(
            matches!(rx.try_recv(), Ok(Err(AudioError::Capture(reason))) if reason == "endpoint lost")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_capture_interrupts_backoff_without_reopening() {
        let (tx, rx) = mpsc::channel(1);
        let mut states = Vec::new();
        let start = tokio::time::Instant::now();
        let task = supervise(
            &tx,
            |_, _| ready(Err::<(), _>(ErrorKind::DeviceNotAvailable.into())),
            |state| states.push(state),
        );
        tokio::join!(task, async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            drop(rx);
        });
        assert_eq!(states, [VoiceDeviceState::Recovering { attempt: 1 }]);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn format_negotiation_propagates_device_and_permission_errors() {
        let native = SupportedStreamConfig::new(4, 48_000, Default::default(), SampleFormat::F32);
        for kind in [ErrorKind::DeviceNotAvailable, ErrorKind::PermissionDenied] {
            let error = Error::with_message(kind, "original WASAPI diagnostic");
            let result = negotiate(
                Ok(native),
                || -> Result<[_; 0], _> { panic!("unexpected format probe") },
                false,
                |_| Err::<(), _>(error.clone()),
            );
            assert_eq!(result, Err(error));
        }
    }

    #[test]
    fn rejected_four_channel_default_uses_an_advertised_format() {
        let native = SupportedStreamConfig::new(4, 48_000, Default::default(), SampleFormat::F32);
        let range =
            |format| SupportedStreamConfigRange::new(4, 48_000, 48_000, Default::default(), format);
        let mut tried = Vec::new();
        let selected = negotiate(
            Ok(native),
            || Ok([range(SampleFormat::F32), range(SampleFormat::I16)]),
            false,
            |config| {
                tried.push(config);
                if config == native {
                    Err(ErrorKind::UnsupportedConfig.into())
                } else {
                    Ok(config)
                }
            },
        )
        .unwrap();
        assert_eq!(selected, range(SampleFormat::I16).with_max_sample_rate());
        assert_eq!(tried, [native, selected]);
    }
}
