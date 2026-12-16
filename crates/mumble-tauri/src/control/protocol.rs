//! Control protocol: one JSON object per line. A request is
//! `{"id": 7, "cmd": "join_channel", "args": {"channel_id": 12}}`, a reply
//! `{"id": 7, "ok": true, "result": {...}}` or `{"id": 7, "ok": false,
//! "error": "..."}`, an event `{"event": "user-talking", "data": [3, true]}`.
//! A line that does not start with `{` is a legacy action word (`mute`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::state::VoiceState;

/// Bumped when a command or reply changes shape.
pub const PROTOCOL_VERSION: u32 = 1;

/// A command from a control client.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum Request {
    Hello,
    Snapshot,
    Subscribe,
    ListServers,
    Connect { server_id: String },
    Disconnect,
    SetSelfMute { muted: bool },
    SetSelfDeaf { deafened: bool },
    JoinChannel { channel_id: u32 },
}

/// What the first (or any later) line of a connection holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// A bare action word, as written by `--action`.
    Legacy(String),
    Request { id: Option<u64>, req: Request },
    Invalid { id: Option<u64>, error: String },
}

/// Classify and parse one line.
pub fn parse_line(line: &str) -> Incoming {
    let text = line.trim();
    if !text.starts_with('{') {
        return Incoming::Legacy(text.to_string());
    }
    let mut value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Incoming::Invalid { id: None, error: format!("bad json: {e}") },
    };
    let id = value.get("id").and_then(Value::as_u64);
    if let Some(obj) = value.as_object_mut() {
        let _ = obj.remove("id");
    }
    match serde_json::from_value::<Request>(value) {
        Ok(req) => Incoming::Request { id, req },
        Err(e) => Incoming::Invalid { id, error: format!("bad request: {e}") },
    }
}

fn to_line(value: &Value) -> String {
    let mut line = value.to_string();
    line.push('\n');
    line
}

/// Successful reply line.
pub fn ok_line(id: Option<u64>, result: Value) -> String {
    to_line(&json!({ "id": id, "ok": true, "result": result }))
}

/// Error reply line.
pub fn err_line(id: Option<u64>, error: &str) -> String {
    to_line(&json!({ "id": id, "ok": false, "error": error }))
}

/// Event line. `raw_payload` is the JSON text of a Tauri event payload;
/// empty or invalid JSON becomes `null`. Output is always a single line.
pub fn event_line(event: &str, raw_payload: &str) -> String {
    let data = serde_json::from_str::<Value>(raw_payload).unwrap_or(Value::Null);
    format!("{{\"event\":{},\"data\":{}}}\n", Value::from(event), data)
}

/// The existing voice call that moves the voice state toward a wanted
/// mute or deafen state. The app only has toggles, so `set_*` commands map
/// onto them here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceStep {
    Nothing,
    ToggleMute,
    ToggleDeafen,
    EnableVoice,
}

/// Step for `set_self_mute`. `Inactive` (deafened, or voice never enabled)
/// already sends nothing; unmuting it enables voice.
pub fn mute_step(state: VoiceState, muted: bool) -> VoiceStep {
    match (state, muted) {
        (VoiceState::Active, true) | (VoiceState::Muted, false) => VoiceStep::ToggleMute,
        (VoiceState::Inactive, false) => VoiceStep::EnableVoice,
        _ => VoiceStep::Nothing,
    }
}

/// Step for `set_self_deaf`. Undeafening uses the app's own toggle, which
/// leaves the microphone muted.
pub fn deaf_step(state: VoiceState, deafened: bool) -> VoiceStep {
    match (state, deafened) {
        (VoiceState::Active | VoiceState::Muted, true) | (VoiceState::Inactive, false) => {
            VoiceStep::ToggleDeafen
        }
        _ => VoiceStep::Nothing,
    }
}

/// A saved server as the plugin sees it (no password, no certificate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSummary {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
}

