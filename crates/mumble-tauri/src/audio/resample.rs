//! Sample rate conversion for devices that do not run at 48 kHz.
//!
//! Linear interpolation, which rodio uses, leaves a 10 kHz tone only 20 dB
//! above its own distortion.  This is a windowed-sinc filter bank instead.

/// Filter length at the lower of the two rates.  Delays by half of it, 1.5 ms
/// at 44.1 kHz.
const TAPS: usize = 128;
/// Kaiser window shape: about 90 dB of attenuation.
const KAISER_BETA: f64 = 9.0;
/// Where the filter starts to cut, relative to the lower Nyquist frequency.
/// 20.3 kHz at 44.1 kHz, just above the highest frequency Opus carries.
const CUTOFF: f64 = 0.92;
/// Real devices need at most 640 (11.025 kHz to 48 kHz).  Odd rates beyond
/// that use the nearest of this many filters.
const MAX_PHASES: usize = 1024;

/// Streaming mono resampler.
pub(crate) struct Resampler {
    /// Output samples per `step` input samples, in lowest terms.
    rate: usize,
    step: usize,
    /// Position of the next output sample after the newest input, in `1/rate`.
    position: usize,
    taps: usize,
    /// One filter of `taps` coefficients per phase.
    filters: Vec<f32>,
    /// The last `taps` inputs, stored twice so that they are always contiguous.
    history: Vec<f32>,
    newest: usize,
}

impl Resampler {
    pub(crate) fn new(from_hz: u32, to_hz: u32) -> Self {
        let (from, to) = (from_hz.max(1) as usize, to_hz.max(1) as usize);
        let divisor = gcd(from, to);
        let (rate, step) = (to / divisor, from / divisor);
        if rate == step {
            return Self { rate, step, position: 0, taps: 0, filters: Vec::new(), history: Vec::new(), newest: 0 };
        }
        // Going down, the filter has to span the same time at the higher rate.
        let taps = TAPS * from.div_ceil(to);
        let cutoff = CUTOFF * (to as f64 / from as f64).min(1.0);
        let phases = rate.min(MAX_PHASES);
        let mut filters = Vec::with_capacity(phases * taps);
        for phase in 0..phases {
            let center = (taps / 2 - 1) as f64 + phase as f64 / phases as f64;
            let filter: Vec<f64> = (0..taps)
                .map(|i| {
                    let x = i as f64 - center;
                    sinc(x * cutoff) * kaiser(x / (taps / 2) as f64)
                })
                .collect();
            let gain: f64 = filter.iter().sum();
            filters.extend(filter.iter().map(|c| (c / gain) as f32));
        }
        Self { rate, step, position: 0, taps, filters, history: vec![0.0; 2 * taps], newest: 0 }
    }

    /// Feed one input sample; `out` receives the output samples now complete.
    pub(crate) fn push(&mut self, sample: f32, out: &mut impl FnMut(f32)) {
        if self.taps == 0 {
            out(sample);
            return;
        }
        self.history[self.newest] = sample;
        self.history[self.newest + self.taps] = sample;
        self.newest = (self.newest + 1) % self.taps;
        let window = &self.history[self.newest..self.newest + self.taps];
        let phases = self.filters.len() / self.taps;
        while self.position < self.rate {
            let start = self.position * phases / self.rate * self.taps;
            out(dot(window, &self.filters[start..start + self.taps]));
            self.position += self.step;
        }
        self.position -= self.rate;
    }

    /// How many inputs it takes until `outputs` more samples have come out.
    pub(crate) fn inputs_for(&self, outputs: usize) -> usize {
        match outputs.checked_sub(1) {
            None => 0,
            Some(before) => (before * self.step + self.position) / self.rate + 1,
        }
    }
}

/// Summed in lanes, because the compiler may not reorder float additions and
/// would otherwise not vectorize this.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 8;
    let mut sums = [0.0_f32; LANES];
    for (a, b) in a.as_chunks::<LANES>().0.iter().zip(b.as_chunks::<LANES>().0) {
        for ((sum, a), b) in sums.iter_mut().zip(a).zip(b) {
            *sum += a * b;
        }
    }
    sums.iter().sum()
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn sinc(x: f64) -> f64 {
    let x = x * std::f64::consts::PI;
    if x.abs() < 1e-9 { 1.0 } else { x.sin() / x }
}

