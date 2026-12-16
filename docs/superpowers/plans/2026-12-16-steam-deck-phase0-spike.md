# Steam Deck Game Mode Voice, Plan 1: Phase 0 On-Device Spike

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Measure on the owner's Steam Deck, with no production code, the
platform facts the design depends on (spike checks S1 to S10), record them in
the spec, and leave the Deck as it was.

**Architecture:** Upstream's released AppImage runs unchanged. A throwaway
Decky plugin built from the official template, transient systemd user units
and a standalone PipeWire echo-cancel process probe the rest, driven over SSH
from the Mac. Only the spec is committed; everything else is deleted at the
end.

**Tech Stack:** SSH, systemd `--user` (`systemd-run`), PipeWire and
WirePlumber (`pactl`, `wpctl`, `pipewire -c`), Decky Loader with
decky-plugin-template (TypeScript, `@decky/api`, pnpm, Python), FancyMumble
AppImage.

**Spec:** `docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md`
(section 8: S1 to S10 and the re-plan triggers; section 2 and 6.3: the
performance and latency budgets come from this spike).

**Scope:** Plan 2 (fork AppImage workflow, Rust headless mode, IPC) and Plan 3
(Decky plugin, bridge, routing) are written after this plan from the recorded
results, because S1 to S4 can trigger a re-plan. The fork CI workflow moves to
Plan 2; this spike uses the upstream release.

## Global Constraints

- Git: branch `feat/steam-deck-voice`. Commits in this plan touch only the
  spec. No pushes, resets or force pushes. Untracked `indow_cornersp` and
  `ith_subjectp` stay untouched. No AI attribution or Co-Authored-By lines.
- Local spike files live in `spike/steam-deck/` (listed in
  `.git/info/exclude`), are never committed and are deleted in Task 8 after
  the owner confirms.
- Every shell block runs from the repo root after `. spike/steam-deck/env.sh`,
  which defines `DECK` (the SSH target the owner gives, for example
  `deck@steamdeck.local`) and `mode_check` (Task 1).
- AppImage: `FancyMumble_0.4.0-beta.208_amd64.AppImage` from release
  `v0.4.0-beta.208` of `Fancy-Mumble/FancyMumble`, 110029304 bytes, sha256
  `367d080f7caa00bbdcdf8d288a91a0df4c6ed2a308ab75f88a25285eeb6935b5` (GitHub
  asset digest), installed at `~/Applications/FancyMumble.AppImage`.
- On the Deck: no `steamos-readonly disable`, no `pacman`, files only under
  `/home/deck`, no edits to Steam Input layouts. Spike names: units
  `fm-spike-*`, always started with `systemd-run --user --collect`; files in
  `~/fm-spike/`, `~/fm-spike-plugin/` and `~/.config/pipewire/**/fm-spike-ec.conf`.
- Kept after the spike: the AppImage, the owner's FancyMumble setup (server,
  certificate) and the non-Steam shortcut. Everything else is reverted in
  Task 8.
- `sudo` runs only in the owner's own terminal (`ssh -t`), where the owner
  types the password. The password never goes into a file, a command line or
  a log. Never print `passwords.json` or certificate files.
- Every `rm -rf` and every restore of WirePlumber state needs the owner's OK
  first.
- A Game Mode step starts with `mode_check` printing `GAME`, a Desktop Mode
  step with `DESKTOP`; a mismatch stops the step. No SSH command runs while
  the Deck switches modes or is suspended.
- Far side for voice checks: the owner's FancyMumble on the Mac, same server
  and channel, headphones on the Mac.
