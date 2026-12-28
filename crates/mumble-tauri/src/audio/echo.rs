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
use std::time::Instant;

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
const WATCH_FRAMES: u32 = 1_000;
/// What the reference stays behind beyond the need, 5 ms.  Every later step back
/// lets the echo through for up to 10 s.
const RESERVE: f64 = 240.0;
/// Frames until it is clear how much the output takes at a time, 0.25 s.
const START_FRAMES: u32 = 25;
/// More frames than any output takes at a time, 0.1 s.
const STANDSTILL: u32 = 10;
/// Until then [`Pace`] has noticed lost audio and said how much exactly, 0.7 s.
const PATIENCE: u32 = 70;
/// This many frames without enough played audio in the second after that are
/// not bad luck any more.
const TOO_MANY_MISSING: u32 = 10;
/// Samples around a position that [`between`] looks at.
const NEIGHBOURS: usize = 4;

pub(crate) struct EchoCanceller {
    /// Open microphones that want to know what is played.
    listeners: AtomicUsize,
    /// How often a microphone was opened.
    opened: AtomicUsize,
    played: Mutex<Played>,
    engine: Mutex<Option<AudioProcessing>>,
}

/// How fast a sound card really runs, seen from the system clock.
///
/// Every card has a clock of its own.  Two of them are easily 100 ppm apart,
/// 5 samples per second, and AEC3 loses the echo when the reference moves.
#[derive(Default)]
struct Pace {
    began: Option<Instant>,
    samples: u64,
    /// When the current block ends, and its least late callback.
    block: Option<(f64, Lateness)>,
    /// What later blocks are compared with.
    anchor: Option<Lateness>,
    /// Seconds that the card loses per second.  Outlives a pause.
    loses: f64,
    /// How often audio was lost.
    gaps: u32,
}

/// How far the samples are behind the clock, in seconds.
#[derive(Clone, Copy)]
struct Lateness {
    at: f64,
    late: f64,
}

impl Pace {
    /// A callback can only be late, never early.  Of this many seconds the
    /// least late one tells the truth.
    const BLOCK: f64 = 0.25;
    /// A change by more than this is not the clock, audio was lost.
    const LOST: f64 = 0.003;
    /// After this much it may be another card.
    const STOPPED: f64 = 0.5;
    /// Soon enough that a clock 2000 ppm off does not look like lost audio.
    const LEARN: f64 = 1.0;
    const REMEMBER: f64 = 60.0;
    /// More than any crystal is off.
    const MOST: f64 = 0.002;

    /// Count `samples` that the card took or delivered.  Returns how many it
    /// has skipped since the last block, negative if they turned up after all.
    fn count(&mut self, now: Instant, samples: usize) -> f64 {
        let at = now.saturating_duration_since(*self.began.get_or_insert(now)).as_secs_f64();
        self.samples += samples as u64;
        let this = Lateness { at, late: at - self.samples as f64 / f64::from(RATE) };
        let Some((end, least)) = &mut self.block else {
            self.block = Some((at + Self::BLOCK, this));
            return 0.0;
        };
        if at < *end {
            if this.late < least.late {
                *least = this;
            }
            return 0.0;
        }
        let least = *least;
        self.block = Some((at + Self::BLOCK, this));
        self.learn(least) * f64::from(RATE)
    }

    fn learn(&mut self, block: Lateness) -> f64 {
        let Some(anchor) = &mut self.anchor else {
            self.anchor = Some(block);
            return 0.0;
        };
        let span = block.at - anchor.at;
        let lost = block.late - (anchor.late + self.loses * span);
        if lost.abs() > Self::LOST {
            anchor.late += lost;
            if lost.abs() > Self::STOPPED {
                *anchor = block;
            }
            self.gaps += 1;
            return lost;
        }
        if span >= Self::LEARN {
            self.loses = ((block.late - anchor.late) / span).clamp(-Self::MOST, Self::MOST);
        }
        if span >= Self::REMEMBER {
            anchor.at += span / 2.0;
            anchor.late += self.loses * span / 2.0;
        }
        0.0
    }
}

/// What was played, read at the pace of the microphone.
#[derive(Default)]
struct Played {
    waiting: VecDeque<f32>,
    /// Where in `waiting` the next frame begins.
    position: f64,
    output: Pace,
    microphone: Pace,
    /// Frames read so far, and since the last look at `least_spare`.
    frames: u32,
    watched: u32,
    least_spare: Option<f64>,
    /// Frames since the output took something.
    idle: u32,
    shortage: Option<Shortage>,
}

/// Frames that lack played audio although the output is running.
#[derive(Clone, Copy)]
struct Shortage {
    since: u32,
    /// How many after [`PATIENCE`], and how many samples they lacked at most.
    frames: u32,
    most: f64,
}

