//! Cpal-based audio capture and mixing playback implementations.
//!
//! Bridges the OS audio subsystem (via `cpal`) to the protocol
//! library's [`AudioCapture`] trait and the [`MixingPlayback`] trait
//! so that real hardware can be driven by the mixer infrastructure.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tracing::{debug, error, warn};

use mumble_protocol::audio::capture::AudioCapture;
use mumble_protocol::audio::sample::{AudioFormat, AudioFrame};
use mumble_protocol::error::{Error, Result};

// -- Capture --------------------------------------------------------

/// Captures microphone input via cpal and makes it available as
/// [`AudioFrame`]s through the [`AudioCapture`] trait.
///
/// Internally a cpal input stream pushes samples into a lock-based
/// ring buffer. [`read_frame`](AudioCapture::read_frame) drains
/// exactly one frame's worth of samples (960 @ 48 kHz = 20 ms).
pub struct CpalCapture {
    format: AudioFormat,
    /// Samples per channel per frame (e.g. 960 for 20 ms @ 48 kHz).
    frame_size: usize,
    sequence: u64,
    buffer: Arc<Mutex<VecDeque<f32>>>,
    stream: Option<cpal::Stream>,
    device: cpal::Device,
    /// Number of channels the hardware actually uses.
    hw_channels: u16,
    /// Hardware sample rate reported by `default_input_config()`.
    hw_sample_rate: u32,
    /// Hardware sample format reported by `default_input_config()`.
    hw_sample_format: cpal::SampleFormat,
    /// Live input volume multiplier (`f32` bits in `AtomicU32`).
    volume: Arc<AtomicU32>,
    /// Suppresses repeated overflow warnings from the cpal callback.
    /// Set to `true` on first overflow, cleared when the consumer
    /// catches up in `read_frame`.
    overflow_warned: Arc<AtomicBool>,
    /// Last error reported by the cpal input stream callback, surfaced
    /// on the next `read_frame` call so the loop does not silently stall.
    stream_error: Arc<Mutex<Option<String>>>,
}

// SAFETY: On Windows / WASAPI the underlying COM objects use the MTA
// model and are safe to send between threads.  The `!Send` marker in
// cpal is a conservative cross-platform guard that does not apply here.
#[allow(unsafe_code, reason = "WASAPI COM objects are MTA-safe; cpal's !Send is a conservative cross-platform guard")]
unsafe impl Send for CpalCapture {}

impl CpalCapture {
    /// Create a new capture source.
    ///
    /// * `device_name` - choose a specific device, or `None` for default.
    /// * `frame_size` - samples per channel per frame (480 for Mumble).
    /// * `volume` - shared atomic volume multiplier (f32 bits as u32).
    pub fn new(device_name: Option<&str>, frame_size: usize, volume: Arc<AtomicU32>) -> Result<Self> {
        let host = cpal::default_host();

        let device = if let Some(name) = device_name {
            match host
                .input_devices()
                .map_err(|e| Error::InvalidState(e.to_string()))?
                .find(|d| {
                    d.description()
                        .ok()
                        .map(|desc| desc.name().to_string())
                        .as_deref()
                        == Some(name)
                }) {
                Some(d) => d,
                None => {
                    warn!("cpal capture: selected input device '{name}' not found, falling back to default");
                    host.default_input_device()
                        .ok_or_else(|| Error::InvalidState("No default input device".into()))?
                }
            }
        } else {
            host.default_input_device()
                .ok_or_else(|| Error::InvalidState("No default input device".into()))?
        };

        // Use the device's preferred channel count, rate, and format so
        // WASAPI shared-mode and Bluetooth HFP mics open cleanly.
        let default_cfg = device
            .default_input_config()
            .map_err(|e| Error::InvalidState(e.to_string()))?;
        let hw_channels = default_cfg.channels();
        let hw_sample_rate = default_cfg.sample_rate();
        let hw_sample_format = default_cfg.sample_format();

        Ok(Self {
            format: AudioFormat::MONO_48KHZ_F32,
            frame_size,
            sequence: 0,
            buffer: Arc::new(Mutex::new(VecDeque::with_capacity(9_600))),
            stream: None,
            device,
            hw_channels,
            hw_sample_rate,
            hw_sample_format,
            volume,
            overflow_warned: Arc::new(AtomicBool::new(false)),
            stream_error: Arc::new(Mutex::new(None)),
        })
    }
}

fn push_cpal_mono_samples(
    buffer: &Arc<Mutex<VecDeque<f32>>>,
    mono_samples: impl Iterator<Item = f32>,
    resampler: &mut super::MonoResampler,
    overflow_warned: &Arc<AtomicBool>,
) {
    let Ok(mut buf) = buffer.lock() else { return };
    for mono in mono_samples {
        resampler.push(mono, &mut |s| buf.push_back(s));
    }
    const MAX_SAMPLES: usize = 9_600;
    if buf.len() > MAX_SAMPLES {
        if !overflow_warned.swap(true, Ordering::Relaxed) {
            warn!("cpal capture buffer overflow, discarding oldest samples");
        }
        let excess = buf.len() - MAX_SAMPLES;
        let _ = buf.drain(..excess);
    }
}

