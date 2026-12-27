//! Outbound and inbound audio pipelines.
//!
//! Each pipeline is a linear composition of the independently swappable
//! stages defined elsewhere in the `audio` module:
//!
//! **Outbound** (capture -> network):
//!   `AudioCapture -> FilterChain -> AudioEncoder -> EncodedPacket`
//!
//! **Inbound** (network -> playback):
//!   `EncodedPacket -> AudioDecoder -> FilterChain -> AudioPlayback`
//!
//! Pipelines do **not** own async tasks - they expose simple `tick`
//! methods that the caller (e.g. the client event loop) drives at the
//! appropriate cadence.

use crate::audio::capture::AudioCapture;
use crate::audio::decoder::AudioDecoder;
use crate::audio::encoder::{AudioEncoder, EncodedPacket};
use crate::audio::filter::FilterChain;
use crate::audio::playback::AudioPlayback;
use crate::audio::sample::{AudioFormat, AudioFrame, SampleFormat};
use crate::error::Result;

/// Number of samples to crossfade at frame boundaries to smooth
/// discontinuities between decoded frames.  0.5 ms at 48 kHz.
const CROSSFADE_LEN: usize = 24;

// -----------------------------------------------------------------------
//  Outbound pipeline
// -----------------------------------------------------------------------

/// Result of a single outbound pipeline tick.
///
/// The audio loop uses this to decide whether to send a packet, send a
/// terminator, or skip.
#[derive(Debug)]
pub enum OutboundTick {
    /// Encoded speech frame ready to send (`is_terminator = false`).
    Audio(EncodedPacket),
    /// Final encoded frame - speech just ended (`is_terminator = true`).
    /// After this, the caller should stop sending until `Audio` appears.
    Terminator(EncodedPacket),
    /// Frame was captured but silenced by the noise gate - keep draining
    /// the capture buffer but do **not** send anything.
    Silence,
    /// Captured 10 ms frame passed the filter chain and is being accumulated
    /// until a full encoder packet (e.g. 20/40/60 ms) is ready.
    Buffering,
    /// Capture buffer is empty - no data available yet.
    NoData,
}

/// Frame-level amplitude and noise-gate telemetry from a single outbound tick.
#[derive(Debug, Clone, Copy, Default)]
pub struct OutboundTickMetrics {
    /// RMS amplitude measured on the raw captured frame before any filter.
    pub raw_rms: f32,
    /// Peak amplitude measured on the raw captured frame before any filter.
    pub raw_peak: f32,
    /// RMS amplitude after AGC/denoiser and immediately before the noise gate.
    pub processed_rms: f32,
    /// Whether the frame passed the noise gate (`!frame.is_silent`).
    pub gate_open: bool,
}

/// Drives the microphone -> network direction.
///
/// ```text
/// capture.read_frame()
///     |
///     v
/// filter_chain.process()   (noise gate -> AGC -> denoiser -> ...)
///     |
///     v
/// encoder.encode()  -> EncodedPacket
/// ```
pub struct OutboundPipeline {
    capture: Box<dyn AudioCapture>,
    filters: FilterChain,
    encoder: Box<dyn AudioEncoder>,
    /// Tracks whether we were sending speech on the previous tick,
    /// so we can emit a terminator when speech ends.
    was_talking: bool,
    /// Accumulation buffer used when capture delivers smaller DSP frames
    /// (e.g. 10 ms = 480 samples) than the encoder packet duration (20/40/60 ms).
    encode_accum: Vec<f32>,
    accum_seq: u64,
}

impl std::fmt::Debug for OutboundPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundPipeline")
            .field("filters", &self.filters)
            .field("was_talking", &self.was_talking)
            .finish_non_exhaustive()
    }
}

impl OutboundPipeline {
    /// Build a new outbound pipeline from its three stages.
    pub fn new(
        capture: Box<dyn AudioCapture>,
        filters: FilterChain,
        encoder: Box<dyn AudioEncoder>,
    ) -> Self {
        Self {
            capture,
            filters,
            encoder,
            was_talking: false,
            encode_accum: Vec::new(),
            accum_seq: 0,
        }
    }