- Results go into a new `### 8.1 Spike results` at the end of section 8 of
  the spec: per check the date, the mode, pass, fail or partial, and the
  evidence (an output excerpt, or the owner's observation marked "owner
  observed").

## Review Focus

1. The spike leaves the Deck changed: units, the echo-cancel process or
   drop-in, a stream target WirePlumber remembers (it would later send the
   desktop GUI's capture to the wrong mic), default devices, card profiles,
   the spike plugin. Task 6 Step 1 records defaults and backs up WirePlumber
   state; Task 8 Step 3 compares and restores.
2. A Game Mode check runs in Desktop Mode, where the environment and
   compositor differ. `mode_check` gates every mode-specific step.
3. A leftover FancyMumble instance skews a result: Linux has no single-instance
   guard (`platform/mod.rs:70-72` only handles `--action`) and a new instance
   unlinks and takes the socket (`desktop.rs:283`). Task 2 Step 1, Task 3
   Steps 1 and 5 and Task 5 Step 4 check that none runs.
4. Suspend or a mode switch drops the SSH session or restarts the user manager
   and hides what happened. The suspend ticker runs as a transient unit and is
   read in a new session (Task 6 Step 2); Task 5 records the user manager's
   start time around each switch.
5. A wrong or partial AppImage. Task 1 Step 5 checks size and sha256 against
   the release digest.

---

### Task 1: Deck access, baseline and AppImage (S1)

**Files:**
- Create (local, excluded): `spike/steam-deck/env.sh`,
  `spike/steam-deck/baseline/{inventory,game-mode,desktop-mode,audio}.txt`
- Modify: the spec (add `### 8.1 Spike results`)

**Interfaces:**
- Produces: `env.sh` with `DECK` and `mode_check()` (prints `GAME` or
  `DESKTOP`); baseline files used by Tasks 5, 6 and 8.

- [ ] **Step 1: Exclude the spike directory, write `env.sh`, check SSH**

```bash
mkdir -p spike/steam-deck/baseline
x=$(git rev-parse --git-path info/exclude); grep -qx 'spike/' "$x" || echo 'spike/' >> "$x"
git status --porcelain | grep -c spike                 # expect 0
printf "DECK='%s'\n" '<target from the owner>' > spike/steam-deck/env.sh
. spike/steam-deck/env.sh
ssh -o BatchMode=yes "$DECK" 'echo ok'                # expect: ok
```

If it fails, the owner runs `ssh-copy-id <target>` once in their own terminal
(this also accepts the host key).

- [ ] **Step 2: Record the inventory**

```bash
ssh "$DECK" 'grep -E "^(NAME|VERSION_ID|BUILD_ID)=" /etc/os-release; uname -r; ldd --version | head -1
pipewire --version; wireplumber --version 2>/dev/null
echo "uid=$(id -u) XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR"; loginctl show-user "$(id -un)" -p Linger
for c in python3 nc socat rsync curl pactl wpctl systemd-run; do printf "%s: " $c; command -v $c || echo missing; done
stat -c "%n %U %a" ~/homebrew ~/homebrew/plugins; ls ~/homebrew/plugins; cat ~/homebrew/services/.loader.version 2>/dev/null
ls -l /dev/fuse; df -h /home | tail -1' > spike/steam-deck/baseline/inventory.txt
cat spike/steam-deck/baseline/inventory.txt
```

Expected: every line filled. If the Decky version is below 3.0, stop and ask
the owner (the template targets `@decky/api`).

- [ ] **Step 3: Find each mode's signature and define `mode_check`**

The owner puts the Deck in Game Mode, then:

```bash
ssh "$DECK" 'ps -eo comm= | sort -u | grep -i -E "gamescope|kwin|plasma"; echo ---; systemctl --user list-units --state=active --no-legend --plain | awk "{print \$1}" | sort' \
  > spike/steam-deck/baseline/game-mode.txt
```

The owner switches to Desktop Mode; run the same command into
`desktop-mode.txt`. Expected: a process name that appears only in
`game-mode.txt`. Use it:

```bash
cat >> spike/steam-deck/env.sh <<'EOF'
mode_check() { ssh "$DECK" "ps -eo comm= | grep -qx '<GAME_MODE_NAME>' && echo GAME || echo DESKTOP"; }
EOF
. spike/steam-deck/env.sh; mode_check                 # expect: DESKTOP
```

- [ ] **Step 4: Record the audio baseline (Desktop Mode)**

```bash
ssh "$DECK" 'wpctl status; echo ---; pactl list short modules; echo ---; pactl list short sources; pactl list short sinks; echo ---; systemctl --user show-environment' \
  > spike/steam-deck/baseline/audio.txt
```

Expected: non-empty; the default sink and source are the `*` entries under
Audio in `wpctl status`.

- [ ] **Step 5: Install and verify the AppImage**

```bash
ssh "$DECK" 'mkdir -p ~/Applications && curl -fL -o ~/Applications/FancyMumble.AppImage https://github.com/Fancy-Mumble/FancyMumble/releases/download/v0.4.0-beta.208/FancyMumble_0.4.0-beta.208_amd64.AppImage && chmod +x ~/Applications/FancyMumble.AppImage && stat -c %s ~/Applications/FancyMumble.AppImage && sha256sum ~/Applications/FancyMumble.AppImage'
```

Expected: `110029304` and
`367d080f7caa00bbdcdf8d288a91a0df4c6ed2a308ab75f88a25285eeb6935b5`. On a
mismatch, delete the file and download once more; a second mismatch stops the
task.

- [ ] **Step 6: S1, run and set up in Desktop Mode**

`mode_check` prints `DESKTOP`. The owner opens
`~/Applications/FancyMumble.AppImage` from the file manager, adds the server
and certificate, connects and enables voice; the Mac joins the same channel.

```bash
ssh "$DECK" 'ps -eo pid,rss,args | grep -i -E "[m]ount_fancy|[w]ebkit"; ls -la ~/.config/com.fancymumble.app ~/.local/share/com.fancymumble.app 2>&1'
```

Pass: the GUI opens and both sides hear each other. Record the process names
and which directory holds `servers.json`, `passwords.json` and
`preferences.json` (evidence for the preferences-path finding in section 3).
If the start fails with a FUSE error, retry with
`--appimage-extract-and-run` and record.

- [ ] **Step 7: Record and commit**

Write `### 8.1 Spike results` with the inventory highlights (SteamOS,
PipeWire, WirePlumber and Decky versions, linger), the mode signature and S1.

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck baseline and spike S1"
```

### Task 2: Voice during play, notification and legacy socket (S2 GUI route, S6)

S2 is split in this plan. This task measures voice and cost with the GUI
started as a non-Steam game (connecting needs clicks). Task 3 checks the start
from a systemd unit. Voice from a unit-started headless process is verified in
Plan 2. Record the split in 8.1.

**Files:**
- Modify: the spec (8.1)
- Create on the Deck: `~/fm-spike/qa.py`

- [ ] **Step 1: Add the non-Steam shortcut (Desktop Mode)**

The owner adds `~/Applications/FancyMumble.AppImage` with Steam's "Add a
Non-Steam Game to My Library", then quits FancyMumble.

```bash
ssh "$DECK" 'pgrep -f -i "[m]ount_fancy" || echo none'    # expect: none
```

- [ ] **Step 2: Voice during a game**

The owner switches to Game Mode; `mode_check` prints `GAME`. The owner starts
FancyMumble from the library, connects, enables voice, starts any installed
game and talks during play.
Pass: the Mac side and the owner hear each other during play.

- [ ] **Step 3: Measure cost with the game running, then after quitting it**

```bash
ssh "$DECK" 'top -b -d 5 -n 2 -p "$(pgrep -d, -f -i "[m]ount_fancy|[w]ebkit")" | awk "/^ *PID/{n++} n==2"'
```

Expected: one row per FancyMumble and WebKit process. Record the summed RES
(MiB) and %CPU for both runs.

- [ ] **Step 4: Notification check**

During play the Mac sends a text message to the channel. Record (owner
observed) whether anything appears over the game and whether the game loses
focus.

- [ ] **Step 5: S6, legacy socket action during play**

```bash
ssh "$DECK" 'mkdir -p ~/fm-spike && cat > ~/fm-spike/qa.py' <<'EOF'
import os, socket, sys
path = os.path.join(os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}"), "com.fancymumble.app.sock")
s = socket.socket(socket.AF_UNIX)
s.connect(path)
s.sendall(sys.argv[1].encode())
s.shutdown(socket.SHUT_WR)
s.close()
EOF
ssh "$DECK" 'python3 ~/fm-spike/qa.py mute'
```

Pass: the Mac shows the owner muted. Record (owner observed) whether the game
lost focus (expected today, `desktop.rs:335-337`). Run it again to unmute. If
the inventory shows no `python3`, use the spec's form
`printf mute | nc -U "$XDG_RUNTIME_DIR/com.fancymumble.app.sock"`.

- [ ] **Step 6: Record and commit**

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S2 GUI route and S6"
```

### Task 3: Start from a systemd user unit in Game Mode (S2 unit route)

**Files:**
- Modify: the spec (8.1)

- [ ] **Step 1: Free the instance**

The owner exits FancyMumble in Steam.

```bash
ssh "$DECK" 'pgrep -f -i "[m]ount_fancy" || echo none'    # expect: none
```

- [ ] **Step 2: Compare the user manager's environment with Steam's**

`mode_check` prints `GAME`.

```bash
ssh "$DECK" 'systemctl --user show-environment | grep -E "^(DISPLAY|WAYLAND_DISPLAY|GAMESCOPE_WAYLAND_DISPLAY|XAUTHORITY|XDG_SESSION_TYPE)="; echo ---; tr "\0" "\n" < /proc/$(pgrep -x steam | head -1)/environ | grep -E "^(DISPLAY|WAYLAND_DISPLAY|GAMESCOPE_WAYLAND_DISPLAY|XAUTHORITY|XDG_SESSION_TYPE)="'
```

Record which variables Steam has that the user manager lacks.

- [ ] **Step 3: Start the AppImage as a transient user unit**

```bash
ssh "$DECK" 'systemd-run --user --collect --unit fm-spike-app ~/Applications/FancyMumble.AppImage; sleep 10; systemctl --user is-active fm-spike-app; journalctl --user -u fm-spike-app --no-pager | tail -20; ps -eo rss,args | grep -i -E "[m]ount_fancy|[w]ebkit"'
```

Record `is-active`, the log tail (GTK or display errors) and the processes.
Record (owner observed) whether a window appeared in Game Mode and whether it
took focus.

- [ ] **Step 4: Retry with Steam's display variables (only if Step 3 failed on the display)**

```bash
ssh "$DECK" 'systemd-run --user --collect --unit fm-spike-app2 --setenv=DISPLAY=<value from Step 2> ~/Applications/FancyMumble.AppImage; sleep 10; systemctl --user is-active fm-spike-app2; journalctl --user -u fm-spike-app2 --no-pager | tail -20'
```

Add `--setenv=XAUTHORITY=<value>` if Steam has one. Record the smallest set
that works.

- [ ] **Step 5: Stop and verify nothing is left**

```bash
ssh "$DECK" 'systemctl --user stop fm-spike-app fm-spike-app2 2>/dev/null; systemctl --user list-units "fm-spike*" --all --no-legend; pgrep -f -i "[m]ount_fancy" || echo none'
```

Expected: no unit lines, then `none`.

- [ ] **Step 6: Record and commit**

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S2 unit route"
```

### Task 4: Throwaway Decky plugin for back buttons and bridge environment (S3, S5)

**Files (local, excluded, never committed):**
- Create: `spike/steam-deck/fm-spike/` (clone of decky-plugin-template)
- Modify: `spike/steam-deck/fm-spike/plugin.json`, `main.py`, `src/index.tsx`
- Modify: the spec (8.1)

**Interfaces:**
- Backend callable `log_buttons(rows: list[dict]) -> None`. Each row is
  `{"nA": int, "bS": bool, "t": int}` (`t` = frontend `Date.now()`, ms). The
  backend adds `rt` (its receipt time, ms since epoch) and appends one
  `json.dumps` line per row to `~/fm-spike/buttons.log`. A row with `nA: -1`
  is a load marker the frontend sends once each time it loads.
- Backend writes `~/fm-spike/env-probe.json` on load:
  `{"env": {name: value}, "inherited": {cmd: {"rc", "out", "err"}}, "session": {cmd: {...}}}`.
- Consumed by Task 5 (load markers) and Task 6 (events around suspend).

- [ ] **Step 1: Clone the template**

```bash
git clone --depth 1 https://github.com/SteamDeckHomebrew/decky-plugin-template spike/steam-deck/fm-spike
git -C spike/steam-deck/fm-spike log -1 --format=%h      # record the template commit
```

- [ ] **Step 2: Edit `plugin.json`**

Set `"name": "FM Spike"` and `"flags": ["debug"]` (no root flag, so the
backend runs as `deck`); keep `api_version`.

- [ ] **Step 3: Write the backend in `main.py`**

`class Plugin` with:
- `async def log_buttons(self, rows: list[dict]) -> None`, appending to
  `Path(decky.DECKY_USER_HOME) / "fm-spike" / "buttons.log"` (parent created
  if missing), `rt = time.time_ns() // 1_000_000`.
- `async def _main(self) -> None`, which runs
  `["systemctl", "--user", "show-environment"]`, `["pactl", "info"]` and
  `["wpctl", "status"]` under two environments with
  `asyncio.create_subprocess_exec` and a 10 s `asyncio.wait_for`:
  - `inherited`: `os.environ` as is;
  - `session`: `os.environ` without `LD_LIBRARY_PATH`, plus
    `XDG_RUNTIME_DIR=/run/user/<os.getuid()>` and
    `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<os.getuid()>/bus`.

  It keeps `rc` and the first 300 characters of stdout and stderr, adds `env`
  with `USER`, `HOME`, `LD_LIBRARY_PATH`, `XDG_RUNTIME_DIR`,
  `DBUS_SESSION_BUS_ADDRESS`, `DISPLAY` and `PATH`, and writes
  `env-probe.json`.

- [ ] **Step 4: Register the listener and the load marker in `src/index.tsx`**

Inside the `definePlugin` factory, not in a panel component. Keep the
template's `titleView` and `icon`; the panel content is the text
"FM Spike: logging buttons"; `onDismount` calls `reg.unregister()`.

```tsx
declare const SteamClient: any;
type Row = { nA: number; bS: boolean; t: number };
const logButtons = callable<[rows: Row[]], void>("log_buttons");

// inside definePlugin(() => { ... }):
const mark = () => { logButtons([{ nA: -1, bS: true, t: Date.now() }]).catch(() => setTimeout(mark, 2000)); };
mark();
const reg = SteamClient.Input.RegisterForControllerInputMessages((events: any[]) => {
  void logButtons(events.map((e) => ({ nA: e.nA, bS: e.bS, t: Date.now() })));
});
```

Source of the API shape: Deckcord `src/components/buttons/PushToTalk.tsx`.

- [ ] **Step 5: Build**

```bash
pnpm -C spike/steam-deck/fm-spike install && pnpm -C spike/steam-deck/fm-spike build && ls spike/steam-deck/fm-spike/dist/index.js   # expect: the path
```

- [ ] **Step 6: Copy to the Deck**

```bash
rsync -a --delete --exclude node_modules --exclude .git spike/steam-deck/fm-spike/ "$DECK":fm-spike-plugin/
```

Use `scp -r` if the inventory shows no `rsync` on the Deck.

- [ ] **Step 7: Install (owner, own terminal)**

```bash
ssh -t <target> 'sudo cp -r ~/fm-spike-plugin ~/homebrew/plugins/fm-spike && sudo systemctl restart plugin_loader'
```

Pass: in Game Mode the QAM's Decky tab lists "FM Spike", and
`ssh "$DECK" 'grep -c "\"nA\": -1" ~/fm-spike/buttons.log'` prints 1 or more.

- [ ] **Step 8: S5, read the environment probe**

```bash
ssh "$DECK" 'cat ~/fm-spike/env-probe.json'
```

Pass: one variant where all three commands return `rc` 0. Record both
variants and the env values.

- [ ] **Step 9: S3, back buttons in a game, and button latency**

`mode_check` prints `GAME`. The owner starts a game and, in this order,
presses and holds about 1 s, then releases, L4, L5, R4, R5, then presses A
once. Record (owner observed) whether the game reacted to a back button.

```bash
ssh "$DECK" 'tail -n 80 ~/fm-spike/buttons.log'
ssh "$DECK" 'cat ~/fm-spike/buttons.log' | python3 -c 'import json,statistics,sys; d=[r["rt"]-r["t"] for r in map(json.loads, sys.stdin) if r["nA"] >= 0]; print(len(d), statistics.median(d), max(d))'
```

Pass: four distinct `nA` values in press order, each with `bS` true then
false, and the game ignored them. Record each button's id and the
button-to-backend latency (count, median, max in ms).

- [ ] **Step 10: Record and commit**

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S3 and S5"
```

### Task 5: Tie a service to Game Mode (S4)

**Files:**
- Modify: the spec (8.1)

**Interfaces:**
- Consumes: `spike/steam-deck/baseline/{game-mode,desktop-mode}.txt`
  (Task 1 Step 3); load markers in `buttons.log` (Task 4).

- [ ] **Step 1: List units active only in Game Mode, note the user manager's start**

```bash
comm -13 <(sed '1,/^---$/d' spike/steam-deck/baseline/desktop-mode.txt | sort) <(sed '1,/^---$/d' spike/steam-deck/baseline/game-mode.txt | sort)
ssh "$DECK" 'ps -o lstart= -p "$(pgrep -u "$(id -u)" -x systemd)"; grep -c "\"nA\": -1" ~/fm-spike/buttons.log'
```

Record the candidates (try names that mention gamescope first), the start
time and the marker count.

- [ ] **Step 2: Start a bound transient unit in Game Mode**

`mode_check` prints `GAME`.

```bash
ssh "$DECK" 'systemd-run --user --collect --unit fm-spike-tie -p BindsTo=<CANDIDATE> -p After=<CANDIDATE> sleep infinity; systemctl --user is-active fm-spike-tie'   # expect: active
```

- [ ] **Step 3: Switch to Desktop Mode and check**

The owner switches; `mode_check` prints `DESKTOP`.

```bash
ssh "$DECK" 'systemctl --user is-active fm-spike-tie; ps -o lstart= -p "$(pgrep -u "$(id -u)" -x systemd)"; systemctl is-active plugin_loader; grep -c "\"nA\": -1" ~/fm-spike/buttons.log'
```

Pass: `fm-spike-tie` is `inactive`. Record:
- whether the user manager restarted (start time changed; if so, the stop
  came from that, not from `BindsTo`);
- whether `plugin_loader` runs in Desktop Mode;
- whether the marker count grew (the frontend also loads in Desktop Mode,
  against the assumption in 6.5).

If `fm-spike-tie` is still active: stop it, return to Game Mode and repeat
Step 2 with the next candidate.

- [ ] **Step 4: The GUI in Desktop Mode**

The owner starts the FancyMumble GUI; it opens and connects; the owner quits
it.

```bash
ssh "$DECK" 'pgrep -f -i "[m]ount_fancy" || echo none'    # expect: none
```

- [ ] **Step 5: Return to Game Mode**

The owner switches back; `mode_check` prints `GAME`. Run the Step 3 command
again.
Pass: the marker count grew by one (the frontend loaded again and would start
the service). Record the user manager's start time.

```bash
ssh "$DECK" 'systemctl --user list-units "fm-spike*" --all --no-legend'   # expect: empty
```

- [ ] **Step 6: Record and commit**

Record the working `BindsTo` target, or "none found" with the evidence, and
the per-mode behavior of the frontend, backend and user manager.

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S4"
```

### Task 6: Suspend, wired and Bluetooth headsets (S8, S9, S10)

These run before S7 so that no FancyMumble stream has been moved yet. S8's
"PTT held at suspend" is checked at the input level here; the transmit side is
part of Plan 3's acceptance. Record this in 8.1.

**Files:**
- Modify: the spec (8.1)
- Create (local, excluded): `spike/steam-deck/baseline/defaults-before.txt`
- Create on the Deck: `~/fm-spike/wp-state-before/` (backup, removed in Task 8)

- [ ] **Step 1: Record defaults and back up WirePlumber state**

No headset connected. `mode_check` prints `GAME`.

```bash
ssh "$DECK" 'wpctl inspect @DEFAULT_AUDIO_SINK@ | grep -w node.name; wpctl inspect @DEFAULT_AUDIO_SOURCE@ | grep -w node.name' \
  > spike/steam-deck/baseline/defaults-before.txt
ssh "$DECK" 'cp -a ~/.local/state/wireplumber ~/fm-spike/wp-state-before && ls ~/fm-spike/wp-state-before'
```

Expected: two `node.name` lines; a non-empty listing.

- [ ] **Step 2: S8, suspend and resume during a call with R5 held**

The owner starts FancyMumble from the library, connects and enables voice.

```bash
ssh "$DECK" 'systemd-run --user --collect --unit fm-spike-ticker /bin/sh -c "while :; do echo tick; sleep 1; done"'
```

The owner holds R5, presses the power button, releases R5 once the screen is
off, waits 30 s, wakes the Deck and presses R5 once. In a new SSH session:

```bash
ssh "$DECK" 'journalctl --user -u fm-spike-ticker --no-pager -o short-unix' | awk '$NF == "tick" { t = int($1); if (p && t - p > 5) print p, t, t - p; p = t }'
ssh "$DECK" 'tail -n 12 ~/fm-spike/buttons.log; systemctl --user stop fm-spike-ticker'
```

Expected: one gap of about 30 s. Record whether R5's release arrived (before
suspend, after resume, or never) and whether events arrive after resume.
Record (owner and Mac observed): still connected, and voice both ways without
action.

- [ ] **Step 3: S9, wired headset plug and unplug**

During the call the owner plugs in a wired headset, waits 30 s, then unplugs.
After each change:

```bash
ssh "$DECK" 'pactl list sinks | grep -E "Name:|Active Port"; pactl list sources | grep -E "Name:|Active Port"; pactl list sink-inputs | grep -E "^Sink Input #|application.name|Sink:"; pactl list source-outputs | grep -E "^Source Output #|application.name|Source:"'
```

Record which nodes and ports FancyMumble's streams use, and (owner and Mac
observed) whether audio followed each change without restarting FancyMumble.

