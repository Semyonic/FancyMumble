//! Acoustic echo cancellation for people who listen on loudspeakers.
//!
//! The microphone picks up what the speakers play, and the others hear
//! themselves.  WebRTC's AEC3 removes that part of the microphone signal once
//! it is told what was played.  The [`EchoCanceller`] is shared between the
//! output callback, which records what it plays, and the microphone's filter
//! chain.  It outlives both: what it has learned about the room is still
//! right after the next push-to-talk press.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mumble_protocol::audio::filter::AudioFilter;
use mumble_protocol::audio::sample::AudioFrame;
use mumble_protocol::error::Result;
use sonora::config::{EchoCanceller3Config, TransparentModeType};
use sonora::{AudioProcessing, Config, StreamConfig};

const RATE: u32 = 48_000;
/// AEC3 works on 10 ms at a time.
const FRAME: usize = 480;
/// Played audio that waits longer than this is of no use any more, 250 ms.
const MAX_WAITING: usize = 12_000;
/// How long to watch before concluding that more waits than necessary, 10 s.
/// Without a reserve every late output callback shifts the reference, and AEC3
/// has to start over.
const DRIFT_FRAMES: u32 = 1_000;

pub(crate) struct EchoCanceller {
    /// Open microphones that want to know what is played.
    listeners: AtomicUsize,
    /// How often a microphone was opened.
    opened: AtomicUsize,
    played: Mutex<Played>,
    engine: Mutex<Option<AudioProcessing>>,
}

struct Played {
    waiting: VecDeque<f32>,
    least_waiting: usize,
    frames: u32,
}

impl Default for Played {
    fn default() -> Self {
        Self { waiting: VecDeque::new(), least_waiting: usize::MAX, frames: 0 }
    }
}

impl Played {
    fn push(&mut self, samples: &[f32]) {
        self.waiting.extend(samples.iter().map(|s| if s.is_finite() { *s } else { 0.0 }));
        let excess = self.waiting.len().saturating_sub(MAX_WAITING);
        let _ = self.waiting.drain(..excess);
    }

    /// The next 10 ms, at the pace of the microphone.
    ///
    /// The sound card takes audio in larger pieces, so some of it waits here.
    /// If too little does, one whole frame of silence shifts everything back
    /// once, instead of a few samples again and again: AEC3 has to find the
    /// delay again after every shift.  The same goes for the opposite case,
    /// when the output's clock is faster than the microphone's.
    fn next_frame(&mut self) -> [f32; FRAME] {
        let mut frame = [0.0; FRAME];
        if self.waiting.len() < FRAME {
            self.restart_watch();
            return frame;
        }
        for (to, from) in frame.iter_mut().zip(self.waiting.drain(..FRAME)) {
            *to = from;
        }
        self.least_waiting = self.least_waiting.min(self.waiting.len());
        self.frames += 1;
        if self.frames >= DRIFT_FRAMES {
            // All of it at once.  After the microphone lost some audio this can
            // be a lot, and while the reference lags behind the echo nothing is
            // removed at all.
            let needless = (self.least_waiting / FRAME).saturating_sub(1) * FRAME;
            let _ = self.waiting.drain(..needless);
            self.restart_watch();
        }
        frame
    }

    fn restart_watch(&mut self) {
        self.least_waiting = usize::MAX;
        self.frames = 0;
    }
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self {
            listeners: AtomicUsize::new(0),
            opened: AtomicUsize::new(0),
            played: Mutex::default(),
            // Built with the first filter, most people never need it.
            engine: Mutex::new(None),
        }
    }
}

impl EchoCanceller {
    /// Record 48 kHz mono audio that is about to be played.
    pub(crate) fn played(&self, samples: &[f32]) {
        if self.listeners.load(Ordering::Relaxed) > 0 {
            self.played.lock().unwrap_or_else(PoisonError::into_inner).push(samples);
        }
    }

    /// The filter for a microphone that is about to be opened.
    pub(crate) fn filter(self: &Arc<Self>) -> EchoFilter {
        let mut engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        let engine = engine.get_or_insert_with(new_engine);
        // The delay is a few ms off after a pause.  Any change of the volume
        // makes AEC3 stop trusting its estimate too much, without forgetting
        // the room or that there are headphones.
        engine.set_playout_volume(engine_volume(self.opened.fetch_add(1, Ordering::Relaxed)));
        let _ = self.listeners.fetch_add(1, Ordering::Relaxed);
        EchoFilter { shared: Arc::clone(self), enabled: true, started: false }
    }

