//! Audio encoder trait and real Opus implementation.
//!
//! An [`AudioEncoder`] takes raw PCM [`AudioFrame`]s and produces
//! compressed packets ready for network transmission. The trait is
//! codec-agnostic - swap in any encoder by implementing the trait.

use crate::audio::sample::{AudioFormat, AudioFrame};
use crate::error::Result;

#[cfg(feature = "opus-codec")]
use crate::error::Error;

/// Maximum Opus payload size accepted by Mumble servers.
///
/// Matches the official Mumble desktop client's 960-byte `EncodingOutputBuffer`
/// so that `payload + protobuf header + 4-byte OCB2 tag` never exceeds
/// `mumble-server`'s hard 1024-byte `MAX_UDP_PACKET_SIZE` limit (enforced on
/// both UDP datagrams and TCP `UDPTunnel`).
pub const MAX_OPUS_PACKET_BYTES: usize = 960;

/// Target Opus payload budget in bytes, leaving 40 bytes of headroom for
/// constrained-VBR frame variance below [`MAX_OPUS_PACKET_BYTES`].
pub const MAX_OPUS_PACKET_TARGET_BYTES: usize = 920;

/// Bitrate threshold (bits/s) below which Opus switches to [`OpusApplication::Voip`]
/// (SILK/hybrid), matching the official Mumble client (`AudioInput.cpp`).
pub const VOIP_BITRATE_THRESHOLD_BPS: i32 = 32_000;

/// A compressed audio packet ready for network transmission.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// The compressed payload bytes.
    pub data: Vec<u8>,
    /// Monotonically increasing sequence number.
    pub sequence: u64,
    /// Duration of audio this packet represents, in samples.
    pub frame_samples: u32,
}

/// Encodes raw PCM frames into compressed packets.
pub trait AudioEncoder: Send + 'static {
    /// The audio format this encoder expects as input.
    fn input_format(&self) -> AudioFormat;

    /// Encode a single PCM frame into a compressed packet.
    fn encode(&mut self, frame: &AudioFrame) -> Result<EncodedPacket>;

    /// Expected PCM samples per channel per encoded packet, or `None` if arbitrary.
    fn frame_size_samples(&self) -> Option<usize> {
        None
    }

    /// Reset encoder state (e.g. at the start of a new transmission).
    fn reset(&mut self);
}

// ---------------------------------------------------------------------------
//  Opus encoder (requires the `opus-codec` feature)
// ---------------------------------------------------------------------------

/// Opus application mode.
#[cfg(feature = "opus-codec")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpusApplication {
    /// Optimised for voice / `VoIP` (lower latency, better speech quality).
    ///
    /// Uses the SILK codec for narrowband-to-wideband speech and a
    /// SILK+CELT hybrid for super-wideband, matching the official Mumble
    /// desktop client.  Preferred for all Mumble use-cases.
    Voip,
    /// Optimised for general audio (higher quality music).
    ///
    /// Uses the CELT codec (full-band).  Not recommended for voice -
    /// wastes bits on empty high-frequency bands and can produce
    /// artifacts with narrow-bandwidth microphone input.
    Audio,
    /// Lowest possible latency (at the cost of quality).
    LowDelay,
}

#[cfg(feature = "opus-codec")]
impl From<OpusApplication> for opus::Application {
    fn from(app: OpusApplication) -> Self {
        match app {
            OpusApplication::Voip => opus::Application::Voip,
            OpusApplication::Audio => opus::Application::Audio,
            OpusApplication::LowDelay => opus::Application::LowDelay,
        }
    }
}

