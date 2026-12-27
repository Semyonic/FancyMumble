//! Keeps the inbound playback stream alive while voice is on.
//!
//! [`PlaybackWatch`] is the pure decision logic (no audio hardware, no
//! clock of its own); [`inbound_playback_watchdog`] is the task that feeds
//! it and restarts the output stream.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{info, warn};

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
    opened_device: Option<String>,
}

/// Decides when the output stream has to be restarted.
#[derive(Debug, Default)]
struct PlaybackWatch {
    last_ticks: Option<u64>,
    stalled_polls: u32,
    /// Baseline for default-device changes when the backend could not name
    /// the device it opened.
    known_default: Option<String>,
    restarts: usize,
    last_restart_at: Option<Instant>,
}

impl PlaybackWatch {
    /// Returns the reason when the stream has to be restarted now.
    ///
    /// `stream` is `None` when no stream is open because the previous restart
    /// failed.  `default_device` is the current OS default output, or `None`
    /// when it was not polled or the user selected a specific device.
    fn poll(
        &mut self,
        now: Instant,
        stream: Option<&StreamProbe>,
        default_device: Option<&str>,
    ) -> Option<&'static str> {
        let since_restart = self.last_restart_at.map(|t| now.duration_since(t));
        let Some(reason) = self.fault(stream, default_device) else {
            if since_restart.is_some_and(|age| age >= HEALTHY_RESET_AGE) {
                self.restarts = 0;
                self.last_restart_at = None;
            }
            return None;
        };
        let backoff = BACKOFF_SECS[self.restarts.clamp(1, BACKOFF_SECS.len()) - 1];
        if since_restart.is_some_and(|age| age < Duration::from_secs(backoff)) {
            return None;
        }
        *self = Self {
            restarts: self.restarts + 1,
            last_restart_at: Some(now),
            ..Self::default()
        };
        Some(reason)
    }

    fn fault(&mut self, stream: Option<&StreamProbe>, default_device: Option<&str>) -> Option<&'static str> {
        let Some(stream) = stream else {
            return Some("no_stream");
        };
        if stream.error.is_some() {
            return Some("stream_error");
        }
        if stream.ticks.is_some() && stream.ticks == self.last_ticks {
            self.stalled_polls += 1;
        } else {
            self.last_ticks = stream.ticks;
            self.stalled_polls = 0;
        }
        if self.stalled_polls >= STALLED_POLLS {
            return Some("callback_stalled");
        }
        let current = default_device?;
        match stream.opened_device.as_deref().or(self.known_default.as_deref()) {
            Some(opened) if opened != current => Some("default_output_changed"),
            Some(_) => None,
            None => {
                self.known_default = Some(current.to_string());
                None
            }
        }
    }
}

/// Watches the output stream of `session` and restarts it on OS errors,
/// callback stalls and default device changes.  Decoders and buffered audio
/// in the `AudioMixer` are kept.
pub(super) async fn inbound_playback_watchdog(session: Arc<Mutex<SharedState>>) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = PlaybackWatch::default();
    let mut polls: u32 = 0;

    loop {
        let _ = interval.tick().await;
        polls = polls.wrapping_add(1);

        let (stream, follows_default) = {
            let Ok(state) = session.lock() else {
                break;
            };
            // No mixer means the inbound pipeline was torn down.
            if state.audio.voice_state == VoiceState::Inactive || state.audio.mixer.is_none() {
                break;
            }
            let stream = state.audio.mixing_playback.as_ref().map(|pb| StreamProbe {
                error: pb.stream_error(),
                ticks: pb.callback_ticks(),
                opened_device: pb.opened_device_name(),
            });
            (stream, state.audio.settings.selected_output_device.is_none())
        };

        // CoreAudio moves a default output stream to the new default by itself.
        // Elsewhere, asking costs a device query, so do it every other poll.
        let poll_default = !cfg!(target_os = "macos") && polls.is_multiple_of(2);
        let default_device = (follows_default && poll_default)
            .then(crate::audio::default_output_device_name)
            .flatten();

        let Some(reason) = watch.poll(Instant::now(), stream.as_ref(), default_device.as_deref()) else {
            continue;
        };
        warn!(?stream, ?default_device, "inbound playback: restarting output stream ({reason})");
        match super::audio::recover_inbound_playback(&session) {
            Ok(()) => info!("inbound playback: output stream restarted"),
            Err(e) => warn!("inbound playback: restart failed, will retry: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy(ticks: u64) -> StreamProbe {
        StreamProbe { ticks: Some(ticks), opened_device: Some("Speakers".into()), ..Default::default() }
    }

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    #[test]
    fn healthy_stream_is_left_alone() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        for s in 0..60 {
            assert_eq!(watch.poll(at(t0, s), Some(&healthy(s * 100)), Some("Speakers")), None);
        }
    }

    #[test]
    fn failed_restart_is_retried_with_backoff_and_never_given_up() {
        let t0 = Instant::now();
        let mut watch = PlaybackWatch::default();
        // The device is gone for good: every restart fails and leaves no stream.
        let restarts: Vec<u64> = (0..40)
            .filter(|&s| watch.poll(at(t0, s), None, None) == Some("no_stream"))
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
        assert_eq!(stopped.poll(at(t0, 4), Some(&healthy(20)), None), Some("callback_stalled"));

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
        assert_eq!(watch.poll(t0, Some(&healthy(1)), Some("Speakers")), None);
        assert_eq!(
            watch.poll(at(t0, 1), Some(&healthy(2)), Some("Headset")),
            Some("default_output_changed")
        );
        let on_headset = |ticks| StreamProbe { opened_device: Some("Headset".into()), ..healthy(ticks) };
        for s in 2..20 {
            assert_eq!(watch.poll(at(t0, s), Some(&on_headset(s)), Some("Headset")), None);
        }
    }

    #[test]
    fn unnamed_device_does_not_cause_a_restart_loop_but_still_follows_the_default() {
        let t0 = Instant::now();
        let unnamed = |ticks| StreamProbe { opened_device: None, ..healthy(ticks) };
        let mut watch = PlaybackWatch::default();
        for s in 0..20 {
            assert_eq!(watch.poll(at(t0, s), Some(&unnamed(s)), Some("Speakers")), None);
        }
        assert_eq!(
            watch.poll(at(t0, 20), Some(&unnamed(20)), Some("Headset")),
            Some("default_output_changed")
        );
        for s in 21..40 {
            assert_eq!(watch.poll(at(t0, s), Some(&unnamed(s)), Some("Headset")), None);
        }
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
        assert_eq!(watch.poll(at(t0, 20), None, None), Some("no_stream"));
        assert_eq!(watch.poll(at(t0, 21), None, None), Some("no_stream"));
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