    fn remove_echo(&self, microphone: &mut [f32]) {
        // The engine remembers: one NaN would silence every microphone after it.
        for sample in microphone.iter_mut().filter(|s| !s.is_finite()) {
            *sample = 0.0;
        }
        let mut played = self.played.lock().unwrap_or_else(PoisonError::into_inner).next_frame();
        let mut engine = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(engine) = engine.as_mut() else {
            return;
        };
        let (source, input) = (played, microphone.to_vec());
        let cleaned = engine
            .process_render_f32(&[&source], &mut [&mut played])
            .and_then(|()| engine.process_capture_f32(&[&input], &mut [&mut *microphone]));
        if let Err(e) = cleaned {
            tracing::warn!("echo cancellation failed: {e}");
            microphone.copy_from_slice(&input);
        }
    }
}

/// A different value each time, the value itself has no meaning.
fn engine_volume(opened: usize) -> i32 {
    if opened.is_multiple_of(2) { 100 } else { 101 }
}

/// WebRTC's defaults, moved towards keeping one's own voice while others are
/// talking.  In simulated rooms that costs 6 to 13 dB less of it, and still
/// removes 45 dB of echo.
fn new_engine() -> AudioProcessing {
    let mut tuning = EchoCanceller3Config::default();
    tuning.filter.refined.length_blocks = 20;
    tuning.filter.coarse.length_blocks = 20;
    tuning.erle.max_l = 16.0;
    tuning.erle.max_h = 8.0;
    let own_voice = &mut tuning.suppressor.dominant_nearend_detection;
    own_voice.enr_threshold = 1.0;
    own_voice.snr_threshold = 10.0;
    own_voice.trigger_threshold = 4;

    let echo_canceller = sonora::config::EchoCanceller {
        // Notices headphones within 3 s instead of 8 s.
        transparent_mode: TransparentModeType::Hmm,
        ..Default::default()
    };
    AudioProcessing::builder()
        .config(Config { echo_canceller: Some(echo_canceller), ..Default::default() })
        .echo_canceller3_config(tuning)
        .capture_config(StreamConfig::new(RATE, 1))
        .render_config(StreamConfig::new(RATE, 1))
        .build()
}

/// Removes the echo from microphone frames.  Has to be the first filter: AEC3
/// cannot follow the changing level behind an automatic gain control.
pub(crate) struct EchoFilter {
    shared: Arc<EchoCanceller>,
    enabled: bool,
    /// Whether the microphone has delivered something yet.
    started: bool,
}

impl Drop for EchoFilter {
    fn drop(&mut self) {
        let _ = self.shared.listeners.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AudioFilter for EchoFilter {
    fn name(&self) -> &str {
        "EchoCanceller"
    }

    fn process(&mut self, frame: &mut AudioFrame) -> Result<()> {
        if !self.started {
            self.started = true;
            // Opening the microphone takes up to seconds for Bluetooth.  What
            // was played meanwhile would make the reference lag behind.
            *self.shared.played.lock().unwrap_or_else(PoisonError::into_inner) = Played::default();
        }
        for microphone in frame.as_f32_samples_mut().as_chunks_mut::<FRAME>().0 {
            self.shared.remove_echo(microphone);
        }
        Ok(())
    }

    fn reset(&mut self) {}

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mumble_protocol::audio::sample::AudioFormat;

    /// Repeatable noise that swells and fades like syllables.
    fn babble(samples: usize, mut seed: u32) -> Vec<f32> {
        let mut smooth = 0.0;
        (0..samples)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                smooth += 0.3 * ((seed >> 8) as f32 / 8_388_608.0 - 1.0 - smooth);
                let swell = (i as f32 * std::f32::consts::TAU / 12_000.0).sin().max(0.0);
                0.5 * smooth * swell
            })
            .collect()
    }

    /// A direct sound and two reflections, 60 ms after it was played.
    fn echo_of(played: &[f32]) -> Vec<f32> {
        let at = |i: usize, delay: usize| i.checked_sub(2_880 + delay).map_or(0.0, |i| played[i]);
        (0..played.len()).map(|i| 0.4 * at(i, 0) + 0.2 * at(i, 310) - 0.1 * at(i, 1_270)).collect()
    }