    /// Read one frame from capture, process it, and encode it.
    ///
    /// Returns an [`OutboundTick`] variant telling the caller exactly
    /// what to do:
    ///
    /// - `Audio` - send the packet with `is_terminator = false`.
    /// - `Terminator` - send the packet with `is_terminator = true`,
    ///   then stop sending until the next `Audio`.
    /// - `Silence` - frame was silenced; keep draining but don't send.
    /// - `NoData` - capture buffer empty; stop draining for this tick.
    pub fn tick(&mut self) -> Result<OutboundTick> {
        self.tick_with_metrics().map(|(tick, _)| tick)
    }

    /// Read one frame from capture, process it, encode it, and return
    /// both the [`OutboundTick`] and pre-/post-filter level metrics.
    pub fn tick_with_metrics(&mut self) -> Result<(OutboundTick, OutboundTickMetrics)> {
        let frame = match self.capture.read_frame() {
            Ok(f) => f,
            Err(crate::error::Error::NotEnoughSamples) => {
                // Expected: not enough samples yet - non-blocking.
                return Ok((OutboundTick::NoData, OutboundTickMetrics::default()));
            }
            Err(e) => {
                // Genuine device failure - propagate so caller can log.
                return Err(e);
            }
        };

        let mut frame = frame;
        let (raw_rms, raw_peak, processed_rms) = self.filters.process_measured(&mut frame)?;
        let gate_open = !frame.is_silent;
        let metrics = OutboundTickMetrics {
            raw_rms,
            raw_peak,
            processed_rms,
            gate_open,
        };

        let tick = if let Some(target_samples) = self.encoder.frame_size_samples() {
            let channels = usize::from(frame.format.channels.max(1));
            let target_total = target_samples * channels;
            if frame.format.sample_format == SampleFormat::F32
                && frame.as_f32_samples().len() < target_total
            {
                self.tick_accumulated(&frame, target_total)?
            } else {
                self.encode_direct(&frame)?
            }
        } else {
            self.encode_direct(&frame)?
        };
        Ok((tick, metrics))
    }

    fn encode_direct(&mut self, frame: &AudioFrame) -> Result<OutboundTick> {
        if frame.is_silent {
            if self.was_talking {
                // Speech just ended - encode one last (silent) frame as
                // a terminator so the server/receiver know we stopped.
                self.was_talking = false;
                let packet = self.encoder.encode(frame)?;
                Ok(OutboundTick::Terminator(packet))
            } else {
                // Still silent - don't waste bandwidth.
                Ok(OutboundTick::Silence)
            }
        } else {
            // NOTE: we intentionally do NOT reset the encoder here.
            // Opus handles silence-to-speech transitions gracefully on its own.
            self.was_talking = true;
            let packet = self.encoder.encode(frame)?;
            Ok(OutboundTick::Audio(packet))
        }
    }

    fn tick_accumulated(
        &mut self,
        frame: &AudioFrame,
        target_total: usize,
    ) -> Result<OutboundTick> {
        if frame.is_silent {
            if !self.was_talking {
                self.encode_accum.clear();
                return Ok(OutboundTick::Silence);
            }
            let remaining = target_total.saturating_sub(self.encode_accum.len());
            let samples = frame.as_f32_samples();
            let take = remaining.min(samples.len());
            self.encode_accum.extend_from_slice(&samples[..take]);
            let packet = self.encode_terminator(frame.format, target_total)?;
            return Ok(OutboundTick::Terminator(packet));
        }

        self.was_talking = true;
        self.encode_accum.extend_from_slice(frame.as_f32_samples());
        self.accum_seq = frame.sequence;

        if self.encode_accum.len() < target_total {
            return Ok(OutboundTick::Buffering);
        }

        let chunk: Vec<f32> = self.encode_accum.drain(..target_total).collect();
        let pkt_frame = build_f32_frame(&chunk, frame.format, frame.sequence, false);
        let packet = self.encoder.encode(&pkt_frame)?;
        Ok(OutboundTick::Audio(packet))
    }

    /// Encode the buffered rest of the speech, padded with silence to a full
    /// packet, as the last packet of the transmission.
    fn encode_terminator(&mut self, format: AudioFormat, target_total: usize) -> Result<EncodedPacket> {
        self.was_talking = false;
        self.encode_accum.resize(target_total, 0.0);
        let padded = build_f32_frame(&self.encode_accum, format, self.accum_seq, true);
        self.encode_accum.clear();
        self.encoder.encode(&padded)
    }