- [ ] **Step 4: S10, Bluetooth headset (skip if the owner has none)**

The owner connects the headset during the call.

```bash
ssh "$DECK" 'pactl list cards | grep -E "Name: bluez|Active Profile|headset|a2dp"; pactl list source-outputs | grep -E "^Source Output #|application.name|Source:"'
```

Record the active profile, FancyMumble's capture source and (owner observed)
game audio quality. If capture is not on the headset mic: record the active
profile name, switch the card to its headset profile with
`pactl set-card-profile <card> <headset profile>`, move capture with
`pactl move-source-output <ID> <headset source>`, and record quality (owner)
and the Mac's view of the headset mic. Then move capture to the Deck mic
(source name from `audio.txt`), wait 5 s and record the profile again. If it
did not return to the recorded A2DP profile by itself, set that profile back
and record that it did not.
Pass: with the Deck mic the profile is an A2DP one and quality is high.

- [ ] **Step 5: Record and commit**

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S8 to S10"
```

### Task 7: Echo cancellation and the Speakers threshold (S7)

**Files:**
- Modify: the spec (8.1)
- Create on the Deck (removed in Task 8): `~/.config/pipewire/fm-spike-ec.conf`

**Interfaces:**
- Consumes: `defaults-before.txt` (Task 6 Step 1), the store directory found
  in Task 1 Step 6.

- [ ] **Step 1: Echo cancellation in monitor mode, as a separate PipeWire client**

This needs no PipeWire restart, so it is the method production could use.

```bash
ssh "$DECK" 'cat > ~/.config/pipewire/fm-spike-ec.conf' <<'EOF'
context.properties = { log.level = 2 }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt args = { nice.level = -11 } flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-echo-cancel
      args = {
        library.name = aec/libspa-aec-webrtc
        monitor.mode = true
        source.props = { node.name = "fm_spike_ec_source" }
      }
    }
]
EOF
ssh "$DECK" 'sed -n "/context.modules/,\$p" /usr/share/pipewire/filter-chain.conf | grep "name ="'
ssh "$DECK" 'systemd-run --user --collect --unit fm-spike-ec pipewire -c fm-spike-ec.conf; sleep 3; pactl list short sources | grep fm_spike_ec_source || journalctl --user -u fm-spike-ec --no-pager | tail -10'
```

The second command lists the base modules of the Deck's own client config;
add any that the file above lacks and start again. Pass: a
`fm_spike_ec_source` line.

Fallbacks, recorded with the reason:
- B, the module fails to load in a client: put the same echo-cancel module
  block in `~/.config/pipewire/pipewire.conf.d/fm-spike-ec.conf` and run
  `systemctl --user restart pipewire pipewire-pulse wireplumber` before
  FancyMumble or a game starts (a restart cuts running audio).
- C, `monitor.mode` is rejected in both: the spec's fallback (6.7).
  `pactl load-module module-echo-cancel aec_method=webrtc` (record the module
  id); make its source and sink the defaults with `pactl set-default-source`
  and `pactl set-default-sink`; rate as in Step 3; then restore both defaults
  by name from `defaults-before.txt` and run `pactl unload-module <id>`.

- [ ] **Step 2: Move FancyMumble's capture stream**

No headset connected. FancyMumble runs, connected, voice on.

```bash
ssh "$DECK" 'pactl list source-outputs | grep -E "^Source Output #|application.name|application.process.binary|Source:"'
ssh "$DECK" 'pactl move-source-output <ID> fm_spike_ec_source; pactl list short source-outputs; pactl list short sources'
```

Pass: the move succeeds and the stream's source index is
`fm_spike_ec_source`'s.

- [ ] **Step 3: Speakers comparison, judged by the far side**

With game audio on the Deck speakers and the owner talking, the Mac
(headphones) rates 30 s each of (a) capture on the raw mic
(`pactl move-source-output <ID> @DEFAULT_SOURCE@`) and (b) capture on
`fm_spike_ec_source`. For each, the Mac rates the echo of its own voice and
the game audio it hears as none, faint or clear.
Pass: (b) has no clear echo of the Mac's voice and less game audio than (a).

- [ ] **Step 4: Speakers voice-activity threshold**

In (b), with game audio playing and the owner silent, the owner raises the
voice activation threshold in FancyMumble's audio settings until the Mac sees
no talking indicator for 30 s, then checks that normal speech still
transmits.

```bash
ssh "$DECK" 'grep -o "\"vad_threshold\":[^,}]*" ~/.local/share/com.fancymumble.app/preferences.json ~/.config/com.fancymumble.app/preferences.json 2>/dev/null'
```

Record the value shown in the settings and the stored `vad_threshold`, then
set the threshold back to its previous value.

- [ ] **Step 5: Record and commit**

Record which echo-cancel variant worked and whether per-stream moves work.

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): record Deck spike S7"
```

