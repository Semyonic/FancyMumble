//! Pure, deterministic state machine for outbound (TX) audio health
//! diagnostics, transport probing, and recovery tracking.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mumble_protocol::audio::pipeline::OutboundTickMetrics;
use mumble_protocol::client::OutboundTransportStats;

use super::types::{AudioSettings, TxAudioHealthPayload, TxHealthEvent, TxHealthStatus, VoiceState};

pub(super) const MAX_RECENT_EVENTS: usize = 10;
const RECOVERY_BACKOFF_SECS: [u64; 4] = [1, 2, 4, 10];
pub(super) const HEALTH_EMIT_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const STALL_THRESHOLD: Duration = Duration::from_millis(3_500);
const HEALTHY_RESET_AGE: Duration = Duration::from_secs(5);
const PROBE_COOLDOWN: Duration = Duration::from_secs(3);
/// Audio packets sent between two server reports before they are compared.
const MIN_PACKETS_TO_JUDGE: u64 = 25;
/// Consecutive server reports with most packets missing before the alarm.
/// One report can be off by the packets still in flight.
const BAD_REPORTS_BEFORE_ALARM: u32 = 2;
const SPEECH_RAW_RMS_FLOOR: f32 = 0.015;

/// Wait before reopening the microphone after `failed_attempts` tries.
///
/// There is no last attempt: a headset that comes back after a minute has to
/// work without the user toggling mute.
pub(super) fn recovery_backoff(failed_attempts: u32) -> Duration {
    let idx = (failed_attempts as usize).min(RECOVERY_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RECOVERY_BACKOFF_SECS[idx])
}

/// Action returned by [`TxHealthTracker::evaluate_transport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeAction {
    Idle,
    SendPing,
}

/// Snapshot of lock-free transport counters from `mumble-protocol`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TransportSnapshot {
    pub udp_active: bool,
    pub udp_audio_sent: u64,
    pub tcp_audio_sent: u64,
    pub udp_send_fallbacks: u64,
    pub tcp_tunnel_dropped: u64,
    pub server_resync_requests: u64,
    pub client_nonce_resyncs_sent: u64,
    pub udp_pongs_received: u64,
    pub server_ping_replies: u64,
    pub server_udp_good: u32,
    pub server_udp_late: u32,
    pub server_udp_lost: u32,
    pub server_udp_resync: u32,
    pub client_udp_good: u32,
    pub udp_fallback_active: bool,
    pub udp_fallbacks: u64,
    pub udp_recoveries: u64,
    pub rx_decrypt_errors: u64,
    pub rx_resyncs_requested: u64,
    pub rx_resyncs_applied: u64,
}