    /// End a transmission from our side (mute, push-to-talk release, device
    /// switch).  Returns the packet to send as terminator, or `None` when
    /// nobody was talking.
    pub fn finish(&mut self) -> Result<Option<EncodedPacket>> {
        let format = self.capture.format();
        match self.encoder.frame_size_samples() {
            Some(samples) if self.was_talking => {
                let target_total = samples * usize::from(format.channels.max(1));
                self.encode_terminator(format, target_total).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Start the capture source.
    pub fn start(&mut self) -> Result<()> {
        self.capture.start()
    }

    /// Stop the capture source.
    pub fn stop(&mut self) -> Result<()> {
        self.capture.stop()
    }

    /// Reset all internal state (filters + encoder).
    pub fn reset(&mut self) {
        self.filters.reset();
        self.encoder.reset();
        self.was_talking = false;
        self.encode_accum.clear();
        self.accum_seq = 0;
    }

    /// Mutable access to the filter chain (enable/disable at runtime).
    pub fn filters_mut(&mut self) -> &mut FilterChain {
        &mut self.filters
    }
}

fn build_f32_frame(
    samples: &[f32],
    format: AudioFormat,
    sequence: u64,
    is_silent: bool,
) -> AudioFrame {
    let mut data = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        data.extend_from_slice(&s.to_ne_bytes());
    }
    AudioFrame {
        data,
        format,
        sequence,
        is_silent,
    }
}

// -----------------------------------------------------------------------
//  Inbound pipeline
// -----------------------------------------------------------------------

/// Drives the network -> speaker direction.
///
/// Tracks sequence numbers to detect packet gaps and invoke Opus PLC
/// (packet-loss concealment) for missing frames, following the same
/// approach as the official Mumble C++ client's `AudioOutputSpeech`.
///
/// ```text
/// EncodedPacket
///     |
///     v
/// [gap detection - PLC for missing frames]
///     |
///     v
/// decoder.decode()
///     |
///     v
/// filter_chain.process()   (volume -> ...)
///     |
///     v
/// playback.write_frame()
/// ```
pub struct InboundPipeline {
    decoder: Box<dyn AudioDecoder>,
    filters: FilterChain,
    playback: Box<dyn AudioPlayback>,
    /// Last sequence number successfully decoded, used for gap detection.
    last_seq: Option<u64>,
    /// Auto-detected step between consecutive sequence numbers.
    /// Different Mumble clients use different numbering: some increment
    /// by 1 per frame, others by `frame_size` (480, 960, etc.).
    /// `None` until two consecutive packets establish the pattern.
    seq_step: Option<u64>,
    /// Last sample value from the end of the previous decoded frame,
    /// used to apply a short correction ramp at frame boundaries.
    prev_last_sample: Option<f32>,
}

impl std::fmt::Debug for InboundPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboundPipeline")
            .field("filters", &self.filters)
            .field("last_seq", &self.last_seq)
            .field("seq_step", &self.seq_step)
            .finish_non_exhaustive()
    }
}

impl InboundPipeline {
    /// Build a new inbound pipeline from its three stages.
    pub fn new(
        decoder: Box<dyn AudioDecoder>,
        filters: FilterChain,
        playback: Box<dyn AudioPlayback>,
    ) -> Self {
        Self {
            decoder,
            filters,
            playback,
            last_seq: None,
            seq_step: None,
            prev_last_sample: None,
        }
    }

    /// Decode a received packet, filter it, and send it to playback.
    ///
    /// Automatically detects sequence gaps and generates PLC
    /// (packet-loss concealment) frames for each missing packet before
    /// decoding the current one.  Caps PLC to 3 frames to avoid
    /// filling the buffer with concealment data during long gaps (e.g.
    /// silence between speech turns).
    ///
    /// The gap detection auto-learns the sequence step from the first
    /// two packets so it works regardless of whether the sender
    /// increments by 1 (our encoder) or by `frame_size` (official Mumble
    /// C++ client).  Crossfade correction is applied at every frame
    /// boundary to smooth discontinuities.
    pub fn tick(&mut self, packet: &EncodedPacket) -> Result<()> {
        // Detect and conceal gaps in the sequence.
        let gap = detect_sequence_gap(self.last_seq, self.seq_step, packet.sequence, &mut self.seq_step);
        for _ in 0..gap.unwrap_or(0) {
            let _ = self.tick_lost();
        }
        self.last_seq = Some(packet.sequence);

        let mut frame = self.decoder.decode(packet)?;
        self.filters.process(&mut frame)?;
        self.apply_boundary_crossfade(&mut frame);
        self.playback.write_frame(&frame)
    }

