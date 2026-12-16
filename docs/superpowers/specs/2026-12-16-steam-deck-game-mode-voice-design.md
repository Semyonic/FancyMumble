# Steam Deck Game Mode voice: design

- Date: 2026-12-16
- Status: approach approved by the owner; builder check answered; second
  review (Claude Fable) of this document incorporated
- Scope: Linux (SteamOS) only. Desktop behavior stays unchanged; the only
  desktop-side change is the lock check in the socket listener (6.2).
- Repository: the owner's fork `Semyonic/FancyMumble` only, no upstream PR.
  Work branches from the current local `main`, which carries the owner's macOS
  commits. No resets, no force pushes; untracked files are left alone.

## 1. Intent

The owner wants to talk on their Mumble server through FancyMumble **while
playing games on a Steam Deck in Game Mode**. Only voice is needed on the Deck.
Everything must be controllable from Decky Loader's Quick Access Menu (QAM)
without leaving the game. Headphones (wired or Bluetooth) are the usual setup,
but playing with the Deck's built-in speakers and microphone must also work.

## 2. Goals, non-goals, anti-goals

Goals

- G1. Two-way voice works in Game Mode while a game is running and focused.
- G2. QAM panel: pick a saved server, connect/disconnect, connection status;
  channel tree with users and live talking indicators; join a channel; self
  mute and deafen; transmit mode (voice activity or push-to-talk); mic and
  voice output level; per-user volume; audio profile (Headset or Speakers);
  mic choice in the Headset profile.
- G3. Push-to-talk (PTT) on a Deck back button.
- G4. Two audio profiles: Headset (default) and Speakers (echo cancellation on).
- G5. Same certificate identity, saved servers and audio settings as the
  FancyMumble desktop app installed on the Deck, set up once in Desktop Mode
  with the normal UI.

Non-goals (v1)

- Text chat, DMs, persistent chat, profiles, screen sharing, file server,
  plugins, admin tools on the Deck.
- Adding or editing servers or certificates from the QAM (done in Desktop Mode).
- Publishing to the Decky Plugin Store.
- Contributing upstream (Fancy-Mumble); this stays in the fork.
- Desktop behavior changes (Windows, macOS, Android, Linux GUI), except the
  socket lock check in 6.2. Fixing the Linux GUI's preferences path is a
  separate follow-up.

Anti-goals (failure even if it technically works)

- A window or popup that takes focus or covers the game. Steam's own small
  toasts are allowed for rare connection events.
- PTT clips the first syllable, or the mic keeps transmitting after release.
- FancyMumble changes the system's default audio devices and leaves them
  changed after it stops or crashes.
- Regressions in the desktop app.
- Losing any of the owner's existing work in the repository.
- Noticeable game performance cost (budget set from the spike, section 8).

## 3. Constraints and facts

Platform