/// Saved servers from the UI's `servers.json` store file (key `servers`).
/// A missing or malformed file gives an empty list; bad entries are skipped.
pub fn saved_servers(store_json: &str) -> Vec<ServerSummary> {
    let Ok(Value::Object(mut root)) = serde_json::from_str::<Value>(store_json) else {
        return Vec::new();
    };
    let Some(Value::Array(entries)) = root.remove("servers") else {
        return Vec::new();
    };
    entries.into_iter().filter_map(|e| serde_json::from_value(e).ok()).collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unwrap is acceptable in test code")]
mod tests {
    use super::*;
    use crate::state::VoiceState;
    use serde_json::json;

    #[test]
    fn parse_line_legacy_word() {
        assert_eq!(parse_line("mute"), Incoming::Legacy("mute".into()));
        assert_eq!(parse_line("  deafen \n"), Incoming::Legacy("deafen".into()));
    }

    #[test]
    fn parse_line_json_request_with_args() {
        assert_eq!(
            parse_line(r#"{"id":7,"cmd":"join_channel","args":{"channel_id":12}}"#),
            Incoming::Request { id: Some(7), req: Request::JoinChannel { channel_id: 12 } }
        );
    }

    #[test]
    fn parse_line_json_request_without_args() {
        assert_eq!(
            parse_line(r#"{"id":1,"cmd":"hello"}"#),
            Incoming::Request { id: Some(1), req: Request::Hello }
        );
        assert_eq!(
            parse_line(r#"{"cmd":"snapshot"}"#),
            Incoming::Request { id: None, req: Request::Snapshot }
        );
    }

    #[test]
    fn parse_line_all_other_commands() {
        let cases = [
            (r#"{"cmd":"subscribe"}"#, Request::Subscribe),
            (r#"{"cmd":"list_servers"}"#, Request::ListServers),
            (r#"{"cmd":"connect","args":{"server_id":"abc"}}"#, Request::Connect { server_id: "abc".into() }),
            (r#"{"cmd":"disconnect"}"#, Request::Disconnect),
            (r#"{"cmd":"set_self_mute","args":{"muted":true}}"#, Request::SetSelfMute { muted: true }),
            (r#"{"cmd":"set_self_deaf","args":{"deafened":false}}"#, Request::SetSelfDeaf { deafened: false }),
        ];
        for (line, want) in cases {
            assert_eq!(parse_line(line), Incoming::Request { id: None, req: want }, "{line}");
        }
    }

    #[test]
    fn parse_line_unknown_command_keeps_id() {
        match parse_line(r#"{"id":9,"cmd":"explode"}"#) {
            Incoming::Invalid { id, .. } => assert_eq!(id, Some(9)),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn parse_line_bad_json_is_invalid() {
        assert!(matches!(parse_line("{not json"), Incoming::Invalid { id: None, .. }));
    }

    #[test]
    fn ok_line_format() {
        assert_eq!(ok_line(Some(7), json!({})), "{\"id\":7,\"ok\":true,\"result\":{}}\n");
    }

    #[test]
    fn err_line_format() {
        let line = err_line(Some(3), "nope");
        assert!(line.ends_with('\n'));
        let v: Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(v, json!({"id": 3, "ok": false, "error": "nope"}));
    }

    #[test]
    fn event_line_embeds_payload() {
        assert_eq!(
            event_line("user-talking", "[3,true]"),
            "{\"event\":\"user-talking\",\"data\":[3,true]}\n"
        );
        assert_eq!(event_line("server-connected", ""), "{\"event\":\"server-connected\",\"data\":null}\n");
        assert_eq!(event_line("x", "{broken"), "{\"event\":\"x\",\"data\":null}\n");
        assert!(!event_line("x", "{\n\"a\": 1\n}").trim_end().contains('\n'));
    }

    #[test]
    fn mute_step_table() {
        use VoiceStep::*;
        assert_eq!(mute_step(VoiceState::Active, true), ToggleMute);
        assert_eq!(mute_step(VoiceState::Muted, true), Nothing);
        assert_eq!(mute_step(VoiceState::Inactive, true), Nothing);
        assert_eq!(mute_step(VoiceState::Active, false), Nothing);
        assert_eq!(mute_step(VoiceState::Muted, false), ToggleMute);
        assert_eq!(mute_step(VoiceState::Inactive, false), EnableVoice);
    }

    #[test]
    fn deaf_step_table() {
        use VoiceStep::*;
        assert_eq!(deaf_step(VoiceState::Active, true), ToggleDeafen);
        assert_eq!(deaf_step(VoiceState::Muted, true), ToggleDeafen);
        assert_eq!(deaf_step(VoiceState::Inactive, true), Nothing);
        assert_eq!(deaf_step(VoiceState::Inactive, false), ToggleDeafen);
        assert_eq!(deaf_step(VoiceState::Active, false), Nothing);
        assert_eq!(deaf_step(VoiceState::Muted, false), Nothing);
    }

    #[test]
    fn saved_servers_reads_store_file() {
        let json = r#"{"servers":[{"id":"a","label":"Home","host":"h","port":64738,"username":"u","cert_label":null},{"id":"bad"}]}"#;
        assert_eq!(
            saved_servers(json),
            vec![ServerSummary {
                id: "a".into(),
                label: "Home".into(),
                host: "h".into(),
                port: 64738,
                username: "u".into(),
            }]
        );
    }

    #[test]
    fn saved_servers_missing_or_malformed_is_empty() {
        assert!(saved_servers("{}").is_empty());
        assert!(saved_servers("not json").is_empty());
        assert!(saved_servers(r#"{"servers":"x"}"#).is_empty());
    }

    #[test]
    fn protocol_version_is_one() {
        assert_eq!(PROTOCOL_VERSION, 1);
    }
}
