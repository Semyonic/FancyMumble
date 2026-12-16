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

## Phase 0 spike plan rulings

Plan: `docs/superpowers/plans/2026-12-16-steam-deck-phase0-spike.md`. Copied from its execution ledger in order.

- Setup: Ruling: workspace = existing checkout on branch feat/steam-deck-voice (not main), no new worktree -- plan commits only the spec; owner's untracked files stay untouched here -- cost if wrong: a stray file in this checkout's status (spike/ is self-ignored, removed in Task 8).
- Setup: Ruling: TDD not applied -- spike is throwaway by the approved spec (section 8) and plan Scope; no production code; each step is gated by its Expected line and the evidence recorded in spec 8.1 -- cost if wrong: none for production code.
- Setup: Ruling: task-done test command per task = grep that spec 8.1 records the task's check ids -- the plan names no test command -- cost if wrong: weak gate; the evidence itself is in 8.1.
- Setup: Ruling: spike/ is ignored by a self-ignoring spike/.gitignore ("*") instead of .git/info/exclude -- the harness protects .git/ against agent writes; this touches no tracked file and leaves with rm -rf spike/ -- cost if wrong: none.
- Setup: Ruling: Fable reviews at two decision points (after Task 5 on the S1-S4 re-plan triggers; final whole-branch review) -- owner chose "sen yurut" after the offer "ben yurutürüm, Fable karar noktalarinda bakar" -- cost if wrong: two Fable review runs.
- Task 1: Ruling: S1 two-way voice not checked (owner closed the app after connecting); folded into Task 2 Step 2 -- spec S1 pass = starts without errors -- cost if wrong: a Desktop-only voice failure shows up only in Task 5 Step 4.
- Task 1: Ruling: S1 errors judged from the owner's observation -- the app writes no log files by default -- cost if wrong: a silent GTK/WebKit warning goes unrecorded (Task 3's journal captures stderr for the unit route).
- Task 1: Ruling: Game Mode signature captured first (Deck was in Game Mode), AppImage installed before the switch -- same commands, saves one mode switch -- cost if wrong: none.
- Task 2: Ruling: Steps 4 (notification) and 5 (S6 socket mute) skipped at the owner's request ("buralari gec") -- focus stealing is known from desktop.rs:335-337 and headless drops set_focus and notifications (spec 6.2) -- cost if wrong: an unexpected Game Mode notification overlay goes unmeasured until Plan 2 acceptance.
- Task 2: Ruling: cost "after quitting the game" replaced by the no-game samples taken before play (UI visible; UI hidden during shader pre-compile) -- same processes, saves a game restart -- cost if wrong: the hidden-UI no-game sample includes shader pre-compile noise on other processes, not on the measured ones.
- Task 3: Ruling: focus observation for the unit-started GUI was made over the Steam UI, not a running game (the game had closed with FancyMumble) -- headless creates no window, so the result only needs "no window appears" -- cost if wrong: a GUI window could still take focus from a running game.
- Task 4: Ruling: S3 run 1 logged 0 button events. @decky/ui 4.11 types RegisterForControllerInputMessages as (controllerIndex, gamepadButton, isButtonPressed), not an array of {nA,bS}; the spike read arg 0 (a number) as the array. Fixed the spike frontend to accept both shapes, record the arg types once, and log callable errors as nA=-2; reinstall with cp -rT (plain cp -r would nest into the existing dir) and repeat Step 9. Cost if wrong: one more owner reinstall.
- Task 4: Ruling: owner dropped PTT (uses voice activation) and asked to skip the button test; S3 recorded as skipped by the owner, not re-run. Cost if wrong: back-button ids stay unverified on device (only matters if PTT returns).
- Plan 1: Ruling: Tasks 5 (S4), 6 (S8-S10) and 7 (S7) deferred by owner decisions 8 and 9 (voice activation only; fast route, spec 6.9). Cost if wrong: Game Mode tie, suspend, headset switching, Bluetooth and speaker echo stay unmeasured until v1 acceptance or later.
- Plan 1: Ruling: Task 8 (evaluation and Deck cleanup) folded into the v1 plan's Task 7 Step 4. The planned Fable re-plan review after Task 5 was superseded by the owner's direct decision; the final whole-branch review moves to the end of the v1 plan. Cost if wrong: spike files stay on the Deck until then.