fn handle_cpal_input_f32(
    buffer: &Arc<Mutex<VecDeque<f32>>>,
    data: &[f32],
    hw_channels: u16,
    resampler: &mut super::MonoResampler,
    overflow_warned: &Arc<AtomicBool>,
) {
    let ch = usize::from(hw_channels.max(1));
    if ch == 1 {
        push_cpal_mono_samples(buffer, data.iter().copied(), resampler, overflow_warned);
    } else {
        let inv = 1.0 / ch as f32;
        let iter = data
            .chunks(ch)
            .map(|chunk| chunk.iter().sum::<f32>() * inv);
        push_cpal_mono_samples(buffer, iter, resampler, overflow_warned);
    }
}

fn handle_cpal_input_i16(
    buffer: &Arc<Mutex<VecDeque<f32>>>,
    data: &[i16],
    hw_channels: u16,
    resampler: &mut super::MonoResampler,
    overflow_warned: &Arc<AtomicBool>,
) {
    let ch = usize::from(hw_channels.max(1));
    let inv = 1.0 / (ch as f32 * 32_768.0);
    let iter = data
        .chunks(ch)
        .map(|chunk| chunk.iter().map(|&s| f32::from(s)).sum::<f32>() * inv);
    push_cpal_mono_samples(buffer, iter, resampler, overflow_warned);
}

fn handle_cpal_input_u16(
    buffer: &Arc<Mutex<VecDeque<f32>>>,
    data: &[u16],
    hw_channels: u16,
    resampler: &mut super::MonoResampler,
    overflow_warned: &Arc<AtomicBool>,
) {
    let ch = usize::from(hw_channels.max(1));
    let inv = 1.0 / (ch as f32 * 32_768.0);
    let iter = data.chunks(ch).map(|chunk| {
        chunk
            .iter()
            .map(|&s| f32::from(s) - 32_768.0)
            .sum::<f32>()
            * inv
    });
    push_cpal_mono_samples(buffer, iter, resampler, overflow_warned);
}

impl AudioCapture for CpalCapture {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read_frame(&mut self) -> Result<AudioFrame> {
        if let Ok(slot) = self.stream_error.lock() {
            if let Some(ref msg) = *slot {
                return Err(Error::InvalidState(format!(
                    "Audio input stream error: {msg}"
                )));
            }
        }

        let mut buf = self
            .buffer
            .lock()
            .map_err(|e| Error::InvalidState(e.to_string()))?;

        if buf.len() < self.frame_size {
            return Err(Error::NotEnoughSamples);
        }

        // If the buffer has accumulated significantly more than one
        // frame, the encoding loop fell behind.  Skip old audio to
        // avoid sending stale voice packets.
        let max_queued = (self.frame_size * 5).max(4_800); // ~100 ms at 48 kHz
        if buf.len() > max_queued {
            let excess = buf.len() - self.frame_size;
            warn!(
                "capture buffer overflow: {} samples ({:.0} ms), dropping {} stale samples",
                buf.len(),
                buf.len() as f32 / 48.0,
                excess,
            );
            let _ = buf.drain(..excess);
        }

        self.overflow_warned.store(false, Ordering::Relaxed);

        let vol = f32::from_bits(self.volume.load(Ordering::Relaxed));
        let mut data = Vec::with_capacity(self.frame_size * 4);
        for s in buf.drain(..self.frame_size) {
            data.extend_from_slice(&(s * vol).to_ne_bytes());
        }

        self.sequence += 1;
        Ok(AudioFrame {
            data,
            format: self.format,
            sequence: self.sequence,
            is_silent: false,
        })
    }

