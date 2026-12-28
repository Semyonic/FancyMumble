//! Audio / voice pipeline management: enable, disable, mute, deafen,
//! and the background outbound audio loop.
//!
//! Platform-specific audio I/O is abstracted behind factory functions
//! (`create_capture` / `create_playback`) that return trait objects.
//! On desktop, cpal is used; on Android, oboe.

use std::sync::Arc;
use tauri::Emitter;

use super::types::VoiceState;
use super::AppState;

// -- Shared methods (all platforms) --------------------------------

impl AppState {
    /// Get current audio settings.
    pub fn audio_settings(&self) -> super::types::AudioSettings {
        self.inner.snapshot()
            .lock()
            .map(|s| s.audio.settings.clone())
            .unwrap_or_default()
    }

    /// Update audio settings.
    ///
    /// Returns which pipelines of the active session have to be restarted:
    /// `(outbound, inbound, force_tcp)`.
    /// Volume changes are applied live via atomic handles (no restart).
    pub fn set_audio_settings(&self, settings: super::types::AudioSettings) -> Option<(bool, bool, bool)> {
        use std::sync::atomic::Ordering;

        let restarts = {
            let active = self.inner.snapshot();
            let state = active.lock().ok()?;
            let old = &state.audio.settings;
            (
                // Whether voice is on is checked once a running start or stop is over.
                old.needs_pipeline_restart(&settings),
                state.audio.voice_state != VoiceState::Inactive && old.needs_inbound_restart(&settings),
                old.force_tcp_audio != settings.force_tcp_audio,
            )
        };

        // The settings belong to the app, not to one connection.  Without this
        // the next connection (and every other open one) keeps the old devices
        // until the app is restarted.
        for session in self.all_sessions() {
            let Ok(mut state) = session.lock() else {
                continue;
            };
            if let Some(ref h) = state.audio.input_volume_handle {
                h.store(settings.input_volume.to_bits(), Ordering::Relaxed);
            }
            if let Some(ref h) = state.audio.output_volume_handle {
                h.store(settings.output_volume.to_bits(), Ordering::Relaxed);
            }
            state.audio.settings = settings.clone();
        }

        Some(restarts)
    }

    /// Tell every connection whether voice has to go through TCP.
    pub fn set_force_tcp(&self, force: bool) {
        for session in self.all_sessions() {
            if let Ok(state) = session.lock() {
                if let Some(ref handle) = state.conn.client_handle {
                    handle.set_force_tcp(force);
                }
            }
        }
    }

    /// Get current voice state.
    pub fn voice_state(&self) -> VoiceState {
        self.inner.snapshot()
            .lock()
            .map(|s| s.audio.voice_state)
            .unwrap_or_default()
    }

    /// Snapshot the latest outbound (TX) audio health payload.
    pub fn tx_audio_health(&self) -> super::types::TxAudioHealthPayload {
        self.inner
            .snapshot()
            .lock()
            .map(|s| {
                let mut payload = s
                    .audio
                    .tx_health
                    .lock()
                    .map(|h| h.clone())
                    .unwrap_or_default();
                payload.voice_state = s.audio.voice_state;
                payload
            })
            .unwrap_or_default()
    }

    /// Trigger an immediate TCP Ping so the server reports fresh UDP receipt stats.
    pub async fn probe_tx_health(&self) -> Result<(), String> {
        let handle = {
            let session = self.inner.snapshot();
            let state = session.lock().map_err(|e| e.to_string())?;
            state
                .conn
                .client_handle
                .clone()
                .ok_or_else(|| "Not connected".to_string())?
        };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        handle
            .send(mumble_protocol::command::SendPing { timestamp: ts })
            .await
            .map_err(|e| format!("Failed to send ping: {e}"))
    }

    /// Emit voice-state-changed event to the frontend.
    pub(super) fn emit_voice_state(&self) {
        if let Some(app) = self.app_handle() {
            let vs = self.voice_state();
            let _ = app.emit("voice-state-changed", vs);
        }
    }

    /// Publish a `Muted` TX health snapshot when outbound audio is stopped.
    pub(super) fn publish_inactive_tx_health(
        &self,
        arc: &Arc<std::sync::Mutex<super::SharedState>>,
        voice_state: VoiceState,
    ) {
        let (app, payload) = {
            let Ok(state) = arc.lock() else {
                return;
            };
            let payload = if let Ok(mut health) = state.audio.tx_health.lock() {
                *health = super::types::TxAudioHealthPayload {
                    status: super::types::TxHealthStatus::Muted,
                    voice_state,
                    backend: crate::audio::backend_name().to_string(),
                    input_device: state.audio.settings.selected_device.clone(),
                    noise_gate_enabled: state.audio.settings.noise_gate_enabled(),
                    vad_threshold: state.audio.settings.vad_threshold,
                    server_muted: state
                        .audio
                        .server_muted
                        .load(std::sync::atomic::Ordering::Relaxed),
                    server_suppressed: state
                        .audio
                        .server_suppressed
                        .load(std::sync::atomic::Ordering::Relaxed),
                    ..Default::default()
                };
                health.clone()
            } else {
                super::types::TxAudioHealthPayload {
                    voice_state,
                    ..Default::default()
                }
            };
            (state.conn.tauri_app_handle.clone(), payload)
        };
        if let Some(app) = app {
            let _ = app.emit("tx-audio-health", payload);
        }
    }

    /// Set the local playback volume for a specific remote user.
    ///
    /// `volume` is a multiplier (0.0 = muted, 1.0 = normal, 2.0 = 200%).
    pub fn set_user_volume(&self, session: u32, volume: f32) {
        // Guard against NaN: `f32::clamp` propagates NaN, which would poison the
        // mixer (every `sample * NaN` becomes NaN) and silently break this
        // user's audio. Drop the update instead.
        if volume.is_nan() {
            return;
        }
        if let Ok(state) = self.inner.snapshot().lock() {
            if let Ok(mut sv) = state.audio.speaker_volumes.lock() {
                if (volume - 1.0).abs() < f32::EPSILON {
                    let _ = sv.remove(&session);
                } else {
                    let _ = sv.insert(session, volume.clamp(0.0, 2.0));
                }
            }
        }
    }
}

// -- Voice pipeline (all platforms) ---------------------------------

mod voice_pipeline {
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;
    use std::time::Duration;

    use tauri::Emitter;
    use tracing::info;

    use mumble_protocol::audio::encoder::{
        OpusApplication, OpusEncoder, OpusEncoderConfig, MAX_OPUS_PACKET_TARGET_BYTES,
        VOIP_BITRATE_THRESHOLD_BPS,
    };
    use mumble_protocol::audio::filter::automatic_gain::{AgcConfig, AutomaticGainControl};
    use mumble_protocol::audio::filter::denoiser::{DenoiserConfig, SpectralDenoiser};
    use mumble_protocol::audio::filter::noise_gate::{NoiseGate, NoiseGateConfig};
    use mumble_protocol::audio::filter::FilterChain;
    use mumble_protocol::audio::mixer::{AudioMixer, SpeakerBuffers};
    use mumble_protocol::audio::pipeline::OutboundPipeline;
    use mumble_protocol::audio::sample::AudioFormat;
    use mumble_protocol::client::ClientHandle;
    use mumble_protocol::command;

