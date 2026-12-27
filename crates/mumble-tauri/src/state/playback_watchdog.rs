//! Keeps the inbound playback stream alive while voice is on.
//!
//! [`PlaybackWatch`] is the pure decision logic (no audio hardware, no
//! clock of its own); [`inbound_playback_watchdog`] is the task that feeds
//! it and restarts the output stream.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::audio::{OpenedOutput, OutputRoute};

use super::audio::Reopen;
use super::types::VoiceState;
use super::SharedState;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Polls without a single output callback before the stream counts as dead.
const STALLED_POLLS: u32 = 3;
/// Minimum wait after the 1st, 2nd, ... consecutive restart.  Retries never
/// stop: giving up would leave the user deaf until they toggle voice.
const BACKOFF_SECS: [u64; 4] = [1, 2, 4, 8];
/// A stream that survives this long resets the backoff.
const HEALTHY_RESET_AGE: Duration = Duration::from_secs(10);

/// What the watchdog can observe about an open output stream.
#[derive(Debug, Clone, Default)]
struct StreamProbe {
    error: Option<String>,
    /// `None` when the backend does not report callbacks.
    ticks: Option<u64>,
    opened: Option<OpenedOutput>,
}

/// Decides when the output stream has to be restarted.
#[derive(Debug, Default)]
struct PlaybackWatch {
    last_ticks: Option<u64>,
    stalled_polls: u32,
    /// Where the last restart was supposed to go.
    last_target: Option<String>,
    restarts: usize,
    last_restart_at: Option<Instant>,
}

impl PlaybackWatch {
    /// Returns the reason when the stream has to be restarted now, and how.
    ///
    /// `stream` is `None` when no stream is open because the previous restart
    /// failed.  `route` is `None` when the OS has no output device at all.
    fn poll(
        &mut self,
        now: Instant,
        stream: Option<&StreamProbe>,
        route: Option<&OutputRoute>,
    ) -> Option<(&'static str, Reopen)> {
        let since_restart = self.last_restart_at.map(|t| now.duration_since(t));
        let Some(fault) = self.fault(stream, route) else {
            if since_restart.is_some_and(|age| age >= HEALTHY_RESET_AGE) {
                self.restarts = 0;
                self.last_restart_at = None;
            }
            return None;
        };
        let target = route.map(|r| r.target.clone());
        // Only repeated attempts on one device have to slow down.
        if target == self.last_target {
            let backoff = BACKOFF_SECS[self.restarts.clamp(1, BACKOFF_SECS.len()) - 1];
            if since_restart.is_some_and(|age| age < Duration::from_secs(backoff)) {
                return None;
            }
        } else {
            self.restarts = 0;
        }
        *self = Self {
            restarts: self.restarts + 1,
            last_restart_at: Some(now),
            last_target: target,
            ..Self::default()
        };
        Some(fault)
    }

    fn fault(
        &mut self,
        stream: Option<&StreamProbe>,
        route: Option<&OutputRoute>,
    ) -> Option<(&'static str, Reopen)> {
        let Some(stream) = stream else {
            return Some(("no_stream", Reopen::Dead));
        };
        if stream.error.is_some() {
            return Some(("stream_error", Reopen::Dead));
        }
        if stream.ticks.is_some() && stream.ticks == self.last_ticks {
            self.stalled_polls += 1;
        } else {
            self.last_ticks = stream.ticks;
            self.stalled_polls = 0;
        }
        if self.stalled_polls >= STALLED_POLLS {
            return Some(("callback_stalled", Reopen::Dead));
        }
        // The selected device was plugged in or out, or the default changed.
        (!stream.opened.as_ref()?.is_on(route?)).then_some(("device_changed", Reopen::Moved))
    }
}

