# Steam Deck v1 (fast route) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Decky plugin that starts FancyMumble in the background in Game Mode and lets the owner connect, mute, deafen and switch channels from the Quick Access Menu, with voice activation.

**Architecture:** The existing GUI build runs as a systemd user service with a new `--background` flag (window never shown, no focus stealing). The existing Unix action socket gains an NDJSON control protocol next to the legacy bare-word actions. `connect` is handed to the UI's own connect flow through a Tauri event. A Decky plugin (Python bridge + `@decky/ui` panel) talks to the socket.

**Tech Stack:** Rust (Tauri 2, serde_json, std Unix sockets), React/TypeScript UI (vitest), Decky plugin template b75c4e9 (`@decky/api`, `@decky/ui`, Python asyncio), GitHub Actions on the fork.

**Spec:** `docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md` (section 6.9 is v1; 6.4 framing; 6.5 unit; 8.1 S2 and S5 facts).

## Global Constraints

- Fork only (`fork` remote, Semyonic/FancyMumble), branch `feat/steam-deck-voice`; no resets, no force pushes; untracked strays (`indow_cornersp`, `ith_subjectp`) untouched.
- Without `--background` the app behaves exactly as today on every platform.
- Socket path stays `$XDG_RUNTIME_DIR/com.fancymumble.app.sock`; mode 0600; no network listener.
- Legacy actions (`mute`, `deafen`, `disconnect`, written without newline then EOF by `--action`) keep working.
- The bridge's subprocesses drop `LD_LIBRARY_PATH` and set `XDG_RUNTIME_DIR=/run/user/<uid>` and `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus` (S5).
- The unit runs `<AppImage> --background` with `Environment=DISPLAY=:0` (S2 unit route).
- On the Deck: files only under `/home/deck`; sudo only in the owner's own terminal; no `steamos-readonly disable`.
- No secrets in logs or replies; `passwords.json` is read only by the UI, never by Rust or the plugin.

## Review Focus

1. A subscribed JSON client that disconnects: its subscriber entry is dropped on the next failed write; other clients and the app keep running.
2. The plugin loads while the service is stopped or the socket is missing: the panel shows the service as off, nothing spins (reconnect waits at least 2 s).
3. `servers.json` missing (fresh install): `list_servers` returns an empty list, not an error.
4. The GUI is already running (Steam shortcut) when the service starts: a second instance takes the socket (known v1 limitation, `desktop.rs:283`); the panel talks to whichever instance owns it.
5. Switching to Desktop Mode with the service running: the X display goes away; record on the device what systemd does (v1 limitation, 6.9).

---

### Task 1: `--background` flag and its gates

**Files:**
- Modify: `crates/mumble-tauri/src/platform/mod.rs` (new `background_mode()`, `has_background_flag()`; gate `install_desktop_entry` in the Linux `setup`)
- Modify: `crates/mumble-tauri/src/updater/mod.rs:40-44` (skip `spawn_startup_check` in background)
- Modify: `crates/mumble-tauri/src/updater/window.rs:18` (early return in background)
- Modify: `crates/mumble-tauri/src/state/event_handler.rs:66` (`send_notification_with_icon` returns early in background)
- Modify: `crates/mumble-tauri/src/platform/linux/desktop.rs:335-336` (no `set_focus` in background)

**Interfaces:**
- Produces: `pub fn crate::platform::background_mode() -> bool` (Linux: cached `--background` in argv; other OS: false); `pub(crate) fn has_background_flag<I: IntoIterator<Item = String>>(args: I) -> bool`.

- [ ] **Step 1: Failing test** in `platform/mod.rs` `#[cfg(test)]`: `has_background_flag(["app","--background"])` is true; `["app","--action","mute"]` and `["app"]` are false.
- [ ] **Step 2:** `cargo test -p mumble-tauri --lib has_background_flag` → FAIL (not defined).
- [ ] **Step 3:** Implement both functions and the five gates.
- [ ] **Step 4:** Same command → PASS; `cargo check -p mumble-tauri` clean.
- [ ] **Step 5:** Commit `feat(deck): add --background launch flag`.

### Task 2: Control protocol (pure)

**Files:**
- Create: `crates/mumble-tauri/src/control/mod.rs` (`#[cfg(unix)]` from `lib.rs`), `crates/mumble-tauri/src/control/protocol.rs`