    fn start(&mut self) -> Result<()> {
        if let Ok(mut slot) = self.stream_error.lock() {
            *slot = None;
        }
        let buffer = self.buffer.clone();
        let hw_channels = self.hw_channels;
        let hw_sample_rate = self.hw_sample_rate;
        let overflow_warned = self.overflow_warned.clone();
        let err_slot = self.stream_error.clone();

        let stream_config = cpal::StreamConfig {
            channels: hw_channels,
            sample_rate: hw_sample_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let err_cb = move |err: cpal::StreamError| {
            if !super::is_fatal_stream_error(&err) {
                debug!("cpal input overrun: {err}");
                return;
            }
            error!("cpal input error: {err}");
            if let Ok(mut slot) = err_slot.lock() {
                *slot = Some(err.to_string());
            }
        };

        let stream = match self.hw_sample_format {
            cpal::SampleFormat::I16 => {
                let mut resampler = super::MonoResampler::new(hw_sample_rate, 48_000);
                self.device.build_input_stream(
                    &stream_config,
                    move |data: &[i16], _: &cpal::InputCallbackInfo| {
                        handle_cpal_input_i16(&buffer, data, hw_channels, &mut resampler, &overflow_warned);
                    },
                    err_cb,
                    None,
                )
            }
            cpal::SampleFormat::U16 => {
                let mut resampler = super::MonoResampler::new(hw_sample_rate, 48_000);
                self.device.build_input_stream(
                    &stream_config,
                    move |data: &[u16], _: &cpal::InputCallbackInfo| {
                        handle_cpal_input_u16(&buffer, data, hw_channels, &mut resampler, &overflow_warned);
                    },
                    err_cb,
                    None,
                )
            }
            _ => {
                let mut resampler = super::MonoResampler::new(hw_sample_rate, 48_000);
                self.device.build_input_stream(
                    &stream_config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        handle_cpal_input_f32(&buffer, data, hw_channels, &mut resampler, &overflow_warned);
                    },
                    err_cb,
                    None,
                )
            }
        }
        .map_err(|e| Error::InvalidState(e.to_string()))?;

        stream
            .play()
            .map_err(|e| Error::InvalidState(e.to_string()))?;

        self.stream = Some(stream);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.stream = None;
        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
        }
        if let Ok(mut slot) = self.stream_error.lock() {
            *slot = None;
        }
        Ok(())
    }
}

// -- Factory -------------------------------------------------------

/// Desktop audio device factory backed by cpal.
pub struct CpalAudioFactory;

impl super::AudioDeviceFactory for CpalAudioFactory {
    fn create_capture(
        device_name: Option<&str>,
        frame_size: usize,
        volume: Arc<AtomicU32>,
    ) -> std::result::Result<Box<dyn AudioCapture>, String> {
        CpalCapture::new(device_name, frame_size, volume)
            .map(|c| Box::new(c) as _)
            .map_err(|e| format!("Capture init: {e}"))
    }

    fn create_mixing_playback(
        device_name: Option<&str>,
        volume: Arc<AtomicU32>,
        buffers: mumble_protocol::audio::mixer::SpeakerBuffers,
        speaker_volumes: mumble_protocol::audio::mixer::SpeakerVolumes,
    ) -> std::result::Result<Box<dyn super::MixingPlayback>, String> {
        CpalMixingPlayback::new(device_name, volume, buffers, speaker_volumes)
            .map(|c| Box::new(c) as _)
            .map_err(|e| format!("Mixing playback init: {e}"))
    }
}

// -- Mixing playback -----------------------------------------------

/// Batch-drain up to `mono_needed` samples from every active speaker
/// into `mixed_buf` (summed/mixed).
///
/// Per-speaker volume is applied from `speaker_vols` (0.0-2.0,
/// defaulting to 1.0 when absent).
///
/// Returns `(had_data, valid_count, max_buf_before)`: whether any
/// speaker contributed, the number of valid mixed samples (max drained
/// from any single speaker), and the maximum buffer level across all
/// speakers before draining.  Positions beyond `valid_count` in
/// `mixed_buf` are zero and should be treated as underrun by the caller.
pub(super) fn batch_drain_speakers(
    bufs: &mut HashMap<u32, VecDeque<f32>>,
    speaker_vols: &HashMap<u32, f32>,
    mixed_buf: &mut Vec<f32>,
    mono_needed: usize,
) -> (bool, usize, usize) {
    mixed_buf.clear();
    mixed_buf.resize(mono_needed, 0.0_f32);
    let mut any = false;
    let mut max_drained: usize = 0;
    let mut max_buf_before: usize = 0;

    for (session, buf) in bufs.iter_mut() {
        if buf.is_empty() {
            continue;
        }
        any = true;
        max_buf_before = max_buf_before.max(buf.len());
        let vol = speaker_vols.get(session).copied().unwrap_or(1.0);
        let n = buf.len().min(mono_needed);
        max_drained = max_drained.max(n);
        let (a, b) = buf.as_slices();
        let from_a = n.min(a.len());
        for (dst, src) in mixed_buf[..from_a].iter_mut().zip(&a[..from_a]) {
            *dst += *src * vol;
        }
        if from_a < n {
            let from_b = n - from_a;
            for (dst, src) in mixed_buf[from_a..n].iter_mut().zip(&b[..from_b]) {
                *dst += *src * vol;
            }
        }
        let _ = buf.drain(..n);
    }

    (any, max_drained, max_buf_before)
}

/// Multi-speaker mixing playback backed by cpal.
///
/// Instead of receiving frames via `write_frame`, this device reads
/// decoded samples directly from per-speaker ring buffers (managed by
/// [`AudioMixer`](mumble_protocol::audio::mixer::AudioMixer)) and sums
/// them in the cpal output callback.
pub struct CpalMixingPlayback {
    stream: Option<cpal::Stream>,
    device: cpal::Device,
    volume: Arc<AtomicU32>,
    buffers: mumble_protocol::audio::mixer::SpeakerBuffers,
    speaker_volumes: mumble_protocol::audio::mixer::SpeakerVolumes,
    stream_error: Arc<Mutex<Option<String>>>,
    callback_ticks: Arc<AtomicU64>,
    opened_device: Option<String>,
    observed_packet_samples: Arc<AtomicUsize>,
}

