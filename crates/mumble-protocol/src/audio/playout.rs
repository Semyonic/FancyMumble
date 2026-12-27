//! How long a speaker's audio is held back before it is played.
//!
//! Packets do not arrive evenly.  A queue that is too short runs dry and the
//! voice breaks up, one that is too long delays the conversation.  Each
//! speaker gets the shortest delay that has recently been enough: it grows as
//! soon as the queue runs dry and shrinks after some seconds with audio to
//! spare.  What the queue holds when a packet arrives already contains
//! everything that matters: network jitter, packet length and how much the
//! sound card takes at once.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const RATE: u64 = 48_000;
/// Delay before anything is known about a speaker, 40 ms.
pub(crate) const FIRST_CUSHION: usize = 1_920;
const MIN_CUSHION: usize = 480;
/// 200 ms.  More would leave no room for late audio in the speaker buffer.
const MAX_CUSHION: usize = 9_600;
/// 60 ms.
const LONGEST_PACKET: usize = 2_880;
/// What should be left when a packet arrives, 10 ms.
const MARGIN: usize = 480;
/// Audio received before the smallest reserve in it is trusted, 5 s.
const WINDOW: usize = 5 * RATE as usize;
/// At most one cut per 200 ms of audio, so speech is never more than about
/// 7 % faster.
const CUT_INTERVAL: usize = 9_600;
const MIN_CUT: usize = 240;
const MAX_CUT: usize = 720;
/// Not worth a cut below this, 10 ms.  Also one period of a 100 Hz voice.
const WORTH_CUTTING: usize = 480;
/// Overlap of the two ends of a cut.
const OVERLAP: usize = 240;

/// What to do with a speaker's queue before the new packet is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Adjust {
    Keep,
    /// Hold back by this many samples of silence.
    Pad(usize),
    /// Play at most this many samples less, see [`shorten`].
    Cut(usize),
}

/// The delay of one speaker.  Outlives the utterance it was learned in.
#[derive(Debug)]
pub(crate) struct Playout {
    /// Delay that utterances start with.
    cushion: usize,
    /// Delay in the running utterance.
    delay: usize,
    /// When the queue is played to its end.
    dry_at: Option<Instant>,
    /// Smallest queue on arrival in the running and the last full window.
    reserve: usize,
    last_reserve: Option<usize>,
    window: usize,
    since_cut: usize,
}

impl Default for Playout {
    fn default() -> Self {
        Self {
            cushion: FIRST_CUSHION,
            delay: FIRST_CUSHION,
            dry_at: None,
            reserve: usize::MAX,
            last_reserve: None,
            window: 0,
            since_cut: 0,
        }
    }
}

impl Playout {
    /// A packet of `samples` arrives while `queued` samples wait to be played.
    pub(crate) fn arrived(&mut self, now: Instant, queued: usize, samples: usize, starts_utterance: bool) -> Adjust {
        if starts_utterance {
            self.delay = self.cushion.max(queued);
            return match self.cushion.saturating_sub(queued) {
                0 => Adjust::Keep,
                pad => Adjust::Pad(pad),
            };
        }
        // An empty queue may still be playing: the sound card takes audio ahead.
        if queued == 0 && self.dry_at.is_none_or(|dry| now >= dry) {
            // The silence played since then has already moved this speaker
            // back, so only the margin is missing now.  The next utterance
            // has to start with all of it.
            let silence = self.dry_at.map_or(Duration::ZERO, |dry| now.saturating_duration_since(dry));
            self.delay = (self.delay + to_samples(silence) + MARGIN).min(MAX_CUSHION);
            self.cushion = self.cushion.max(self.delay);
            self.reserve = usize::MAX;
            self.last_reserve = None;
            self.window = 0;
            return Adjust::Pad(MARGIN);
        }
        if queued == 0 && self.reserve > 0 {
            // Nothing left, just not for long: a sound card that takes much at
            // once probably got too little.  Once per window is enough.
            self.cushion = (self.cushion + MARGIN).min(MAX_CUSHION);
        }
        self.reserve = self.reserve.min(queued);
        self.window += samples;
        self.since_cut += samples;
        if self.window >= WINDOW {
            self.last_reserve = Some(std::mem::replace(&mut self.reserve, usize::MAX));
            self.window = 0;
        }
        let spare = self.last_reserve.map_or(0, |last| last.min(self.reserve).saturating_sub(MARGIN));
        if spare >= WORTH_CUTTING && self.since_cut >= CUT_INTERVAL {
            Adjust::Cut(spare)
        } else {
            Adjust::Keep
        }
    }