    /// Let the sound card take `burst` samples at a time and clean `microphone`,
    /// except for the frames that `lost` says never arrive.
    fn clean_with_losses(
        canceller: &Arc<EchoCanceller>,
        played: &[f32],
        microphone: &[f32],
        burst: usize,
        lost: impl Fn(usize) -> bool,
    ) -> Vec<f32> {
        let mut filter = canceller.filter();
        let mut bursts = played.chunks(burst);
        let mut taken = 0;
        let mut out = Vec::new();
        for (n, frame) in microphone.as_chunks::<FRAME>().0.iter().enumerate() {
            while taken <= n * FRAME {
                bursts.next().into_iter().for_each(|b| canceller.played(b));
                taken += burst;
            }
            if lost(n) {
                out.extend_from_slice(frame);
                continue;
            }
            let data = frame.iter().flat_map(|s| s.to_ne_bytes()).collect();
            let mut frame = AudioFrame { data, format: AudioFormat::MONO_48KHZ_F32, sequence: 0, is_silent: false };
            assert!(filter.process(&mut frame).is_ok());
            out.extend_from_slice(frame.as_f32_samples());
        }
        out
    }

    fn clean(canceller: &Arc<EchoCanceller>, played: &[f32], microphone: &[f32], burst: usize) -> Vec<f32> {
        clean_with_losses(canceller, played, microphone, burst, |_| false)
    }

    fn level(samples: &[f32]) -> f32 {
        10.0 * (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32 + 1e-12).log10()
    }

    #[test]
    fn what_the_speakers_play_is_removed_from_the_microphone() {
        let played = babble(8 * 48_000, 1);
        let microphone = echo_of(&played);
        for burst in [480, 1_114] {
            let out = clean(&Arc::default(), &played, &microphone, burst);
            let late = 4 * 48_000..;
            let removed = level(&microphone[late.clone()]) - level(&out[late]);
            assert!(removed > 25.0, "only {removed:.0} dB with bursts of {burst}");
        }
    }

    #[test]
    fn a_microphone_that_opens_slowly_or_loses_audio_is_followed() {
        for (what, seconds, lost) in [("opened late", 8, 0..30), ("hiccup", 25, 300..312)] {
            let played = babble((seconds + 4) * 48_000, 1);
            let microphone = echo_of(&played);
            let out = clean_with_losses(&Arc::default(), &played, &microphone, 1_114, |n| lost.contains(&n));
            let late = seconds * 48_000..;
            let removed = level(&microphone[late.clone()]) - level(&out[late]);
            assert!(removed > 25.0, "{what}: only {removed:.0} dB");
        }
    }

    #[test]
    fn a_broken_sample_does_not_silence_the_microphone_for_good() {
        let voice = babble(3 * 48_000, 7);
        let canceller = Arc::default();
        let _ = clean(&canceller, &[f32::INFINITY; FRAME], &[f32::NAN; FRAME], 480);
        let out = clean(&canceller, &[0.0; FRAME], &voice, 480);
        let change = level(&out[48_000..]) - level(&voice[48_000..]);
        assert!(change.abs() < 1.5, "changed by {change:.1} dB");
    }

    #[test]
    fn ones_own_voice_stays_when_nothing_is_played() {
        let voice = babble(4 * 48_000, 7);
        let out = clean(&Arc::default(), &vec![0.0; voice.len()], &voice, 480);
        let change = level(&out[48_000..]) - level(&voice[48_000..]);
        assert!(change.abs() < 1.5, "changed by {change:.1} dB");
    }

    #[test]
    fn nothing_is_recorded_while_no_microphone_is_open() {
        let canceller: Arc<EchoCanceller> = Arc::default();
        let waiting = || canceller.played.lock().map_or(0, |played| played.waiting.len());
        canceller.played(&[0.1; FRAME]);
        assert_eq!(waiting(), 0);
        let filter = canceller.filter();
        let next = canceller.filter();
        drop(filter);
        canceller.played(&[0.1; FRAME]);
        assert_eq!(waiting(), FRAME, "the second microphone is still open");
        drop(next);
        canceller.played(&[0.1; FRAME]);
        assert_eq!(waiting(), FRAME);
    }

    #[test]
    fn a_missing_piece_shifts_everything_by_a_whole_frame() {
        let mut played = Played::default();
        played.push(&[0.1; FRAME - 1]);
        assert!(played.next_frame().iter().all(|s| *s == 0.0));
        played.push(&[0.1; 1]);
        assert!(played.next_frame().iter().all(|s| *s == 0.1), "nothing was lost");
    }

    #[test]
    fn audio_that_piles_up_is_dropped() {
        let mut played = Played::default();
        played.push(&[0.1; 5 * FRAME]);
        for _ in 0..DRIFT_FRAMES {
            played.push(&[0.1; FRAME]);
            let _ = played.next_frame();
        }
        assert_eq!(played.waiting.len(), FRAME);
        played.push(&vec![0.1; 10 * MAX_WAITING]);
        assert_eq!(played.waiting.len(), MAX_WAITING);
    }
}