/// Mutable per-callback underrun tracking state for `CpalMixingPlayback`.
struct PlaybackState {
    last_sample: f32,
    in_underrun: bool,
    ramp_pos: usize,
    underrun_samples: usize,
}

/// Try to drain speaker buffers into `mixed_buf`. Returns
/// `Some((had_data, valid_count, buf_depth))` on success, or `None`
/// when the caller should fill zeros and return early (not yet primed
/// or lock failure).
fn try_drain_speakers_checked(
    buffers: &mumble_protocol::audio::mixer::SpeakerBuffers,
    speaker_volumes: &mumble_protocol::audio::mixer::SpeakerVolumes,
    primed_cb: &AtomicBool,
    prime_wait_samples: &mut usize,
    observed_packet_samples: &AtomicUsize,
    mixed_buf: &mut Vec<f32>,
    mono_needed: usize,
) -> Option<(bool, usize, usize)> {
    let Ok(mut bufs) = buffers.lock() else { return None };
    if !primed_cb.load(Ordering::Relaxed) {
        let max_available = bufs.values().map(VecDeque::len).max().unwrap_or(0);
        if max_available == 0 {
            *prime_wait_samples = 0;
            return None;
        }
        let (pre_buffer, max_prime_wait) = super::adaptive_prebuffer_targets(
            observed_packet_samples.load(Ordering::Relaxed),
        );
        if max_available < pre_buffer {
            *prime_wait_samples += mono_needed;
            if *prime_wait_samples < max_prime_wait {
                return None;
            }
        }
        primed_cb.store(true, Ordering::Relaxed);
        *prime_wait_samples = 0;
    }
    // try_lock avoids blocking the real-time audio thread on a second
    // mutex; on contention we fall back to default volumes (1.0).
    // Borrow the guard instead of cloning the HashMap - this runs on
    // every output callback and a clone would allocate each time.
    let sv_guard = speaker_volumes.try_lock().ok();
    let empty = HashMap::new();
    let sv = sv_guard.as_deref().unwrap_or(&empty);
    Some(batch_drain_speakers(&mut bufs, sv, mixed_buf, mono_needed))
}

/// Apply a short anti-pop ramp when exiting an underrun, then return
/// the output sample. Updates `state` in-place.
fn apply_underrun_ramp(sample: f32, state: &mut PlaybackState) -> f32 {
    if !state.in_underrun {
        return sample;
    }
    const MAX_RAMP: usize = 48; // 1 ms at 48 kHz
    let ramp_len = state.underrun_samples.clamp(8, MAX_RAMP);
    state.ramp_pos += 1;
    if state.ramp_pos >= ramp_len {
        state.in_underrun = false;
        state.ramp_pos = 0;
        state.underrun_samples = 0;
        sample
    } else {
        let t = state.ramp_pos as f32 / ramp_len as f32;
        // Simple linear crossfade from last held value to new audio.
        state.last_sample * (1.0 - t) + sample * t
    }
}

/// Linearly interpolate one sample from `mixed_buf` at the fractional
/// position given by `out_index * src_ratio`. Returns `None` if the
/// computed source index falls outside `valid_count`.
fn resample_linear(
    mixed_buf: &[f32],
    valid_count: usize,
    drained: bool,
    out_index: usize,
    src_ratio: f64,
) -> Option<f32> {
    if !drained {
        return None;
    }
    let src_pos = out_index as f64 * src_ratio;
    let idx = src_pos as usize;
    if idx >= valid_count {
        return None;
    }
    let frac = (src_pos - idx as f64) as f32;
    let s0 = mixed_buf[idx];
    let s1 = if idx + 1 < valid_count { mixed_buf[idx + 1] } else { s0 };
    Some(s0 + (s1 - s0) * frac)
}

/// Compute one output mono sample (soft-clipped, with underrun ramp/decay).
fn next_output_sample(
    sample_opt: Option<f32>,
    state: &mut PlaybackState,
    vol: f32,
) -> f32 {
    const DECAY: f32 = 0.997;
    if let Some(raw) = sample_opt {
        let out = apply_underrun_ramp(raw, state);
        state.last_sample = out;
        super::soft_clip(out * vol)
    } else {
        state.in_underrun = true;
        state.ramp_pos = 0;
        state.underrun_samples += 1;
        state.last_sample *= DECAY;
        if state.last_sample.abs() < 1e-6 {
            state.last_sample = 0.0;
        }
        super::soft_clip(state.last_sample * vol)
    }
}