    /// The packet was added and `queued` samples are waiting now.
    pub(crate) fn queued(&mut self, now: Instant, queued: usize) {
        self.dry_at = Some(now + Duration::from_nanos(queued as u64 * 1_000_000_000 / RATE));
    }

    /// The queue was shortened by `samples`, from `queued`.
    pub(crate) fn was_cut(&mut self, samples: usize, queued: usize) {
        self.since_cut = 0;
        self.delay = self.delay.saturating_sub(samples);
        // Only part of it: how much is left over also depends on where in its
        // cycle the sound card happened to be when the utterance started.  And
        // nothing when the queue is this long, then no output is playing it.
        if queued <= MAX_CUSHION + LONGEST_PACKET {
            self.cushion = self.cushion.saturating_sub(samples / 4).max(MIN_CUSHION);
        }
        self.reserve = self.reserve.saturating_sub(samples);
        self.last_reserve = self.last_reserve.map(|r| r.saturating_sub(samples));
    }
}

fn to_samples(time: Duration) -> usize {
    (time.as_nanos() * u128::from(RATE) / 1_000_000_000) as usize
}

/// Remove 5 to 15 ms from the front of `queue` where it is heard least: a
/// whole number of pitch periods, blended over 5 ms.  Returns the samples
/// removed, never more than `limit` and 0 if the queue is too short.
pub(crate) fn shorten(queue: &mut VecDeque<f32>, limit: usize) -> usize {
    let longest = MAX_CUT.min(limit);
    if longest < MIN_CUT || queue.len() < longest + OVERLAP {
        return 0;
    }
    let samples = queue.make_contiguous();
    let (head, rest) = samples.split_at_mut(OVERLAP);
    // `rest` starts at OVERLAP, so a cut of `cut` continues at `cut - OVERLAP`.
    let similarity = |cut: usize| {
        let other = &rest[cut - OVERLAP..cut];
        let (mut both, mut power) = (0.0_f32, 1e-9_f32);
        for (a, b) in head.iter().zip(other) {
            both += a * b;
            power += b * b;
        }
        both / power.sqrt()
    };
    let cut = (MIN_CUT..=longest)
        .step_by(4)
        .map(|cut| (cut, similarity(cut)))
        // Prefers the longest cut in silence, where all are equal.
        .fold((longest, f32::MIN), |best, new| if new.1 >= best.1 { new } else { best })
        .0;
    for (i, a) in head.iter_mut().enumerate() {
        let w = (i as f32 + 0.5) / OVERLAP as f32;
        *a = *a * (1.0 - w) + rest[cut - OVERLAP + i] * w;
    }
    let _ = queue.drain(OVERLAP..OVERLAP + cut);
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: usize = 48;

    /// What a listener got from one simulated stream.
    #[derive(Debug, Default)]
    struct Heard {
        /// Milliseconds of silence inside speech, in the second half.
        gaps_ms: usize,
        /// Average time from arrival at the best case to being played, ms.
        delay_ms: usize,
        /// Delay that the next utterance would start with.
        start_ms: usize,
    }

    /// Play `seconds` of 20 ms packets that arrive `lateness(i)` ms late, on a
    /// sound card that takes `burst` samples at once.  Speech pauses for 0.7 s
    /// every `utterance` packets.
    fn simulate(seconds: usize, burst: usize, utterance: usize, mut lateness: impl FnMut(usize) -> f64) -> Heard {
        let t0 = Instant::now();
        let at = |sample: usize| t0 + Duration::from_nanos(sample as u64 * 1_000_000_000 / RATE);
        let mut playout = Playout::default();
        let mut queue: VecDeque<f32> = VecDeque::new();
        let (mut heard, mut delays, mut last_arrival) = (Heard::default(), Vec::new(), 0);
        // (sent, arrival, starts, ends), all in samples; the order is kept.
        let mut packets = Vec::new();
        let mut sent = 0;
        for i in 0..seconds * 50 {
            let arrival = (sent + (lateness(i) * MS as f64) as usize).max(last_arrival);
            last_arrival = arrival;
            packets.push((sent, arrival, i % utterance == 0, i % utterance == utterance - 1));
            sent += 960;
            if packets[i].3 {
                sent += 700 * MS;
            }
        }
        let half = sent / 2;
        let (mut next, mut speaking) = (0, false);
        for tick in (0..sent + 48_000).step_by(48) {
            while next < packets.len() && packets[next].1 <= tick {
                let (sent, arrival, starts, ends) = packets[next];
                match playout.arrived(at(tick), queue.len(), 960, starts) {
                    Adjust::Keep => {}
                    Adjust::Pad(n) => queue.resize(queue.len() + n, 0.0),
                    Adjust::Cut(limit) => {
                        let before = queue.len();
                        let cut = shorten(&mut queue, limit);
                        playout.was_cut(cut, before);
                    }
                }
                if arrival > half {
                    delays.push((tick - sent + queue.len()) / MS);
                }
                queue.resize(queue.len() + 960, 0.1);
                playout.queued(at(tick), queue.len());
                next += 1;
                speaking = !ends && next < packets.len();
            }
            if tick % (burst / 48 * 48) == 0 {
                let got = burst.min(queue.len());
                let _ = queue.drain(..got);
                if speaking && tick > half {
                    heard.gaps_ms += (burst - got) / MS;
                }
            }
        }
        heard.delay_ms = delays.iter().sum::<usize>() / delays.len().max(1);
        heard.start_ms = playout.cushion / MS;
        heard
    }

    /// Repeatable noise in 0..1.
    fn noise(i: usize) -> f64 {
        let x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((x ^ (x >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 40) as f64 / f64::from(1 << 24)
    }

    #[test]
    fn a_calm_network_gets_a_short_delay_without_gaps() {
        for burst in [480, 960, 2208] {
            let heard = simulate(60, burst, 150, |_| 0.0);
            // Shrinking the delay may go too far once, by a hair.
            assert!(heard.gaps_ms <= 2, "burst {burst}: {heard:?}");
            assert!(heard.delay_ms <= burst / MS + 25, "burst {burst}: {heard:?}");
        }
    }

    #[test]
    fn a_jittery_network_gets_the_delay_it_needs() {
        for jitter in [30.0, 60.0, 100.0] {
            let heard = simulate(120, 960, 150, |i| noise(i) * jitter);
            assert!(heard.gaps_ms <= 60, "jitter {jitter}: {heard:?}");
            assert!(heard.delay_ms as f64 <= jitter + 60.0, "jitter {jitter}: {heard:?}");
        }
    }

    #[test]
    fn a_sound_card_that_takes_a_lot_at_once_is_learned() {
        for burst in [2_208, 3_072] {
            let heard = simulate(600, burst, 150, |i| noise(i) * 20.0);
            assert!(heard.gaps_ms <= 100, "burst {burst}: {heard:?}");
        }
    }

    #[test]
    fn someone_who_never_pauses_does_not_stay_delayed_after_a_stall() {
        // 300 ms of nothing after 10 s, then the held back packets at once.
        let stall = |i: usize| if (500..515).contains(&i) { (515 - i) as f64 * 20.0 } else { 0.0 };
        let heard = simulate(80, 960, usize::MAX, stall);
        assert_eq!(heard.gaps_ms, 0, "{heard:?}");
        assert!(heard.delay_ms <= 60, "{heard:?}");
    }

    #[test]
    fn rare_late_packets_do_not_add_up() {
        // One packet every 10 s, for 20 minutes.
        for late in [30.0, 60.0] {
            let heard = simulate(1_200, 960, 1_500, |i| if i % 500 == 250 { late } else { 0.0 });
            assert!(heard.start_ms <= 100, "{late} ms late: {heard:?}");
        }
    }

    #[test]
    fn a_stopped_output_teaches_nothing() {
        let mut playout = Playout::default();
        let t0 = Instant::now();
        let _ = playout.arrived(t0, 0, 960, true);
        // 20 s in which nobody plays the queue.
        for _ in 0..1_000 {
            if let Adjust::Cut(_) = playout.arrived(t0, 19_200, 960, false) {
                playout.was_cut(720, 19_200);
            }
        }
        assert_eq!(playout.arrived(t0, 0, 960, true), Adjust::Pad(FIRST_CUSHION));
    }

    #[test]
    fn a_cut_in_a_vowel_keeps_the_waveform_going() {
        // 150 Hz with overtones: a period is 320 samples.
        let wave = |i: usize| {
            let x = i as f32 * std::f32::consts::TAU / 320.0;
            0.4 * x.sin() + 0.2 * (3.0 * x).sin() + 0.1 * (7.0 * x).cos()
        };
        let mut queue: VecDeque<f32> = (0..2_000).map(wave).collect();
        let cut = shorten(&mut queue, usize::MAX);
        assert_eq!(cut % 320, 0, "whole periods, not {cut}");
        assert_eq!(queue.len(), 2_000 - cut);
        for (i, &sample) in queue.iter().enumerate() {
            assert!((sample - wave(i)).abs() < 1e-3, "sample {i}");
        }
    }

    #[test]
    fn a_short_queue_is_not_cut() {
        let mut queue: VecDeque<f32> = vec![0.5; MAX_CUT].into();
        assert_eq!(shorten(&mut queue, usize::MAX), 0);
        assert_eq!(queue.len(), MAX_CUT);
    }
}