    /// Handle a missing packet (packet-loss concealment).
    pub fn tick_lost(&mut self) -> Result<()> {
        let mut frame = self.decoder.decode_lost()?;
        self.filters.process(&mut frame)?;
        self.apply_boundary_crossfade(&mut frame);
        self.playback.write_frame(&frame)
    }

    /// Apply a short correction ramp at the start of each decoded frame
    /// to smooth any sample-level discontinuity at the boundary.
    ///
    /// Instead of a full overlap-add (which would duplicate samples),
    /// this adds a decaying correction: at sample 0 the output equals
    /// the previous frame's last sample (continuity), and across
    /// `CROSSFADE_LEN` samples the correction fades to zero via a
    /// raised-cosine window.  This removes clicks without smearing
    /// the signal.
    fn apply_boundary_crossfade(&mut self, frame: &mut AudioFrame) {
        if frame.format.sample_format != SampleFormat::F32 {
            return;
        }

        if let Some(prev_val) = self.prev_last_sample {
            let samples = frame.as_f32_samples_mut();
            let correction = match samples.first() {
                Some(&first) if (prev_val - first).abs() > 0.002 => prev_val - first,
                _ => 0.0,
            };
            if correction != 0.0 {
                let cf_len = CROSSFADE_LEN.min(samples.len());
                apply_crossfade_correction(samples, correction, cf_len);
            }
        }

        // Store the last sample for the next boundary.
        let samples = frame.as_f32_samples();
        self.prev_last_sample = samples.last().copied();
    }

    /// Start the playback sink.
    pub fn start(&mut self) -> Result<()> {
        self.playback.start()
    }

    /// Stop the playback sink.
    pub fn stop(&mut self) -> Result<()> {
        self.playback.stop()
    }

    /// Reset all internal state (decoder + filters + sequence tracking).
    pub fn reset(&mut self) {
        self.decoder.reset();
        self.filters.reset();
        self.last_seq = None;
        self.seq_step = None;
        self.prev_last_sample = None;
    }

    /// Mutable access to the filter chain.
    pub fn filters_mut(&mut self) -> &mut FilterChain {
        &mut self.filters
    }
}

// -----------------------------------------------------------------------
//  Builder helpers
// -----------------------------------------------------------------------

/// Convenience builder for [`OutboundPipeline`].
pub struct OutboundPipelineBuilder {
    capture: Option<Box<dyn AudioCapture>>,
    filters: FilterChain,
    encoder: Option<Box<dyn AudioEncoder>>,
}

impl std::fmt::Debug for OutboundPipelineBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundPipelineBuilder")
            .field("filters", &self.filters)
            .finish_non_exhaustive()
    }
}

impl OutboundPipelineBuilder {
    /// Create a new empty builder.
    pub fn new() -> Self {
        Self {
            capture: None,
            filters: FilterChain::new(),
            encoder: None,
        }
    }

    /// Set the capture source.
    pub fn capture(mut self, capture: Box<dyn AudioCapture>) -> Self {
        self.capture = Some(capture);
        self
    }

    /// Append a filter to the processing chain.
    pub fn filter(mut self, filter: Box<dyn crate::audio::filter::AudioFilter>) -> Self {
        self.filters.push(filter);
        self
    }

    /// Set the encoder.
    pub fn encoder(mut self, encoder: Box<dyn AudioEncoder>) -> Self {
        self.encoder = Some(encoder);
        self
    }

    /// Build the pipeline.
    ///
    /// # Errors
    /// Returns an error if a capture source or encoder has not been set.
    pub fn build(self) -> Result<OutboundPipeline> {
        Ok(OutboundPipeline::new(
            self.capture
                .ok_or_else(|| crate::error::Error::InvalidState("capture source is required".into()))?,
            self.filters,
            self.encoder
                .ok_or_else(|| crate::error::Error::InvalidState("encoder is required".into()))?,
        ))
    }
}

impl Default for OutboundPipelineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Convenience builder for [`InboundPipeline`].
pub struct InboundPipelineBuilder {
    decoder: Option<Box<dyn AudioDecoder>>,
    filters: FilterChain,
    playback: Option<Box<dyn AudioPlayback>>,
}

