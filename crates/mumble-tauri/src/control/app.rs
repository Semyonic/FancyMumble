//! Connects the control channel to the running app: requests call
//! `AppState`, `connect` and `disconnect` go through the UI's own flows,
//! and selected Tauri events are forwarded to subscribed clients.

use std::collections::HashSet;
use std::os::unix::net::UnixListener;
use std::sync::Arc;

use serde_json::{json, Value};
use tauri::{Emitter, Listener, Manager};
use tracing::warn;

use super::protocol::{
    deaf_step, event_line, mute_step, saved_servers, Request, ServerSummary, VoiceStep,
    PROTOCOL_VERSION,
};
use super::server::{serve, Handler, Subscribers};
use crate::state::{AppState, ConnectionStatus};

/// Tauri events forwarded to subscribed control clients.
const FORWARDED_EVENTS: [&str; 8] = [
    "server-connected",
    "server-disconnected",
    "connection-rejected",
    "status-changed",
    "voice-state-changed",
    "user-talking",
    "state-changed",
    "current-channel-changed",
];

/// The UI runs its own connect flow (password, identity, voice) on this event.
const DECK_CONNECT_EVENT: &str = "deck-connect";

/// The UI runs its own disconnect flow on this event, so its auto-reconnect
/// treats the disconnect as manual.
const DECK_DISCONNECT_EVENT: &str = "deck-disconnect";

/// Runs a legacy action word (`mute`, `deafen`, `disconnect`).
pub(crate) type LegacyFn = fn(&tauri::AppHandle, &str);

/// Serve the control protocol on `listener` and forward app events.
pub(crate) fn start(app: tauri::AppHandle, listener: UnixListener, legacy: LegacyFn) {
    let subs = Subscribers::new();
    for name in FORWARDED_EVENTS {
        let subs = subs.clone();
        let _ = app.listen(name, move |event| {
            subs.broadcast(&event_line(name, event.payload()));
        });
    }
    let handler = Arc::new(AppHandler { app, legacy });
    if let Err(e) = serve(listener, handler, subs) {
        warn!("control: failed to start: {e}");
    }
}

struct AppHandler {
    app: tauri::AppHandle,
    legacy: LegacyFn,
}

impl Handler for AppHandler {
    fn legacy(&self, word: &str) {
        (self.legacy)(&self.app, word);
    }

    fn request(&self, req: Request) -> Result<Value, String> {
        let state = self.app.state::<AppState>();
        match req {
            Request::Hello => Ok(json!({
                "protocol": PROTOCOL_VERSION,
                "app_version": self.app.package_info().version.to_string(),
                "background": crate::platform::background_mode(),
            })),
            Request::Snapshot => Ok(snapshot(&state)),
            Request::Subscribe => Ok(json!({})),
            Request::ListServers => Ok(json!(self.servers())),
            Request::Connect { server_id } => self.connect(&server_id),
            Request::Disconnect => self.dispatch(DECK_DISCONNECT_EVENT, json!({})),
            Request::SetSelfMute { muted } => {
                run_step(&state, mute_step(state.voice_state(), muted))
            }
            Request::SetSelfDeaf { deafened } => {
                run_step(&state, deaf_step(state.voice_state(), deafened))
            }
            Request::JoinChannel { channel_id } => block(state.join_channel(channel_id, None)),
        }
    }
}

impl AppHandler {
    /// Saved servers from the UI store file in the app data dir.
    fn servers(&self) -> Vec<ServerSummary> {
        let Ok(dir) = self.app.path().app_data_dir() else {
            return Vec::new();
        };
        std::fs::read_to_string(dir.join("servers.json"))
            .map(|text| saved_servers(&text))
            .unwrap_or_default()
    }

    fn connect(&self, server_id: &str) -> Result<Value, String> {
        if !self.servers().iter().any(|s| s.id == server_id) {
            return Err(format!("unknown server id: {server_id}"));
        }
        self.dispatch(DECK_CONNECT_EVENT, json!({ "serverId": server_id }))
    }

    /// Hand a request to the UI's own flow through a Tauri event.
    fn dispatch(&self, event: &str, payload: Value) -> Result<Value, String> {
        self.app.emit(event, payload).map_err(|e| e.to_string())?;
        Ok(json!({ "dispatched": true }))
    }
}

/// Run an app future from a control connection thread (not a runtime thread).
fn block<F>(fut: F) -> Result<Value, String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    tauri::async_runtime::block_on(fut).map(|()| json!({}))
}

fn run_step(state: &AppState, step: VoiceStep) -> Result<Value, String> {
    let _ = match step {
        VoiceStep::Nothing => json!({}),
        VoiceStep::ToggleMute => block(state.toggle_mute())?,
        VoiceStep::ToggleDeafen => block(state.toggle_deafen())?,
        VoiceStep::EnableVoice => block(state.enable_voice())?,
    };
    Ok(json!({ "voice": state.voice_state() }))
}

/// Everything the panel shows, for the active server.
fn snapshot(state: &AppState) -> Value {
    let status = state.status();
    let talking: HashSet<u32> = state.talking_sessions().into_iter().collect();
    let server = (status != ConnectionStatus::Disconnected).then(|| {
        let info = state.server_info();
        json!({ "host": info.host, "port": info.port })
    });
    let channels: Vec<Value> = state
        .channels()
        .into_iter()
        .map(|c| json!({ "id": c.id, "parent_id": c.parent_id, "name": c.name, "position": c.position }))
        .collect();
    let users: Vec<Value> = state
        .users()
        .into_iter()
        .map(|u| {
            json!({
                "session": u.session,
                "name": u.name,
                "channel_id": u.channel_id,
                "self_mute": u.self_mute,
                "self_deaf": u.self_deaf,
                "mute": u.mute,
                "deaf": u.deaf,
                "talking": talking.contains(&u.session),
            })
        })
        .collect();
    json!({
        "status": status,
        "server": server,
        "voice": state.voice_state(),
        "own_session": state.get_own_session(),
        "current_channel": state.current_channel(),
        "channels": channels,
        "users": users,
    })
}