fn kaiser(x: f64) -> f64 {
    bessel_i0(KAISER_BETA * (1.0 - x * x).max(0.0).sqrt()) / bessel_i0(KAISER_BETA)
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..40 {
        term *= (x / (2.0 * f64::from(k))).powi(2);
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn convert(from: u32, to: u32, input: impl IntoIterator<Item = f32>) -> Vec<f32> {
        let mut resampler = Resampler::new(from, to);
        let mut out = Vec::new();
        for sample in input {
            resampler.push(sample, &mut |s| out.push(s));
        }
        out
    }

    fn tone(hz: f64, rate: u32) -> impl Iterator<Item = f32> {
        (0..rate).map(move |i| (0.5 * (TAU * hz * f64::from(i) / f64::from(rate)).sin()) as f32)
    }

    /// Level of the `hz` tone in `x`, and of everything that is not it, in dB.
    fn tone_and_rest(x: &[f32], hz: f64, rate: u32) -> (f64, f64) {
        let wave = |i: usize| (TAU * hz * i as f64 / f64::from(rate)).sin_cos();
        let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let ((s, c), v) = (wave(i), f64::from(v));
            (ss, cc, sc, xs, xc) = (ss + s * s, cc + c * c, sc + s * c, xs + v * s, xc + v * c);
        }
        let det = ss * cc - sc * sc;
        let (a, b) = ((xs * cc - xc * sc) / det, (xc * ss - xs * sc) / det);
        let (mut signal, mut rest) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() {
            let (s, c) = wave(i);
            let fitted = a * s + b * c;
            signal += fitted * fitted;
            rest += (f64::from(v) - fitted).powi(2);
        }
        let db = |power: f64| 10.0 * (power / x.len() as f64 / 0.125).log10();
        (db(signal), db(rest))
    }

    #[test]
    fn tones_stay_clean_and_keep_their_level() {
        for (from, to) in [(48_000, 44_100), (44_100, 48_000), (16_000, 48_000), (24_000, 48_000), (96_000, 48_000), (48_000, 16_000)] {
            for hz in [100.0, 1_000.0, 3_000.0, 6_000.0, 10_000.0, 15_000.0, 19_000.0] {
                if hz > 0.43 * f64::from(from.min(to)) {
                    continue;
                }
                let out = convert(from, to, tone(hz, from).take(from as usize / 5));
                let (level, rest) = tone_and_rest(&out[1000..], hz, to);
                assert!(level.abs() < 0.1, "{from} -> {to}, {hz} Hz: level changed by {level:.2} dB");
                assert!(rest < -80.0, "{from} -> {to}, {hz} Hz: distortion at {rest:.0} dB");
            }
        }
    }

    #[test]
    fn what_the_lower_rate_cannot_carry_is_removed_instead_of_folded_back() {
        let out = convert(48_000, 16_000, tone(11_000.0, 48_000));
        // 11 kHz would come back as 5 kHz.
        let (alias, _) = tone_and_rest(&out[1000..], 5_000.0, 16_000);
        assert!(alias < -80.0, "alias at {alias:.0} dB");
    }

    #[test]
    fn equal_rates_pass_through_unchanged() {
        let input: Vec<f32> = tone(1_000.0, 48_000).collect();
        assert_eq!(convert(48_000, 48_000, input.iter().copied()), input);
    }

    #[test]
    fn output_length_follows_the_rates_exactly() {
        for (from, to) in [(48_000, 44_100), (44_100, 48_000), (16_000, 48_000), (96_000, 48_000), (44_099, 48_000)] {
            assert_eq!(convert(from, to, tone(100.0, from)).len(), to as usize, "{from} -> {to}");
        }
    }

    #[test]
    fn inputs_for_is_exact() {
        for (from, to) in [(48_000, 44_100), (16_000, 48_000), (96_000, 48_000), (48_000, 48_000)] {
            let mut resampler = Resampler::new(from, to);
            for wanted in [1, 0, 512, 441, 3, 1024, 7] {
                let needed = resampler.inputs_for(wanted);
                let mut produced = 0;
                for i in 0..needed {
                    assert!(produced < wanted, "{from} -> {to}: input {i} of {needed} was not needed");
                    resampler.push(0.0, &mut |_| produced += 1);
                }
                // One input can complete several outputs when going up.
                assert!(produced >= wanted && produced < wanted + (to / from).max(1) as usize + 1);
            }
        }
    }
}