**Interfaces:**
- Produces:
  - `enum Incoming { Legacy(String), Request { id: Option<u64>, req: Request }, Invalid { id: Option<u64>, error: String } }`; `fn parse_line(line: &str) -> Incoming` (first non-space char `{` means JSON, else the trimmed word is `Legacy`).
  - `enum Request { Hello, Snapshot, Subscribe, ListServers, Connect { server_id: String }, Disconnect, SetSelfMute { muted: bool }, SetSelfDeaf { deafened: bool }, JoinChannel { channel_id: u32 } }`.
  - `fn ok_line(id: Option<u64>, result: serde_json::Value) -> String`, `fn err_line(id: Option<u64>, error: &str) -> String`, `fn event_line(event: &str, raw_payload: &str) -> String` (raw payload is JSON text; empty or invalid becomes `null`). Every line ends with `\n`.
  - `enum VoiceStep { Nothing, ToggleMute, ToggleDeafen, EnableVoice }`; `fn mute_step(state: VoiceState, muted: bool) -> VoiceStep` (Active+true→ToggleMute, Muted+false→ToggleMute, Inactive+false→EnableVoice, else Nothing); `fn deaf_step(state: VoiceState, deafened: bool) -> VoiceStep` (Active|Muted+true→ToggleDeafen, Inactive+false→ToggleDeafen, else Nothing).
  - `struct ServerSummary { id, label, host, port: u16, username }` (Serialize); `fn saved_servers(store_json: &str) -> Vec<ServerSummary>` (key `servers`; missing or malformed gives empty).
  - `const PROTOCOL_VERSION: u32 = 1`.

- [ ] **Step 1: Failing tests** in `protocol.rs`: `parse_line("mute")` is `Legacy("mute")`; `parse_line(r#"{"id":7,"cmd":"join_channel","args":{"channel_id":12}}"#)` is `Request{id:Some(7), JoinChannel{channel_id:12}}`; unknown cmd gives `Invalid` with the id kept; `ok_line(Some(7), json!({}))` equals `{"id":7,"ok":true,"result":{}}\n`; `err_line` has `"ok":false`; `event_line("user-talking","[3,true]")` equals `{"event":"user-talking","data":[3,true]}\n`; the `mute_step`/`deaf_step` tables above; `saved_servers` on `{"servers":[{"id":"a","label":"Home","host":"h","port":64738,"username":"u","cert_label":null}]}` gives one entry and on `{}` gives none.
- [ ] **Step 2:** `cargo test -p mumble-tauri --lib control::protocol` → FAIL.
- [ ] **Step 3:** Implement with serde (`#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]` on `Request` is acceptable).
- [ ] **Step 4:** Same command → PASS.
- [ ] **Step 5:** Commit `feat(deck): add control protocol`.

### Task 3: Control server (socket plumbing)

**Files:**
- Create: `crates/mumble-tauri/src/control/server.rs`