/// Configuration for [`OpusEncoder`].
#[cfg(feature = "opus-codec")]
#[derive(Debug, Clone)]
pub struct OpusEncoderConfig {
    /// Bit-rate in bits/s (e.g. 72 000).
    pub bitrate: i32,
    /// Frame size in samples per channel.
    ///
    /// Must be one of: 120, 240, 480, 960, 1920, 2880.
    /// 960 = 20 ms @ 48 kHz (Mumble default).
    pub frame_size: usize,
    /// Encoder application mode.
    pub application: OpusApplication,
    /// Enable variable bit-rate.
    pub vbr: bool,
    /// Enable constrained VBR (caps burst frame sizes near target bitrate).
    pub vbr_constraint: bool,
    /// Encoder complexity (0-10). Higher = better quality, more CPU.
    pub complexity: i32,
    /// Enable in-band forward error correction.
    pub fec: bool,
    /// Expected packet loss percentage (0-100). Tunes FEC redundancy.
    pub packet_loss_percent: i32,
    /// Enable discontinuous transmission (saves bandwidth in silence
    /// by sending very small "comfort-noise" packets).
    ///
    /// **Disabled by default** - DTX can cause robotic-sounding artefacts
    /// when the signal is near the noise-gate threshold, because the
    /// encoder alternates between normal and comfort-noise modes.
    pub dtx: bool,
}

#[cfg(feature = "opus-codec")]
impl Default for OpusEncoderConfig {
    fn default() -> Self {
        let application = if cfg!(target_os = "android") {
            OpusApplication::Voip
        } else {
            OpusApplication::Audio
        };

        Self {
            bitrate: 72_000,
            frame_size: 960,
            application,
            vbr: true,
            vbr_constraint: true,
            complexity: 8,
            fec: true,
            packet_loss_percent: 3,
            dtx: false,
        }
    }
}

/// Opus encoder wrapping [`opus::Encoder`].
///
/// Accepts F32 frames at the format supplied on construction.
/// The sample rate and channel count must match the Opus encoder's
/// configuration (typically mono 48 kHz for Mumble).
#[cfg(feature = "opus-codec")]
pub struct OpusEncoder {
    config: OpusEncoderConfig,
    format: AudioFormat,
    inner: opus::Encoder,
    /// Pre-allocated output buffer (avoids per-frame allocation).
    out_buf: Vec<u8>,
    sequence: u64,
}

#[cfg(feature = "opus-codec")]
impl std::fmt::Debug for OpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusEncoder")
            .field("config", &self.config)
            .field("format", &self.format)
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "opus-codec")]
impl OpusEncoder {
    /// Construct a new Opus encoder.
    ///
    /// `format` describes the PCM input; its `sample_rate` and `channels`
    /// are also used to configure the underlying Opus codec.
    pub fn new(config: OpusEncoderConfig, format: AudioFormat) -> Result<Self> {
        let channels = match format.channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            n => {
                return Err(Error::InvalidState(format!(
                    "Opus only supports 1 or 2 channels, got {n}"
                )));
            }
        };

        let mut inner = opus::Encoder::new(
            format.sample_rate,
            channels,
            config.application.into(),
        )
        .map_err(|e| Error::OpusCodec(e.to_string()))?;

        Self::configure_encoder(&mut inner, &config)?;

        Ok(Self {
            config,
            format,
            inner,
            out_buf: vec![0u8; MAX_OPUS_PACKET_BYTES],
            sequence: 0,
        })
    }

    /// Apply all quality-relevant settings to an Opus encoder instance.
    fn configure_encoder(
        enc: &mut opus::Encoder,
        config: &OpusEncoderConfig,
    ) -> Result<()> {
        enc.set_bitrate(opus::Bitrate::Bits(config.bitrate))
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_vbr(config.vbr)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_vbr_constraint(config.vbr_constraint)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_complexity(config.complexity)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_inband_fec(config.fec)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_packet_loss_perc(config.packet_loss_percent)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        enc.set_dtx(config.dtx)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;
        Ok(())
    }
}

#[cfg(feature = "opus-codec")]
impl AudioEncoder for OpusEncoder {
    fn input_format(&self) -> AudioFormat {
        self.format
    }