// SAFETY: See CpalCapture.
#[allow(unsafe_code, reason = "WASAPI COM objects are MTA-safe; cpal's !Send is a conservative cross-platform guard")]
unsafe impl Send for CpalMixingPlayback {}

impl CpalMixingPlayback {
    pub fn new(
        device_name: Option<&str>,
        volume: Arc<AtomicU32>,
        buffers: mumble_protocol::audio::mixer::SpeakerBuffers,
        speaker_volumes: mumble_protocol::audio::mixer::SpeakerVolumes,
    ) -> Result<Self> {
        let host = cpal::default_host();
        let device = if let Some(name) = device_name {
            match host
                .output_devices()
                .map_err(|e| Error::InvalidState(e.to_string()))?
                .find(|d| {
                    d.description()
                        .ok()
                        .map(|desc| desc.name() == name)
                        .unwrap_or(false)
                }) {
                Some(d) => d,
                None => {
                    warn!("cpal playback: selected output device '{name}' not found, falling back to default");
                    host.default_output_device()
                        .ok_or_else(|| Error::InvalidState("No default output device".into()))?
                }
            }
        } else {
            host.default_output_device()
                .ok_or_else(|| Error::InvalidState("No default output device".into()))?
        };
        let opened_device = device
            .description()
            .ok()
            .map(|desc| desc.name().to_string());

        Ok(Self {
            stream: None,
            device,
            volume,
            buffers,
            speaker_volumes,
            stream_error: Arc::new(Mutex::new(None)),
            callback_ticks: Arc::new(AtomicU64::new(0)),
            opened_device,
            observed_packet_samples: Arc::new(AtomicUsize::new(960)),
        })
    }
}

/// Diagnostic counters for the playback callback, logged periodically.
struct CallbackDiag {
    callbacks: u64,
    underrun: u64,
    partial: u64,
    none: u64,
    peak: f32,
    buf_depth: usize,
}

impl CallbackDiag {
    fn log_if_due(&self, src_needed: usize, valid_count: usize, out_frames: usize, src_ratio: f64) {
        if self.callbacks.is_multiple_of(500) {
            warn!(
                "audio diag: cb={}, none={}, underrun={}, partial={}, \
                 src_needed={}, valid={}, out_frames={}, ratio={:.4}, \
                 peak={:.4}, buf={}",
                self.callbacks, self.none, self.underrun, self.partial,
                src_needed, valid_count, out_frames, src_ratio,
                self.peak, self.buf_depth,
            );
        }
    }
}

struct OutputCallbackCtx {
    buffers: mumble_protocol::audio::mixer::SpeakerBuffers,
    volume: Arc<AtomicU32>,
    speaker_volumes: mumble_protocol::audio::mixer::SpeakerVolumes,
    primed: Arc<AtomicBool>,
    prime_wait_samples: usize,
    observed_packet_samples: Arc<AtomicUsize>,
    callback_ticks: Arc<AtomicU64>,
    src_ratio: f64,
    diag: CallbackDiag,
    pb_state: PlaybackState,
    mixed_buf: Vec<f32>,
    /// Samples requested since the speaker buffers ran dry.
    empty_samples: usize,
}

impl OutputCallbackCtx {
    fn render_frames(&mut self, out_frames: usize, mut write_frame: impl FnMut(usize, f32)) {
        let _ = self.callback_ticks.fetch_add(1, Ordering::Relaxed);
        let vol = f32::from_bits(self.volume.load(Ordering::Relaxed));
        let src_needed = ((out_frames as f64 * self.src_ratio).ceil() as usize).max(1);
        self.diag.callbacks += 1;

        let drain_result = try_drain_speakers_checked(
            &self.buffers,
            &self.speaker_volumes,
            &self.primed,
            &mut self.prime_wait_samples,
            &self.observed_packet_samples,
            &mut self.mixed_buf,
            src_needed,
        );
        let Some((drained, valid_count, buf_depth)) = drain_result else {
            self.diag.none += 1;
            for i in 0..out_frames {
                write_frame(i, next_output_sample(None, &mut self.pb_state, vol));
            }
            return;
        };
        self.diag.buf_depth = buf_depth;

        if !drained || valid_count == 0 {
            self.diag.underrun += 1;
            self.empty_samples += src_needed;
            let packet_samples = self.observed_packet_samples.load(Ordering::Relaxed);
            if self.empty_samples >= super::reprime_after_samples(packet_samples) {
                self.primed.store(false, Ordering::Relaxed);
            }
        } else {
            self.empty_samples = 0;
            if valid_count < src_needed {
                self.diag.partial += 1;
            }
        }
        self.diag.log_if_due(src_needed, valid_count, out_frames, self.src_ratio);

        for i in 0..out_frames {
            let sample_opt = resample_linear(&self.mixed_buf, valid_count, drained, i, self.src_ratio);
            if let Some(s) = &sample_opt {
                self.diag.peak = self.diag.peak.max(s.abs());
            }
            write_frame(i, next_output_sample(sample_opt, &mut self.pb_state, vol));
        }
    }
}