**Interfaces:**
- Consumes: Task 2.
- Produces: `trait Handler: Send + Sync + 'static { fn legacy(&self, word: &str); fn request(&self, req: Request) -> Result<serde_json::Value, String>; }`; `struct Subscribers` (`Clone`, `fn broadcast(&self, line: &str)` drops writers that fail); `fn serve(listener: UnixListener, handler: Arc<dyn Handler>, subs: Subscribers)` (accept loop on a named thread, one thread per connection; first line legacy means call `legacy` and close; JSON means a session until EOF; `Subscribe` registers the connection's writer and answers `ok`).

- [ ] **Step 1: Failing tests** with a fake handler on a socket in a temp dir: legacy `mute` without newline then shutdown reaches `legacy("mute")`; a JSON `hello` gets its `id` back with `ok:true`; after `subscribe`, `subs.broadcast(...)` reaches the client; a client that closed does not break a later broadcast to a live one.
- [ ] **Step 2:** `cargo test -p mumble-tauri --lib control::server` → FAIL.
- [ ] **Step 3:** Implement (`BufReader::read_line`; writers as `Arc<Mutex<UnixStream>>` shared by replies and events).
- [ ] **Step 4:** Same command → PASS.
- [ ] **Step 5:** Commit `feat(deck): add control socket server`.

### Task 4: Wire the server into the app

**Files:**
- Create: `crates/mumble-tauri/src/control/app.rs` (`AppHandler`, event forwarding, `start`)
- Modify: `crates/mumble-tauri/src/state/query.rs` (add `pub fn talking_sessions(&self) -> Vec<u32>`)
- Modify: `crates/mumble-tauri/src/platform/linux/desktop.rs:279-305` (`start_action_listener` binds, sets 0600, calls `control::app::start`; legacy words map through `QuickAction::from_str` to `dispatch_action`)

**Interfaces:**
- Produces: `pub fn control::app::start(app: tauri::AppHandle, listener: UnixListener, legacy: fn(&tauri::AppHandle, &str))`. Snapshot JSON: `{status, server:{host,port}|null, voice, own_session, current_channel, channels:[{id,parent_id,name}], users:[{session,name,channel_id,self_mute,self_deaf,mute,deaf,talking}]}`. `connect` checks the id against `servers.json` in the app data dir, then emits `deck-connect` `{serverId}`. Forwarded events: `server-connected`, `server-disconnected`, `connection-rejected`, `status-changed`, `voice-state-changed`, `user-talking`, `state-changed`, `current-channel-changed`.

- [ ] **Step 1:** `cargo check -p mumble-tauri` and `cargo test -p mumble-tauri --lib control` → PASS (macOS compiles `control`; `desktop.rs` is checked by the Linux CI build in Task 7).
- [ ] **Step 2:** Commit `feat(deck): serve the control protocol from the app`.

### Task 5: UI handles `deck-connect`

**Files:**
- Modify: `crates/mumble-tauri/ui/src/serverStorage.ts` (add `resolveServerPassword`)
- Modify: `crates/mumble-tauri/ui/src/pages/ConnectPage.tsx:207-221` (use it)
- Create: `crates/mumble-tauri/ui/src/deck/deckConnect.ts`, `crates/mumble-tauri/ui/src/deck/deckConnect.test.ts`
- Modify: `crates/mumble-tauri/ui/src/App.tsx:273-283` (register the listener in the main window only)

**Interfaces:**
- Produces: `resolveServerPassword(server: SavedServer, servers: SavedServer[], lookup?: (id: string) => Promise<string | null>): Promise<string | null>` (own id first, then a sibling with the same host, port and username); `registerDeckConnectListener(): Promise<UnlistenFn>`.

- [ ] **Step 1: Failing test:** own password wins; sibling fallback used when own is null; null when neither.
- [ ] **Step 2:** `npm --prefix crates/mumble-tauri/ui test -- src/deck` → FAIL.
- [ ] **Step 3:** Implement; ConnectPage uses the helper.
- [ ] **Step 4:** Same command → PASS; `npm --prefix crates/mumble-tauri/ui run build` passes (type check).
- [ ] **Step 5:** Commit `feat(deck): connect saved servers on deck-connect`.

### Task 6: Decky plugin

**Files:**
- Create: `decky-plugin/` from the template (b75c4e9): `plugin.json` (name "FancyMumble", no `_root`), `package.json`, `main.py`, `src/index.tsx`, `tests/test_bridge.py`

**Interfaces:**
- Consumes: Task 4 protocol.
- Produces: callables `service_status`, `service_set(on: bool)`, `snapshot`, `list_servers`, `connect(server_id)`, `disconnect`, `set_mute(muted)`, `set_deaf(deafened)`, `join_channel(channel_id)`; frontend event `fancymumble_event` with `(name, data)`. Settings `settings.json` in `DECKY_PLUGIN_SETTINGS_DIR`: `appimage` (default `~/Applications/FancyMumble.AppImage`), `autostart` (default true). Unit `~/.config/systemd/user/fancymumble-deck.service`.

- [ ] **Step 1: Failing tests** (`python3 -m unittest decky-plugin/tests/test_bridge.py`) for pure helpers: `unit_text(appimage)` contains `ExecStart=<path> --background`, `Environment=DISPLAY=:0`, `Restart=on-failure`; `session_env(env, uid)` drops `LD_LIBRARY_PATH` and sets both session variables.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement `main.py` (asyncio socket client with request ids and a reader task; reconnect every 2 s while the unit is active) and `index.tsx` (service toggle, server dropdown, Connect/Disconnect, Mute/Deafen, channel tree with talking and Join; toasts for disconnect and rejection registered in `definePlugin`; on load, start the service if `autostart`).
- [ ] **Step 4:** Tests PASS; `pnpm -C decky-plugin build` produces `dist/index.js`.
- [ ] **Step 5:** Commit `feat(deck): add Decky plugin`.

### Task 7: Build, deploy, accept on the Deck

- [ ] **Step 1:** Push; the Deck AppImage workflow passes; download the artifact.
- [ ] **Step 2:** On the Deck keep the upstream AppImage as `~/Applications/FancyMumble-upstream.AppImage`, install the new one at `~/Applications/FancyMumble.AppImage`; copy the plugin; the owner runs the sudo install (and removes the spike plugin).
- [ ] **Step 3:** Owner acceptance in Game Mode with a game running: panel shows servers; Connect works; two-way voice with voice activation; Mute and Deafen show and act; Join moves channels; no window or focus change in the game.
- [ ] **Step 4:** Record results in spec 8.1 (new rows "v1 acceptance"), clean the spike files with the owner's OK, commit `docs(spec): record Deck v1 acceptance`.