impl Played {
    fn push(&mut self, now: Instant, samples: &[f32]) {
        let lost = self.output.count(now, samples.len());
        self.shift(-lost);
        self.idle = 0;
        self.waiting.extend(samples.iter().map(|s| if s.is_finite() { *s } else { 0.0 }));
        let excess = self.waiting.len().saturating_sub(MAX_WAITING);
        self.forget(excess);
    }

    fn forget(&mut self, samples: usize) {
        let _ = self.waiting.drain(..samples);
        self.position -= samples as f64;
    }

    /// The next 10 ms.
    ///
    /// AEC3 has to find the echo again whenever the reference moves against
    /// the microphone.  So a sound card that asks for more a little late
    /// leaves a gap, and what arrives afterwards still belongs where it does.
    fn next_frame(&mut self, now: Instant) -> [f32; FRAME] {
        let lost = self.microphone.count(now, FRAME);
        self.shift(lost);
        let step = 1.0 + self.microphone.loses - self.output.loses;
        let length = FRAME as f64 * step;
        self.keep_distance(self.waiting.len() as f64 - (self.position + length + NEIGHBOURS as f64));

        let mut frame = [0.0; FRAME];
        for (i, sample) in frame.iter_mut().enumerate() {
            *sample = between(&self.waiting, self.position + i as f64 * step);
        }
        self.position += length;
        self.forget((self.position.max(0.0) as usize).min(self.waiting.len()));
        frame
    }

    /// Follow a card that has lost this many samples.
    fn shift(&mut self, samples: f64) {
        if samples != 0.0 {
            self.position += samples;
            self.restart_watch();
        }
    }

    /// Move the position if there is too little or too much for good, for a
    /// reason that [`Pace`] does not see.
    fn keep_distance(&mut self, spare: f64) {
        self.frames = self.frames.saturating_add(1);
        self.watched += 1;
        self.least_spare = Some(self.least_spare.map_or(spare, |least| least.min(spare)));
        self.idle = self.idle.saturating_add(1);
        if self.idle > STANDSTILL {
            // Nothing can be said about what will be missing.
            self.shortage = None;
        } else if spare < 0.0 && self.frames < START_FRAMES {
            self.position += spare - RESERVE;
            self.restart_watch();
        } else if spare < 0.0 {
            let shortage = self.shortage.get_or_insert(Shortage { since: self.frames, frames: 0, most: 0.0 });
            if self.frames - shortage.since > PATIENCE {
                shortage.frames += 1;
                shortage.most = shortage.most.max(-spare);
            }
            if shortage.frames >= TOO_MANY_MISSING {
                self.position -= shortage.most + RESERVE;
                self.restart_watch();
            }
        }
        if self.shortage.is_some_and(|shortage| self.frames - shortage.since > PATIENCE + 100) {
            self.shortage = None;
        }
        if self.watched >= WATCH_FRAMES {
            let frame = FRAME as f64;
            if let Some(least) = self.least_spare.filter(|least| *least > 2.0 * frame) {
                self.position += least - frame;
            }
            self.restart_watch();
        }
    }

    fn restart_watch(&mut self) {
        self.watched = 0;
        self.least_spare = None;
        self.shortage = None;
    }

    /// Forget what was played, but not the clocks.
    fn restart(&mut self) {
        let clock = |pace: &Pace| Pace { loses: pace.loses, ..Pace::default() };
        // Keep the memory: the thread that fills it must not wait for more.
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.clear();
        *self = Self { waiting, output: clock(&self.output), microphone: clock(&self.microphone), ..Self::default() };
    }
}