impl super::MixingPlayback for CpalMixingPlayback {
    fn start(&mut self) -> Result<()> {
        if let Ok(mut slot) = self.stream_error.lock() {
            *slot = None;
        }
        self.callback_ticks.store(0, Ordering::Relaxed);

        let default_config = self
            .device
            .default_output_config()
            .map_err(|e| Error::InvalidState(format!("output config query: {e}")))?;
        let device_rate = default_config.sample_rate();
        let device_channels = default_config.channels();
        let sample_format = default_config.sample_format();

        warn!(
            "cpal output device: rate={} Hz, channels={}, format={:?}",
            device_rate, device_channels, sample_format
        );

        let stream_config = cpal::StreamConfig {
            channels: device_channels,
            sample_rate: device_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let out_channels = device_channels as usize;
        let mut ctx = OutputCallbackCtx {
            buffers: self.buffers.clone(),
            volume: self.volume.clone(),
            speaker_volumes: self.speaker_volumes.clone(),
            primed: Arc::new(AtomicBool::new(false)),
            prime_wait_samples: 0,
            observed_packet_samples: self.observed_packet_samples.clone(),
            callback_ticks: self.callback_ticks.clone(),
            src_ratio: 48_000.0 / device_rate as f64,
            diag: CallbackDiag { callbacks: 0, underrun: 0, partial: 0, none: 0, peak: 0.0, buf_depth: 0 },
            pb_state: PlaybackState { last_sample: 0.0, in_underrun: false, ramp_pos: 0, underrun_samples: 0 },
            mixed_buf: Vec::new(),
            empty_samples: 0,
        };
        let err_slot = self.stream_error.clone();
        let err_cb = move |err: cpal::StreamError| {
            if !super::is_fatal_stream_error(&err) {
                debug!("cpal output underrun: {err}");
                return;
            }
            error!("cpal mixing output error: {err}");
            if let Ok(mut slot) = err_slot.lock() {
                *slot = Some(err.to_string());
            }
        };

        let stream = match sample_format {
            cpal::SampleFormat::I16 => self.device.build_output_stream(
                &stream_config,
                move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    let frames = data.len() / out_channels;
                    ctx.render_frames(frames, |i, v| {
                        let s = (v * 32_767.0).clamp(-32_768.0, 32_767.0) as i16;
                        for ch in &mut data[i * out_channels..(i + 1) * out_channels] {
                            *ch = s;
                        }
                    });
                },
                err_cb,
                None,
            ),
            cpal::SampleFormat::U16 => self.device.build_output_stream(
                &stream_config,
                move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                    let frames = data.len() / out_channels;
                    ctx.render_frames(frames, |i, v| {
                        let s = ((v * 32_767.0) + 32_768.0).clamp(0.0, 65_535.0) as u16;
                        for ch in &mut data[i * out_channels..(i + 1) * out_channels] {
                            *ch = s;
                        }
                    });
                },
                err_cb,
                None,
            ),
            _ => self.device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let frames = data.len() / out_channels;
                    ctx.render_frames(frames, |i, v| {
                        for ch in &mut data[i * out_channels..(i + 1) * out_channels] {
                            *ch = v;
                        }
                    });
                },
                err_cb,
                None,
            ),
        }
        .map_err(|e| Error::InvalidState(e.to_string()))?;

        stream
            .play()
            .map_err(|e| Error::InvalidState(e.to_string()))?;

        self.stream = Some(stream);
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.stream = None;
        if let Ok(mut bufs) = self.buffers.lock() {
            bufs.clear();
        }
        Ok(())
    }

    fn stream_error(&self) -> Option<String> {
        self.stream_error.lock().ok().and_then(|g| g.clone())
    }

    fn callback_ticks(&self) -> Option<u64> {
        Some(self.callback_ticks.load(Ordering::Relaxed))
    }

    fn opened_device_name(&self) -> Option<String> {
        self.opened_device.clone()
    }

    fn set_observed_packet_samples(&mut self, packet_samples: Arc<AtomicUsize>) {
        self.observed_packet_samples = packet_samples;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, unused_results, reason = "acceptable in test code")]
    use super::*;
    use mumble_protocol::audio::sample::AudioFormat;

    #[test]
    #[ignore = "requires audio hardware - run with --ignored"]
    fn capture_reports_mono_48khz_f32_format() {
        let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let Ok(capture) = CpalCapture::new(None, 960, vol) else {
            eprintln!("Skipping: no audio input device available");
            return;
        };
        assert_eq!(capture.format(), AudioFormat::MONO_48KHZ_F32);
    }

    #[test]
    #[ignore = "requires audio hardware - run with --ignored"]
    fn mixing_playback_can_be_created() {
        let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let bufs: mumble_protocol::audio::mixer::SpeakerBuffers = Arc::new(
            Mutex::new(HashMap::new()),
        );
        let svols: mumble_protocol::audio::mixer::SpeakerVolumes =
            Arc::new(Mutex::new(HashMap::new()));
        let Ok(_p) = CpalMixingPlayback::new(None, vol, bufs, svols) else {
            eprintln!("Skipping: no audio output device available");
            return;
        };
    }

    #[test]
    #[ignore = "requires audio hardware - run with --ignored"]
    fn capture_read_before_start_returns_error() {
        let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
        let Ok(mut capture) = CpalCapture::new(None, 960, vol) else { return };
        // Without calling start(), the buffer is empty so read_frame should fail.
        assert!(capture.read_frame().is_err());
    }

    #[test]
    fn batch_drain_sums_multiple_speakers() {
        let mut bufs = HashMap::new();
        bufs.insert(1u32, VecDeque::from(vec![0.5_f32; 10]));
        bufs.insert(2, VecDeque::from(vec![0.25; 10]));
        let speaker_vols: HashMap<u32, f32> = HashMap::new();
        let mut mixed = Vec::new();

        let (had, valid, _depth) = batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 10);
        assert!(had);
        assert_eq!(valid, 10);
        assert_eq!(mixed.len(), 10);
        for &s in &mixed {
            assert!((s - 0.75).abs() < 1e-6, "expected 0.75, got {s}");
        }
        // Both speakers fully drained (entries kept with empty buffers).
        for buf in bufs.values() {
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn batch_drain_partial_speaker() {
        let mut bufs = HashMap::new();
        bufs.insert(1u32, VecDeque::from(vec![1.0_f32; 5]));
        let speaker_vols: HashMap<u32, f32> = HashMap::new();
        let mut mixed = Vec::new();

        let (had, valid, _depth) = batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 10);
        assert!(had);
        assert_eq!(valid, 5);
        // First 5 samples mixed, rest zero-filled.
        assert_eq!(mixed.len(), 10);
        for &s in &mixed[..5] {
            assert!((s - 1.0).abs() < 1e-6);
        }
        for &s in &mixed[5..] {
            assert!(s.abs() < 1e-6);
        }
    }

    #[test]
    fn batch_drain_empty_returns_false() {
        let mut bufs: HashMap<u32, VecDeque<f32>> = HashMap::new();
        let speaker_vols: HashMap<u32, f32> = HashMap::new();
        let mut mixed = Vec::new();
        assert!(!batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 10).0);
    }

    #[test]
    fn batch_drain_retains_leftover_samples() {
        let mut bufs = HashMap::new();
        bufs.insert(1u32, VecDeque::from(vec![0.5_f32; 20]));
        let speaker_vols: HashMap<u32, f32> = HashMap::new();
        let mut mixed = Vec::new();

        batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 10);
        // 10 drained, 10 remain.
        assert_eq!(bufs[&1].len(), 10);
    }

    #[test]
    fn batch_drain_applies_per_speaker_volume() {
        let mut bufs = HashMap::new();
        bufs.insert(1u32, VecDeque::from(vec![1.0_f32; 4]));
        bufs.insert(2u32, VecDeque::from(vec![1.0_f32; 4]));

        let mut speaker_vols = HashMap::new();
        speaker_vols.insert(1u32, 0.5_f32); // speaker 1 at 50%
        speaker_vols.insert(2u32, 1.5_f32); // speaker 2 at 150%

        let mut mixed = Vec::new();
        let (had, valid, _depth) = batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 4);
        assert!(had);
        assert_eq!(valid, 4);
        // Each sample = 1.0*0.5 + 1.0*1.5 = 2.0
        for &s in &mixed {
            assert!((s - 2.0).abs() < 1e-6, "expected 2.0, got {s}");
        }
    }

    #[test]
    fn batch_drain_default_volume_is_unity() {
        let mut bufs = HashMap::new();
        bufs.insert(1u32, VecDeque::from(vec![0.8_f32; 4]));

        // No entry for speaker 1 means default volume (1.0)
        let speaker_vols: HashMap<u32, f32> = HashMap::new();
        let mut mixed = Vec::new();
        batch_drain_speakers(&mut bufs, &speaker_vols, &mut mixed, 4);

        for &s in &mixed {
            assert!((s - 0.8).abs() < 1e-6, "expected 0.8 (unity), got {s}");
        }
    }

    fn make_speaker_buffers(
        data: HashMap<u32, VecDeque<f32>>,
    ) -> mumble_protocol::audio::mixer::SpeakerBuffers {
        Arc::new(Mutex::new(data))
    }

    fn make_speaker_volumes(
        data: HashMap<u32, f32>,
    ) -> mumble_protocol::audio::mixer::SpeakerVolumes {
        Arc::new(Mutex::new(data))
    }

    #[test]
    fn try_drain_returns_none_before_primed() {
        let bufs = make_speaker_buffers(HashMap::from([(1, VecDeque::from(vec![1.0; 100]))]));
        let vols = make_speaker_volumes(HashMap::new());
        let primed = AtomicBool::new(false);
        let mut prime_wait = 0;
        let pkt_samples = AtomicUsize::new(960);
        let mut mixed = Vec::new();

        // 100 samples is below prebuffer (1920) -> returns None
        let result = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            100,
        );
        assert!(result.is_none());
        assert!(!primed.load(Ordering::Relaxed));
    }

    #[test]
    fn try_drain_primes_when_buffer_sufficient() {
        let bufs = make_speaker_buffers(HashMap::from([(1, VecDeque::from(vec![1.0; 5000]))]));
        let vols = make_speaker_volumes(HashMap::new());
        let primed = AtomicBool::new(false);
        let mut prime_wait = 0;
        let pkt_samples = AtomicUsize::new(960);
        let mut mixed = Vec::new();

        let result = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(result.is_some());
        assert!(primed.load(Ordering::Relaxed));
        let (had_data, valid, _depth) = result.unwrap();
        assert!(had_data);
        assert_eq!(valid, 480);
    }

    #[test]
    fn try_drain_stays_primed_when_empty() {
        let bufs = make_speaker_buffers(HashMap::from([(1, VecDeque::from(vec![1.0; 5000]))]));
        let vols = make_speaker_volumes(HashMap::new());
        let primed = AtomicBool::new(false);
        let mut prime_wait = 0;
        let pkt_samples = AtomicUsize::new(960);
        let mut mixed = Vec::new();

        // Prime the buffer
        let _ = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(primed.load(Ordering::Relaxed));

        // Drain all remaining data
        {
            let mut locked = bufs.lock().unwrap();
            locked.get_mut(&1).unwrap().clear();
        }

        // Once primed, stays primed even when empty (returns zero-filled data)
        let result = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(result.is_some());
        assert!(primed.load(Ordering::Relaxed));
        let (had_data, _valid, _depth) = result.unwrap();
        assert!(!had_data);
    }

    #[test]
    fn try_drain_stays_primed_with_data() {
        let bufs = make_speaker_buffers(HashMap::from([(1, VecDeque::from(vec![1.0; 10000]))]));
        let vols = make_speaker_volumes(HashMap::new());
        let primed = AtomicBool::new(false);
        let mut prime_wait = 0;
        let pkt_samples = AtomicUsize::new(960);
        let mut mixed = Vec::new();

        // Prime
        let _ = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(primed.load(Ordering::Relaxed));

        // Drain again - still has data, should stay primed
        let result = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(result.is_some());
        assert!(primed.load(Ordering::Relaxed));
    }

    #[test]
    fn try_drain_adaptive_60ms_prebuffer_and_short_utterance_timeout() {
        let bufs = make_speaker_buffers(HashMap::from([(1, VecDeque::from(vec![0.7; 2880]))]));
        let vols = make_speaker_volumes(HashMap::new());
        let primed = AtomicBool::new(false);
        let mut prime_wait = 0;
        let pkt_samples = AtomicUsize::new(2880);
        let mut mixed = Vec::new();

        // 2880 < 3840 (60 ms pre-buffer): waits until prime_wait reaches 4800 ms-equiv.
        for _ in 0..9 {
            let res = try_drain_speakers_checked(
                &bufs,
                &vols,
                &primed,
                &mut prime_wait,
                &pkt_samples,
                &mut mixed,
                480,
            );
            assert!(res.is_none());
            assert!(!primed.load(Ordering::Relaxed));
        }
        let flushed = try_drain_speakers_checked(
            &bufs,
            &vols,
            &primed,
            &mut prime_wait,
            &pkt_samples,
            &mut mixed,
            480,
        );
        assert!(flushed.is_some());
        assert!(primed.load(Ordering::Relaxed));
    }

    #[test]
    fn resample_linear_returns_none_when_not_drained() {
        let buf = vec![1.0_f32; 10];
        assert!(resample_linear(&buf, 10, false, 0, 1.0).is_none());
    }

    #[test]
    fn resample_linear_identity_at_ratio_one() {
        let buf = vec![0.0, 0.25, 0.5, 0.75, 1.0];
        for i in 0..5 {
            let s = resample_linear(&buf, 5, true, i, 1.0).unwrap();
            assert!((s - buf[i]).abs() < 1e-6, "index {i}: expected {}, got {s}", buf[i]);
        }
    }

    #[test]
    fn resample_linear_upsamples() {
        // 2 source samples, ratio 0.5 (device at 2x source rate)
        let buf = vec![0.0, 1.0];
        let s0 = resample_linear(&buf, 2, true, 0, 0.5).unwrap();
        let s1 = resample_linear(&buf, 2, true, 1, 0.5).unwrap();
        assert!((s0 - 0.0).abs() < 1e-6);
        assert!((s1 - 0.5).abs() < 1e-6);
    }
}