impl TransportSnapshot {
    pub fn from_stats(stats: &OutboundTransportStats) -> Self {
        Self {
            udp_active: stats.udp_active.load(Ordering::Relaxed),
            udp_audio_sent: stats.udp_audio_sent.load(Ordering::Relaxed),
            tcp_audio_sent: stats.tcp_audio_sent.load(Ordering::Relaxed),
            udp_send_fallbacks: stats.udp_send_fallbacks.load(Ordering::Relaxed),
            tcp_tunnel_dropped: stats.tcp_tunnel_dropped.load(Ordering::Relaxed),
            server_resync_requests: stats.server_resync_requests.load(Ordering::Relaxed),
            client_nonce_resyncs_sent: stats.client_nonce_resyncs_sent.load(Ordering::Relaxed),
            udp_pongs_received: stats.udp_pongs_received.load(Ordering::Relaxed),
            server_ping_replies: stats.server_ping_replies.load(Ordering::Relaxed),
            server_udp_good: stats.server_udp_good.load(Ordering::Relaxed),
            server_udp_late: stats.server_udp_late.load(Ordering::Relaxed),
            server_udp_lost: stats.server_udp_lost.load(Ordering::Relaxed),
            server_udp_resync: stats.server_udp_resync.load(Ordering::Relaxed),
            client_udp_good: stats.client_udp_good.load(Ordering::Relaxed),
            udp_fallback_active: stats.udp_fallback_active.load(Ordering::Relaxed),
            udp_fallbacks: stats.udp_fallbacks.load(Ordering::Relaxed),
            udp_recoveries: stats.udp_recoveries.load(Ordering::Relaxed),
            rx_decrypt_errors: stats.rx_decrypt_errors.load(Ordering::Relaxed),
            rx_resyncs_requested: stats.rx_resyncs_requested.load(Ordering::Relaxed),
            rx_resyncs_applied: stats.rx_resyncs_applied.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct WindowLevels {
    raw_rms: f32,
    raw_peak: f32,
    processed_rms: f32,
}

#[derive(Debug, Default)]
pub(super) struct TrackerCounters {
    pub frames_captured: u64,
    pub frames_silenced: u64,
    pub packets_encoded: u64,
    pub silence_streak_ms: u64,
    pub blocked_speech_streak_ms: u64,
    pub last_dropped_seen: u64,
    pub capture_restarts: u32,
    pub recovery_attempts: u32,
    /// `udp_audio_sent` and `server_udp_good` when they were last compared.
    pub judged_sent: u64,
    pub judged_good: u32,
    pub judged_replies: u64,
    pub bad_reports: u32,
    pub last_seen_resyncs_sent: u64,
    pub last_udp_fallbacks: u64,
    pub last_udp_recoveries: u64,
    pub last_rx_resyncs_requested: u64,
    pub speech_passing: bool,
    pub server_not_receiving: bool,
}

/// Pure, deterministic state machine tracking outbound audio pipeline health.
pub(super) struct TxHealthTracker {
    pub c: TrackerCounters,
    pub send_dropped: Arc<AtomicU64>,
    pub playback_restarts: Arc<AtomicU32>,
    window: WindowLevels,
    pub last_audio_at: Option<Instant>,
    pub last_frame_at: Instant,
    pub last_dropped_at: Option<Instant>,
    pub capture_error: Option<String>,
    pub healthy_since: Option<Instant>,
    pub recent_events: VecDeque<TxHealthEvent>,
    pub last_probe_sent_at: Option<Instant>,
    pub last_status: TxHealthStatus,
    pub frame_duration_ms: u64,
}

impl TxHealthTracker {
    pub fn new(now: Instant, frame_duration_ms: u32, send_dropped: Arc<AtomicU64>) -> Self {
        Self {
            c: TrackerCounters::default(),
            send_dropped,
            playback_restarts: Arc::new(AtomicU32::new(0)),
            window: WindowLevels::default(),
            last_audio_at: None,
            last_frame_at: now,
            last_dropped_at: None,
            capture_error: None,
            healthy_since: None,
            recent_events: VecDeque::with_capacity(MAX_RECENT_EVENTS),
            last_probe_sent_at: None,
            last_status: TxHealthStatus::Standby,
            frame_duration_ms: u64::from(frame_duration_ms.max(10)),
        }
    }

    pub fn with_playback_restarts(mut self, playback_restarts: Arc<AtomicU32>) -> Self {
        self.playback_restarts = playback_restarts;
        self
    }

    /// Start counting from `snap`.  Transport counters accumulate for the whole
    /// connection while a tracker only lives from one unmute to the next, so
    /// without a baseline every unmute would report old drops, fallbacks and
    /// resyncs as new problems.
    pub fn with_transport_baseline(mut self, snap: &TransportSnapshot) -> Self {
        self.c.last_dropped_seen = snap.tcp_tunnel_dropped;
        self.c.last_seen_resyncs_sent = snap.client_nonce_resyncs_sent;
        self.c.last_udp_fallbacks = snap.udp_fallbacks;
        self.c.last_udp_recoveries = snap.udp_recoveries;
        self.c.last_rx_resyncs_requested = snap.rx_resyncs_requested;
        self.restart_server_comparison(snap);
        self
    }

    /// Compare server reports from this point on.
    fn restart_server_comparison(&mut self, snap: &TransportSnapshot) {
        self.c.judged_sent = snap.udp_audio_sent;
        self.c.judged_good = snap.server_udp_good;
        self.c.judged_replies = snap.server_ping_replies;
    }

    pub fn push_event(&mut self, kind: &str, detail: impl Into<String>) {
        if self.recent_events.len() >= MAX_RECENT_EVENTS {
            let _ = self.recent_events.pop_front();
        }
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.recent_events.push_back(TxHealthEvent {
            timestamp_ms,
            kind: kind.to_string(),
            detail: detail.into(),
        });
    }

    pub fn record_frame(
        &mut self,
        now: Instant,
        metrics: OutboundTickMetrics,
        encoded: bool,
        silenced: bool,
        gate_enabled: bool,
    ) {
        self.c.frames_captured += 1;
        if silenced {
            self.c.frames_silenced += 1;
        }
        if encoded {
            self.c.packets_encoded += 1;
            self.last_audio_at = Some(now);
        }
        self.last_frame_at = now;
        self.capture_error = None;
        if self.healthy_since.is_none() {
            self.healthy_since = Some(now);
        } else if self.c.recovery_attempts > 0
            && self
                .healthy_since
                .is_some_and(|t| now.duration_since(t) >= HEALTHY_RESET_AGE)
        {
            self.c.recovery_attempts = 0;
        }

        self.window.raw_rms = self.window.raw_rms.max(metrics.raw_rms);
        self.window.raw_peak = self.window.raw_peak.max(metrics.raw_peak);
        self.window.processed_rms = self.window.processed_rms.max(metrics.processed_rms);
        self.c.speech_passing = metrics.gate_open;

        if metrics.raw_peak <= f32::EPSILON {
            self.c.silence_streak_ms = self
                .c
                .silence_streak_ms
                .saturating_add(self.frame_duration_ms);
        } else {
            self.c.silence_streak_ms = 0;
        }

        if gate_enabled && !metrics.gate_open && metrics.raw_rms >= SPEECH_RAW_RMS_FLOOR {
            self.c.blocked_speech_streak_ms = self
                .c
                .blocked_speech_streak_ms
                .saturating_add(self.frame_duration_ms);
        } else if metrics.gate_open || metrics.raw_rms < SPEECH_RAW_RMS_FLOOR * 0.5 {
            self.c.blocked_speech_streak_ms = 0;
        }
    }

    pub fn record_capture_error(&mut self, msg: String) {
        let changed = self.capture_error.as_deref() != Some(msg.as_str());
        self.capture_error = Some(msg.clone());
        self.healthy_since = None;
        if changed {
            self.push_event("capture_error", msg);
        }
    }

    fn observe_drops(&mut self, now: Instant, transport_dropped: u64) -> u64 {
        let total = self
            .send_dropped
            .load(Ordering::Relaxed)
            .saturating_add(transport_dropped);
        if total > self.c.last_dropped_seen {
            let delta = total - self.c.last_dropped_seen;
            self.c.last_dropped_seen = total;
            self.last_dropped_at = Some(now);
            self.push_event("queue_dropped", format!("Dropped {delta} outbound packet(s)"));
        }
        total
    }

    pub fn evaluate_transport(&mut self, now: Instant, stats: &TransportSnapshot) -> ProbeAction {
        if stats.client_nonce_resyncs_sent > self.c.last_seen_resyncs_sent {
            self.c.last_seen_resyncs_sent = stats.client_nonce_resyncs_sent;
            self.push_event(
                "ocb2_resync_sent",
                "Sent client_nonce OCB2 resync to server",
            );
        }
        if stats.udp_fallbacks > self.c.last_udp_fallbacks {
            self.c.last_udp_fallbacks = stats.udp_fallbacks;
            self.push_event(
                "udp_fallback",
                "Switched audio to TCP tunnel after UDP liveness loss",
            );
        }
        if stats.udp_recoveries > self.c.last_udp_recoveries {
            self.c.last_udp_recoveries = stats.udp_recoveries;
            self.push_event(
                "udp_recovered",
                "UDP path recovered, switched back from TCP tunnel",
            );
        }
        if stats.rx_resyncs_requested > self.c.last_rx_resyncs_requested {
            self.c.last_rx_resyncs_requested = stats.rx_resyncs_requested;
            self.push_event(
                "rx_resync_requested",
                "Requested OCB2 RX nonce resync from server",
            );
        }
        if !stats.udp_active {
            self.c.server_not_receiving = false;
            self.c.bad_reports = 0;
            self.restart_server_comparison(stats);
            return ProbeAction::Idle;
        }
        self.judge_server_report(stats);

        let unjudged = stats.udp_audio_sent.saturating_sub(self.c.judged_sent);
        let cooldown_ok = self
            .last_probe_sent_at
            .is_none_or(|t| now.duration_since(t) >= PROBE_COOLDOWN);
        if unjudged >= MIN_PACKETS_TO_JUDGE && cooldown_ok {
            self.last_probe_sent_at = Some(now);
            return ProbeAction::SendPing;
        }
        ProbeAction::Idle
    }

    /// Check whether the audio we sent since the last comparison arrived.
    ///
    /// The server counts our UDP pings too, so any increase is not enough:
    /// pings can get through while most of the audio is lost.
    fn judge_server_report(&mut self, stats: &TransportSnapshot) {
        // A server that never reports received packets does not support this.
        if stats.server_ping_replies <= self.c.judged_replies || stats.server_udp_good == 0 {
            return;
        }
        let sent = stats.udp_audio_sent.saturating_sub(self.c.judged_sent);
        let received = u64::from(stats.server_udp_good.saturating_sub(self.c.judged_good));
        if sent > 0 && sent < MIN_PACKETS_TO_JUDGE {
            return;
        }
        if received * 2 >= sent {
            self.c.bad_reports = 0;
            self.c.server_not_receiving = false;
        } else {
            self.c.bad_reports += 1;
            if self.c.bad_reports >= BAD_REPORTS_BEFORE_ALARM && !self.c.server_not_receiving {
                self.c.server_not_receiving = true;
                self.push_event(
                    "server_not_receiving",
                    format!("Server received {received} of the last {sent} UDP packets"),
                );
            }
        }
        self.restart_server_comparison(stats);
    }

    pub fn compute_status(
        &self,
        now: Instant,
        server_muted: bool,
        server_suppressed: bool,
        udp_active: bool,
        gate_enabled: bool,
    ) -> TxHealthStatus {
        if server_muted || server_suppressed {
            return TxHealthStatus::ServerMuted;
        }
        if self.capture_error.is_some() {
            return TxHealthStatus::CaptureError;
        }
        if now.duration_since(self.last_frame_at) >= STALL_THRESHOLD {
            return TxHealthStatus::CaptureStalled;
        }
        if self
            .last_dropped_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
        {
            return TxHealthStatus::QueueDropped;
        }
        if udp_active && self.c.server_not_receiving {
            return TxHealthStatus::ServerNotReceiving;
        }
        if gate_enabled && self.c.blocked_speech_streak_ms >= 1_500 {
            return TxHealthStatus::GatedOut;
        }
        if self.c.frames_captured > 0 && self.c.silence_streak_ms >= 4_000 {
            return TxHealthStatus::MicSilent;
        }
        if self.c.speech_passing
            || self
                .last_audio_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(300))
        {
            return TxHealthStatus::Transmitting;
        }
        TxHealthStatus::Standby
    }

    pub fn snapshot_and_reset_window(
        &mut self,
        now: Instant,
        settings: &AudioSettings,
        server_muted: bool,
        server_suppressed: bool,
        transport: &TransportSnapshot,
    ) -> (TxAudioHealthPayload, bool) {
        let gate_enabled = settings.noise_gate_enabled();
        let packets_dropped = self.observe_drops(now, transport.tcp_tunnel_dropped);
        let status = self.compute_status(
            now,
            server_muted,
            server_suppressed,
            transport.udp_active,
            gate_enabled,
        );
        let status_changed = status != self.last_status;
        self.last_status = status;

        let last_frame_age_ms = if self.c.frames_captured > 0 {
            Some(now.duration_since(self.last_frame_at).as_millis() as u64)
        } else {
            None
        };

        let payload = TxAudioHealthPayload {
            status,
            voice_state: VoiceState::Active,
            backend: crate::audio::backend_name().to_string(),
            input_device: settings.selected_device.clone(),
            udp_active: transport.udp_active,
            noise_gate_enabled: gate_enabled,
            vad_threshold: settings.vad_threshold,
            raw_rms: self.window.raw_rms,
            raw_peak: self.window.raw_peak,
            processed_rms: self.window.processed_rms,
            gate_open: self.capture_error.is_none() && self.c.speech_passing,
            server_muted,
            server_suppressed,
            frames_captured: self.c.frames_captured,
            frames_silenced: self.c.frames_silenced,
            packets_encoded: self.c.packets_encoded,
            packets_dropped,
            udp_audio_sent: transport.udp_audio_sent,
            tcp_audio_sent: transport.tcp_audio_sent,
            udp_send_fallbacks: transport.udp_send_fallbacks,
            server_resync_requests: transport.server_resync_requests,
            client_nonce_resyncs_sent: transport.client_nonce_resyncs_sent,
            server_udp_good: transport.server_udp_good,
            server_udp_late: transport.server_udp_late,
            server_udp_lost: transport.server_udp_lost,
            server_udp_resync: transport.server_udp_resync,
            client_udp_good: transport.client_udp_good,
            udp_pongs_received: transport.udp_pongs_received,
            last_frame_age_ms,
            capture_restarts: self.c.capture_restarts,
            recovery_attempts: self.c.recovery_attempts,
            capture_error: self.capture_error.clone(),
            udp_fallback_active: transport.udp_fallback_active,
            udp_fallbacks: transport.udp_fallbacks,
            udp_recoveries: transport.udp_recoveries,
            rx_decrypt_errors: transport.rx_decrypt_errors,
            rx_resyncs_requested: transport.rx_resyncs_requested,
            rx_resyncs_applied: transport.rx_resyncs_applied,
            playback_restarts: self.playback_restarts.load(Ordering::Relaxed),
            recent_events: self.recent_events.iter().cloned().collect(),
        };

        self.window = WindowLevels::default();
        (payload, status_changed)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unwrap is acceptable in test code")]
mod tests {
    use super::*;

    fn metrics(raw_rms: f32, raw_peak: f32, processed_rms: f32, gate_open: bool) -> OutboundTickMetrics {
        OutboundTickMetrics {
            raw_rms,
            raw_peak,
            processed_rms,
            gate_open,
        }
    }

    #[test]
    fn tracker_reports_transmitting_and_standby() {
        let t0 = Instant::now();
        let dropped = Arc::new(AtomicU64::new(0));
        let mut tracker = TxHealthTracker::new(t0, 20, dropped);

        tracker.record_frame(t0, metrics(0.05, 0.1, 0.05, true), true, false, true);
        assert_eq!(
            tracker.compute_status(t0, false, false, true, true),
            TxHealthStatus::Transmitting
        );

        let t1 = t0 + Duration::from_millis(400);
        tracker.record_frame(t1, metrics(0.001, 0.002, 0.001, false), false, true, true);
        assert_eq!(
            tracker.compute_status(t1, false, false, true, true),
            TxHealthStatus::Standby
        );
    }

    #[test]
    fn tracker_detects_server_mute_capture_error_stall_silent_and_gated() {
        let t0 = Instant::now();
        let dropped = Arc::new(AtomicU64::new(0));
        let mut tracker = TxHealthTracker::new(t0, 20, dropped);

        // Even if vad_threshold is misconfigured high (e.g. 0.30), normal speech (raw_rms 0.05)
        // blocked by the gate for >= 1500 ms triggers GatedOut.
        for i in 0..80 {
            let t = t0 + Duration::from_millis(i * 20);
            tracker.record_frame(t, metrics(0.05, 0.1, 0.05, false), false, true, true);
        }
        let t_gated = t0 + Duration::from_millis(1600);
        assert_eq!(
            tracker.compute_status(t_gated, false, false, true, true),
            TxHealthStatus::GatedOut
        );

        for i in 0..205 {
            let t = t_gated + Duration::from_millis(i * 20);
            tracker.record_frame(t, metrics(0.0, 0.0, 0.0, false), false, true, true);
        }
        let t_silent = t_gated + Duration::from_millis(4100);
        assert_eq!(
            tracker.compute_status(t_silent, false, false, true, true),
            TxHealthStatus::MicSilent
        );

        assert_eq!(
            tracker.compute_status(t_silent + Duration::from_millis(3600), false, false, true, true),
            TxHealthStatus::CaptureStalled
        );

        tracker.record_capture_error("device disconnected".into());
        assert_eq!(
            tracker.compute_status(t_silent, false, false, true, true),
            TxHealthStatus::CaptureError
        );

        assert_eq!(
            tracker.compute_status(t_silent, true, false, true, true),
            TxHealthStatus::ServerMuted
        );
    }

    #[test]
    fn server_that_misses_most_audio_is_reported_even_when_pings_arrive() {
        let t0 = Instant::now();
        let mut tracker = TxHealthTracker::new(t0, 20, Arc::new(AtomicU64::new(0)));
        // One entry per server report, 3 s apart.  Returns the alarm after each.
        let mut sent = 0;
        let mut good = 1;
        let mut replies = 0;
        let mut now = t0;
        let mut reports = |deltas: &[(u64, u32)]| -> Vec<bool> {
            deltas
                .iter()
                .map(|(sent_delta, good_delta)| {
                    sent += sent_delta;
                    now += Duration::from_secs(3);
                    let mut snap = TransportSnapshot {
                        udp_active: true,
                        udp_audio_sent: sent,
                        server_udp_good: good,
                        server_ping_replies: replies,
                        ..Default::default()
                    };
                    let expected = if *sent_delta >= 25 { ProbeAction::SendPing } else { ProbeAction::Idle };
                    assert_eq!(tracker.evaluate_transport(now, &snap), expected);
                    good += good_delta;
                    replies += 1;
                    snap.server_udp_good = good;
                    snap.server_ping_replies = replies;
                    let _ = tracker.evaluate_transport(now, &snap);
                    tracker.c.server_not_receiving
                })
                .collect()
        };
        assert_eq!(reports(&[(150, 151), (150, 130), (150, 152)]), [false; 3], "healthy, some in flight");
        assert_eq!(reports(&[(150, 1), (150, 152)]), [false; 2], "a single bad report is not an alarm");
        // Only the keepalive pings arrive, and the alarm must not flicker.
        assert_eq!(reports(&[(150, 2), (150, 1), (150, 2), (150, 1)]), [false, true, true, true]);
        assert_eq!(reports(&[(150, 150)]), [false], "clears once audio arrives again");
        assert_eq!(reports(&[(0, 1), (0, 1), (0, 1)]), [false; 3], "silence proves nothing");
    }

    #[test]
    fn server_without_packet_counters_does_not_raise_an_alarm() {
        let t0 = Instant::now();
        let mut tracker = TxHealthTracker::new(t0, 20, Arc::new(AtomicU64::new(0)));
        for n in 1..20_u64 {
            let snap = TransportSnapshot {
                udp_active: true,
                udp_audio_sent: n * 150,
                server_ping_replies: n,
                ..Default::default()
            };
            let _ = tracker.evaluate_transport(t0 + Duration::from_secs(n * 3), &snap);
            assert!(!tracker.c.server_not_receiving);
        }
    }

    #[test]
    fn tracker_caps_recent_events_at_ten() {
        let t0 = Instant::now();
        let dropped = Arc::new(AtomicU64::new(0));
        let mut tracker = TxHealthTracker::new(t0, 20, dropped);
        for i in 0..15 {
            tracker.push_event("test", format!("event {i}"));
        }
        assert_eq!(tracker.recent_events.len(), MAX_RECENT_EVENTS);
        assert_eq!(tracker.recent_events.front().unwrap().detail, "event 5");
        assert_eq!(tracker.recent_events.back().unwrap().detail, "event 14");
    }

    #[test]
    fn microphone_recovery_slows_down_but_never_stops() {
        let waits: Vec<u64> = [0, 1, 2, 3, 50, u32::MAX].map(|n| recovery_backoff(n).as_secs()).into();
        assert_eq!(waits, [1, 2, 4, 10, 10, 10]);
    }

    #[test]
    fn tracker_resets_recovery_attempts_after_five_healthy_seconds() {
        let t0 = Instant::now();
        let dropped = Arc::new(AtomicU64::new(0));
        let mut tracker = TxHealthTracker::new(t0, 20, dropped);
        tracker.c.recovery_attempts = 2;
        tracker.healthy_since = Some(t0);

        tracker.record_frame(
            t0 + Duration::from_secs(6),
            metrics(0.05, 0.1, 0.05, true),
            true,
            false,
            true,
        );
        assert_eq!(tracker.c.recovery_attempts, 0);
    }

    #[test]
    fn unmuting_again_does_not_report_old_transport_problems() {
        let t0 = Instant::now();
        // State of the connection at the moment of the second unmute.
        let mut snap = TransportSnapshot {
            udp_active: true,
            udp_audio_sent: 5_000,
            tcp_tunnel_dropped: 7,
            client_nonce_resyncs_sent: 2,
            server_ping_replies: 40,
            server_udp_good: 4_900,
            udp_fallbacks: 1,
            udp_recoveries: 1,
            rx_resyncs_requested: 3,
            ..Default::default()
        };
        let mut tracker =
            TxHealthTracker::new(t0, 10, Arc::new(AtomicU64::new(0))).with_transport_baseline(&snap);
        let settings = AudioSettings::default();

        assert_eq!(tracker.evaluate_transport(t0, &snap), ProbeAction::Idle);
        let (payload, _) = tracker.snapshot_and_reset_window(t0, &settings, false, false, &snap);
        assert_eq!(payload.status, TxHealthStatus::Standby);
        assert!(payload.recent_events.is_empty(), "{:?}", payload.recent_events);

        // New problems after the unmute are still reported.
        snap.tcp_tunnel_dropped = 8;
        snap.udp_fallbacks = 2;
        let _ = tracker.evaluate_transport(t0, &snap);
        let (payload, _) = tracker.snapshot_and_reset_window(t0, &settings, false, false, &snap);
        assert_eq!(payload.status, TxHealthStatus::QueueDropped);
        let kinds: Vec<&str> = payload.recent_events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["udp_fallback", "queue_dropped"]);
    }

    #[test]
    fn tracker_records_fallback_recovery_and_rx_resync_events() {
        let t0 = Instant::now();
        let dropped = Arc::new(AtomicU64::new(0));
        let mut tracker = TxHealthTracker::new(t0, 10, dropped);
        let snap = TransportSnapshot {
            udp_fallback_active: true,
            udp_fallbacks: 1,
            udp_recoveries: 1,
            rx_decrypt_errors: 5,
            rx_resyncs_requested: 1,
            rx_resyncs_applied: 1,
            ..Default::default()
        };
        assert_eq!(tracker.evaluate_transport(t0, &snap), ProbeAction::Idle);
        let kinds: Vec<&str> = tracker.recent_events.iter().map(|e| e.kind.as_str()).collect();
        assert!(kinds.contains(&"udp_fallback"));
        assert!(kinds.contains(&"udp_recovered"));
        assert!(kinds.contains(&"rx_resync_requested"));
    }
}