/// The signal between two samples, on a cubic curve; silence where nothing is known.
fn between(samples: &VecDeque<f32>, position: f64) -> f32 {
    if position < 0.0 || position as usize + NEIGHBOURS > samples.len() {
        return 0.0;
    }
    let (first, x) = (position as usize, position.fract() as f32);
    let [a, b, c, d] = std::array::from_fn(|i| samples[first + i]);
    b + 0.5 * x * (c - a + x * (2.0 * a - 5.0 * b + 4.0 * c - d + x * (3.0 * (b - c) + d - a)))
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
        self.played_at(Instant::now(), samples);
    }

    fn played_at(&self, now: Instant, samples: &[f32]) {
        if self.listeners.load(Ordering::Relaxed) > 0 {
            self.played.lock().unwrap_or_else(PoisonError::into_inner).push(now, samples);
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

    fn remove_echo(&self, now: Instant, microphone: &mut [f32]) {
        // The engine remembers: one NaN would silence every microphone after it.
        for sample in microphone.iter_mut().filter(|s| !s.is_finite()) {
            *sample = 0.0;
        }
        let mut played = self.played.lock().unwrap_or_else(PoisonError::into_inner).next_frame(now);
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

impl EchoFilter {
    fn process_at(&mut self, now: Instant, frame: &mut AudioFrame) {
        if !self.started {
            self.started = true;
            // Opening the microphone takes up to seconds for Bluetooth.  What
            // was played meanwhile would make the reference lag behind.
            self.shared.played.lock().unwrap_or_else(PoisonError::into_inner).restart();
        }
        for microphone in frame.as_f32_samples_mut().as_chunks_mut::<FRAME>().0 {
            self.shared.remove_echo(now, microphone);
        }
    }
}

impl Drop for EchoFilter {
    fn drop(&mut self) {
        let _ = self.shared.listeners.fetch_sub(1, Ordering::Relaxed);
        // Not while holding the lock, the output callback waits for it.
        let clocks = {
            let played = self.shared.played.lock().unwrap_or_else(PoisonError::into_inner);
            let clock = |pace: &Pace| (pace.loses * -1e6, pace.gaps);
            (played.frames / 100, clock(&played.output), clock(&played.microphone))
        };
        let (seconds, (output, output_gaps), (microphone, microphone_gaps)) = clocks;
        tracing::info!(
            "echo cancellation: {seconds} s, output clock {output:+.0} ppm with {output_gaps} gaps, \
             microphone clock {microphone:+.0} ppm with {microphone_gaps} gaps"
        );
    }
}

impl AudioFilter for EchoFilter {
    fn name(&self) -> &str {
        "EchoCanceller"
    }

    fn process(&mut self, frame: &mut AudioFrame) -> Result<()> {
        self.process_at(Instant::now(), frame);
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
    use std::time::Duration;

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

    /// What the two sound cards do, in seconds unless noted.
    struct Cards {
        /// Samples that the output takes at a time.
        burst: usize,
        /// Samples that the output really plays per second.
        rate: f64,
        /// How late the output callback for this moment comes.
        late: fn(f64) -> f64,
        /// Whether this microphone frame never arrives.
        lost: fn(usize) -> bool,
    }

    const CARDS: Cards = Cards { burst: 480, rate: 48_000.0, late: |_| 0.0, lost: |_| false };

    /// Clean `microphone` while `cards` play `played`; lost frames stay as they are.
    fn clean(canceller: &Arc<EchoCanceller>, played: &[f32], microphone: &[f32], cards: &Cards) -> Vec<f32> {
        let mut filter = canceller.filter();
        let begin = Instant::now();
        let after = |seconds: f64| begin + Duration::from_secs_f64(seconds);
        let mut bursts = played.chunks(cards.burst);
        let mut taken = 0;
        let mut out = Vec::new();
        for (n, frame) in microphone.as_chunks::<FRAME>().0.iter().enumerate() {
            let now = (n + 1) as f64 * 0.01;
            loop {
                let due = taken as f64 / cards.rate;
                let due = due + (cards.late)(due);
                if due > now {
                    break;
                }
                bursts.next().into_iter().for_each(|b| canceller.played_at(after(due), b));
                taken += cards.burst;
            }
            if (cards.lost)(n) {
                out.extend_from_slice(frame);
                continue;
            }
            let data = frame.iter().flat_map(|s| s.to_ne_bytes()).collect();
            let mut frame = AudioFrame { data, format: AudioFormat::MONO_48KHZ_F32, sequence: 0, is_silent: false };
            filter.process_at(after(now), &mut frame);
            out.extend_from_slice(frame.as_f32_samples());
        }
        out
    }

    fn level(samples: &[f32]) -> f32 {
        10.0 * (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32 + 1e-12).log10()
    }

    /// By how many dB the echo is reduced from second `from` on.
    fn removed(seconds: usize, from: usize, echo: impl Fn(&[f32]) -> Vec<f32>, cards: &Cards) -> f32 {
        let played = babble(seconds * 48_000, 1);
        let microphone = echo(&played);
        let out = clean(&Arc::default(), &played, &microphone, cards);
        let late = from * 48_000..;
        level(&microphone[late.clone()]) - level(&out[late])
    }

    #[test]
    fn what_the_speakers_play_is_removed_from_the_microphone() {
        for burst in [480, 1_114] {
            let removed = removed(8, 4, echo_of, &Cards { burst, ..CARDS });
            assert!(removed > 25.0, "only {removed:.0} dB with bursts of {burst}");
        }
    }

    #[test]
    fn sound_cards_with_different_clocks_do_not_bring_the_echo_back() {
        for ppm in [-200.0, -60.0, 60.0, 200.0] {
            let faster = 1.0 + ppm * 1e-6;
            let echo = |played: &[f32]| {
                let echo: VecDeque<f32> = echo_of(played).into();
                (0..echo.len()).map(|i| between(&echo, i as f64 * faster)).collect()
            };
            let removed = removed(25, 10, echo, &Cards { burst: 1_114, rate: 48_000.0 * faster, ..CARDS });
            assert!(removed > 35.0, "{ppm} ppm: only {removed:.0} dB");
        }
    }

    #[test]
    fn a_sound_card_that_asks_late_now_and_then_does_not_bring_the_echo_back() {
        // For the first time when the echo is long gone.
        let late = |at: f64| if at > 12.0 && at % 2.0 < 0.01 { 0.025 } else { 0.001 * (at * 700.0).sin().abs() };
        let removed = removed(17, 12, echo_of, &Cards { late, ..CARDS });
        assert!(removed > 20.0, "only {removed:.0} dB");
    }

    #[test]
    fn a_sound_card_that_stops_for_a_moment_is_followed() {
        // It plays nothing for this long after 8 s, and everything later than planned.
        for (stop, late) in [(0.15, (|at| if at < 8.0 { 0.0 } else { 0.15 }) as fn(f64) -> f64), (1.5, |at| if at < 8.0 { 0.0 } else { 1.5 })] {
            let echo = |played: &[f32]| {
                let (mut echo, end) = (echo_of(played), played.len());
                let (from, stop) = (8 * 48_000, (stop * 48_000.0) as usize);
                echo.copy_within(from..end - stop, from + stop);
                echo[from..from + stop].fill(0.0);
                echo
            };
            let removed = removed(18, 13, echo, &Cards { late, ..CARDS });
            assert!(removed > 35.0, "{stop} s: only {removed:.0} dB");
        }
    }

    #[test]
    fn a_microphone_that_opens_slowly_or_loses_audio_is_followed() {
        let opened_late = removed(12, 8, echo_of, &Cards { burst: 1_114, lost: |n| n < 30, ..CARDS });
        assert!(opened_late > 25.0, "opened late: only {opened_late:.0} dB");
        let hiccup = removed(12, 7, echo_of, &Cards { burst: 1_114, lost: |n| (500..506).contains(&n), ..CARDS });
        assert!(hiccup > 25.0, "hiccup: only {hiccup:.0} dB");
    }

    #[test]
    fn a_broken_sample_does_not_silence_the_microphone_for_good() {
        let voice = babble(3 * 48_000, 7);
        let canceller = Arc::default();
        let _ = clean(&canceller, &[f32::INFINITY; FRAME], &[f32::NAN; FRAME], &CARDS);
        let out = clean(&canceller, &[0.0; FRAME], &voice, &CARDS);
        let change = level(&out[48_000..]) - level(&voice[48_000..]);
        assert!(change.abs() < 1.5, "changed by {change:.1} dB");
    }

    #[test]
    fn ones_own_voice_stays_when_nothing_is_played() {
        let voice = babble(4 * 48_000, 7);
        let out = clean(&Arc::default(), &vec![0.0; voice.len()], &voice, &CARDS);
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

    /// Count 10 ms at a time, `late(n)` seconds after the clock says so.
    fn paced(ppm: f64, frames: std::ops::Range<u32>, late: impl Fn(u32) -> f64) -> (Pace, f64) {
        let (begin, mut pace, mut lost) = (Instant::now(), Pace::default(), 0.0);
        for n in frames {
            let at = f64::from(n) * 0.01 / (1.0 + ppm * 1e-6) + late(n);
            lost += pace.count(begin + Duration::from_secs_f64(at), FRAME);
        }
        (pace, lost)
    }

    #[test]
    fn the_clock_of_a_sound_card_is_measured_in_spite_of_late_callbacks() {
        for ppm in [-1_500.0, -150.0, 0.0, 40.0, 900.0] {
            let (pace, lost) = paced(ppm, 0..12_000, |n| f64::from(n * 7 % 11) * 0.0008);
            assert!((pace.loses * 1e6 + ppm).abs() < 5.0, "{ppm} ppm measured as {:.0}", -pace.loses * 1e6);
            assert_eq!(lost, 0.0);
        }
    }

    #[test]
    fn lost_audio_is_not_mistaken_for_a_slow_clock() {
        let (pace, lost) = paced(0.0, 0..3_000, |n| if n < 1_200 { 0.0 } else { 0.02 });
        assert!((lost - 960.0).abs() < 1.0, "{lost} samples");
        assert!(pace.loses.abs() < 2e-6);
    }

    #[test]
    fn played_audio_does_not_pile_up() {
        let begin = Instant::now();
        let mut played = Played::default();
        played.push(begin, &[0.1; 5 * FRAME]);
        for n in 1..=WATCH_FRAMES {
            let now = begin + Duration::from_millis(u64::from(n) * 10);
            played.push(now, &[0.1; FRAME]);
            let _ = played.next_frame(now);
        }
        assert!(played.waiting.len() < 2 * FRAME, "{} samples wait", played.waiting.len());
        played.push(begin, &vec![0.1; 10 * MAX_WAITING]);
        assert_eq!(played.waiting.len(), MAX_WAITING);
    }
}