### Task 8: Evaluate, update the design, clean up

**Files:**
- Modify: the spec (8.1 summary; sections 2, 6.2, 6.3, 6.5, 6.6, 6.7 where
  results settle them; section 12)

- [ ] **Step 1: Summary and re-plan triggers**

Add to 8.1 a table of S1 to S10 (pass, fail or partial; one line of
evidence) and evaluate the three triggers of section 8: GTK/WebKit (S1, S2),
PTT input (S3), Game Mode tie (S4). End with one decision line: "Proceed with
approach 1" or "Re-plan: <reason>".

- [ ] **Step 2: Fold the settled facts into the design**

Only where a result exists:
- 6.5: the unit's display variables, the tie mechanism, which of the
  frontend, backend and user manager run or restart per mode;
- 6.6: the back-button ids;
- 6.7: the echo-cancel variant and how production loads it, whether
  per-stream moves work, whether WirePlumber remembers moved stream targets,
  the Speakers threshold, the Bluetooth profile behavior;
- 6.2: the observed notification behavior;
- section 2: the performance budget. Headless RSS and CPU during a call stay
  below the GUI route's values from Task 2 Step 3;
- 6.3 and section 12: the measured button-to-backend latency and, as a
  designer's call, the budget for button press to first voice packet.

- [ ] **Step 3: Restore the Deck and verify (Desktop Mode)**