impl std::fmt::Debug for InboundPipelineBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboundPipelineBuilder")
            .field("filters", &self.filters)
            .finish_non_exhaustive()
    }
}

impl InboundPipelineBuilder {
    /// Create a new empty builder.
    pub fn new() -> Self {
        Self {
            decoder: None,
            filters: FilterChain::new(),
            playback: None,
        }
    }

    /// Set the decoder.
    pub fn decoder(mut self, decoder: Box<dyn AudioDecoder>) -> Self {
        self.decoder = Some(decoder);
        self
    }

    /// Append a filter to the processing chain.
    pub fn filter(mut self, filter: Box<dyn crate::audio::filter::AudioFilter>) -> Self {
        self.filters.push(filter);
        self
    }

    /// Set the playback sink.
    pub fn playback(mut self, playback: Box<dyn AudioPlayback>) -> Self {
        self.playback = Some(playback);
        self
    }

    /// Build the pipeline.
    ///
    /// # Errors
    /// Returns an error if a decoder or playback sink has not been set.
    pub fn build(self) -> Result<InboundPipeline> {
        Ok(InboundPipeline::new(
            self.decoder
                .ok_or_else(|| crate::error::Error::InvalidState("decoder is required".into()))?,
            self.filters,
            self.playback
                .ok_or_else(|| crate::error::Error::InvalidState("playback sink is required".into()))?,
        ))
    }
}

impl Default for InboundPipelineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

fn detect_sequence_gap(
    last_seq: Option<u64>,
    current_step: Option<u64>,
    incoming_seq: u64,
    seq_step: &mut Option<u64>,
) -> Option<u64> {
    let prev = last_seq?;
    if let Some(step) = current_step {
        if step == 0 {
            return None;
        }
        let expected = prev + step;
        if incoming_seq > expected {
            Some(((incoming_seq - expected) / step).min(3))
        } else {
            None
        }
    } else {
        if incoming_seq > prev {
            *seq_step = Some(incoming_seq - prev);
        }
        None
    }
}