    use crate::audio::{AudioDeviceFactory, PlatformAudioFactory};

    use crate::state::types::{AudioSettings, VoiceState};
    use crate::state::AppState;

    impl AppState {
        /// Enable voice calling: unmute + undeaf, start audio pipelines.
        pub async fn enable_voice(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            self.enable_voice_locked().await
        }

        pub(in crate::state) async fn enable_voice_locked(&self) -> Result<(), String> {
            let (handle, audio_settings) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (state.conn.client_handle.clone(), state.audio.settings.clone())
            };

            info!("enable_voice: starting audio pipelines");

            // Create shared volume handles for live updates.
            let input_vol = Arc::new(AtomicU32::new(audio_settings.input_volume.to_bits()));
            let output_vol = Arc::new(AtomicU32::new(audio_settings.output_volume.to_bits()));

            // Inbound: per-speaker decoders + mixing playback.
            let speaker_buffers: SpeakerBuffers = Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            );
            let speaker_volumes = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.speaker_volumes.clone()
            };
            let mixer = AudioMixer::new(speaker_buffers.clone(), AudioFormat::MONO_48KHZ_F32);
            let mut mixing_playback = PlatformAudioFactory::create_mixing_playback(
                audio_settings.selected_output_device.as_deref(),
                output_vol.clone(),
                speaker_buffers,
                speaker_volumes,
            )?;
            let session = self.inner.snapshot();
            mixing_playback.set_echo_canceller(session.lock().map_err(|e| e.to_string())?.audio.echo.clone());
            mixing_playback
                .start()
                .map_err(|e| format!("Playback start: {e}"))?;
            // Playback belongs to the connection whose canceller it feeds.
            if !Arc::ptr_eq(&session, &self.inner.snapshot()) {
                let _ = mixing_playback.stop();
                return Err("The connection changed while the speakers were opening".into());
            }

            {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.mixer = Some(mixer);
                state.audio.mixing_playback = Some(mixing_playback);
                state.audio.input_volume_handle = Some(input_vol);
                state.audio.output_volume_handle = Some(output_vol);
                state.audio.playback_restarts.store(0, std::sync::atomic::Ordering::Relaxed);
            }

            // Outbound: capture -> filters -> encoder -> network.
            if let Err(e) = self.start_outbound_pipeline(&audio_settings, &handle) {
                self.stop_audio();
                return Err(e);
            }

            {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state = VoiceState::Active;
            }
            self.spawn_inbound_watchdog();

            info!("enable_voice: pipelines started, sending unmute");

            // SetSelfMute{false} already carries self_deaf=false (undeafen).
            if let Some(handle) = handle {
                handle
                    .send(command::SetSelfMute { muted: false })
                    .await
                    .map_err(|e| format!("Failed to unmute: {e}"))?;
            }

            self.emit_voice_state();
            Ok(())
        }

        /// Disable voice calling: go back to deaf + muted, stop pipelines.
        pub async fn disable_voice(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            self.disable_voice_locked().await
        }

        async fn disable_voice_locked(&self) -> Result<(), String> {
            self.stop_outbound().await;
            self.stop_audio();

            let handle = {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state = VoiceState::Inactive;
                state.conn.client_handle.clone()
            };

            // SetSelfDeaf{true} already carries self_mute=true (deaf implies mute).
            if let Some(handle) = handle {
                handle
                    .send(command::SetSelfDeaf { deafened: true })
                    .await
                    .map_err(|e| format!("Failed to deafen: {e}"))?;
            }

            self.emit_voice_state();
            Ok(())
        }

        /// Stop all running audio pipelines and tasks.
        pub(in crate::state) fn stop_audio(&self) {
            self.stop_audio_on(&self.inner.snapshot());
        }

        /// Stop all running audio pipelines and tasks for a specific
        /// session arc.  Used during multi-server active-session swaps
        /// so the previous session's pipeline can be torn down even
        /// after `inner` has already been swapped to a new session.
        pub(in crate::state) fn stop_audio_on(
            &self,
            arc: &Arc<std::sync::Mutex<crate::state::SharedState>>,
        ) {
            let stopped_sessions: Vec<(u32, tauri::AppHandle)> = if let Ok(mut state) = arc.lock() {
                if let Some(handle) = state.audio.outbound_task_handle.take() {
                    handle.abort();
                }
                if let Some(handle) = state.audio.inbound_watchdog_handle.take() {
                    handle.abort();
                }
                state.audio.mic_test.stop();
                if let Some(handle) = state.audio.latency_test_handle.take() {
                    handle.abort();
                }
                if let Some(mut playback) = state.audio.mixing_playback.take() {
                    let _ = playback.stop();
                }
                state.audio.mixer = None;
                state.audio.input_volume_handle = None;
                state.audio.output_volume_handle = None;

                // Collect sessions to notify OUTSIDE the lock.
                let sessions: Vec<(u32, tauri::AppHandle)> = state
                    .conn.tauri_app_handle
                    .as_ref()
                    .filter(|_| !state.audio.talking_sessions.is_empty())
                    .map(|app| state.audio.talking_sessions.iter().map(|&s| (s, app.clone())).collect())
                    .unwrap_or_default();
                state.audio.talking_sessions.clear();
                sessions
            } else {
                Vec::new()
            };

            // Emit outside the lock to avoid deadlock with Tauri IPC.
            for (session, app) in stopped_sessions {
                let _ = app.emit("user-talking", (session, false));
            }
            self.publish_inactive_tx_health(arc, VoiceState::Inactive);
        }

        /// Stop only the outbound (mic capture) pipeline.
        ///
        /// The task first sends the end of the speech with a terminator, so
        /// the last word is not cut and others see that we stopped talking.
        pub(in crate::state) async fn stop_outbound(&self) {
            self.stop_outbound_on(&self.inner.snapshot()).await;
        }

        async fn stop_outbound_on(&self, arc: &Arc<std::sync::Mutex<crate::state::SharedState>>) {
            /// Normally done within one 5 ms tick; longer means the task is
            /// stuck opening a device.
            const STOP_TIMEOUT: Duration = Duration::from_millis(150);

            let task = arc.lock().ok().and_then(|mut state| {
                state.audio.outbound_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                state.audio.outbound_task_handle.take()
            });
            if let Some(mut task) = task {
                if tokio::time::timeout(STOP_TIMEOUT, &mut task).await.is_err() {
                    task.abort();
                }
            }
            self.publish_inactive_tx_health(arc, VoiceState::Muted);
        }

        /// Restart the outbound pipeline with the current audio settings.
        ///
        /// Called when the input device (or other capture-relevant settings)
        /// change while voice is active.
        pub async fn restart_outbound(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            let mut result = Ok(());
            // Connecting to a second server leaves voice running on the first.
            for session in self.all_sessions() {
                let (voice_state, audio_settings, client_handle) = {
                    let state = session.lock().map_err(|e| e.to_string())?;
                    (
                        state.audio.voice_state,
                        state.audio.settings.clone(),
                        state.conn.client_handle.clone(),
                    )
                };
                // Muted while waiting for the transition lock: stay muted.
                if voice_state != VoiceState::Active {
                    continue;
                }
                info!("restart_outbound: restarting capture pipeline with new settings");
                self.stop_outbound_on(&session).await;
                result = result.and(self.start_outbound_pipeline_on(session, &audio_settings, &client_handle));
            }
            result
        }

        /// Move playback to the output device from the current settings.
        ///
        /// When the device cannot be opened the old one keeps playing (except on
        /// Linux) and the watchdog keeps retrying.  Does not take `voice_transition`: opening
        /// a Bluetooth output can take seconds, and mute must not wait for it.
        pub async fn restart_inbound(&self) -> Result<(), String> {
            info!("restart_inbound: changing the output device");
            recover_inbound_playback(self.inner.snapshot(), Reopen::Moved).await
        }

        fn spawn_inbound_watchdog(&self) {
            let session = self.inner.snapshot();
            let handle = tokio::spawn(async move {
                super::super::playback_watchdog::inbound_playback_watchdog(session).await;
            });
            if let Ok(mut state) = self.inner.snapshot().lock() {
                if let Some(prev) = state.audio.inbound_watchdog_handle.replace(handle) {
                    prev.abort();
                }
            }
        }

        /// Create and start a fresh outbound audio pipeline (mic -> encoder -> network).
        fn start_outbound_pipeline(
            &self,
            audio_settings: &AudioSettings,
            client_handle: &Option<ClientHandle>,
        ) -> Result<(), String> {
            // One session for the whole start, even if the user switches servers meanwhile.
            self.start_outbound_pipeline_on(self.inner.snapshot(), audio_settings, client_handle)
        }

        fn start_outbound_pipeline_on(
            &self,
            session: Arc<std::sync::Mutex<crate::state::SharedState>>,
            audio_settings: &AudioSettings,
            client_handle: &Option<ClientHandle>,
        ) -> Result<(), String> {
            let in_background = !Arc::ptr_eq(&session, &self.inner.snapshot());
            // Re-use existing input volume handle or create a new one.
            let (epoch, input_vol, app, own_session, max_bandwidth, server_muted, server_suppressed, tx_health, playback_restarts, echo) = {
                let mut state = session.lock().map_err(|e| e.to_string())?;
                if let Some(prev) = state.audio.outbound_task_handle.take() {
                    prev.abort();
                }
                (
                    state.conn.epoch,
                    state.audio.input_volume_handle.clone(),
                    state.conn.tauri_app_handle.clone(),
                    state.conn.own_session,
                    state.server.max_bandwidth,
                    state.audio.server_muted.clone(),
                    state.audio.server_suppressed.clone(),
                    state.audio.tx_health.clone(),
                    state.audio.playback_restarts.clone(),
                    state.audio.echo.clone(),
                )
            };
            let input_vol = input_vol
                .unwrap_or_else(|| Arc::new(AtomicU32::new(audio_settings.input_volume.to_bits())));

            let outbound = build_outbound_pipeline(audio_settings, input_vol.clone(), max_bandwidth, &echo)?;
            // capture.start() is deferred to outbound_audio_loop so the
            // cpal stream only begins producing samples once the encoding
            // loop is ready to consume them, avoiding buffer overflow on
            // startup.

            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let outbound_handle = if let Some(ref client) = client_handle {
                let loop_ctx = super::super::audio_tasks::OutboundLoopContext {
                    handle: client.clone(),
                    app: app.clone(),
                    own_session,
                    audio_settings: audio_settings.clone(),
                    input_vol: input_vol.clone(),
                    max_bandwidth,
                    server_muted,
                    server_suppressed,
                    tx_health,
                    playback_restarts,
                    echo,
                    stop: stop.clone(),
                };
                Some(tokio::spawn(async move {
                    outbound_audio_loop(outbound, loop_ctx).await;
                }))
            } else {
                None
            };

            // Connect, disconnect and server removal do not wait for transitions.
            // If one ran while the pipeline was being built, nobody would stop
            // this task any more.
            let still_active = in_background || Arc::ptr_eq(&session, &self.inner.snapshot());
            let mut state = session.lock().map_err(|e| e.to_string())?;
            let still_connected = client_handle.is_none()
                || (state.conn.client_handle.is_some() && state.conn.epoch == epoch);
            if !still_active || !still_connected {
                if let Some(handle) = outbound_handle {
                    handle.abort();
                }
                return Err("The connection changed while the microphone was starting".into());
            }
            state.audio.outbound_task_handle = outbound_handle;
            state.audio.outbound_stop = stop;
            state.audio.input_volume_handle = Some(input_vol);
            Ok(())
        }

        /// Enable voice in muted state: start inbound pipeline (hearing)
        /// but keep outbound stopped (mic off).
        ///
        /// Used when undeafening from Inactive to land in Muted state.
        pub async fn enable_voice_muted(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            self.enable_voice_muted_locked().await
        }

        pub(in crate::state) async fn enable_voice_muted_locked(&self) -> Result<(), String> {
            let (handle, audio_settings) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (state.conn.client_handle.clone(), state.audio.settings.clone())
            };

            info!("enable_voice_muted: starting inbound pipeline only");

            let output_vol = Arc::new(AtomicU32::new(audio_settings.output_volume.to_bits()));

            let speaker_buffers: SpeakerBuffers = Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            );
            let speaker_volumes = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.speaker_volumes.clone()
            };
            let mixer = AudioMixer::new(speaker_buffers.clone(), AudioFormat::MONO_48KHZ_F32);
            let mut mixing_playback = PlatformAudioFactory::create_mixing_playback(
                audio_settings.selected_output_device.as_deref(),
                output_vol.clone(),
                speaker_buffers,
                speaker_volumes,
            )?;
            let session = self.inner.snapshot();
            mixing_playback.set_echo_canceller(session.lock().map_err(|e| e.to_string())?.audio.echo.clone());
            mixing_playback
                .start()
                .map_err(|e| format!("Playback start: {e}"))?;
            // Playback belongs to the connection whose canceller it feeds.
            if !Arc::ptr_eq(&session, &self.inner.snapshot()) {
                let _ = mixing_playback.stop();
                return Err("The connection changed while the speakers were opening".into());
            }

            {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state = VoiceState::Muted;
                state.audio.mixer = Some(mixer);
                state.audio.mixing_playback = Some(mixing_playback);
                state.audio.output_volume_handle = Some(output_vol);
                state.audio.playback_restarts.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            self.spawn_inbound_watchdog();

            info!("enable_voice_muted: inbound started, sending undeafen");

            if let Some(handle) = handle {
                handle
                    .send(command::SetSelfDeaf { deafened: false })
                    .await
                    .map_err(|e| format!("Failed to undeafen: {e}"))?;
                handle
                    .send(command::SetSelfMute { muted: true })
                    .await
                    .map_err(|e| format!("Failed to mute: {e}"))?;
            }

            self.emit_voice_state();
            self.publish_inactive_tx_health(&self.inner.snapshot(), VoiceState::Muted);
            Ok(())
        }

        /// Toggle mute.
        ///
        /// | Current   | Result  |
        /// |-----------|---------|
        /// | Inactive  | Active  | (full unmute + undeaf)
        /// | Active    | Muted   |
        /// | Muted     | Active  |
        pub async fn toggle_mute(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            let (voice_state, handle, audio_settings) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (
                    state.audio.voice_state,
                    state.conn.client_handle.clone(),
                    state.audio.settings.clone(),
                )
            };

            match voice_state {
                VoiceState::Active => {
                    info!("toggle_mute: muting (stopping outbound)");
                    self.stop_outbound().await;
                    {
                        let __session = self.inner.snapshot();
                        let mut state = __session.lock().map_err(|e| e.to_string())?;
                        state.audio.voice_state = VoiceState::Muted;
                    }
                    if let Some(handle) = handle {
                        handle
                            .send(command::SetSelfMute { muted: true })
                            .await
                            .map_err(|e| format!("Failed to mute: {e}"))?;
                    }
                }
                VoiceState::Muted => {
                    info!("toggle_mute: unmuting (restarting outbound)");
                    self.start_outbound_pipeline(&audio_settings, &handle)?;
                    {
                        let __session = self.inner.snapshot();
                        let mut state = __session.lock().map_err(|e| e.to_string())?;
                        state.audio.voice_state = VoiceState::Active;
                    }
                    if let Some(handle) = handle {
                        handle
                            .send(command::SetSelfMute { muted: false })
                            .await
                            .map_err(|e| format!("Failed to unmute: {e}"))?;
                    }
                }
                VoiceState::Inactive => {
                    info!("toggle_mute: enabling voice from inactive");
                    self.enable_voice_locked().await?;
                    return Ok(());
                }
            }

            self.emit_voice_state();
            Ok(())
        }

        /// Toggle deafen.
        ///
        /// | Current   | Result   |
        /// |-----------|----------|
        /// | Inactive  | Muted    | (undeaf, stay muted)
        /// | Active    | Inactive | (deaf + muted)
        /// | Muted     | Inactive | (deaf + muted)
        pub async fn toggle_deafen(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            let voice_state = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state
            };

            match voice_state {
                VoiceState::Active | VoiceState::Muted => {
                    self.disable_voice_locked().await?;
                }
                VoiceState::Inactive => {
                    self.enable_voice_muted_locked().await?;
                }
            }
            Ok(())
        }

        /// Activate the mic for push-to-talk (key pressed).
        ///
        /// Transitions Muted/Inactive -> Active and sends unmute to the server.
        /// If already Active, this is a no-op so rapid key repeats are harmless.
        pub async fn push_to_talk_start(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            let (voice_state, handle, audio_settings) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (
                    state.audio.voice_state,
                    state.conn.client_handle.clone(),
                    state.audio.settings.clone(),
                )
            };

            if voice_state == VoiceState::Active {
                return Ok(());
            }

            if voice_state == VoiceState::Inactive {
                self.enable_voice_muted_locked().await?;
            }

            self.start_outbound_pipeline(&audio_settings, &handle)?;
            {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state = VoiceState::Active;
            }
            if let Some(handle) = handle {
                handle
                    .send(command::SetSelfMute { muted: false })
                    .await
                    .map_err(|e| format!("Failed to unmute for PTT: {e}"))?;
            }
            self.emit_voice_state();
            Ok(())
        }

        /// Deactivate the mic for push-to-talk (key released).
        ///
        /// Transitions Active -> Muted and sends mute to the server.
        /// If not Active, this is a no-op.
        pub async fn push_to_talk_end(&self) -> Result<(), String> {
            let _transition = self.voice_transition.lock().await;
            let (voice_state, handle) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (state.audio.voice_state, state.conn.client_handle.clone())
            };

            if voice_state != VoiceState::Active {
                return Ok(());
            }

            self.stop_outbound().await;
            {
                let __session = self.inner.snapshot();
                let mut state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.voice_state = VoiceState::Muted;
            }
            if let Some(handle) = handle {
                handle
                    .send(command::SetSelfMute { muted: true })
                    .await
                    .map_err(|e| format!("Failed to mute after PTT: {e}"))?;
            }
            self.emit_voice_state();
            Ok(())
        }


        /// `mic-amplitude` events to the frontend at ~30 Hz.
        ///
        /// When `auto_input_sensitivity` is enabled, the measured
        /// noise floor (post-AGC) is used to auto-adjust `vad_threshold`.
        pub fn start_mic_test(&self) -> Result<(), String> {
            let session = self.inner.clone_arc();
            let run = session.lock().map_err(|e| e.to_string())?.audio.mic_test.begin();
            let opened = self.open_mic_test(&session, run);
            let failed = opened.is_err()
                && session.lock().is_ok_and(|mut state| state.audio.mic_test.failed(run));
            if failed { opened } else { Ok(()) }
        }

        fn open_mic_test(
            &self,
            session: &Arc<std::sync::Mutex<crate::state::SharedState>>,
            run: u64,
        ) -> Result<(), String> {
            let audio_settings = session.lock().map_err(|e| e.to_string())?.audio.settings.clone();
            let input_vol = Arc::new(AtomicU32::new(audio_settings.input_volume.to_bits()));

            let mut capture = PlatformAudioFactory::create_capture(
                audio_settings.selected_device.as_deref(),
                960, // 20ms @ 48kHz
                input_vol,
            )?;

            capture.start().map_err(|e| format!("Mic test capture start: {e}"))?;

            // Same AGC config as the voice pipeline so the calibrator
            // measures the post-gain signal the noise gate will see.
            let agc_filter = build_agc_filter(&audio_settings, 20);

            let app = self.app_handle().ok_or("No app handle")?;
            let auto_sensitivity = audio_settings.auto_input_sensitivity;
            let inner = Arc::clone(session);

            let handle = tauri::async_runtime::spawn(async move {
                mic_test_loop(capture, app, auto_sensitivity, inner, agc_filter).await;
            });

            session.lock().map_err(|e| e.to_string())?.audio.mic_test.started(run, handle);
            Ok(())
        }

        /// Move the mic test, if one is on, to the microphone from the current
        /// settings.  It stays on if that fails, for the next one to be tried.
        pub fn restart_mic_test(&self) -> Result<(), String> {
            let session = self.inner.clone_arc();
            let run = {
                let mut state = session.lock().map_err(|e| e.to_string())?;
                if !state.audio.mic_test.is_wanted() {
                    return Ok(());
                }
                state.audio.mic_test.begin()
            };
            self.open_mic_test(&session, run)
        }

        /// Stop the mic test.
        pub fn stop_mic_test(&self) {
            if let Ok(mut state) = self.inner.snapshot().lock() {
                state.audio.mic_test.stop();
            }
        }

        /// Start a voice replay session.
        ///
        /// Records the local microphone through the *exact* filter chain
        /// used for live transmission (AGC + denoiser + noise gate), then
        /// plays the captured buffer back through the output device.
        ///
        /// Either press stop again (which advances or ends the cycle) or
        /// let the loop auto-stop when the ~20 s buffer fills.
        pub fn start_voice_replay(&self) -> Result<(), String> {
            self.stop_voice_replay();

            let (audio_settings, speaker_volumes) = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                (
                    state.audio.settings.clone(),
                    state.audio.speaker_volumes.clone(),
                )
            };

            let input_vol = Arc::new(AtomicU32::new(audio_settings.input_volume.to_bits()));
            let output_vol = Arc::new(AtomicU32::new(audio_settings.output_volume.to_bits()));

            let capture = PlatformAudioFactory::create_capture(
                audio_settings.selected_device.as_deref(),
                480,
                input_vol,
            )?;
            let filters = build_outbound_filters(&audio_settings, 10, None);
            let (playback, speaker_buffers) = super::super::voice_replay::make_voice_replay_playback(
                &audio_settings,
                output_vol,
                speaker_volumes,
            )?;

            let app = self.app_handle().ok_or("No app handle")?;
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(true);

            let context = super::super::voice_replay::VoiceReplayContext {
                capture,
                filters,
                playback,
                speaker_buffers,
            };

            let handle = tauri::async_runtime::spawn(async move {
                super::super::voice_replay::voice_replay_loop(context, app, stop_rx).await;
            });

            let __session = self.inner.snapshot();
            let mut state = __session.lock().map_err(|e| e.to_string())?;
            state.audio.voice_replay_handle = Some(handle);
            state.audio.voice_replay_stop = Some(stop_tx);
            Ok(())
        }

        /// Signal the replay loop to advance: from Recording it stops
        /// capture and starts playback; from Playing it stops playback;
        /// from Idle it is a no-op.  The task itself emits the matching
        /// `voice-replay-state` event so the UI stays in sync.
        pub fn stop_voice_replay(&self) {
            let session = self.inner.snapshot();
            let Ok(state) = session.lock() else {
                return;
            };
            if let Some(tx) = &state.audio.voice_replay_stop {
                // Flip the watch value to `false` so the loop's
                // `has_changed()` polling sees the request.  The sender
                // is intentionally left in state so a second stop call
                // (e.g. stopping playback after stopping recording) still
                // has a live sender to signal through.
                let _ = tx.send(false);
            }
        }

        /// Start sending TCP pings at high frequency to measure round-trip latency.
        ///
        /// RTT is computed in the event handler when the server echoes the ping
        /// back, and emitted as a `"ping-latency"` Tauri event.
        pub fn start_latency_test(&self) -> Result<(), String> {
            self.stop_latency_test();

            let client_handle = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                state
                    .conn.client_handle
                    .clone()
                    .ok_or_else(|| "Not connected".to_string())?
            };

            let handle = tauri::async_runtime::spawn(async move {
                latency_ping_loop(client_handle).await;
            });

            let __session = self.inner.snapshot();

            let mut state = __session.lock().map_err(|e| e.to_string())?;
            state.audio.latency_test_handle = Some(handle);
            Ok(())
        }

        /// Stop the latency test.
        pub fn stop_latency_test(&self) {
            if let Ok(mut state) = self.inner.snapshot().lock() {
                if let Some(handle) = state.audio.latency_test_handle.take() {
                    handle.abort();
                }
            }
        }

        /// One-shot voice activation calibration.
        ///
        /// Opens the microphone, applies the same AGC filter chain as
        /// the voice pipeline, feeds ~3 seconds of audio into the
        /// shared [`Calibrator`], and writes the resulting open
        /// threshold, close ratio, and hold time back into
        /// [`AudioSettings`].  Returns the new open threshold.
        ///
        /// The estimator rejects digital silence (see
        /// [`super::super::calibration`]) so a user who pauses during
        /// calibration no longer collapses the noise floor.
        pub async fn calibrate_voice_threshold(&self) -> Result<f32, String> {
            use super::super::calibration::{frame_rms, Calibrator, AUTO_CALIBRATION_WINDOW};

            let audio_settings = {
                let __session = self.inner.snapshot();
                let state = __session.lock().map_err(|e| e.to_string())?;
                state.audio.settings.clone()
            };

            let input_vol = Arc::new(AtomicU32::new(audio_settings.input_volume.to_bits()));

            let mut capture = PlatformAudioFactory::create_capture(
                audio_settings.selected_device.as_deref(),
                960,
                input_vol,
            )?;
            capture.start().map_err(|e| format!("Calibration capture start: {e}"))?;

            let mut agc_filter = build_agc_filter(&audio_settings, 20);

            let mut calibrator = Calibrator::new(AUTO_CALIBRATION_WINDOW);
            let mut interval = tokio::time::interval(Duration::from_millis(33));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            // Sample for ~3 s (90 frames at 30 Hz) so the percentile
            // estimator has enough non-silent frames to be meaningful.
            for _ in 0..90 {
                let _ = interval.tick().await;

                let mut latest = None;
                while let Ok(frame) = capture.read_frame() {
                    latest = Some(frame);
                }
                let Some(mut frame) = latest else {
                    continue;
                };

                if let Some(ref mut agc) = agc_filter {
                    use mumble_protocol::audio::filter::AudioFilter as _;
                    let pre_agc_rms = frame_rms(&frame);
                    let _ = agc.process(&mut frame);
                    calibrator.push(frame_rms(&frame), pre_agc_rms);
                } else {
                    let rms = frame_rms(&frame);
                    calibrator.push(rms, rms);
                }
            }

            let _ = capture.stop();

            let Some(calibration) = calibrator.compute() else {
                return Err(
                    "Calibration failed: not enough audio captured.  Speak normally for a few seconds and try again.".into(),
                );
            };

            info!(
                "calibrate_voice_threshold: open={:.5}, close_ratio={:.3}, hold_frames={}, max_gain_db={:.1}",
                calibration.vad_threshold, calibration.noise_gate_close_ratio, calibration.hold_frames, calibration.max_gain_db,
            );

            let payload = if let Ok(mut state) = self.inner.snapshot().lock() {
                state.audio.settings.vad_threshold = calibration.vad_threshold;
                state.audio.settings.noise_gate_close_ratio = calibration.noise_gate_close_ratio;
                state.audio.settings.hold_frames = calibration.hold_frames;
                state.audio.settings.max_gain_db = calibration.max_gain_db;
                Some(super::super::types::VoiceActivationCalibrationPayload {
                    vad_threshold: calibration.vad_threshold,
                    noise_gate_close_ratio: calibration.noise_gate_close_ratio,
                    hold_frames: calibration.hold_frames,
                    max_gain_db: calibration.max_gain_db,
                })
            } else {
                None
            };

            if let (Some(app), Some(payload)) = (self.app_handle(), payload) {
                use tauri::Emitter as _;
                let _ = app.emit("voice-activation-calibrated", payload);
            }

            Ok(calibration.vad_threshold)
        }
    }

    /// Why the output stream is replaced.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(in crate::state) enum Reopen {
        /// It does not play any more.  Closed first, because some devices can
        /// only be opened once.
        Dead,
        /// It may be on the wrong device.  Keeps playing until the new stream
        /// is open, and stays if it already is on the right device.
        Moved,
    }

    /// Replace the output stream without resetting `AudioMixer` or
    /// per-speaker Opus decoders.
    pub(in crate::state) async fn recover_inbound_playback(
        session: Arc<std::sync::Mutex<crate::state::SharedState>>,
        reopen: Reopen,
    ) -> Result<(), String> {
        let one_at_a_time = Arc::clone(&session.lock().map_err(|e| e.to_string())?.audio.playback_reopen);
        let guard = match reopen {
            Reopen::Moved => one_at_a_time.lock_owned().await,
            // Somebody is already replacing the dead stream.
            Reopen::Dead => match one_at_a_time.try_lock_owned() {
                Ok(guard) => guard,
                Err(_) => return Ok(()),
            },
        };
        tokio::task::spawn_blocking(move || {
            // Held to the end even if the caller is aborted meanwhile.
            let _guard = guard;
            replace_output_stream(&session, reopen)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn replace_output_stream(
        session: &Arc<std::sync::Mutex<crate::state::SharedState>>,
        reopen: Reopen,
    ) -> Result<(), String> {
        let selected_output = {
            let state = session.lock().map_err(|e| e.to_string())?;
            state.audio.settings.selected_output_device.clone()
        };
        let route = crate::audio::output_route(selected_output.as_deref());

        let dead_playback;
        let (output_vol, speaker_buffers, speaker_volumes, echo) = {
            let mut state = session.lock().map_err(|e| e.to_string())?;
            if state.audio.voice_state == VoiceState::Inactive {
                return Ok(());
            }
            let Some(ref mixer) = state.audio.mixer else {
                return Ok(());
            };
            let buffers = mixer.buffers();
            let output_vol = state
                .audio
                .output_volume_handle
                .clone()
                .unwrap_or_else(|| Arc::new(AtomicU32::new(state.audio.settings.output_volume.to_bits())));
            let speaker_volumes = state.audio.speaker_volumes.clone();
            dead_playback = match reopen {
                Reopen::Dead => state.audio.mixing_playback.take(),
                Reopen::Moved => {
                    let opened = state.audio.mixing_playback.as_ref().and_then(|pb| pb.opened_output());
                    if opened.zip(route).is_some_and(|(opened, route)| opened.is_on(&route)) {
                        return Ok(());
                    }
                    // ALSA lists a sound card several times but often plays
                    // only one stream on it, so the old one has to go first.
                    if cfg!(target_os = "linux") { state.audio.mixing_playback.take() } else { None }
                }
            };
            (output_vol, buffers, speaker_volumes, state.audio.echo.clone())
        };
        // Closing a stream can wait for its audio thread; do not hold up the
        // network loop, which needs the same lock for every voice packet.
        if let Some(mut dead) = dead_playback {
            let _ = dead.stop();
        }

        let recovered_buffers = Arc::clone(&speaker_buffers);
        let mut fresh_pb = PlatformAudioFactory::create_mixing_playback(
            selected_output.as_deref(),
            output_vol,
            speaker_buffers,
            speaker_volumes,
        )?;
        fresh_pb.set_echo_canceller(echo);
        fresh_pb
            .start()
            .map_err(|e| format!("Playback recovery start: {e}"))?;

        let (replaced, app) = {
            let mut state = session.lock().map_err(|e| e.to_string())?;
            // Opening the device happens without the lock, so voice may have
            // been stopped or restarted meanwhile.  Installing this stream then
            // would replace the new one with a stream that reads dead buffers.
            let still_current = state
                .audio
                .mixer
                .as_ref()
                .is_some_and(|mixer| Arc::ptr_eq(&mixer.buffers(), &recovered_buffers));
            if !still_current {
                drop(state);
                let _ = fresh_pb.stop();
                return Ok(());
            }
            let _ = state
                .audio
                .playback_restarts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (state.audio.mixing_playback.replace(fresh_pb), state.conn.tauri_app_handle.clone())
        };
        // Not `stop()`, which would empty the buffers the new stream plays from.
        drop(replaced);
        if let Some(app) = app {
            let _ = app.emit("audio-output-opened", ());
        }
        Ok(())
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct EffectiveCompression {
        bitrate_bps: i32,
        frame_size_ms: u32,
        use_cbr: bool,
        capped_by_server_bandwidth: bool,
        capped_by_packet_size: bool,
    }

    /// Compute the effective Opus bitrate, packet duration, and VBR/CBR mode
    /// bounded by both the server's `max_bandwidth` and Mumble's 1024-byte
    /// UDP/UDPTunnel packet limit.
    fn compute_effective_compression(
        bitrate_bps: i32,
        frame_size_ms: u32,
        max_bandwidth: Option<u32>,
    ) -> EffectiveCompression {
        const MIN_BITRATE: i32 = 8_000;
        const FRAME_STEPS: [u32; 4] = [10, 20, 40, 60];
        const OVERHEAD_BYTES: i32 = 40;

        let mut frame_ms = if FRAME_STEPS.contains(&frame_size_ms) {
            frame_size_ms
        } else {
            20
        };
        let mut out_bitrate = bitrate_bps.max(MIN_BITRATE);
        let mut capped_by_server_bandwidth = false;

        if let Some(max_bw) = max_bandwidth {
            let max_bw = max_bw as i32;
            let effective_max_bw = max_bw - max_bw / 20;
            loop {
                let packets_per_sec = 1000_u32.div_ceil(frame_ms) as i32;
                let allowed_bitrate = effective_max_bw - packets_per_sec * OVERHEAD_BYTES * 8;
                if out_bitrate <= allowed_bitrate {
                    break;
                }
                if allowed_bitrate >= MIN_BITRATE {
                    out_bitrate = allowed_bitrate;
                    capped_by_server_bandwidth = true;
                    break;
                }
                match FRAME_STEPS.iter().find(|&&f| f > frame_ms) {
                    Some(&next) => {
                        frame_ms = next;
                        capped_by_server_bandwidth = true;
                    }
                    None => {
                        out_bitrate = MIN_BITRATE;
                        capped_by_server_bandwidth = true;
                        break;
                    }
                }
            }
        }

        let packet_max_bps = (MAX_OPUS_PACKET_TARGET_BYTES as i32 * 8 * 1000) / frame_ms as i32;
        let mut capped_by_packet_size = false;
        if out_bitrate > packet_max_bps {
            out_bitrate = packet_max_bps;
            capped_by_packet_size = true;
        }

        EffectiveCompression {
            bitrate_bps: out_bitrate,
            frame_size_ms: frame_ms,
            use_cbr: capped_by_server_bandwidth || capped_by_packet_size,
            capped_by_server_bandwidth,
            capped_by_packet_size,
        }
    }

    /// Build a fresh [`OutboundPipeline`] from audio settings and live volume handle.
    pub(in crate::state) fn build_outbound_pipeline(
        audio_settings: &AudioSettings,
        input_vol: Arc<AtomicU32>,
        max_bandwidth: Option<u32>,
        echo: &Arc<crate::audio::EchoCanceller>,
    ) -> Result<OutboundPipeline, String> {
        /// Always capture and run DSP filters (AGC, denoiser, noise gate) on
        /// fixed 10 ms (480-sample) frames so 40/60 ms packets never distort DSP.
        const DSP_FRAME_SAMPLES: usize = 480;
        const DSP_FRAME_MS: u32 = 10;

        let eff = compute_effective_compression(
            audio_settings.bitrate_bps,
            audio_settings.frame_size_ms,
            max_bandwidth,
        );
        if eff.capped_by_server_bandwidth || eff.capped_by_packet_size {
            info!(
                "outbound compression adjusted (server_bw={:?}, pkt_cap={}): \
                 {} bps @ {} ms CBR={} (configured: {} bps @ {} ms)",
                max_bandwidth,
                eff.capped_by_packet_size,
                eff.bitrate_bps,
                eff.frame_size_ms,
                eff.use_cbr,
                audio_settings.bitrate_bps,
                audio_settings.frame_size_ms,
            );
        }
        let packet_samples = AudioSettings::frame_ms_to_samples(eff.frame_size_ms);

        let capture = PlatformAudioFactory::create_capture(
            audio_settings.selected_device.as_deref(),
            DSP_FRAME_SAMPLES,
            input_vol,
        )?;

        let application = if cfg!(target_os = "android") || eff.bitrate_bps < VOIP_BITRATE_THRESHOLD_BPS {
            OpusApplication::Voip
        } else {
            OpusApplication::Audio
        };
        let encoder_config = OpusEncoderConfig {
            bitrate: eff.bitrate_bps,
            frame_size: packet_samples,
            application,
            vbr: !eff.use_cbr,
            vbr_constraint: true,
            ..OpusEncoderConfig::default()
        };
        let encoder = OpusEncoder::new(encoder_config, AudioFormat::MONO_48KHZ_F32)
            .map_err(|e| format!("Encoder init: {e}"))?;

        let outbound_filters = build_outbound_filters(audio_settings, DSP_FRAME_MS, Some(echo));

        info!(
            "start_outbound_pipeline: filters={}, noise_suppression={}, threshold={:.5}, \
             dsp_ms={}, pkt_ms={}, bitrate={}, cbr={}",
            outbound_filters.len(),
            audio_settings.noise_suppression,
            audio_settings.vad_threshold,
            DSP_FRAME_MS,
            eff.frame_size_ms,
            eff.bitrate_bps,
            eff.use_cbr,
        );

        Ok(OutboundPipeline::new(
            capture,
            outbound_filters,
            Box::new(encoder),
        ))
    }

    /// Build the full outbound filter chain used by the live voice
    /// pipeline.  Shared by `start_outbound_pipeline` and the voice
    /// replay task so users hear *exactly* what is sent over the wire,
    /// gating, denoising, AGC and all.
    pub(super) fn build_outbound_filters(
        settings: &AudioSettings,
        dsp_frame_ms: u32,
        echo: Option<&Arc<crate::audio::EchoCanceller>>,
    ) -> FilterChain {
        let mut filters = FilterChain::new();
        #[cfg(not(target_os = "android"))]
        if let Some(echo) = echo.filter(|_| settings.echo_cancellation) {
            filters.push(Box::new(echo.filter()));
        }
        #[cfg(target_os = "android")]
        let _ = echo;
        if let Some(agc) = build_agc_filter(settings, dsp_frame_ms) {
            filters.push(Box::new(agc));
        }
        if settings.noise_suppression {
            let denoiser_config = DenoiserConfig {
                algorithm: settings.denoiser_algorithm,
                params: settings.denoiser_params.clone(),
                ..DenoiserConfig::default()
            };
            filters.push(Box::new(SpectralDenoiser::new(denoiser_config)));
        }
        // With push-to-talk the key decides what is sent.
        if settings.noise_gate_enabled() {
            let hold_scale = 20 / dsp_frame_ms.max(1);
            filters.push(Box::new(NoiseGate::new(NoiseGateConfig {
                open_threshold: settings.vad_threshold,
                close_threshold: settings.vad_threshold * settings.noise_gate_close_ratio,
                hold_frames: settings.hold_frames.saturating_mul(hold_scale.max(1)),
                ..NoiseGateConfig::default()
            })));
        }
        filters
    }

    /// Build the AGC filter used by the calibration paths.  Mirrors
    /// the configuration applied by `start_outbound_pipeline` so the
    /// calibrator sees the same post-gain signal the noise gate will.
    fn build_agc_filter(settings: &AudioSettings, dsp_frame_ms: u32) -> Option<AutomaticGainControl> {
        if !settings.auto_gain {
            return None;
        }
        let max_gain_linear = 10.0_f32.powf(settings.max_gain_db / 20.0);
        let (attack, release) = if dsp_frame_ms <= 10 {
            (0.08, 0.025)
        } else {
            (0.15, 0.05)
        };
        #[cfg(target_os = "android")]
        let agc_config = AgcConfig {
            max_gain: max_gain_linear.min(2.0),
            attack,
            release,
            ..AgcConfig::default()
        };
        #[cfg(not(target_os = "android"))]
        let agc_config = AgcConfig {
            max_gain: max_gain_linear,
            attack,
            release,
            ..AgcConfig::default()
        };
        Some(AutomaticGainControl::new(agc_config))
    }

    // Background task functions are in the `audio_tasks` sibling module
    // to keep this file's size manageable.
    use super::super::audio_tasks::{latency_ping_loop, mic_test_loop, outbound_audio_loop};

    #[cfg(test)]
    mod tests {
        use super::*;
        use mumble_protocol::audio::sample::AudioFormat;

        #[test]
        fn bandwidth_unknown_keeps_settings() {
            let eff = compute_effective_compression(128_000, 10, None);
            assert_eq!(eff.bitrate_bps, 128_000);
            assert_eq!(eff.frame_size_ms, 10);
            assert!(!eff.use_cbr);
        }

        #[test]
        fn bandwidth_generous_budget_keeps_settings() {
            let eff = compute_effective_compression(128_000, 10, Some(558_000));
            assert_eq!(eff.bitrate_bps, 128_000);
            assert_eq!(eff.frame_size_ms, 10);
            assert!(!eff.use_cbr);
        }

        #[test]
        fn bandwidth_legacy_default_clamps_bitrate_with_cbr() {
            // 72 kbit/s * 0.95 = 68.4 kbit/s; 100 pkt/s * 40B * 8 = 32 kbit/s -> 36.4 kbit/s.
            let eff = compute_effective_compression(128_000, 10, Some(72_000));
            assert_eq!(eff.frame_size_ms, 10);
            assert!((8_000..=36_400).contains(&eff.bitrate_bps), "got {}", eff.bitrate_bps);
            assert!(eff.bitrate_bps + 100 * 40 * 8 <= 72_000);
            assert!(eff.capped_by_server_bandwidth);
            assert!(eff.use_cbr);
        }

        #[test]
        fn bandwidth_tight_budget_grows_frame_size() {
            let eff = compute_effective_compression(72_000, 10, Some(16_000));
            assert!(eff.frame_size_ms > 20, "expected longer packets, got {} ms", eff.frame_size_ms);
            assert!(eff.bitrate_bps >= 8_000);
            assert!(eff.use_cbr);
        }

        #[test]
        fn bandwidth_absurd_budget_floors_at_min_bitrate() {
            let eff = compute_effective_compression(72_000, 20, Some(1_000));
            assert_eq!(eff.bitrate_bps, 8_000);
            assert_eq!(eff.frame_size_ms, 60);
            assert!(eff.use_cbr);
        }

        #[test]
        fn high_bitrate_40ms_and_60ms_cap_to_udp_packet_limit() {
            let eff40 = compute_effective_compression(320_000, 40, Some(558_000));
            assert_eq!(eff40.frame_size_ms, 40);
            assert!(eff40.bitrate_bps <= 184_000, "got {}", eff40.bitrate_bps);
            assert!(eff40.capped_by_packet_size);
            assert!(eff40.use_cbr);

            let eff60 = compute_effective_compression(320_000, 60, Some(558_000));
            assert_eq!(eff60.frame_size_ms, 60);
            assert!(eff60.bitrate_bps <= 122_666, "got {}", eff60.bitrate_bps);
            assert!(eff60.capped_by_packet_size);
            assert!(eff60.use_cbr);

            let ok60 = compute_effective_compression(72_000, 60, Some(558_000));
            assert_eq!(ok60.bitrate_bps, 72_000);
            assert!(!ok60.use_cbr);
        }

        #[tokio::test]
        async fn voice_transitions_wait_for_each_other() {
            async fn waits(transition: impl std::future::Future<Output = Result<(), String>>) -> bool {
                tokio::time::timeout(Duration::from_millis(20), transition).await.is_err()
            }
            let app = AppState::new();
            let running = app.voice_transition.lock().await;
            assert!(waits(app.enable_voice()).await);
            assert!(waits(app.enable_voice_muted()).await);
            assert!(waits(app.disable_voice()).await);
            assert!(waits(app.toggle_mute()).await);
            assert!(waits(app.toggle_deafen()).await);
            assert!(waits(app.push_to_talk_start()).await);
            assert!(waits(app.push_to_talk_end()).await);
            assert!(waits(app.restart_outbound()).await);
            drop(running);

            // A tap shorter than the time it takes to open the microphone.
            if let Ok(mut state) = app.inner.snapshot().lock() {
                state.audio.voice_state = VoiceState::Muted;
            }
            let (start, end) = tokio::join!(app.push_to_talk_start(), app.push_to_talk_end());
            assert_eq!((start, end), (Ok(()), Ok(())));
            assert_eq!(app.voice_state(), VoiceState::Muted, "the microphone must not stay open");
        }

        #[test]
        fn push_to_talk_is_not_gated() {
            let voice_activation = AudioSettings { auto_gain: false, ..Default::default() };
            let push_to_talk = AudioSettings { push_to_talk: true, ..voice_activation.clone() };
            // Denoiser and gate, or just the denoiser.
            assert_eq!(build_outbound_filters(&voice_activation, 10, None).len(), 2);
            assert_eq!(build_outbound_filters(&push_to_talk, 10, None).len(), 1);
            assert!(voice_activation.needs_pipeline_restart(&push_to_talk));
        }

        #[cfg(not(target_os = "android"))]
        #[test]
        fn echo_is_removed_unless_switched_off() {
            let echo = Arc::default();
            let on = AudioSettings::default();
            assert!(on.echo_cancellation, "nobody should have to find the switch first");
            let off = AudioSettings { echo_cancellation: false, ..on.clone() };
            assert!(off.needs_pipeline_restart(&on));
            let filters = |settings| build_outbound_filters(settings, 10, Some(&echo)).len();
            assert_eq!(filters(&on), filters(&off) + 1);
        }

        #[test]
        fn settings_saved_before_the_echo_switch_existed_have_it_on() -> Result<(), serde_json::Error> {
            let mut saved = serde_json::to_value(AudioSettings::default())?;
            let _ = saved.as_object_mut().and_then(|all| all.remove("echo_cancellation"));
            assert!(saved.get("echo_cancellation").is_none());
            assert!(serde_json::from_value::<AudioSettings>(saved.clone())?.echo_cancellation);
            saved["echo_cancellation"] = false.into();
            let switched_off = serde_json::from_value::<AudioSettings>(saved)?;
            assert!(!switched_off.echo_cancellation, "switched off stays off");
            Ok(())
        }

        #[test]
        #[ignore = "requires audio hardware - run with --ignored"]
        fn create_capture_returns_correct_format() {
            let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let Ok(capture) = PlatformAudioFactory::create_capture(None, 960, vol) else {
                eprintln!("Skipping: no audio input device available");
                return;
            };
            assert_eq!(capture.format(), AudioFormat::MONO_48KHZ_F32);
        }

        #[test]
        #[ignore = "requires audio hardware - run with --ignored"]
        fn factory_capture_is_compatible_with_pipeline() {
            use mumble_protocol::audio::filter::FilterChain;
            use mumble_protocol::audio::pipeline::OutboundPipeline;

            let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let Ok(capture) = PlatformAudioFactory::create_capture(None, 960, vol) else { return };

            let Ok(encoder) = OpusEncoder::new(
                OpusEncoderConfig::default(),
                AudioFormat::MONO_48KHZ_F32,
            ) else {
                return;
            };

            let _pipeline = OutboundPipeline::new(
                capture,
                FilterChain::new(),
                Box::new(encoder),
            );
        }

        #[test]
        #[ignore = "requires audio hardware - run with --ignored"]
        fn factory_mixing_playback_can_be_started() {
            let vol = Arc::new(AtomicU32::new(1.0_f32.to_bits()));
            let bufs: SpeakerBuffers = Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            );
            let sv: mumble_protocol::audio::mixer::SpeakerVolumes = Default::default();
            let Ok(mut playback) = PlatformAudioFactory::create_mixing_playback(None, vol, bufs, sv)
            else {
                eprintln!("Skipping: no audio output device available");
                return;
            };
            if playback.start().is_err() {
                eprintln!("Skipping: audio output device found but stream could not start");
                return;
            }
            assert!(playback.stop().is_ok());
        }
    }
}

pub(super) use voice_pipeline::{build_outbound_pipeline, recover_inbound_playback, Reopen};