The owner quits FancyMumble; `mode_check` prints `DESKTOP`.

```bash
ssh "$DECK" 'systemctl --user stop "fm-spike*"; rm -f ~/.config/pipewire/fm-spike-ec.conf ~/.config/pipewire/pipewire.conf.d/fm-spike-ec.conf; diff -r ~/fm-spike/wp-state-before ~/.local/state/wireplumber'
```

If fallback B ran in Task 7, also run
`systemctl --user restart pipewire pipewire-pulse wireplumber`. If the diff is
not empty, show it to the owner; with their OK:

```bash
ssh "$DECK" 'systemctl --user stop wireplumber && rm -rf ~/.local/state/wireplumber && cp -a ~/fm-spike/wp-state-before ~/.local/state/wireplumber && systemctl --user start wireplumber'
```

Then:

```bash
ssh "$DECK" 'systemctl --user list-units "fm-spike*" --all --no-legend; echo ---; pactl list short modules | grep -i echo; echo ---; wpctl inspect @DEFAULT_AUDIO_SINK@ | grep -w node.name; wpctl inspect @DEFAULT_AUDIO_SOURCE@ | grep -w node.name; echo ---; pactl list short sources | grep fm_spike'
```

Pass: no unit lines, no echo module, the two `node.name` lines equal
`defaults-before.txt`, no `fm_spike` source.