fn apply_crossfade_correction(samples: &mut [f32], correction: f32, cf_len: usize) {
    for (i, sample) in samples.iter_mut().take(cf_len).enumerate() {
        let t = i as f32 / cf_len as f32;
        let decay = 0.5 * (1.0 + (std::f32::consts::PI * t).cos());
        *sample += correction * decay;
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "opus-codec")]
    use super::*;

    #[cfg(feature = "opus-codec")]
    use crate::audio::filter::volume::VolumeFilter;
    #[cfg(feature = "opus-codec")]
    use crate::audio::playback::NullPlayback;
    #[cfg(feature = "opus-codec")]
    use crate::audio::sample::{AudioFormat, AudioFrame};

    #[cfg(feature = "opus-codec")]
    #[test]
    fn outbound_roundtrip() -> Result<()> {
        use crate::audio::capture::SilentCapture;
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(SilentCapture::new(fmt, 480)))
            .filter(Box::new(VolumeFilter::new(1.0)))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;

        pipeline.start()?;
        // SilentCapture produces 480-sample (10 ms) frames while the default
        // OpusEncoder expects 960 samples (20 ms), so the first tick buffers
        // and the second tick emits Audio.
        assert!(matches!(pipeline.tick()?, OutboundTick::Buffering));
        let result = pipeline.tick()?;
        assert!(matches!(result, OutboundTick::Audio(_)));
        Ok(())
    }

    /// A test capture source that produces frames with a controllable
    /// amplitude to exercise the noise gate at different levels.
    #[cfg(feature = "opus-codec")]
    struct ToneCapture {
        format: AudioFormat,
        frame_size: usize,
        amplitude: f32,
        sequence: u64,
    }

    #[cfg(feature = "opus-codec")]
    impl ToneCapture {
        fn new(format: AudioFormat, frame_size: usize, amplitude: f32) -> Self {
            Self {
                format,
                frame_size,
                amplitude,
                sequence: 0,
            }
        }
    }

    #[cfg(feature = "opus-codec")]
    impl AudioCapture for ToneCapture {
        fn format(&self) -> AudioFormat {
            self.format
        }
        fn read_frame(&mut self) -> Result<AudioFrame> {
            let n = self.frame_size;
            let mut data = Vec::with_capacity(n * 4);
            for i in 0..n {
                // Simple sine wave at the given amplitude.
                let sample = self.amplitude
                    * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin();
                data.extend_from_slice(&sample.to_ne_bytes());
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
            Ok(())
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn noise_gate_silences_silent_capture() -> Result<()> {
        use crate::audio::capture::SilentCapture;
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};
        use crate::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(SilentCapture::new(fmt, 960)))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 0.01,
                close_threshold: 0.008,
                hold_frames: 5,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;

        pipeline.start()?;
        // Silent input + noise gate = should be silenced.
        for _ in 0..10 {
            let tick = pipeline.tick()?;
            assert!(
                matches!(tick, OutboundTick::Silence),
                "Silent input should produce Silence ticks, got {tick:?}",
            );
        }
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn noise_gate_at_max_threshold_blocks_all_audio() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};
        use crate::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        // Amplitude 0.3 -> RMS ~0.21 (for a sine wave, RMS = amp / sqrt(2))
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 960, 0.3)))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 1.0, // Maximum threshold - should block everything
                close_threshold: 0.8,
                hold_frames: 5,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;

        pipeline.start()?;
        // Even with a 0.3 amplitude signal, threshold of 1.0 should block.
        for _ in 0..10 {
            let tick = pipeline.tick()?;
            assert!(
                matches!(tick, OutboundTick::Silence),
                "Max threshold should produce Silence for moderate signal, got {tick:?}",
            );
        }
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn noise_gate_at_low_threshold_passes_audio() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};
        use crate::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        // Amplitude 0.3 -> RMS ~0.21, well above threshold of 0.01.
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 960, 0.3)))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 0.01,
                close_threshold: 0.008,
                hold_frames: 5,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;

        pipeline.start()?;
        // A 0.3 amplitude signal should pass through at threshold 0.01.
        let tick = pipeline.tick()?;
        assert!(
            matches!(tick, OutboundTick::Audio(_)),
            "Low threshold should produce Audio for moderate signal, got {tick:?}",
        );
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn inbound_roundtrip() -> Result<()> {
        use crate::audio::decoder::OpusDecoder;
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;

        // Produce a real Opus packet via the encoder so the decoder
        // receives valid compressed data.
        let config = OpusEncoderConfig::default();
        let frame_size = config.frame_size;
        let mut encoder = OpusEncoder::new(config, fmt)?;
        let silent_frame = AudioFrame {
            data: vec![0u8; frame_size * fmt.channels as usize * fmt.sample_format.byte_width()],
            format: fmt,
            sequence: 0,
            is_silent: false,
        };
        let packet = encoder.encode(&silent_frame)?;

        let mut pipeline = InboundPipelineBuilder::new()
            .decoder(Box::new(OpusDecoder::new(fmt)?))
            .filter(Box::new(VolumeFilter::new(1.0)))
            .playback(Box::new(NullPlayback::new(fmt)))
            .build()?;

        pipeline.start()?;
        pipeline.tick(&packet)?;
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn tick_with_metrics_reports_raw_processed_and_gate_state() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};
        use crate::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;

        // High threshold blocks the tone, but metrics must still report raw and pre-gate RMS.
        let mut blocked_pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 960, 0.3)))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 1.0,
                close_threshold: 0.8,
                hold_frames: 5,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;
        blocked_pipeline.start()?;
        let (tick, metrics) = blocked_pipeline.tick_with_metrics()?;
        assert!(matches!(tick, OutboundTick::Silence));
        assert!(metrics.raw_rms > 0.15);
        assert!(metrics.processed_rms > 0.15);
        assert!(!metrics.gate_open);

        // Low threshold passes the tone and reports gate_open == true.
        let mut open_pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 960, 0.3)))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 0.01,
                close_threshold: 0.008,
                hold_frames: 5,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(OpusEncoderConfig::default(), fmt)?))
            .build()?;
        open_pipeline.start()?;
        let (tick, metrics) = open_pipeline.tick_with_metrics()?;
        assert!(matches!(tick, OutboundTick::Audio(_)));
        assert!(metrics.raw_rms > 0.15);
        assert!(metrics.processed_rms > 0.15);
        assert!(metrics.gate_open);
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn accumulates_10ms_frames_into_60ms_opus_packets() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        let enc_cfg = OpusEncoderConfig {
            frame_size: 2880,
            ..OpusEncoderConfig::default()
        };
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 480, 0.3)))
            .encoder(Box::new(OpusEncoder::new(enc_cfg, fmt)?))
            .build()?;
        pipeline.start()?;

        for _ in 0..5 {
            assert!(matches!(pipeline.tick()?, OutboundTick::Buffering));
        }
        let OutboundTick::Audio(p0) = pipeline.tick()? else {
            panic!("expected Audio packet on 6th 10ms frame");
        };
        assert_eq!(decoded_samples(&p0)?, 2880);
        assert_eq!(p0.sequence, 0);

        for _ in 0..5 {
            assert!(matches!(pipeline.tick()?, OutboundTick::Buffering));
        }
        let OutboundTick::Audio(p1) = pipeline.tick()? else {
            panic!("expected Audio packet on 12th 10ms frame");
        };
        assert_eq!(decoded_samples(&p1)?, 2880);
        assert_eq!(p1.sequence, 6);
        Ok(())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn short_speech_burst_zero_pads_terminator_for_60ms_encoder() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};
        use crate::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};

        struct PatternCapture {
            fmt: AudioFormat,
            frames: std::collections::VecDeque<f32>,
            seq: u64,
        }
        impl AudioCapture for PatternCapture {
            fn format(&self) -> AudioFormat {
                self.fmt
            }
            fn read_frame(&mut self) -> Result<AudioFrame> {
                let amp = self.frames.pop_front().ok_or(crate::error::Error::NotEnoughSamples)?;
                self.seq += 1;
                let samples = vec![amp; 480];
                Ok(build_f32_frame(&samples, self.fmt, self.seq, false))
            }
            fn start(&mut self) -> Result<()> {
                Ok(())
            }
            fn stop(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let fmt = AudioFormat::MONO_48KHZ_F32;
        let enc_cfg = OpusEncoderConfig {
            frame_size: 2880,
            ..OpusEncoderConfig::default()
        };
        let capture = PatternCapture {
            fmt,
            frames: std::collections::VecDeque::from(vec![0.4, 0.4, 0.0, 0.0]),
            seq: 0,
        };
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(capture))
            .filter(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: 0.05,
                close_threshold: 0.04,
                hold_frames: 0,
                ..NoiseGateConfig::default()
            })))
            .encoder(Box::new(OpusEncoder::new(enc_cfg, fmt)?))
            .build()?;
        pipeline.start()?;

        assert!(matches!(pipeline.tick()?, OutboundTick::Buffering));
        assert!(matches!(pipeline.tick()?, OutboundTick::Buffering));
        let OutboundTick::Terminator(term) = pipeline.tick()? else {
            panic!("expected Terminator on speech end");
        };
        assert_eq!(decoded_samples(&term)?, 2880, "padded to a full packet");
        assert!(matches!(pipeline.tick()?, OutboundTick::Silence));
        assert!(pipeline.finish()?.is_none(), "already ended by the gate");
        Ok(())
    }

    /// Length of the audio a receiver gets out of `packet`.
    #[cfg(feature = "opus-codec")]
    fn decoded_samples(packet: &EncodedPacket) -> Result<usize> {
        use crate::audio::decoder::OpusDecoder;
        let frame = OpusDecoder::new(AudioFormat::MONO_48KHZ_F32)?.decode(packet)?;
        Ok(frame.as_f32_samples().len())
    }

    #[cfg(feature = "opus-codec")]
    #[test]
    fn finish_sends_the_rest_of_the_speech_exactly_once() -> Result<()> {
        use crate::audio::encoder::{OpusEncoder, OpusEncoderConfig};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        let enc_cfg = OpusEncoderConfig { frame_size: 2880, ..OpusEncoderConfig::default() };
        let mut pipeline = OutboundPipelineBuilder::new()
            .capture(Box::new(ToneCapture::new(fmt, 480, 0.3)))
            .encoder(Box::new(OpusEncoder::new(enc_cfg, fmt)?))
            .build()?;
        pipeline.start()?;
        assert!(pipeline.finish()?.is_none(), "nothing was said yet");

        // 8 frames of 10 ms: one full 60 ms packet and 20 ms that would be lost.
        for _ in 0..8 {
            let _ = pipeline.tick()?;
        }
        let Some(last) = pipeline.finish()? else {
            panic!("expected a terminator with the buffered speech");
        };
        assert_eq!(last.sequence, 6);
        assert_eq!(decoded_samples(&last)?, 2880);
        assert!(pipeline.finish()?.is_none());
        Ok(())
    }
}
