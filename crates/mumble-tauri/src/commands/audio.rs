//! Audio device enumeration, audio settings, voice toggles, mic test,
//! latency test and recording.

use crate::audio;
use crate::state::types::AudioDevices;
use crate::state::{self, AppState, AudioSettings, VoiceState};

/// List the connected microphones and speakers.
///
/// Cheap while nothing was plugged in or out, so the UI can poll it.
/// `refresh` describes every device again.  Empty on Android, which picks
/// the device itself.
#[tauri::command]
pub(crate) async fn get_audio_devices(refresh: bool) -> Result<AudioDevices, String> {
    // A sync command would freeze the window: it runs on the main thread, and
    // describing the devices can take half a second.
    tokio::task::spawn_blocking(move || list_audio_devices(refresh))
        .await
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
fn list_audio_devices(refresh: bool) -> AudioDevices {
    use audio::devices::{list, Direction};

    let describe = |direction, refresh| {
        list(direction, refresh)
            .into_iter()
            .map(|(info, is_default)| state::AudioDevice {
                name: info.name,
                short_name: info.short_name,
                is_default,
            })
            .collect()
    };
    AudioDevices {
        inputs: describe(Direction::Input, refresh),
        outputs: describe(Direction::Output, false),
    }
}

#[cfg(target_os = "android")]
fn list_audio_devices(_refresh: bool) -> AudioDevices {
    AudioDevices::default()
}

/// Get current audio settings.
#[tauri::command]
pub(crate) fn get_audio_settings(state: tauri::State<'_, AppState>) -> AudioSettings {
    state.audio_settings()
}

/// List the tunable knobs the given denoiser algorithm exposes.
///
/// The UI uses this to render dynamic sliders in advanced/expert
/// mode without hard-coding the knob list per algorithm.
#[tauri::command]
pub(crate) fn get_denoiser_param_specs(
    algorithm: mumble_protocol::audio::filter::denoiser::NoiseSuppressionAlgorithm,
) -> Vec<mumble_protocol::audio::filter::denoiser::DenoiserParamSpec> {
    mumble_protocol::audio::filter::denoiser::algorithm_param_specs(algorithm).to_vec()
}

/// List the noise-suppression algorithms whose backends are actually
/// compiled into this build.
#[tauri::command]
pub(crate) fn get_available_denoiser_algorithms()
 -> Vec<mumble_protocol::audio::filter::denoiser::NoiseSuppressionAlgorithm>
{
    mumble_protocol::audio::filter::denoiser::NoiseSuppressionAlgorithm::available()
}

/// Update audio settings.
///
/// If any pipeline-relevant setting changes while voice is active, the
/// capture/playback pipelines are automatically restarted as needed.
#[tauri::command]
pub(crate) async fn set_audio_settings(
    state: tauri::State<'_, AppState>,
    settings: AudioSettings,
) -> Result<(), String> {
    let force_tcp = settings.force_tcp_audio;
    let mic_changed = state.audio_settings().selected_device != settings.selected_device;
    let (needs_outbound, needs_inbound, force_tcp_changed) = state
        .set_audio_settings(settings)
        .unwrap_or((false, false, false));

    if force_tcp_changed {
        state.set_force_tcp(force_tcp);
    }
    // One broken device must not keep the others from changing.
    let mic_test = if mic_changed { state.restart_mic_test() } else { Ok(()) };
    let outbound = if needs_outbound { state.restart_outbound().await } else { Ok(()) };
    let inbound = if needs_inbound { state.restart_inbound().await } else { Ok(()) };
    outbound.and(inbound).and(mic_test)
}

/// Switch the desktop audio backend at runtime.
///
/// `true` selects the rodio backend (default), `false` selects the
/// legacy cpal backend. Takes effect on the next voice toggle.
#[tauri::command]
pub(crate) fn set_audio_backend(use_rodio: bool) {
    audio::set_use_rodio_backend(use_rodio);
}

/// Returns `true` if the rodio backend is selected, `false` for legacy cpal.
#[tauri::command]
pub(crate) fn get_audio_backend() -> bool {
    audio::is_rodio_backend()
}

/// Get the current voice state.
#[tauri::command]
pub(crate) fn get_voice_state(state: tauri::State<'_, AppState>) -> VoiceState {
    state.voice_state()
}

/// Get the latest outbound (TX) audio health snapshot.
#[tauri::command]
pub(crate) fn get_tx_audio_health(
    state: tauri::State<'_, AppState>,
) -> state::types::TxAudioHealthPayload {
    state.tx_audio_health()
}

/// Restart the outbound microphone capture pipeline while voice is active.
///
/// Must stay `async`: Tauri runs sync commands on the main thread, outside the
/// Tokio runtime, where the `tokio::spawn` in the pipeline start would panic.
#[tauri::command]
pub(crate) async fn restart_outbound_audio(state: tauri::State<'_, AppState>) -> Result<(), String> {
    if state.voice_state() != VoiceState::Active {
        return Err("Voice is not active".into());
    }
    state.restart_outbound().await
}

/// Trigger an immediate TCP Ping to refresh server UDP receipt statistics.
#[tauri::command]
pub(crate) async fn probe_tx_health(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.probe_tx_health().await
}

/// Enable voice calling for the current channel.
/// Sends unmute/undeaf to the server.
#[tauri::command]
pub(crate) async fn enable_voice(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.enable_voice().await
}

/// Enable voice calling directly in the muted state (undeaf + mute, inbound
/// only). Used by the reconnect voice-restore so the muted state is established
/// in one atomic step instead of `enable_voice` then `toggle_mute`, which can
/// race on a reconnect and leave the user unmuted.
#[tauri::command]
pub(crate) async fn enable_voice_muted(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.enable_voice_muted().await
}

/// Disable voice calling (go back to deaf+muted).
#[tauri::command]
pub(crate) async fn disable_voice(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.disable_voice().await
}

/// Toggle mute (mic on/off, still hearing).
#[tauri::command]
pub(crate) async fn toggle_mute(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.toggle_mute().await
}

/// Toggle deafen (all audio on/off).
#[tauri::command]
pub(crate) async fn toggle_deafen(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.toggle_deafen().await
}

/// Activate mic for push-to-talk (key pressed).
#[tauri::command]
pub(crate) async fn push_to_talk_start(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.push_to_talk_start().await
}

/// Deactivate mic for push-to-talk (key released).
#[tauri::command]
pub(crate) async fn push_to_talk_end(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.push_to_talk_end().await
}

/// Activate mic for voice priority override (key pressed).
///
/// Behaves identically to push-to-talk for now; voice-target routing
/// will be added in a future iteration.
#[tauri::command]
pub(crate) async fn voice_priority_start(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.push_to_talk_start().await
}

/// Deactivate mic for voice priority override (key released).
#[tauri::command]
pub(crate) async fn voice_priority_end(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.push_to_talk_end().await
}

/// Set the local playback volume for a specific remote user.
///
/// `volume` is a multiplier (0.0 = muted, 1.0 = normal, 2.0 = 200%).
#[tauri::command]
pub(crate) fn set_user_volume(state: tauri::State<'_, AppState>, session: u32, volume: f32) {
    state.set_user_volume(session, volume);
}

/// Start monitoring the microphone and emitting amplitude events.
///
/// `async`, because opening a Bluetooth microphone on the main thread would
/// freeze the window for seconds.
#[tauri::command]
pub(crate) async fn start_mic_test(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.start_mic_test().inspect_err(|_| state.stop_mic_test())
}

/// Stop monitoring the microphone.
#[tauri::command]
pub(crate) fn stop_mic_test(state: tauri::State<'_, AppState>) {
    state.stop_mic_test();
}

/// Calibrate the voice activation threshold by measuring the ambient
/// noise floor for ~2 seconds (with AGC applied).  Returns the new threshold.
#[tauri::command]
pub(crate) async fn calibrate_voice_threshold(state: tauri::State<'_, AppState>) -> Result<f32, String> {
    state.calibrate_voice_threshold().await
}

/// Begin a voice replay session: record up to ~20 s of microphone
/// audio through the live outbound filter chain, then play it back
/// through the output device.
///
/// Lifecycle events are emitted on `voice-replay-state`.
#[tauri::command]
pub(crate) fn start_voice_replay(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.start_voice_replay()
}

/// Advance the voice replay state machine - stops recording (which
/// auto-transitions into playback), or stops playback entirely.
#[tauri::command]
pub(crate) fn stop_voice_replay(state: tauri::State<'_, AppState>) {
    state.stop_voice_replay();
}

/// Start periodic TCP pings for live latency measurement.
#[tauri::command]
pub(crate) fn start_latency_test(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.start_latency_test()
}

/// Stop the latency test.
#[tauri::command]
pub(crate) fn stop_latency_test(state: tauri::State<'_, AppState>) {
    state.stop_latency_test();
}

/// Start recording inbound audio to a file.
#[tauri::command]
pub(crate) fn start_recording(
    state: tauri::State<'_, AppState>,
    directory: String,
    filename: String,
    format: state::recording::RecordingFormat,
) -> Result<String, String> {
    state.start_recording(directory, filename, format)
}

/// Stop the current recording and finalize the file.
#[tauri::command]
pub(crate) fn stop_recording(state: tauri::State<'_, AppState>) -> Result<String, String> {
    state.stop_recording()
}

/// Get the current recording state.
#[tauri::command]
pub(crate) fn get_recording_state(state: tauri::State<'_, AppState>) -> state::recording::RecordingState {
    state.recording_state()
}
