# Steam Deck v1 fast route: execution rulings and deferred review findings

Plan: `docs/superpowers/plans/2026-12-16-steam-deck-v1-fast-route.md`. Final review on fable over e5aeda0f..3d78ce16: 0 Critical, 3 Important (fixed in c1dc4715, 96531542, e244f888), 13 Minor. Lines are copied from the execution ledger in order.

## Rulings

- Ruling: the Deck workflow (Task 7 prerequisite) was committed before the plan (a45873f6). Run 1 failed: ubuntu-latest is 26.04, its apt mirrors returned 404 for amd64v3 packages, and cache-apt-pkgs-action hid the failed install (glib-2.0 missing at build). Fixed in 2f158562: ubuntu-24.04 and plain apt-get. Cost if wrong: the AppImage links against glibc 2.39 rather than the release's; SteamOS has 2.43.
- Task 4: Ruling: desktop.rs is compiled only on Linux, so its change is verified by the Deck CI build (Task 7 Step 1), not locally. clippy --no-deps on macOS shows findings only in pre-existing macOS files (system_audio/macos.rs, window/macos.rs); mumble-protocol has pre-existing clippy errors with clippy 1.100. Cost if wrong: a Linux-only compile error surfaces at Task 7 and costs one more CI run.
- Task 5: Ruling: test file at src/deck/__tests__/deckConnect.test.ts (repo convention) instead of src/deck/deckConnect.test.ts; the testable part moved to src/deck/connectSaved.ts so the test does not import the store. Cost if wrong: none.
- Task 6: Ruling: unit gets ExecCondition=/usr/bin/pgrep -x gamescope-wl (not in the plan) - a cheap Game Mode tie: the service cannot start or restart outside Game Mode. Cost if wrong: if gamescope-wl is named differently after an update, the service never starts (visible as "Off"/condition failed in the panel).
- Task 6: Ruling: ControlClient tests added beyond the plan (written after the code); a mutation (events dropped) turned them red, restored green. tsc reports 3 errors inside node_modules type declarations; the pristine template shows the same 3; with --skipLibCheck the plugin source is clean. Cost if wrong: none for the build (rollup builds), only editor noise.
- Task 7: Ruling: CI run 2 (49893215265) failed at bundling: 'A public key has been found, but no private key' - TAURI_CONFIG env was not applied by the CLI (not in the v2 CLI env var docs). Switched to --config with the same JSON (createUpdaterArtifacts false, signal-bridge/*.so resource, which build.rs copies into crates/mumble-tauri/signal-bridge/). Cost if wrong: one more CI run.
- Task 7: Ruling: Step 3 acceptance is partial: the owner reported connect + voice ('ses çalışıyor') and switched Service off; Mute, Deafen, Join, focus during a game and the Desktop Mode switch were not tested. Recorded as 'v1: not reported' in spec 8.1, task closed on the owner's word: the owner limited testing ('buraları geç', 'ya buton muton geç ya'). Cost if wrong: a broken mute/deafen/join or a focus steal ships unnoticed until first use.
- Final: Ruling: untracked strays in the working tree (review item 16) — no change: the Plan 1 doc was committed after a privacy scan (37431611); indow_cornersp and ith_subjectp stay untouched per the owner ("mevcut değişiklikler de kaybedilmesin sakın !") — cost if wrong: none.
- Final: Ruling: systemctl start exit code when ExecCondition fails — stands: only the error toast text depends on it, and autostart runs from Game Mode where the condition passes — cost if wrong: a silent non-start without a toast.
- Final: Ruling: server-disconnected after an IPC disconnect on the device — moot: disconnect now runs the UI's own flow (fix 96531542) — cost if wrong: none beyond that path.
- Final: Ruling: WebKitGTK timer throttling in a never-shown window — stands: connect and voice worked on the device (spec 8.1 v1 rows) — cost if wrong: slower UI-side reconnect timers.
- Final: Ruling: second instance takes the socket, IPC mute does not update voiceMutedOnReconnect, no Game Mode tie — stand as accepted v1 limits (spec 6.9) — cost if wrong: as documented there.
- Final: Ruling: user-talking event volume through decky.emit while gaming — stands for v1, not measured — cost if wrong: some Decky backend CPU during play; measure if the owner notices load.
- Final: Ruling: accept loop stops on any accept error (server.rs:93-95) — stands: same as before the branch, errors like EMFILE are rare — cost if wrong: control channel dead until app restart.
- Final: Ruling: audio streams created on a control thread via enable_voice — stands: the types are Send (it compiles) and ALSA streams own their worker threads — cost if wrong: enabling voice from the panel fails on the device (not tested there).

## Deferred minors

- connect returns dispatched:true before the webview registers deck-connect; Connect in the first seconds after boot is lost silently (control/app.rs connect).
- panel error set by refresh is cleared only by run; a stale "FancyMumble is not running" can stay after recovery (index.tsx:133).
- Mute/Deafen toggles read the server echo, so they flip back about 250 ms after a press (index.tsx:179-180).
- _dispatch drops the create_task result; an event task may be garbage collected (main.py:136).
- systemctl wait_for timeout leaves the child running and shows a raw error (main.py:174).
- a subscriber dropped after the 500 ms write timeout keeps its socket open and still thinks it is subscribed (server.rs:45).
- control read_line has no size cap; same-user memory growth only (server.rs:129).
- set_self_mute false while disconnected runs enable_voice and opens audio with no connection; the panel hides the toggles then (control/app.rs mute arm).
- Join on a restricted channel gives no feedback; permission-denied is not forwarded (state/channels.rs:39-42).
- deep link (lib.rs:541-543) and tray (tray.rs:92,223) can still show the main window in background mode.
- socket falls back to /tmp without XDG_RUNTIME_DIR and chmod 0600 runs after bind (desktop.rs:80); the plugin never bridges there anyway.
- unit_text escapes only %; a path with a quote, backslash, $ or newline breaks the unit; only reachable by editing settings.json (main.py:28-35).