- [ ] **Step 4: Remove the spike files from the Deck (owner confirms)**

The owner runs in their own terminal:

```bash
ssh -t <target> 'sudo rm -rf ~/homebrew/plugins/fm-spike && sudo systemctl restart plugin_loader'
```

Then:

```bash
ssh "$DECK" 'rm -rf ~/fm-spike ~/fm-spike-plugin; ls ~/homebrew/plugins'
```

Pass: the plugin list equals the one in `inventory.txt`.

- [ ] **Step 5: Remove the local spike files (owner confirms)**

```bash
rm -rf spike/
sed -i '' '/^spike\/$/d' "$(git rev-parse --git-path info/exclude)"
git status --porcelain
```

Expected: only `?? indow_cornersp`, `?? ith_subjectp` and the modified spec.

- [ ] **Step 6: Commit**

```bash
git add docs/superpowers/specs/2026-12-16-steam-deck-game-mode-voice-design.md
git commit -m "docs(spec): Deck spike results and decisions"
```

- [ ] **Step 7: Hand off**

If the decision line says proceed, write Plan 2 (fork AppImage workflow, Rust
headless mode, IPC) and Plan 3 (Decky plugin, bridge, routing) from the
updated spec with superpowers:writing-plans. If it says re-plan, return to the
owner with the evidence first.
