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
    recovery_backoff, ProbeAction, TransportSnapshot, TxHealthTracker, HEALTH_EMIT_INTERVAL,
    STALL_THRESHOLD,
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

/// The microphone level test.
///
/// Opening a microphone can take seconds, so a test can be stopped or
/// replaced before it has started.
#[derive(Default)]
pub(crate) struct MicTest {
    /// From start to stop, even while no microphone could be opened.
    wanted: bool,
    run: u64,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
}

impl MicTest {
    /// End the current test and return the number of the new one.
    pub(super) fn begin(&mut self) -> u64 {
        self.stop();
        self.wanted = true;
        self.run
    }

    /// Keep `task`, unless test `run` was stopped or replaced meanwhile.
    pub(super) fn started(&mut self, run: u64, task: tauri::async_runtime::JoinHandle<()>) {
        if self.run == run {
            self.task = Some(task);
        } else {
            task.abort();
        }
    }

    /// Give up test `run`.  Returns `false` if it was stopped or replaced
    /// meanwhile, so that its failure does not matter any more.
    pub(super) fn failed(&mut self, run: u64) -> bool {
        let current = self.run == run;
        if current {
            self.wanted = false;
        }
        current
    }

    pub(super) fn stop(&mut self) {
        self.wanted = false;
        self.run += 1;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    pub(super) fn is_wanted(&self) -> bool {
        self.wanted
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
    pub echo: Arc<crate::audio::EchoCanceller>,
    /// Set by `stop_outbound`: finish the transmission and exit.
    pub stop: Arc<AtomicBool>,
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
    let send_task = tokio::spawn(outbound_send_task(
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
    .with_playback_restarts(ctx.playback_restarts.clone())
    .with_transport_baseline(&TransportSnapshot::from_stats(&transport_stats));
    // Asked before opening, so a change while the microphone opens is noticed.
    #[cfg(not(target_os = "android"))]
    let mut input_target = InputTargetWatch::default();
    #[cfg(not(target_os = "android"))]
    let _ = input_target.changed(Instant::now(), || ask_input_target(&ctx.audio_settings));
    let mut pipeline = Some(initial_pipeline);
    let mut next_recovery_at = start_initial_pipeline(&mut pipeline, &mut tracker).await;

    debug!("outbound_audio_loop: entering encoding loop");

    let mut interval = tokio::time::interval(Duration::from_millis(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats = OutboundStats::default();
    let mut last_emit = Instant::now();
    let mut guard = TalkingGuard {
        app: ctx.app.clone(),
        session: ctx.own_session,
        is_talking: false,
    };

    loop {
        let _ = interval.tick().await;
        let now = Instant::now();

        if ctx.stop.load(Ordering::Relaxed) {
            // What was said before the key was released still belongs to it.
            if let Some(ref mut p) = pipeline {
                drain_captured(p, &tx, &ctx, &mut guard, &mut stats, &mut tracker, now);
            }
            close_pipeline(&mut pipeline, &tx, &mut guard);
            drop(tx);
            let _ = send_task.await;
            return;
        }

        #[cfg(not(target_os = "android"))]
        if input_target.changed(now, || ask_input_target(&ctx.audio_settings)) {
            warn!("outbound_audio: a different microphone should be in use, restarting capture");
            tracker.push_event("input_device_changed", "Microphone changed, switching stream");
            close_pipeline(&mut pipeline, &tx, &mut guard);
            next_recovery_at = Some(now);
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

/// Notices when a different microphone should be in use: the selected one was
/// plugged in or out, or the OS default changed while we follow it.
#[cfg(not(target_os = "android"))]
#[derive(Default)]
struct InputTargetWatch {
    /// `None` until the first answer, which is only the baseline.
    known: Option<Option<String>>,
    asked_at: Option<Instant>,
    answer: Option<tokio::sync::oneshot::Receiver<Option<String>>>,
}

#[cfg(not(target_os = "android"))]
impl InputTargetWatch {
    const CHECK_INTERVAL: Duration = Duration::from_secs(1);

    /// Never blocks: `ask` starts a query whose answer is picked up later.
    fn changed(
        &mut self,
        now: Instant,
        ask: impl FnOnce() -> tokio::sync::oneshot::Receiver<Option<String>>,
    ) -> bool {
        use tokio::sync::oneshot::error::TryRecvError;

        if let Some(ref mut answer) = self.answer {
            let current = match answer.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Closed) => None,
                Ok(current) => current,
            };
            self.answer = None;
            return self.observe(current);
        }
        if self.asked_at.is_none_or(|t| now.duration_since(t) >= Self::CHECK_INTERVAL) {
            self.asked_at = Some(now);
            self.answer = Some(ask());
        }
        false
    }

    /// Losing the last microphone is not a change, there is nothing to switch
    /// to.  Getting one back is.
    fn observe(&mut self, current: Option<String>) -> bool {
        let known = self.known.replace(current.clone());
        current.is_some() && known.is_some_and(|known| known != current)
    }
}

/// Runs on its own thread, because describing a new device can take long and
/// the outbound loop has to keep the audio flowing.
#[cfg(not(target_os = "android"))]
fn ask_input_target(settings: &AudioSettings) -> tokio::sync::oneshot::Receiver<Option<String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let selected = settings.selected_device.clone();
    drop(tokio::task::spawn_blocking(move || {
        let _ = tx.send(crate::audio::devices::input_target(selected.as_deref()));
    }));
    rx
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
        return Some(Instant::now() + recovery_backoff(tracker.c.recovery_attempts));
    }
    // Opening a Bluetooth microphone can take seconds; do not count that as a stall.
    tracker.last_frame_at = Instant::now();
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
        drain_captured(p, tx, ctx, guard, stats, tracker, now);
        if tracker.capture_error.is_some() {
            close_pipeline(pipeline, tx, guard);
            *next_recovery_at = Some(now + recovery_backoff(tracker.c.recovery_attempts));
        } else if now.duration_since(tracker.last_frame_at) >= STALL_THRESHOLD {
            warn!("outbound_audio: capture stalled, restarting capture pipeline");
            tracker.push_event("capture_stalled", "No audio frames for 3.5s, restarting mic");
            close_pipeline(pipeline, tx, guard);
            *next_recovery_at = Some(now + recovery_backoff(tracker.c.recovery_attempts));
        }
    } else if next_recovery_at.is_some_and(|at| now >= at) {
        attempt_capture_recovery(ctx, pipeline, tracker, next_recovery_at, now);
    }
}

/// Process the frames captured since the last tick.
fn drain_captured(
    pipeline: &mut OutboundPipeline,
    tx: &tokio::sync::mpsc::Sender<AudioPacketOut>,
    ctx: &OutboundLoopContext,
    guard: &mut TalkingGuard,
    stats: &mut OutboundStats,
    tracker: &mut TxHealthTracker,
    now: Instant,
) {
    for _ in 0..10 {
        if !process_outbound_tick(pipeline, tx, ctx, guard, stats, tracker, now) {
            break;
        }
    }
}

/// Stop capturing and end a running transmission with a terminator.
fn close_pipeline(
    pipeline: &mut Option<OutboundPipeline>,
    tx: &tokio::sync::mpsc::Sender<AudioPacketOut>,
    guard: &mut TalkingGuard,
) {
    if let Some(mut p) = pipeline.take() {
        if let Ok(Some(packet)) = p.finish() {
            let _ = tx.try_send(AudioPacketOut {
                data: packet.data,
                sequence: packet.sequence,
                is_terminator: true,
            });
        }
        let _ = p.stop();
    }
    clear_talking_guard(guard);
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
        &ctx.echo,
    ) {
        Ok(mut rebuilt) => match rebuilt.start() {
            Ok(()) => {
                tracker.c.capture_restarts += 1;
                tracker.capture_error = None;
                // Not `now`: opening a Bluetooth microphone can take seconds.
                tracker.last_frame_at = Instant::now();
                tracker.healthy_since = Some(tracker.last_frame_at);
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
                *next_recovery_at = Some(now + recovery_backoff(attempt));
            }
        },
        Err(e) => {
            warn!("outbound_audio: recovery build failed (attempt {attempt}): {e}");
            tracker.record_capture_error(e);
            *next_recovery_at = Some(now + recovery_backoff(attempt));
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
    // Mute already published its own status; do not overwrite it.
    if ctx.stop.load(Ordering::Relaxed) {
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
    let gate_enabled = ctx.audio_settings.noise_gate_enabled();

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

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;

    fn observe(watch: &mut InputTargetWatch, targets: &[Option<&str>]) -> Vec<bool> {
        targets.iter().map(|t| watch.observe(t.map(str::to_owned))).collect()
    }

    #[test]
    fn each_microphone_change_is_reported_once() {
        let mut watch = InputTargetWatch::default();
        let targets = [Some("Built-in"), Some("Built-in"), Some("Headset"), Some("Headset"), Some("Built-in")];
        assert_eq!(observe(&mut watch, &targets), [false, false, true, false, true]);
    }

    #[test]
    fn the_only_microphone_is_reopened_when_it_comes_back() {
        let mut watch = InputTargetWatch::default();
        let targets = [Some("Headset"), None, None, Some("Headset"), Some("Headset")];
        assert_eq!(observe(&mut watch, &targets), [false, false, false, true, false]);
    }

    /// A mic test task; the receiver fails once the task is gone.
    fn mic_test_task() -> (tauri::async_runtime::JoinHandle<()>, tokio::sync::oneshot::Receiver<()>) {
        let (open, gone) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _microphone = open;
            std::future::pending::<()>().await;
        });
        (tauri::async_runtime::JoinHandle::Tokio(task), gone)
    }

    #[tokio::test]
    async fn a_mic_test_stopped_while_it_opens_does_not_keep_the_microphone() {
        let mut test = MicTest::default();
        let run = test.begin();
        test.stop();
        let (task, gone) = mic_test_task();
        test.started(run, task);
        assert!(gone.await.is_err(), "microphone closed");
        assert!(!test.is_wanted());
    }

    #[tokio::test]
    async fn only_the_latest_of_two_mic_tests_survives() {
        let mut test = MicTest::default();
        let (first, second) = (test.begin(), test.begin());
        let (new_task, mut new_gone) = mic_test_task();
        let (old_task, old_gone) = mic_test_task();
        test.started(second, new_task);
        test.started(first, old_task);
        assert!(old_gone.await.is_err());
        assert!(new_gone.try_recv().is_err_and(|e| e == tokio::sync::oneshot::error::TryRecvError::Empty));
        test.stop();
        assert!(new_gone.await.is_err());
    }

    #[test]
    fn a_late_failure_does_not_end_the_newer_mic_test() {
        let mut test = MicTest::default();
        let (first, second) = (test.begin(), test.begin());
        assert!(!test.failed(first));
        assert!(test.is_wanted());
        assert!(test.failed(second));
        assert!(!test.is_wanted());
    }

    #[test]
    fn a_slow_device_query_does_not_hold_up_the_audio() {
        let t0 = Instant::now();
        let mut watch = InputTargetWatch { known: Some(Some("Built-in".into())), ..Default::default() };
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(!watch.changed(t0, || rx));
        // Still running long after the next check would be due: no second one.
        assert!(!watch.changed(t0 + 5 * InputTargetWatch::CHECK_INTERVAL, || unreachable!("one at a time")));
        assert!(tx.send(Some("Headset".into())).is_ok());
        assert!(watch.changed(t0 + 6 * InputTargetWatch::CHECK_INTERVAL, || unreachable!("answer first")));
    }
}