/// Watches the output stream of `session` and restarts it on OS errors,
/// callback stalls and device changes.  Decoders and buffered audio in the
/// `AudioMixer` are kept.
pub(super) async fn inbound_playback_watchdog(session: Arc<Mutex<SharedState>>) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = PlaybackWatch::default();

    loop {
        let _ = interval.tick().await;

        let Ok(selected) = session.lock().map(|s| s.audio.settings.selected_output_device.clone()) else {
            break;
        };
        // Usually microseconds, but a new device can take long to describe.
        let route = tokio::task::spawn_blocking(move || crate::audio::output_route(selected.as_deref()))
            .await
            .ok()
            .flatten();

        let stream = {
            let Ok(state) = session.lock() else {
                break;
            };
            // No mixer means the inbound pipeline was torn down.
            if state.audio.voice_state == VoiceState::Inactive || state.audio.mixer.is_none() {
                break;
            }
            state.audio.mixing_playback.as_ref().map(|pb| StreamProbe {
                error: pb.stream_error(),
                ticks: pb.callback_ticks(),
                opened: pb.opened_output(),
            })
        };

        let Some((reason, reopen)) = watch.poll(Instant::now(), stream.as_ref(), route.as_ref()) else {
            continue;
        };
        warn!(?stream, ?route, "inbound playback: restarting output stream ({reason})");
        match super::audio::recover_inbound_playback(Arc::clone(&session), reopen).await {
            Ok(()) => info!("inbound playback: output stream restarted"),
            Err(e) => warn!("inbound playback: restart failed, will retry: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(device: &str) -> OpenedOutput {
        OpenedOutput { device: device.into(), moves_with_default: false }
    }

    fn playing_on(device: OpenedOutput, ticks: u64) -> StreamProbe {
        StreamProbe { error: None, ticks: Some(ticks), opened: Some(device) }
    }

    fn healthy(ticks: u64) -> StreamProbe {
        playing_on(opened("Speakers"), ticks)
    }

    fn route(target: &str, default: &str) -> OutputRoute {
        OutputRoute { target: target.into(), default: Some(default.into()) }
    }

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    fn reason(action: Option<(&'static str, Reopen)>) -> Option<&'static str> {
        action.map(|(reason, _)| reason)
    }

    #[test]
    fn healthy_stream_is_left_alone() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        for s in 0..60 {
            let action = watch.poll(at(t0, s), Some(&healthy(s * 100)), Some(&route("Speakers", "Speakers")));
            assert_eq!(action, None);
        }
    }

    #[test]
    fn failed_restart_is_retried_with_backoff_and_never_given_up() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        // The device is gone for good: every restart fails and leaves no stream.
        let restarts: Vec<u64> = (0..40)
            .filter(|&s| reason(watch.poll(at(t0, s), None, None)) == Some("no_stream"))
            .collect();
        assert_eq!(restarts, [0, 1, 3, 7, 15, 23, 31, 39]);
    }

    #[test]
    fn stream_that_stops_or_never_starts_calling_back_is_restarted() {
        let t0 = Instant::now();
        let mut stopped = PlaybackWatch::default();
        assert_eq!(stopped.poll(t0, Some(&healthy(10)), None), None);
        assert_eq!(stopped.poll(at(t0, 1), Some(&healthy(20)), None), None);
        assert_eq!(stopped.poll(at(t0, 2), Some(&healthy(20)), None), None);
        assert_eq!(stopped.poll(at(t0, 3), Some(&healthy(20)), None), None);
        assert_eq!(
            stopped.poll(at(t0, 4), Some(&healthy(20)), None),
            Some(("callback_stalled", Reopen::Dead))
        );

        let mut never_started = PlaybackWatch::default();
        let first = (0..10).find(|&s| never_started.poll(at(t0, s), Some(&healthy(0)), None).is_some());
        assert_eq!(first, Some(3));
    }

    #[test]
    fn backend_without_tick_support_is_not_treated_as_stalled() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        for s in 0..20 {
            assert_eq!(watch.poll(at(t0, s), Some(&StreamProbe::default()), None), None);
        }
    }

    #[test]
    fn default_device_change_restarts_once() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        assert_eq!(watch.poll(t0, Some(&healthy(1)), Some(&route("Speakers", "Speakers"))), None);
        let headset = route("Headset", "Headset");
        assert_eq!(
            watch.poll(at(t0, 1), Some(&healthy(2)), Some(&headset)),
            Some(("device_changed", Reopen::Moved))
        );
        for s in 2..20 {
            assert_eq!(watch.poll(at(t0, s), Some(&playing_on(opened("Headset"), s)), Some(&headset)), None);
        }
    }

    #[test]
    fn selected_device_is_used_again_when_it_comes_back() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        // The selected headset is unplugged: playing on the default is right.
        let missing = route("Speakers", "Speakers");
        assert_eq!(watch.poll(t0, Some(&healthy(1)), Some(&missing)), None);
        let back = route("Headset", "Speakers");
        assert_eq!(reason(watch.poll(at(t0, 1), Some(&healthy(2)), Some(&back))), Some("device_changed"));
    }

    #[test]
    fn selected_device_keeps_the_sound_when_the_os_default_moves_away() {
        let t0 = Instant::now();
        let moved = route("Speakers", "Headset");
        // Opened as a stream of its own: nothing to do.
        assert_eq!(PlaybackWatch::default().poll(t0, Some(&healthy(1)), Some(&moved)), None);
        // Opened while it was the default: CoreAudio has moved the sound.
        let follows = OpenedOutput { moves_with_default: true, ..opened("Speakers") };
        assert_eq!(
            PlaybackWatch::default().poll(t0, Some(&playing_on(follows, 1)), Some(&moved)),
            Some(("device_changed", Reopen::Moved))
        );
    }

    #[test]
    fn switching_quickly_between_devices_is_not_slowed_down() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        let mut playing = "Speakers";
        for (s, next) in (0..).zip(["Headset", "Monitor", "Speakers", "Headset", "Monitor"]) {
            let action = watch.poll(at(t0, s), Some(&playing_on(opened(playing), s)), Some(&route(next, next)));
            assert_eq!(reason(action), Some("device_changed"), "switch to {next}");
            playing = next;
        }
    }

    #[test]
    fn a_device_that_cannot_be_opened_is_retried_with_backoff() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        let broken = route("Broken", "Speakers");
        // The old stream keeps playing while the new device refuses to open.
        let tries: Vec<u64> = (0..20)
            .filter(|&s| watch.poll(at(t0, s), Some(&healthy(s)), Some(&broken)).is_some())
            .collect();
        assert_eq!(tries, [0, 1, 3, 7, 15]);
    }

    #[test]
    fn backoff_resets_after_a_healthy_period() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        for s in 0..8 {
            let _ = watch.poll(at(t0, s), None, None);
        }
        assert!(watch.restarts >= 3);
        for s in 8..20 {
            assert_eq!(watch.poll(at(t0, s), Some(&healthy(s)), None), None);
        }
        assert_eq!(watch.restarts, 0);
        assert_eq!(reason(watch.poll(at(t0, 20), None, None)), Some("no_stream"));
        assert_eq!(reason(watch.poll(at(t0, 21), None, None)), Some("no_stream"));
    }

    #[tokio::test]
    async fn watchdog_ends_when_the_inbound_pipeline_is_gone() {
        let mut state = SharedState::default();
        state.audio.voice_state = VoiceState::Muted;
        let session = Arc::new(Mutex::new(state));
        let ended = tokio::time::timeout(Duration::from_secs(5), inbound_playback_watchdog(session)).await;
        assert!(ended.is_ok());
    }
}
