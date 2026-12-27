//! Background async tasks for audio: outbound encoding/sending loop,
//! mic test loop with auto-calibration, and latency ping loop.
//!
//! Extracted from `audio.rs` to keep file sizes manageable.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{debug, warn};

use mumble_protocol::audio::capture::AudioCapture;
use mumble_protocol::audio::filter::automatic_gain::AutomaticGainControl;
use mumble_protocol::audio::pipeline::{OutboundPipeline, OutboundTick};
use mumble_protocol::client::ClientHandle;
use mumble_protocol::command;
use mumble_protocol::message::UdpMessage;
use mumble_protocol::proto::mumble_udp;

use super::calibration::{
    frame_peak, frame_rms, CalibrationResult, Calibrator, AUTO_CALIBRATION_WINDOW,
};
use super::tx_health::{
    ProbeAction, TransportSnapshot, TxHealthTracker, HEALTH_EMIT_INTERVAL,
    MAX_RECOVERY_ATTEMPTS, RECOVERY_BACKOFF_SECS, STALL_THRESHOLD,
};
use super::types::{
    AudioSettings, MicAmplitudePayload, TxAudioHealthPayload, VoiceActivationCalibrationPayload,
};
use super::SharedState;

// -----------------------------------------------------------------------
//  Outbound audio
// -----------------------------------------------------------------------

/// Payload queued from the encoding loop to the network send task.
pub(super) struct AudioPacketOut {
    pub data: Vec<u8>,
    pub sequence: u64,
    pub is_terminator: bool,
}

/// When dropped, emits a `user-talking` = false event so the frontend
/// clears the self-talking indicator if the task is cancelled.
struct TalkingGuard {
    app: Option<tauri::AppHandle>,
    session: Option<u32>,
    is_talking: bool,
}

impl Drop for TalkingGuard {
    fn drop(&mut self) {
        if self.is_talking {
            if let (Some(app), Some(session)) = (&self.app, self.session) {
                use tauri::Emitter;
                let _ = app.emit("user-talking", (session, false));
            }
        }
    }
}

/// Context passed into [`outbound_audio_loop`] for telemetry and recovery.
pub(super) struct OutboundLoopContext {
    pub handle: ClientHandle,
    pub app: Option<tauri::AppHandle>,
    pub own_session: Option<u32>,
    pub audio_settings: AudioSettings,
    pub input_vol: Arc<AtomicU32>,
    pub max_bandwidth: Option<u32>,
    pub server_muted: Arc<AtomicBool>,
    pub server_suppressed: Arc<AtomicBool>,
    pub tx_health: Arc<Mutex<TxAudioHealthPayload>>,
    pub playback_restarts: Arc<AtomicU32>,
}