    fn encode(&mut self, frame: &AudioFrame) -> Result<EncodedPacket> {
        let samples = frame.as_f32_samples();
        // Bound output to MAX_OPUS_PACKET_BYTES (960) so Mumble's 1024-byte
        // UDP/UDPTunnel packet limit is never exceeded.
        let written = self
            .inner
            .encode_float(samples, &mut self.out_buf)
            .map_err(|e| Error::OpusCodec(e.to_string()))?;

        let packet = EncodedPacket {
            data: self.out_buf[..written].to_vec(),
            sequence: self.sequence,
            frame_samples: self.config.frame_size as u32,
        };
        self.sequence += (self.config.frame_size as u64 / 480).max(1);
        Ok(packet)
    }

    fn frame_size_samples(&self) -> Option<usize> {
        Some(self.config.frame_size)
    }

    fn reset(&mut self) {
        self.sequence = 0;
        // Reset by creating a fresh encoder.
        let channels = if self.format.channels == 1 {
            opus::Channels::Mono
        } else {
            opus::Channels::Stereo
        };
        if let Ok(mut fresh) = opus::Encoder::new(
            self.format.sample_rate,
            channels,
            self.config.application.into(),
        ) {
            let _ = OpusEncoder::configure_encoder(&mut fresh, &self.config);
            self.inner = fresh;
        }
    }
}

#[cfg(all(test, feature = "opus-codec"))]
mod tests {
    use super::*;
    use crate::audio::sample::AudioFormat;

    fn silent_frame(format: AudioFormat, frame_size: usize) -> AudioFrame {
        let bytes = frame_size
            * format.channels as usize
            * format.sample_format.byte_width();
        AudioFrame {
            data: vec![0u8; bytes],
            format,
            sequence: 0,
            is_silent: false,
        }
    }

    #[test]
    fn encodes_silent_frame_f32() -> Result<()> {
        let fmt = AudioFormat::MONO_48KHZ_F32;
        let config = OpusEncoderConfig::default();
        let frame_size = config.frame_size;
        let mut enc = OpusEncoder::new(config, fmt)?;
        let frame = silent_frame(fmt, frame_size);
        let packet = enc.encode(&frame)?;
        assert!(!packet.data.is_empty(), "Opus should produce at least 1 byte");
        assert_eq!(packet.sequence, 0);
        Ok(())
    }

    #[test]
    fn encodes_silent_frame_large() -> Result<()> {
        let fmt = AudioFormat::MONO_48KHZ_F32;
        let config = OpusEncoderConfig {
            frame_size: 960, // 20 ms
            ..OpusEncoderConfig::default()
        };
        let frame_size = config.frame_size;
        let mut enc = OpusEncoder::new(config, fmt)?;
        let frame = silent_frame(fmt, frame_size);
        let packet = enc.encode(&frame)?;
        assert!(!packet.data.is_empty());
        assert_eq!(packet.frame_samples, 960);
        Ok(())
    }

    #[test]
    fn sequence_increments() -> Result<()> {
        let fmt = AudioFormat::MONO_48KHZ_F32;
        let config = OpusEncoderConfig::default();
        let frame_size = config.frame_size;
        let mut enc = OpusEncoder::new(config, fmt)?;
        let frame = silent_frame(fmt, frame_size);
        let p0 = enc.encode(&frame)?;
        let p1 = enc.encode(&frame)?;
        let p2 = enc.encode(&frame)?;
        assert_eq!(p0.sequence, 0);
        assert_eq!(p1.sequence, 2);
        assert_eq!(p2.sequence, 4);

        let cfg_10ms = OpusEncoderConfig {
            frame_size: 480,
            ..OpusEncoderConfig::default()
        };
        let mut enc_10 = OpusEncoder::new(cfg_10ms, fmt)?;
        let frame_10 = silent_frame(fmt, 480);
        assert_eq!(enc_10.encode(&frame_10)?.sequence, 0);
        assert_eq!(enc_10.encode(&frame_10)?.sequence, 1);
        assert_eq!(enc_10.encode(&frame_10)?.sequence, 2);

        let cfg_40ms = OpusEncoderConfig {
            frame_size: 1920,
            ..OpusEncoderConfig::default()
        };
        let mut enc_40 = OpusEncoder::new(cfg_40ms, fmt)?;
        let frame_40 = silent_frame(fmt, 1920);
        assert_eq!(enc_40.encode(&frame_40)?.sequence, 0);
        assert_eq!(enc_40.encode(&frame_40)?.sequence, 4);
        assert_eq!(enc_40.encode(&frame_40)?.sequence, 8);
        Ok(())
    }