- Steam Deck is x86_64 and runs SteamOS. Installs must stay under `$HOME`
  (read-only root; not yet checked on the owner's device).
- Decky plugin structure (Decky docs): React frontend in the QAM
  (`@decky/ui`, `@decky/api`), optional Python backend `main.py`, optional
  binaries in `bin/`. The backend runs as the Decky owner user (`deck`) unless
  `plugin.json` sets the `root` flag. Frontend to backend: `call`/`callable`.
  Backend to frontend: `decky.emit(event, ...)` and `addEventListener`.

Code (paths under `crates/mumble-tauri/` unless stated)

- `AppState::connect` requires a Tauri `AppHandle` (`src/state/connection.rs:27`).
  Tauri must therefore run on the Deck, only without a window.
- The voice lifecycle lives in the UI today. Voice is inactive (deaf and muted)
  after connect until the UI calls `enable_voice` (`ui/src/store.ts:1598`); on
  reconnect it calls `enable_voice_muted` (`ui/src/store.ts:3137`).
- `AudioSettings.push_to_talk` exists (`src/state/types.rs:1007`) but no Rust
  code reads it. The UI drives PTT through `push_to_talk_start/end`, which
  start the outbound pipeline and send `SetSelfMute` on each press
  (`src/state/audio.rs:596-609`).
- Per-user volumes are stored as `userVolumes[cert hash]` in percent; the UI
  applies `vol / 100` per session and skips users without a hash
  (`ui/src/store.ts:277-282`). No Rust code reads `userVolumes`.
- The UI's reconnect is opt-in, `autoReconnect: false` by default
  (`ui/src/preferencesStorage.ts:42`).
- cpal stream error callbacks only log (`src/audio/desktop.rs:188`, `:585`);
  nothing restarts a dead stream.
- Rust shows desktop notifications for chat messages
  (`src/state/event_handler.rs:97-102`).
- The saved `selected_device` is passed straight to capture
  (`src/state/audio.rs:381`).
- `hydrate_persisted_prefs` reads `app_config_dir()/preferences.json`
  (`src/lib.rs:437-440`), but the store plugin writes into the app data dir
  (`ui/src/utils/store.ts:9-10`). On Linux these differ (Tauri `PathResolver`
  docs: config dir is `$XDG_CONFIG_HOME` or `~/.config`), so saved audio
  settings are never applied at startup on Linux today; the GUI hides this by
  pushing settings after it loads.
- The legacy quick action writes a bare word and shuts the socket down
  (`src/platform/linux/desktop.rs:238-240`); the listener reads to EOF
  (`desktop.rs:265`) and unlinks the socket path unconditionally at start
  (`desktop.rs:283`).
- No acoustic echo cancellation exists. `AudioFilter::process` only receives
  the mic frame (`crates/mumble-protocol/src/audio/filter/mod.rs:21-29`).
- DeepFilterNet is behind the optional cargo feature `deepfilternet-denoiser`,
  off by default (`Cargo.toml` `[features]`). RNNoise is always built in.
- Workspace lints apply to new Rust code (`unsafe_code = "deny"`,
  `missing_docs = "deny"`, `unused_results = "deny"`, ...; root `Cargo.toml`).

Build

- Linux x86_64 `.deb`/`.AppImage` are built only in CI on `ubuntu-latest`
  (`.github/workflows/ci.yml:135-213`); `ci.yml` runs on push to `main` and on
  PRs to `main`/`develop` (`ci.yml:3-7`). The owner's Mac is arm64.
- The CI Linux build signs updater artifacts with `TAURI_SIGNING_PRIVATE_KEY`
  (`ci.yml:192-193`; `"createUpdaterArtifacts": true` at `tauri.conf.json:35`).
  The fork has Actions enabled but no runs and no secrets yet. The in-app
  updater checks upstream's releases (`tauri.conf.json:44-45`).
- CI's version guard compares only `tauri.conf.json`, `ui/package.json` and
  `mumble-protocol/Cargo.toml` (`ci.yml:23-42`). The plugin versions
  independently.

## 4. Approaches considered

| # | Approach | Trade-off | Verdict |
|---|---|---|---|
| 1 | Same Tauri binary in a new windowless `--headless` mode, run as a systemd user service managed by the plugin. The existing Unix socket grows into a bidirectional NDJSON protocol. QAM React panel plus a Python bridge. | Reuses `AppState`, certificates, audio settings and denoisers. But the voice lifecycle, transmit mode, reconnect and per-user volumes live in `ui/src/store.ts` and must be ported to Rust. Still ships GTK/WebKit libraries in the AppImage, and GTK needs an X display in Game Mode. | **Picked** |
| 2 | New headless voice daemon crate on `mumble-protocol` plus the audio I/O code, no GTK/WebKit. | Lightest runtime. But `connect` needs an `AppHandle`, and 20 of the 77 files in `state/` and `audio/` reference `tauri::`/`AppHandle`: a wide refactor or a duplicate of the session logic, on top of the same UI port as approach 1. | Re-planned only if the spike shows GTK/WebKit is fragile on SteamOS |
| 3 | Windowed app launched as a non-Steam game; the plugin is only a remote. | Least code. Manual launch before every game, WebKit running next to the game, focus stealing (`set_focus` on every socket action, `desktop.rs:335-337`; the updater shows the window 300 ms after start, `src/updater/mod.rs:87-105`). | Used only as part of the Phase 0 check |
| - | Python Mumble client inside the plugin (like Deckyble). | Discards FancyMumble's audio engine. The prior art is abandoned (last push 2023-08) and its README calls PTT "kind of works". | Rejected |
| - | Whole React UI in a background Steam browser tab (like Deckcord). | Voice-only scope does not need it; about 187 distinct `invoke` commands would need a transport shim. | Rejected |

Why 1: nothing appears on screen during play, the existing engine and
settings are reused, and it needs the least new code. Claude Fable gave a
second opinion on the approach (headless scope, systemd unit, Rust-owned
server list and reconnect, NDJSON, PTT latency, echo cancellation) and later
reviewed this document: it found that several UI responsibilities are a port
rather than reuse, and raised the stuck-PTT, stream-recovery, notification and
audio-routing issues handled below.

## 5. Decided by the owner

1. Approach 1, with the second opinion's additions.
2. Voice only, in Game Mode, while gaming.
3. Both setups: headphones (wired or Bluetooth) and built-in speakers + mic.
4. Headset profile offers both mics: the Deck's built-in mic and the
   headset's own mic.
5. Linux builds run on GitHub Actions in the fork.
6. The Deck is reachable over SSH (host and user supplied when the spike
   starts).
7. Fork only, no upstream PR. Existing changes must not be lost.
8. (2026-12-16, after the spike's S3) Voice activation only; push-to-talk is
   out of scope.
9. (2026-12-16) Fast route first: v1 runs the existing GUI build in the
   background and adds the control channel (6.9). Headless (6.2) is deferred.

## 6. Design

### 6.1 Overview

```
 Steam Game Mode UI (CEF)                     deck user session
+-----------------------------+  call()   +------------------+  NDJSON / Unix  +----------------------------+
| QAM panel (@decky/ui)       | --------> | main.py bridge   | --------------> | FancyMumble --headless     |
| PTT listener (SteamClient   | <-------- | socket client,   | <-------------- | systemd --user service     |
|  .Input, in definePlugin)   | decky.emit| systemd control, |     events      | AppState, audio, Opus,     |
+-----------------------------+           | stream routing   |                 | denoiser, no window        |
                                          +------------------+                 +----------------------------+
                                                   | pactl
                                                   v
                                                PipeWire
```

### 6.2 Headless mode (`crates/mumble-tauri`)

Startup and what is skipped

- New CLI flag `--headless`, Linux only. Without the flag the startup path is
  unchanged on every platform.
- Hard requirement: **no webview is created** in headless mode (no WebKit
  processes, nothing for gamescope to show). `tauri.conf.json` stays as it is;
  only when `--headless` is set, the window list is removed from the app
  config at runtime before the app is built (for example by mutating the
  generated context's config; the exact Tauri API is unverified).
- Skipped in headless mode: tray (`src/lib.rs:291`), updater init and its
  delayed `show_main_window` (`src/lib.rs:298-301`, `src/updater/mod.rs:87-105`),
  `.desktop` install (`src/platform/mod.rs:75`), the quick-action `set_focus`
  (`desktop.rs:335-337`), desktop notifications
  (`src/state/event_handler.rs:97-102`), and anything else that shows or
  focuses the main window.
- Kept: `AppState`, the store plugin, logging, and the Linux environment
  workarounds in `src/platform/linux/webview.rs` (it forces `GDK_BACKEND=x11`,
  `webview.rs:202-204`, so an X display is needed; it re-executes the AppImage
  with host libraries first, `webview.rs:206-217`).

Settings

- Headless loads `preferences.json` from the app data dir, where the store
  plugin writes it. The GUI's lookup (`src/lib.rs:437-440`) is not changed.
- After loading, headless clears the saved device selection
  (`selected_device`, `src/state/audio.rs:381`, and the output equivalent) so
  capture and playback always use the system default and the bridge can route
  FancyMumble's own streams (6.7).
- Deck-only settings come from `deck.json` (6.8).
- Denoiser: the saved setting is used. If the spike shows it is too expensive
  while gaming, headless forces RNNoise.

Ported from the UI into Rust

- Voice lifecycle: enable voice after every connect and every reconnect, and
  restore the user's last mute and deafen intent.
- Transmit mode and PTT: the state machine in 6.3.
- Reconnect: always reconnect with backoff after a lost connection and after
  resume from suspend, except after `connection-rejected` or a user-initiated
  disconnect.
- Server list: read saved servers and passwords from `servers.json` key
  `servers` and `passwords.json` key `passwords`
  (`ui/src/serverStorage.ts:10-17`). Read-only.
- Start-up connect: on service start, reconnect to the last server only if
  the previous session ended while connected (suspend, reboot, crash). A
  user-initiated disconnect clears this.
- Per-user volumes: 6.8.

Audio stream recovery

- Restart capture and playback when a stream reports an error (today the
  callbacks only log), after resume from suspend, and when the bridge reports
  a routing change. A connected but silent call is a failure of G1.

Events to the bridge

- Forward these existing Tauri events to IPC subscribers with a Rust-side
  `listen_any` (Tauri 2: `emit` reaches all listeners and `listen_any`
  receives all events): `user-talking`, `state-changed`, `voice-state-changed`,
  `user-list`, `current-channel-changed`, `connection-rejected`,
  `status-changed`. Not forwarded in v1: `mic-amplitude`, `ping-latency`.

Single instance

- `start_action_listener` takes a lock file next to the socket before it
  unlinks and binds the socket path. If another instance holds the lock, the
  GUI skips the listener and logs a warning (its only behavior change), and
  headless exits with an error the plugin shows.

### 6.3 Transmit mode, PTT and mute

State: `mode` (`vad` or `ptt`), `muted` and `deafened` (the user's intent),
`ptt_held`.

| mode | muted | deafened | ptt_held | server self_mute | server self_deaf | voice frames sent |
|---|---|---|---|---|---|---|
| vad | no | no | n/a | no | no | when voice activity opens the gate |
| ptt | no | no | yes | no | no | yes |
| ptt | no | no | no | no | no | no |
| any | yes | no | any | yes | no | no |
| any | any | yes | any | yes | yes | no |

- PTT never changes the server mute state. Capture and the outbound pipeline
  keep running while voice is enabled and not deafened; frames are gated
  locally, so a press costs no pipeline start and no server round trip.
- Deafen mutes on the server; undeafen restores the user's own mute intent.
- PTT while muted or deafened sends nothing; mute wins, and the panel shows
  the mute state.
- Switching mode sets `ptt_held` to false; going from `vad` to `ptt` stops
  transmission until the next press.
- Stuck-open protection:
  - While the button is held, the bridge refreshes `ptt {pressed: true}`
    periodically. Rust releases PTT if no refresh arrives within a timeout
    (values chosen by the builder, for example 500 ms refresh and 1.5 s
    timeout).
  - Rust releases PTT when the IPC client that pressed it disconnects.
  - The bridge sends a release when the frontend unloads and after resume.
- Desktop PTT behavior is unchanged.
- The latency budget (button press to first voice packet) is set from spike
  measurements; the anti-goal is a clipped first syllable.

### 6.4 IPC protocol

- Same path: `$XDG_RUNTIME_DIR/com.fancymumble.app.sock`. Socket file mode
  0600, no network listener.
- Long-lived connections, one JSON object per line (NDJSON).
- Legacy actions stay supported: a connection that sends a single bare word
  (`mute`, `deafen`, `disconnect`) and then EOF, as `--action` does, is handled
  as before. The reader dispatches on the first complete line or on EOF, so a
  legacy writer never hangs.
- Request: `{"id": 7, "cmd": "join_channel", "args": {"channel_id": 12}}`
- Response: `{"id": 7, "ok": true, "result": {}}` or
  `{"id": 7, "ok": false, "error": "..."}`
- Event (after `subscribe`): `{"event": "talking", "data": {}}`
- v1 commands: `hello` (protocol version), `snapshot`, `subscribe`,
  `list_servers`, `connect {server}`, `disconnect`,
  `join_channel {channel_id}`, `set_self_mute {muted}`,
  `set_self_deaf {deafened}`, `ptt {pressed}` (with refresh, 6.3),
  `set_transmit_mode {mode: "vad" | "ptt"}`,
  `set_user_volume {session, percent}`, `set_input_level {level}`,
  `set_output_level {level}`, `set_profile {profile: "headset" | "speakers"}`,
  `set_mic_choice {choice: "auto" | "deck_mic"}`.
- `set_user_volume` takes a session id from the panel; Rust maps it to the
  user's certificate hash to persist it (6.8).
- Snapshot content: connection status and server name; channel tree (id,
  parent, name, user sessions); users (session, name, channel, self and server
  mute/deaf, talking); own state (voice enabled, muted, deafened, transmit
  mode, profile, mic choice, levels).

### 6.5 Launch and lifecycle

- The plugin writes `~/.config/systemd/user/fancymumble-headless.service` and
  controls it with `systemctl --user` as `deck`. This gives the process the
  user session (PipeWire, D-Bus) and lets it survive Decky reloads.
- `ExecStart=<AppImage path> --headless`, `Restart=on-failure`. The unit's
  environment comes from the systemd user manager, not from Decky; whether it
  holds the display variables GTK needs under gamescope is checked in S2
  (`systemctl --user show-environment` in Game Mode). If not, the bridge
  provides them when it starts the service.
- The bridge's own subprocesses (`systemctl --user`, `pactl`) need
  `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` and must not inherit
  Decky's library path if that breaks host binaries (unverified; S5).
- The service runs only during Game Mode:
  - The plugin backend may also run in Desktop Mode (Decky's loader is a
    system service; unverified), so it never starts the service on its own.
  - The plugin frontend exists only inside Game Mode's Steam UI. When it loads
    it asks the backend to start the service.
  - The service is tied to the Game Mode session so it stops when the Deck
    switches to Desktop Mode; switching modes ends the call. The tie mechanism
    is found in spike S4.
  - In Desktop Mode the GUI is free to take the lock.
- AppImage location: default `~/Applications/FancyMumble.AppImage`, overridable
  in the plugin's settings file. Not bundled in the plugin zip in v1.
- The panel shows service state and has Start/Stop. Disconnect does not stop
  the service.

### 6.6 Decky plugin

- New top-level directory `decky-plugin/`, scaffolded from the official
  decky-plugin-template (TypeScript, `@decky/ui`, `@decky/api`, Python
  `main.py`), built with pnpm on the Mac. It is outside the Cargo workspace and
  outside `ci.yml`.
- `main.py`: asyncio Unix-socket client with reconnect; exposes the commands
  in 6.4 as callables; forwards events with
  `decky.emit("fancymumble/<event>", data)`; manages the systemd unit; owns
  stream routing (6.7); refreshes and releases PTT (6.3).
- PTT listener: registered in `definePlugin`, not inside the panel (the panel
  unmounts when the QAM closes), using
  `SteamClient.Input.RegisterForControllerInputMessages`. Deckcord uses this
  call with button id 33 for R5 (`marios8543/Deckcord`,
  `src/components/buttons/PushToTalk.tsx:5,23-28`). Default button R5,
  selectable among the four back buttons (ids found in S3). This is a private
  Steam API that may break on Steam client updates; no fallback in v1.
- Steam toasts only for connection lost, reconnected and failed.
- QAM panel sketch:

```
+--------------------------------------+
| FancyMumble            service: on   |
| Server: Home server            [v]   |
| Connected              [Disconnect]  |
| [ Mute ]  [ Deafen ]                 |
| Transmit: (o) Voice  ( ) PTT (R5)    |
| Profile:  (o) Headset ( ) Speakers   |
| Mic:      (o) Auto   ( ) Deck mic    |
| Mic level     [=======---]           |
| Voice output  [========--]           |
|--------------------------------------|
| v Lobby (you)                        |
|     alice   talking        [vol]     |
|     bob     muted          [vol]     |
|     you                              |
| > Raid (3)                  [Join]   |
| > AFK                       [Join]   |
+--------------------------------------+
```

### 6.7 Audio routing, profiles and echo cancellation

- Principle: route only FancyMumble's own streams; do not change the system
  default devices. The bridge finds the service's capture and playback streams
  (for example by process id) and moves them with
  `pactl move-source-output` / `pactl move-sink-input`. It re-applies the
  routing after each service start and stream restart.
- Headset (default):
  - Mic choice `auto` (default): capture stays on the system default source.
    Right for wired headsets, and for a Bluetooth headset when its own mic
    should be used.
  - Mic choice `deck_mic`: FancyMumble's capture stream is moved to the Deck's
    built-in mic, so a Bluetooth headset's mic is never opened. Opening it
    usually switches the headset to a low-quality mono mode for as long as it
    is open, which here is the whole session (not yet checked on SteamOS; S10
    checks both cases).
- Speakers:
  - PipeWire's echo-cancel module in a mode that uses the monitor of the
    default sink as its reference, so game audio and FancyMumble's playback
    are both cancelled without rerouting the game; FancyMumble's capture
    stream is moved to the echo-cancel source. Whether this mode exists on
    SteamOS's PipeWire is unverified (S7).
  - Fallback if it does not: make the echo-cancel source and sink the system
    defaults. Only in this fallback does the bridge record the previous
    defaults in a state file and restore them when leaving Speakers, stopping
    the service, unloading the plugin, or at the next plugin start after a
    crash.
  - Rust raises the voice-activity threshold in this profile (value from the
    spike). The panel recommends PTT here but does not force it.
- Why not in-app echo cancellation: the mic also picks up game audio, which a
  canceller fed only with FancyMumble's own playback cannot remove; it would
  also need new reference-signal plumbing in `AudioFilter`.

### 6.8 Deck settings

- Deck-only settings live in `deck.json` in the app data dir, next to the
  store files: transmit mode, PTT button, profile, mic choice, input and output
  level, Speakers voice-activity threshold, last server and whether the last
  session ended connected, and per-user volume overrides.
- Layering: audio settings from `preferences.json` (`audioSettings`, with the
  device selection cleared), then `deck.json`.
- Per-user volumes: desktop values from `preferences.json` `userVolumes`, then
  overrides from `deck.json`, both keyed by certificate hash in percent; Rust
  applies `percent / 100` per session when a user appears. Users without a
  hash get a session-only volume.
- Headless never writes the desktop store files (`servers.json`,
  `passwords.json`, `preferences.json`).

### 6.9 v1 scope (owner decisions 8 and 9)

v1 overrides the sections above where they differ:

- Deferred: headless mode (6.2), profiles, mic choice and echo cancellation
  (6.7), `deck.json` (6.8), per-user volumes and level sliders. Dropped: PTT
  (6.3 PTT rows, the PTT listener in 6.6, S8's PTT part). Transmit mode stays
  whatever the user set on the desktop; voice activation is expected.
- Launch flag `--background` (Linux only): the main window is never shown.
  Skipped: updater init and its delayed show, the `.desktop` install, the
  quick-action `set_focus`, desktop notifications. The webview and all UI
  logic (voice lifecycle, reconnect, voice activation) run as today. Measured
  cost while gaming: about 620 MiB RSS and 16% of one core (S2).
- IPC: 6.4 framing on the existing socket, legacy bare words kept. v1
  commands: `hello`, `snapshot`, `subscribe`, `list_servers`,
  `connect {server_id}`, `disconnect`, `set_self_mute {muted}`,
  `set_self_deaf {deafened}`, `join_channel {channel_id}`. `connect` is handed
  to the UI's own connect flow (stored password, identity, voice enable,
  reconnect) through a Tauri event (`deck-connect`); the result arrives as
  events. `disconnect` goes through the UI's disconnect flow the same way
  (`deck-disconnect`), so the UI's auto-reconnect treats it as manual.
- Service: the unit from 6.5 with `ExecStart=<AppImage> --background` and
  `Environment=DISPLAY=:0` (S2 unit route). The bridge's subprocesses use the
  environment found in S5.
- Panel: service on/off, server picker with Connect and Disconnect, Mute and
  Deafen, the channel tree with users (talking, muted) and Join.
- Not in v1: the Game Mode tie (S4). Stopping the service before switching to
  Desktop Mode is the user's job, from the panel.

## 7. Development loop

- Branch: a feature branch from the current local `main`; pushed only to the
  fork. No resets, no force pushes, untracked files untouched.
- Plugin frontend and bridge: built on the Mac with pnpm.
- Rust: a new workflow in the fork, separate from `ci.yml`, builds the Linux
  x86_64 AppImage on GitHub Actions. It runs on pushes to the Deck feature
  branch and on manual dispatch, builds with `createUpdaterArtifacts: false`
  so no signing secret is needed, and uploads the AppImage as an artifact.
  Deck builds must not offer upstream releases through the in-app updater
  (mechanism left to the builder).
- Deck access: SSH. Deploys (AppImage to the path in 6.5, plugin per the
  template's deploy task), log collection and spike steps are scripted over
  SSH.
- Far side for voice tests (S2, S7, S10): the owner's FancyMumble on the Mac in
  the same channel, with headphones on the Mac.

## 8. Phase 0: on-device spike (gate before production code)

Uses the latest upstream release AppImage if one is published, otherwise the
first build of the fork workflow, with no code changes and throwaway scripts.
Results are recorded in this document. S1 to S4 run first: they decide the
architecture.

| # | Check | Pass when |
|---|---|---|
| S1 | AppImage runs on SteamOS at all (FUSE, glibc, library mix from the re-exec in `webview.rs:206-217`) | Starts without errors; otherwise try `--appimage-extract-and-run` |
| S2 | AppImage started from a systemd user unit in Game Mode connects, and voice works both ways while a game runs. Also: `systemctl --user show-environment`; cost of the hidden window and WebKit processes; a chat message arrives during play | Two-way audio; RSS and CPU recorded with and without the game; display variables known; whether a notification shows is recorded |
| S3 | A throwaway Decky frontend logs back-button press and release in-game via `RegisterForControllerInputMessages` | Press and release events with ids for L4, L5, R4, R5; the game does not react in its default layout |
| S4 | Switch Game Mode to Desktop Mode and back | A mechanism is found that stops the service on leaving Game Mode; the service starts again on return; the GUI starts in Desktop Mode |
| S5 | A throwaway `main.py` runs `systemctl --user`, `pactl` and `wpctl` | All three work; the required environment and any library-path fix are known |
| S6 | `printf mute \| nc -U $XDG_RUNTIME_DIR/com.fancymumble.app.sock` during a game | Mute toggles; focus loss noted (expected today) |
| S7 | Echo cancellation: does the monitor-reference mode exist; does `pactl move-source-output` work on FancyMumble's stream; a Speakers call with game audio, judged by the far side | The far side hears no echo of themselves and little game audio; otherwise the fallback is confirmed to work |
| S8 | Suspend for 30 s, then resume, with PTT held at suspend | What breaks (connection, audio streams, PTT state) is recorded |
| S9 | Wired headset plug and unplug during a call | Streams follow the default device, or the failure is recorded |
| S10 | Bluetooth headset: call with its own mic, then with FancyMumble's capture moved to the Deck mic | Playback quality while the headset mic is open is recorded; with the Deck mic, playback keeps high quality |

Re-plan before production code if: S1 or S2 fail in ways that point at
GTK/WebKit (consider approach 2), S3 fails (PTT needs another input path), or
S4 finds no way to tie the service to Game Mode.

### 8.1 Spike results

Device: Steam Deck on SteamOS 3.9.8 (build 20261208.2), kernel
7.2.15-valve1, glibc 2.43, PipeWire 1.6.8, WirePlumber 0.5.18, Decky Loader
v3.3.1 with 18 plugins (`~/homebrew/plugins` is owned by root). User `deck`,
uid 1000, `Linger=no`. Present: `python3`, `socat`, `rsync`, `curl`, `pactl`,
`wpctl`, `systemd-run`; missing: `nc`. AppImage: upstream v0.4.0-beta.208,
size and sha256 match the release digest.

Mode signature: Game Mode runs `gamescope-wl` and `start-gamescope` (120
active user units); Desktop Mode runs `kwin_wayland` and `plasmashell` (148
active user units) and no `gamescope-wl`.

Audio baseline (Desktop Mode): default sink "Audio Coprocessor Speaker";
default source
`alsa_loopback_device.alsa_input.pci-0000_04_00.5-platform-nau8821-max.HiFi__Internal_Mic__source`.
Speaker and headphones are separate sink nodes (`…HiFi__Speaker__sink`,
`…HiFi__Headphones__sink`), so plugging a headset can move playback to
another node, not only another port (relevant to S9).

| # | Date | Mode | Result | Evidence |
|---|---|---|---|---|
| S1 | 2026-12-16 | Desktop | Pass: starts and connects | Owner observed: opened from the file manager, connected to the server, no error seen. Two-way voice is checked in S2. The store wrote `servers.json`, `passwords.json`, `preferences.json` and `identities/` to `~/.local/share/com.fancymumble.app/`; `~/.config/com.fancymumble.app/` holds only `.window-state.json`, which confirms the preferences-path finding in section 3. The app installed `~/.local/share/applications/com.fancymumble.app.desktop`. No log directory is written by default. |
| S2, GUI route | 2026-12-16 | Game | Pass: two-way voice during play | Owner observed. FancyMumble ran as a non-Steam shortcut (AppId 2799873301) while a Proton game ran (LEGO Star Wars: The Skywalker Saga, AppId 920210). Streams appear as "PipeWire ALSA [mumble-tauri]" (pipewire-alsa); stream-restore key `source-output-by-application-name:PipeWire ALSA [mumble-tauri]`. Cost as RES and %CPU of one core: UI visible, no game: 608 MiB, 26.4%; UI hidden during shader pre-compile: 623 MiB, 7.0%; during play: 623 MiB, 15.8% (mumble-tauri 244 MiB, 8.0%; WebKitWebProcess 287 MiB, 7.6%; WebKitNetworkProcess 92 MiB, 0.2%). Notification check skipped by the owner. |
| S2, unit route | 2026-12-16 | Game | Pass with `DISPLAY=:0` | In Game Mode the user manager has `XDG_CURRENT_DESKTOP=gamescope` and `XDG_SESSION_TYPE=x11` but no `DISPLAY`; Steam has `DISPLAY=:0` and `GAMESCOPE_WAYLAND_DISPLAY=gamescope-0`, no `XAUTHORITY`. A plain `systemd-run --user` start panics with `Failed to initialize gtk backend!` (`tao-0.34.6` `event_loop.rs:217`) and dumps core after 1.9 s. With `--setenv=DISPLAY=:0` the unit stays active with `mumble-tauri` and both WebKit processes (RSS about 203, 68 and 249 MB, not connected); the only warnings are two GTK modules not loaded (`colorreload-gtk-module`, `window-decorations-gtk-module`). Owner observed: no window appeared (no game was running at that moment). Voice from a unit-started process is checked in Plan 2. |
| S3 | 2026-12-16 | Game | Skipped by the owner: PTT out of scope | The owner uses voice activation, so the back-button PTT path is dropped. Run 1 logged no button events, but that is not a result about the API: `@decky/ui` 4.11 types `RegisterForControllerInputMessages` as `(controllerIndex, gamepadButton, isButtonPressed)`, while the spike (following 6.6) read a single array of `{nA, bS}`. Typed ids, not checked on the device: L5 `GAMEPAD_BUTTON_LBACK` 32, R5 `GAMEPAD_BUTTON_RBACK` 33, L4 `GAMEPAD_BUTTON_LBACK_UPPER` 44, R4 `GAMEPAD_BUTTON_RBACK_UPPER` 45. A fixed frontend was built and copied to the Deck but not installed or run. |
| S5 | 2026-12-16 | Game | Pass with a session environment | The Decky backend's environment has no `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS` or `DISPLAY`, and has `LD_LIBRARY_PATH` set to the loader's PyInstaller directory (`/tmp/_MEI…`). With that environment `systemctl --user show-environment`, `pactl info` and `wpctl status` fail (rc 1, 1, 2). With `LD_LIBRARY_PATH` removed, `XDG_RUNTIME_DIR=/run/user/1000` and `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus`, all three return rc 0. The frontend's load marker reached the backend through `callable`. |
| S6 | 2026-12-16 | Game | Skipped by the owner | Focus stealing stays expected from the code (`desktop.rs:335-337`); headless does not call `set_focus` (6.2). |
| v1: install | 2026-12-16 | Game | Pass | CI run 49896882697 built `FancyMumble_0.3.0_amd64.AppImage` (91888120 bytes, sha256 `c965a98b…e626`); the copy at `~/Applications/FancyMumble.AppImage` has the same hash, and the upstream file is kept as `FancyMumble-upstream.AppImage`. The owner installed the plugin with sudo and removed `fm-spike`. The bridge started at 23:49:58; the plugin wrote the unit and started it at 23:50:06, and `ExecCondition` passed (`pgrep` printed the `gamescope-wl` pid). |
| v1: connect and voice | 2026-12-16 | Game | Pass | The owner reported that voice works with voice activation ("ses çalışıyor"). Neither the UI nor the Rust code connects on start, so the connection came from the panel's Connect through `deck-connect`. `preferences.json` has `voiceOnReconnect=true`, so voice came up on connect. The journal shows two `audio stream error: … alsa::poll() spuriously returned` lines (23:50:16 and 23:50:39) next to the known GTK module warnings; the owner noticed no audio problem. |
| v1: service off | 2026-12-16 | Game | Pass | The owner switched Service off in the panel at 23:51:08. The unit stopped cleanly (`Result=success`; 1 min 1.7 s wall, 5.6 s CPU, 405.3M memory peak) and `settings.json` saved `autostart=false` in the same second. The app leaves its socket file behind; the next start removes it (`desktop.rs:266-267`). |
| v1: not reported | 2026-12-16 | Game | Not tested | Mute, Deafen, Join, a window or focus change during a game, and the switch to Desktop Mode. |

Other findings:

- The desktop entry the app installs points at the temporary AppImage mount
  (`Exec=/tmp/.mount_FancyM…/usr/bin/mumble-tauri`), so the entry and its
  quick actions break once the app exits. The binary inside the AppImage is
  `mumble-tauri`.

## 9. Risks

| Risk | Likelihood | Mitigation or check |
|---|---|---|
| GTK init fails without the right display variables under gamescope | High from a bare Decky environment | S2 |
| AppImage library mix (host GTK/glib with Ubuntu-built WebKit), FUSE, glibc | Medium | S1; `--appimage-extract-and-run`; re-plan to approach 2 |
| Porting UI logic (voice lifecycle, transmit mode, reconnect, volumes) is larger than expected | High | Sized as a port in the plan; covered by unit tests (section 10) |
| Mic stuck transmitting after a lost PTT release | Medium | Refresh and timeout, release on client disconnect, on unload and after resume (6.3); S8 |
| Audio streams die (suspend, unplug, routing change) and the call goes silent | High | Stream restart (6.2); S8, S9 |
| PTT latency | Medium after local gating | Local gating (6.3); measure in S3 |
| Bluetooth headset drops to low-quality mode while its mic is open | High when its mic is used | Mic choice `deck_mic` (6.7); S10 |
| Echo-cancel monitor mode or per-stream moves unavailable on SteamOS | Medium | S7; default-switching fallback with restore (6.7) |
| Private Steam input API changes | Medium over time | Isolate in one module; accept for v1 |
| Decky's environment breaks host binaries called from the bridge | Medium | S5 |
| GUI and headless instances fight over the socket | Low with the lock | Lock in the listener (6.2); Game Mode only service (6.5) |
| In-app updater offers an upstream release without `--headless` in Desktop Mode | Medium | Deck builds do not offer upstream releases (7) |
| AppImage size and updates | Low for personal use | Fixed path, manual update in v1 |

## 10. Testing

- Rust unit tests: NDJSON framing and command dispatch (without a real
  socket); legacy bare-word actions with EOF; the 6.3 state table, mode
  switches and the PTT refresh timeout; reconnect policy (including no
  reconnect after rejection or user disconnect); start-up connect rule;
  `deck.json` layering and percent-to-multiplier volume mapping. Existing
  `cargo clippy --workspace --all-targets -- -D warnings` and tests stay green
  on all CI platforms.
- Bridge unit tests: framing and reconnect against a fake socket server; PTT
  refresh and release on unload; stream routing commands stubbed; the
  default-switching fallback's record and restore.
- Manual on-device checklist: the section 8 checks repeated against the real
  build, plus a one-hour play session per profile.

## 11. Left to the builder

- Exact NDJSON schema, Rust module layout, how the window list is removed at
  runtime in headless mode, reconnect backoff values, PTT refresh and timeout
  values.
- Python bridge internals, how it identifies FancyMumble's streams, plugin
  build and deploy tooling per the template, test depth.
- How Deck builds avoid offering upstream releases; the workflow's exact
  triggers.

## 12. Designer's calls (for the owner to check)

1. Servers and certificates are managed only in Desktop Mode; the QAM shows a
   read-only server list.
2. Start-up connect: the service reconnects to the last server only if the
   previous session ended while connected; no toggle.
3. GUI and headless share one lock in the socket listener. If the lock is
   held, the GUI skips the listener (no message); headless exits with an
   error.
4. Desktop PTT behavior is unchanged; local gating only in headless mode.
5. The AppImage lives at `~/Applications/FancyMumble.AppImage` and is not
   bundled in the plugin.
6. The plugin lives in top-level `decky-plugin/`, outside the Cargo workspace
   and `ci.yml`.
7. Default PTT button is R5.
8. No Decky Plugin Store release in v1.
9. Headless uses the saved audio settings minus the device selection; RNNoise
   is forced only if the spike shows the configured denoiser costs too much.
10. In the Speakers profile PTT is recommended, not forced.
11. The service runs only in Game Mode; switching to Desktop Mode ends the
    call.
12. Deck-only settings go to `deck.json`; headless never writes the desktop
    store files.
13. The preferences path is fixed only in headless; the Linux GUI fix is a
    separate follow-up.
14. Only FancyMumble's own streams are routed; system defaults change only in
    the echo-cancel fallback.
15. The voice output slider stays (Steam's QAM volume is system-wide and
    cannot balance voice against the game). No ping or mic-level meter in v1.
16. No event sink trait for approach 2; approach 2 would be re-planned.
17. The far side for voice tests is the owner's FancyMumble on the Mac.
18. Deck builds do not offer upstream releases through the in-app updater.