/// Background task that reads from the microphone, encodes, and queues
/// Opus packets for network transmission, while tracking TX health and
/// recovering from capture stream errors or stalls.
pub(super) async fn outbound_audio_loop(
    initial_pipeline: OutboundPipeline,
    ctx: OutboundLoopContext,
) {
    debug!("outbound_audio_loop: task started");

    // Bounded channel: 50 packets ~ 1 second of audio at 20ms/frame.
    let (tx, rx) = tokio::sync::mpsc::channel::<AudioPacketOut>(50);
    let send_dropped = Arc::new(AtomicU64::new(0));
    let _outbound_send_task = tokio::spawn(outbound_send_task(
        rx,
        ctx.handle.clone(),
        Arc::clone(&send_dropped),
    ));

    let transport_stats = ctx.handle.transport_stats();
    let mut tracker = TxHealthTracker::new(
        Instant::now(),
        10,
        send_dropped,
    )
    .with_playback_restarts(ctx.playback_restarts.clone());
    let mut pipeline = Some(initial_pipeline);
    let mut next_recovery_at = start_initial_pipeline(&mut pipeline, &mut tracker).await;

    debug!("outbound_audio_loop: entering encoding loop");

    let mut interval = tokio::time::interval(Duration::from_millis(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats = OutboundStats::default();
    let mut last_tick = tokio::time::Instant::now();
    let mut last_emit = Instant::now();
    #[cfg(not(target_os = "android"))]
    let mut known_default_input = if ctx.audio_settings.selected_device.is_none() {
        crate::audio::default_input_device_name()
    } else {
        None
    };
    #[cfg(not(target_os = "android"))]
    let mut last_default_check = Instant::now();
    let mut guard = TalkingGuard {
        app: ctx.app.clone(),
        session: ctx.own_session,
        is_talking: false,
    };

    loop {
        let _ = interval.tick().await;
        let now_tok = tokio::time::Instant::now();
        let elapsed = now_tok.duration_since(last_tick);
        last_tick = now_tok;
        let now = Instant::now();

        if elapsed > Duration::from_millis(200) {
            warn!(
                "outbound_audio: tick delayed by {:.0} ms, skipping to discard stale audio",
                elapsed.as_millis()
            );
            if let Some(ref mut p) = pipeline {
                while p.tick().is_ok_and(|t| !matches!(t, OutboundTick::NoData)) {}
            }
            continue;
        }

        #[cfg(not(target_os = "android"))]
        if ctx.audio_settings.selected_device.is_none()
            && pipeline.is_some()
            && now.duration_since(last_default_check) >= Duration::from_secs(2)
        {
            last_default_check = now;
            if let Some(cur_default) = crate::audio::default_input_device_name() {
                if known_default_input.as_deref() != Some(cur_default.as_str()) {
                    warn!(
                        "outbound_audio: OS default input changed ({:?} -> {:?}), restarting capture",
                        known_default_input, cur_default
                    );
                    known_default_input = Some(cur_default);
                    tracker.push_event(
                        "default_input_changed",
                        "Default microphone changed, switching stream",
                    );
                    if let Some(ref mut p) = pipeline {
                        let _ = p.stop();
                    }
                    pipeline = None;
                    clear_talking_guard(&mut guard);
                    next_recovery_at = Some(now);
                }
            }
        }

        step_pipeline(
            &mut pipeline,
            &tx,
            &ctx,
            &mut guard,
            &mut stats,
            &mut tracker,
            &mut next_recovery_at,
            now,
        );

        let snap = TransportSnapshot::from_stats(&transport_stats);
        if tracker.evaluate_transport(now, &snap) == ProbeAction::SendPing {
            spawn_tx_probe(&ctx.handle);
        }

        let emit_interval = if pipeline.is_some() {
            HEALTH_EMIT_INTERVAL
        } else {
            Duration::from_millis(500)
        };
        if now.duration_since(last_emit) >= emit_interval || tracker.capture_error.is_some() {
            maybe_publish_tx_health(&ctx, &mut tracker, &snap, now, &mut last_emit);
        }
    }
}

async fn start_initial_pipeline(
    pipeline: &mut Option<OutboundPipeline>,
    tracker: &mut TxHealthTracker,
) -> Option<Instant> {
    let Some(ref mut p) = pipeline else {
        return None;
    };
    if let Err(e) = p.start() {
        warn!("outbound_audio_loop: capture start failed: {e}");
        tracker.record_capture_error(e.to_string());
        *pipeline = None;
        return schedule_recovery(tracker, Instant::now());
    }
    tokio::task::yield_now().await;
    while p.tick().is_ok_and(|t| !matches!(t, OutboundTick::NoData)) {}
    None
}

#[allow(clippy::too_many_arguments, reason = "coordinates capture tick, stall check, and backoff recovery")]
fn step_pipeline(
    pipeline: &mut Option<OutboundPipeline>,
    tx: &tokio::sync::mpsc::Sender<AudioPacketOut>,
    ctx: &OutboundLoopContext,
    guard: &mut TalkingGuard,
    stats: &mut OutboundStats,
    tracker: &mut TxHealthTracker,
    next_recovery_at: &mut Option<Instant>,
    now: Instant,
) {
    if let Some(ref mut p) = pipeline {
        for _ in 0..10 {
            if !process_outbound_tick(p, tx, ctx, guard, stats, tracker, now) {
                break;
            }
        }
        if tracker.capture_error.is_some() {
            let _ = p.stop();
            *pipeline = None;
            clear_talking_guard(guard);
            *next_recovery_at = schedule_recovery(tracker, now);
        } else if tracker.c.frames_captured > 0
            && now.duration_since(tracker.last_frame_at) >= STALL_THRESHOLD
            && tracker.c.recovery_attempts < MAX_RECOVERY_ATTEMPTS
        {
            warn!("outbound_audio: capture stalled, restarting capture pipeline");
            tracker.push_event("capture_stalled", "No audio frames for 3.5s, restarting mic");
            let _ = p.stop();
            *pipeline = None;
            clear_talking_guard(guard);
            *next_recovery_at = Some(now);
        }
    } else if next_recovery_at.is_some_and(|at| now >= at) {
        attempt_capture_recovery(ctx, pipeline, tracker, next_recovery_at, now);
    }
}

fn clear_talking_guard(guard: &mut TalkingGuard) {
    if guard.is_talking {
        guard.is_talking = false;
        if let (Some(app), Some(session)) = (&guard.app, guard.session) {
            use tauri::Emitter;
            let _ = app.emit("user-talking", (session, false));
        }
    }
}

fn schedule_recovery(tracker: &mut TxHealthTracker, now: Instant) -> Option<Instant> {
    if tracker.c.recovery_attempts >= MAX_RECOVERY_ATTEMPTS {
        return None;
    }
    let idx = (tracker.c.recovery_attempts as usize).min(RECOVERY_BACKOFF_SECS.len() - 1);
    Some(now + Duration::from_secs(RECOVERY_BACKOFF_SECS[idx]))
}

fn attempt_capture_recovery(
    ctx: &OutboundLoopContext,
    pipeline: &mut Option<OutboundPipeline>,
    tracker: &mut TxHealthTracker,
    next_recovery_at: &mut Option<Instant>,
    now: Instant,
) {
    tracker.c.recovery_attempts += 1;
    let attempt = tracker.c.recovery_attempts;
    match super::audio::build_outbound_pipeline(
        &ctx.audio_settings,
        Arc::clone(&ctx.input_vol),
        ctx.max_bandwidth,
    ) {
        Ok(mut rebuilt) => match rebuilt.start() {
            Ok(()) => {
                tracker.c.capture_restarts += 1;
                tracker.capture_error = None;
                tracker.last_frame_at = now;
                tracker.healthy_since = Some(now);
                tracker.push_event(
                    "capture_restarted",
                    format!("Microphone restarted (attempt {attempt})"),
                );
                *pipeline = Some(rebuilt);
                *next_recovery_at = None;
            }
            Err(e) => {
                warn!("outbound_audio: recovery start failed (attempt {attempt}): {e}");
                tracker.record_capture_error(e.to_string());
                *next_recovery_at = schedule_recovery(tracker, now);
            }
        },
        Err(e) => {
            warn!("outbound_audio: recovery build failed (attempt {attempt}): {e}");
            tracker.record_capture_error(e);
            *next_recovery_at = schedule_recovery(tracker, now);
        }
    }
}

fn spawn_tx_probe(handle: &ClientHandle) {
    let client = handle.clone();
    let _probe = tokio::spawn(async move {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let _ = client.send(command::SendPing { timestamp: ts }).await;
    });
}

fn maybe_publish_tx_health(
    ctx: &OutboundLoopContext,
    tracker: &mut TxHealthTracker,
    snap: &TransportSnapshot,
    now: Instant,
    last_emit: &mut Instant,
) {
    let server_muted = ctx.server_muted.load(Ordering::Relaxed);
    let server_suppressed = ctx.server_suppressed.load(Ordering::Relaxed);
    let (payload, status_changed) = tracker.snapshot_and_reset_window(
        now,
        &ctx.audio_settings,
        server_muted,
        server_suppressed,
        snap,
    );
    if !status_changed && now.duration_since(*last_emit) < HEALTH_EMIT_INTERVAL {
        return;
    }
    *last_emit = now;
    if let Ok(mut slot) = ctx.tx_health.lock() {
        *slot = payload.clone();
    }
    if let Some(ref app) = ctx.app {
        use tauri::Emitter;
        let _ = app.emit("tx-audio-health", payload);
    }
}

/// Counters for periodic outbound audio diagnostics.
#[derive(Default)]
struct OutboundStats {
    packets: u64,
    silence: u64,
    total: u64,
}

/// Process a single outbound pipeline tick.
///
/// Returns `true` when more frames may be available in the same tick
/// batch, `false` when the caller should stop the inner loop.
fn process_outbound_tick(
    pipeline: &mut OutboundPipeline,
    tx: &tokio::sync::mpsc::Sender<AudioPacketOut>,
    ctx: &OutboundLoopContext,
    guard: &mut TalkingGuard,
    stats: &mut OutboundStats,
    tracker: &mut TxHealthTracker,
    now: Instant,
) -> bool {
    use tauri::Emitter;
    let gate_enabled =
        ctx.audio_settings.noise_suppression && !ctx.audio_settings.push_to_talk;

    match pipeline.tick_with_metrics() {
        Ok((OutboundTick::Audio(packet), metrics)) => {
            stats.packets += 1;
            stats.total += 1;
            tracker.record_frame(now, metrics, true, false, gate_enabled);
            if !guard.is_talking {
                guard.is_talking = true;
                if let (Some(app), Some(session)) = (&ctx.app, ctx.own_session) {
                    let _ = app.emit("user-talking", (session, true));
                }
            }
            if stats.packets == 1 || stats.packets.is_multiple_of(500) {
                debug!(
                    "outbound_audio: sending packet #{} (opus {} bytes, seq {})",
                    stats.packets,
                    packet.data.len(),
                    packet.sequence
                );
            }
            if tx
                .try_send(AudioPacketOut {
                    data: packet.data,
                    sequence: packet.sequence,
                    is_terminator: false,
                })
                .is_err()
            {
                let _ = tracker.send_dropped.fetch_add(1, Ordering::Relaxed);
                warn!("outbound_audio: send channel full, dropping packet");
            }
            true
        }
        Ok((OutboundTick::Terminator(packet), metrics)) => {
            stats.total += 1;
            tracker.record_frame(now, metrics, true, false, gate_enabled);
            if guard.is_talking {
                guard.is_talking = false;
                if let (Some(app), Some(session)) = (&ctx.app, ctx.own_session) {
                    let _ = app.emit("user-talking", (session, false));
                }
            }
            debug!(
                "outbound_audio: sending terminator (opus {} bytes)",
                packet.data.len()
            );
            if tx
                .try_send(AudioPacketOut {
                    data: packet.data,
                    sequence: packet.sequence,
                    is_terminator: true,
                })
                .is_err()
            {
                let _ = tracker.send_dropped.fetch_add(1, Ordering::Relaxed);
            }
            true
        }
        Ok((OutboundTick::Buffering, metrics)) => {
            stats.total += 1;
            tracker.record_frame(now, metrics, false, false, gate_enabled);
            if !guard.is_talking {
                guard.is_talking = true;
                if let (Some(app), Some(session)) = (&ctx.app, ctx.own_session) {
                    let _ = app.emit("user-talking", (session, true));
                }
            }
            true
        }
        Ok((OutboundTick::Silence, metrics)) => {
            stats.silence += 1;
            stats.total += 1;
            tracker.record_frame(now, metrics, false, true, gate_enabled);
            if stats.total.is_multiple_of(500) {
                debug!(
                    "outbound_audio stats: total={}, sent={}, silenced={}, silence_rate={:.1}%",
                    stats.total,
                    stats.packets,
                    stats.silence,
                    if stats.total > 0 {
                        stats.silence as f64 / stats.total as f64 * 100.0
                    } else {
                        0.0
                    },
                );
            }
            true
        }
        Ok((OutboundTick::NoData, _)) => false,
        Err(e) => {
            warn!("outbound audio error: {e}");
            tracker.record_capture_error(e.to_string());
            false
        }
    }
}

/// Drains encoded audio packets from the channel and sends them to
/// the server via the high-priority audio path.
async fn outbound_send_task(
    mut rx: tokio::sync::mpsc::Receiver<AudioPacketOut>,
    handle: ClientHandle,
    send_dropped: Arc<AtomicU64>,
) {
    let mut sent: u64 = 0;
    let mut dropped: u64 = 0;
    while let Some(pkt) = rx.recv().await {
        let audio = mumble_udp::Audio {
            header: Some(mumble_udp::audio::Header::Target(0)),
            sender_session: 0,
            frame_number: pkt.sequence,
            opus_data: pkt.data,
            positional_data: Vec::new(),
            volume_adjustment: 0.0,
            is_terminator: pkt.is_terminator,
        };
        match handle.send_audio(UdpMessage::Audio(audio)) {
            Ok(()) => {
                sent += 1;
                if sent == 1 {
                    debug!("outbound_send_task: first packet queued to event loop");
                }
            }
            Err(e) => {
                dropped += 1;
                let _ = send_dropped.fetch_add(1, Ordering::Relaxed);
                if dropped == 1 || dropped.is_multiple_of(100) {
                    warn!(
                        "outbound_audio: send failed (dropped={dropped}, sent={sent}): {e}",
                    );
                }
            }
        }
    }
    debug!("outbound_send_task: channel closed, sent={sent}, dropped={dropped}");
}

// -----------------------------------------------------------------------
//  Mic test
// -----------------------------------------------------------------------

/// Background loop for the mic test.
///
/// Reads frames from the capture device, computes RMS/peak, and
/// emits `mic-amplitude` events to the frontend.  When
/// `auto_sensitivity` is enabled, applies AGC to measure
/// post-gain levels for noise floor estimation and writes the
/// auto-computed `vad_threshold` back into `AudioSettings`.
pub(super) async fn mic_test_loop(
    mut capture: Box<dyn AudioCapture>,
    app: tauri::AppHandle,
    auto_sensitivity: bool,
    inner: Arc<Mutex<SharedState>>,
    mut agc_filter: Option<AutomaticGainControl>,
) {
    use mumble_protocol::audio::filter::AudioFilter as _;
    use tauri::Emitter;

    let mut interval = tokio::time::interval(Duration::from_millis(33));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut calibrator = Calibrator::new(AUTO_CALIBRATION_WINDOW);
    let mut frames_since_emit: u32 = 0;
    const EMIT_INTERVAL_FRAMES: u32 = 10;

    loop {
        let _ = interval.tick().await;

        // Drain all buffered frames to avoid latency buildup.
        let mut latest = None;
        while let Ok(frame) = capture.read_frame() {
            latest = Some(frame);
        }
        let Some(mut frame) = latest else {
            continue;
        };

        let pre_agc_rms = frame_rms(&frame);

        // Apply AGC so the emitted RMS/peak match what the noise gate
        // sees in the live pipeline.  No-op when AGC is disabled.
        if let Some(ref mut agc) = agc_filter {
            let _ = agc.process(&mut frame);
        }

        let rms = frame_rms(&frame);
        let peak = frame_peak(&frame);

        if rms == 0.0 && peak == 0.0 {
            continue;
        }

        let _ = app.emit("mic-amplitude", MicAmplitudePayload { rms, peak });

        if !auto_sensitivity {
            continue;
        }

        calibrator.push(rms, pre_agc_rms);
        frames_since_emit += 1;

        if frames_since_emit < EMIT_INTERVAL_FRAMES {
            continue;
        }
        frames_since_emit = 0;

        let Some(calibration) = calibrator.compute() else {
            continue;
        };

        if let Some(payload) = update_voice_activation_if_changed(&inner, calibration) {
            let _ = app.emit("voice-activation-calibrated", payload);
        }
    }
}

// -----------------------------------------------------------------------
//  Latency test
// -----------------------------------------------------------------------

/// Background task that sends TCP pings at ~2 Hz so the event handler can
/// compute RTT and emit `"ping-latency"` events for the latency graph.
pub(super) async fn latency_ping_loop(client_handle: ClientHandle) {
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let _ = interval.tick().await;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        if client_handle
            .send(command::SendPing { timestamp: ts })
            .await
            .is_err()
        {
            break;
        }
    }
}

/// Apply a calibration result to the live audio settings.
///
/// Returns a payload to emit if anything actually changed.  The
/// threshold is the most sensitive value; the close ratio and hold
/// frames are compared with a small epsilon to avoid spamming events
/// when the calibrator is stable.
fn update_voice_activation_if_changed(
    inner: &Mutex<SharedState>,
    calibration: CalibrationResult,
) -> Option<VoiceActivationCalibrationPayload> {
    let Ok(mut state) = inner.lock() else {
        return None;
    };
    let settings = &mut state.audio.settings;

    let threshold_changed = (settings.vad_threshold - calibration.vad_threshold).abs() > 0.002;
    let ratio_changed =
        (settings.noise_gate_close_ratio - calibration.noise_gate_close_ratio).abs() > 0.01;
    let hold_changed = settings.hold_frames != calibration.hold_frames;
    let gain_changed = (settings.max_gain_db - calibration.max_gain_db).abs() > 0.5;

    if !threshold_changed && !ratio_changed && !hold_changed && !gain_changed {
        return None;
    }

    settings.vad_threshold = calibration.vad_threshold;
    settings.noise_gate_close_ratio = calibration.noise_gate_close_ratio;
    settings.hold_frames = calibration.hold_frames;
    settings.max_gain_db = calibration.max_gain_db;

    Some(VoiceActivationCalibrationPayload {
        vad_threshold: settings.vad_threshold,
        noise_gate_close_ratio: settings.noise_gate_close_ratio,
        hold_frames: settings.hold_frames,
        max_gain_db: settings.max_gain_db,
    })
}

// -----------------------------------------------------------------------
//  Inbound playback watchdog
// -----------------------------------------------------------------------

/// Monitors the active inbound [`MixingPlayback`] stream for OS errors,
/// callback stalls, or default output device switches (on desktop), and
/// restarts only the playback sink while preserving `AudioMixer` decoders.
pub(super) async fn inbound_playback_watchdog(session: Arc<Mutex<SharedState>>) {
    const BACKOFF_SECS: [u64; 4] = [1, 2, 4, 8];
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut last_ticks: u64 = 0;
    let mut seen_ticks = false;
    let mut stall_secs: u32 = 0;
    let mut recovery_attempts: usize = 0;
    let mut last_recovery_at: Option<Instant> = None;
    let mut last_healthy_at = Instant::now();
    #[cfg(not(target_os = "android"))]
    let mut tick_count: u32 = 0;

    loop {
        let _ = interval.tick().await;
        let now = Instant::now();
        #[cfg(not(target_os = "android"))]
        {
            tick_count = tick_count.wrapping_add(1);
        }

        let recovery_reason: Option<&'static str> = {
            let Ok(state) = session.lock() else {
                break;
            };
            if state.audio.voice_state == super::types::VoiceState::Inactive {
                break;
            }
            let Some(ref pb) = state.audio.mixing_playback else {
                continue;
            };
            if let Some(err) = pb.stream_error() {
                warn!("inbound_playback_watchdog: stream error: {err}");
                Some("stream_error")
            } else {
                let ticks = pb.callback_ticks();
                if ticks > 0 {
                    seen_ticks = true;
                }
                if seen_ticks && ticks == last_ticks {
                    stall_secs += 1;
                } else {
                    last_ticks = ticks;
                    stall_secs = 0;
                }
                if stall_secs >= 3 {
                    warn!("inbound_playback_watchdog: output callback stalled");
                    Some("callback_stalled")
                } else {
                    None
                }
            }
        };

        #[cfg(not(target_os = "android"))]
        let recovery_reason = recovery_reason.or_else(|| {
            if !tick_count.is_multiple_of(2) {
                return None;
            }
            let (use_default, opened) = {
                let Ok(state) = session.lock() else {
                    return None;
                };
                (
                    state.audio.settings.selected_output_device.is_none(),
                    state
                        .audio
                        .mixing_playback
                        .as_ref()
                        .and_then(|pb| pb.opened_device_name()),
                )
            };
            if !use_default {
                return None;
            }
            let current = crate::audio::default_output_device_name()?;
            if opened.as_deref() != Some(current.as_str()) {
                warn!(
                    "inbound_playback_watchdog: OS default output changed ({:?} -> {:?})",
                    opened, current
                );
                Some("default_output_changed")
            } else {
                None
            }
        });

        let Some(reason) = recovery_reason else {
            if recovery_attempts > 0 && now.duration_since(last_healthy_at) >= Duration::from_secs(10) {
                recovery_attempts = 0;
            }
            continue;
        };

        let backoff = Duration::from_secs(BACKOFF_SECS[recovery_attempts.min(BACKOFF_SECS.len() - 1)]);
        if last_recovery_at.is_some_and(|t| now.duration_since(t) < backoff) {
            continue;
        }
        last_recovery_at = Some(now);
        recovery_attempts = recovery_attempts.saturating_add(1);

        warn!("inbound_playback_watchdog: recovering playback ({reason})");
        if let Err(e) = super::audio::recover_inbound_playback(&session) {
            warn!("inbound_playback_watchdog: recovery failed: {e}");
        } else {
            last_ticks = 0;
            seen_ticks = false;
            stall_secs = 0;
            last_healthy_at = now;
        }
    }
}