    #[test]
    fn reset_clears_sequence() -> Result<()> {
        let fmt = AudioFormat::MONO_48KHZ_F32;
        let config = OpusEncoderConfig::default();
        let frame_size = config.frame_size;
        let mut enc = OpusEncoder::new(config, fmt)?;
        let frame = silent_frame(fmt, frame_size);
        let _ = enc.encode(&frame)?;
        enc.reset();
        let p = enc.encode(&frame)?;
        assert_eq!(p.sequence, 0);
        Ok(())
    }

    #[test]
    fn high_bitrate_60ms_never_exceeds_mumble_udp_limit() -> Result<()> {
        use crate::audio::decoder::{AudioDecoder, OpusDecoder};

        let fmt = AudioFormat::MONO_48KHZ_F32;
        for frame_size in [1920usize, 2880usize] {
            let config = OpusEncoderConfig {
                bitrate: 320_000,
                frame_size,
                ..OpusEncoderConfig::default()
            };
            let mut enc = OpusEncoder::new(config, fmt)?;
            let mut dec = OpusDecoder::new(fmt)?;
            // Complex multi-tone signal at high amplitude to maximize Opus entropy.
            let mut data = Vec::with_capacity(frame_size * 4);
            for i in 0..frame_size {
                let t = i as f32 / 48_000.0;
                let s = 0.45 * (t * 440.0 * std::f32::consts::TAU).sin()
                    + 0.35 * (t * 1730.0 * std::f32::consts::TAU).cos()
                    + 0.15 * (t * 5120.0 * std::f32::consts::TAU).sin();
                data.extend_from_slice(&s.to_ne_bytes());
            }
            for seq_idx in 0..10 {
                let frame = AudioFrame {
                    data: data.clone(),
                    format: fmt,
                    sequence: seq_idx,
                    is_silent: false,
                };
                let packet = enc.encode(&frame)?;
                assert!(
                    !packet.data.is_empty() && packet.data.len() <= MAX_OPUS_PACKET_BYTES,
                    "packet len {} exceeded limit for frame_size={frame_size}",
                    packet.data.len()
                );
                let decoded = dec.decode(&packet)?;
                assert_eq!(decoded.as_f32_samples().len(), frame_size);
            }
        }
        Ok(())
    }

    #[test]
    fn cbr_packets_have_a_constant_size_and_vbr_packets_do_not() -> Result<()> {
        let fmt = AudioFormat::MONO_48KHZ_F32;
        let packet_sizes = |vbr: bool| -> Result<std::collections::BTreeSet<usize>> {
            let config = OpusEncoderConfig { bitrate: 64_000, frame_size: 960, vbr, ..Default::default() };
            let mut enc = OpusEncoder::new(config, fmt)?;
            // Alternate silence and noise, the hardest case for a rate limit.
            let mut noise = 1_u32;
            (0..40)
                .map(|n| {
                    let mut frame = silent_frame(fmt, 960);
                    if n % 2 == 1 {
                        frame.data = (0..960)
                            .flat_map(|_| {
                                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                                (noise as f32 / u32::MAX as f32 - 0.5).to_ne_bytes()
                            })
                            .collect();
                    }
                    Ok(enc.encode(&frame)?.data.len())
                })
                .collect()
        };
        // 64 kbit/s for 20 ms = 160 bytes.
        assert_eq!(packet_sizes(false)?.into_iter().collect::<Vec<_>>(), [160]);
        assert!(packet_sizes(true)?.len() > 1);
        Ok(())
    }
}
