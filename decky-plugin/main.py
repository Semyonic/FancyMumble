"""FancyMumble Decky bridge.

Runs FancyMumble as a systemd user service (`--background`) and talks to its
control socket: one JSON object per line, requests with ids, events after
`subscribe`. App events are forwarded to the frontend as `fancymumble_event`.
"""

import asyncio
import json
import os
from pathlib import Path

import decky

UNIT_NAME = "fancymumble-deck.service"
SOCKET_NAME = "com.fancymumble.app.sock"
RECONNECT_DELAY_S = 2.0
REQUEST_TIMEOUT_S = 10.0
SYSTEMCTL_TIMEOUT_S = 15.0
LINE_LIMIT = 1 << 20


# -- pure helpers (unit tested) -----------------------------------------------

def unit_text(appimage: str) -> str:
    """systemd user unit for the background app. It only starts while Game
    Mode's compositor runs, so a restart after leaving Game Mode is skipped."""
    path = appimage.replace("%", "%%")
    return (
        "[Unit]\n"
        "Description=FancyMumble for Steam Deck Game Mode\n"
        "\n"
        "[Service]\n"
        "ExecCondition=/usr/bin/pgrep -x gamescope-wl\n"
        f'ExecStart="{path}" --background\n'
        "Environment=DISPLAY=:0\n"
        "Restart=on-failure\n"
        "RestartSec=3\n"
    )


def session_env(env: dict, uid: int) -> dict:
    """Environment for host binaries: Decky's backend lacks the session bus
    variables and carries a library path that breaks them (spike S5)."""
    out = {k: v for k, v in env.items() if k != "LD_LIBRARY_PATH"}
    out["XDG_RUNTIME_DIR"] = f"/run/user/{uid}"
    out["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path=/run/user/{uid}/bus"
    return out


def load_settings(path: Path, home: str) -> dict:
    defaults = {"appimage": f"{home}/Applications/FancyMumble.AppImage", "autostart": True}
    try:
        saved = json.loads(path.read_text())
    except (OSError, ValueError):
        saved = {}
    if not isinstance(saved, dict):
        saved = {}
    return {**defaults, **{k: v for k, v in saved.items() if k in defaults}}


def save_settings(path: Path, settings: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(settings, indent=2))


# -- control socket client ----------------------------------------------------

class ControlClient:
    """One long-lived connection to the app's control socket, reconnecting."""

    def __init__(self, path: str, on_event):
        self._path = path
        self._on_event = on_event
        self._writer = None
        self._pending: dict = {}
        self._next_id = 0

    @property
    def connected(self) -> bool:
        return self._writer is not None

    async def run(self) -> None:
        while True:
            try:
                reader, writer = await asyncio.open_unix_connection(self._path, limit=LINE_LIMIT)
            except OSError:
                await asyncio.sleep(RECONNECT_DELAY_S)
                continue
            self._writer = writer
            try:
                self._send({"id": self._new_id(), "cmd": "subscribe"})
                await self._on_event("bridge-connected", None)
                async for raw in reader:
                    self._dispatch(raw)
            except Exception as e:
                # Any failure ends this connection, never the bridge: it reconnects below.
                decky.logger.info(f"control connection ended: {e!r}")
            finally:
                self._writer = None
                for fut in self._pending.values():
                    if not fut.done():
                        fut.set_exception(ConnectionError("FancyMumble closed the connection"))
                self._pending.clear()
                writer.close()
            try:
                await self._on_event("bridge-disconnected", None)
            except Exception as e:
                decky.logger.info(f"bridge-disconnected not delivered: {e!r}")
            await asyncio.sleep(RECONNECT_DELAY_S)

    async def request(self, cmd: str, args: dict | None = None):
        if self._writer is None:
            raise ConnectionError("FancyMumble is not running")
        rid = self._new_id()
        fut = asyncio.get_running_loop().create_future()
        self._pending[rid] = fut
        msg = {"id": rid, "cmd": cmd}
        if args is not None:
            msg["args"] = args
        try:
            self._send(msg)
            return await asyncio.wait_for(fut, REQUEST_TIMEOUT_S)
        finally:
            self._pending.pop(rid, None)

    def _new_id(self) -> int:
        self._next_id += 1
        return self._next_id

    def _send(self, msg: dict) -> None:
        self._writer.write((json.dumps(msg) + "\n").encode())

    def _dispatch(self, raw: bytes) -> None:
        try:
            msg = json.loads(raw)
        except ValueError:
            return
        if not isinstance(msg, dict):
            return
        if "event" in msg:
            asyncio.get_running_loop().create_task(self._on_event(msg["event"], msg.get("data")))
            return
        fut = self._pending.pop(msg.get("id"), None)
        if fut is None or fut.done():
            return
        if msg.get("ok"):
            fut.set_result(msg.get("result"))
        else:
            fut.set_exception(RuntimeError(msg.get("error") or "request failed"))


# -- plugin -------------------------------------------------------------------

class Plugin:
    async def _main(self):
        self.settings_path = Path(decky.DECKY_PLUGIN_SETTINGS_DIR) / "settings.json"
        self.settings = load_settings(self.settings_path, decky.DECKY_USER_HOME)
        self.uid = os.getuid()
        self.client = ControlClient(f"/run/user/{self.uid}/{SOCKET_NAME}", self._forward)
        self.client_task = asyncio.get_running_loop().create_task(self.client.run())
        decky.logger.info("FancyMumble bridge started")

    async def _unload(self):
        # The service keeps running across plugin reloads.
        self.client_task.cancel()
        decky.logger.info("FancyMumble bridge stopped")

    async def _forward(self, name: str, data) -> None:
        await decky.emit("fancymumble_event", name, data)

    # service ------------------------------------------------------------------

    async def _systemctl(self, *args: str) -> tuple:
        proc = await asyncio.create_subprocess_exec(
            "systemctl", "--user", *args,
            env=session_env(dict(os.environ), self.uid),
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
        )
        out, err = await asyncio.wait_for(proc.communicate(), SYSTEMCTL_TIMEOUT_S)
        text = (out or err or b"").decode(errors="replace").strip()
        return proc.returncode, text

    def _unit_path(self) -> Path:
        return Path(decky.DECKY_USER_HOME) / ".config" / "systemd" / "user" / UNIT_NAME

    async def _install_unit(self) -> None:
        path = self._unit_path()
        text = unit_text(self.settings["appimage"])
        if path.exists() and path.read_text() == text:
            return
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        await self._systemctl("daemon-reload")

    async def _start(self) -> str | None:
        appimage = Path(self.settings["appimage"])
        if not os.access(appimage, os.X_OK):
            return f"AppImage not found or not executable: {appimage}"
        await self._install_unit()
        rc, text = await self._systemctl("start", UNIT_NAME)
        return None if rc == 0 else f"systemctl start failed: {text}"

    async def service_status(self) -> dict:
        _, state = await self._systemctl("is-active", UNIT_NAME)
        return {
            "active": state,
            "autostart": bool(self.settings["autostart"]),
            "bridge": self.client.connected,
            "appimage": self.settings["appimage"],
        }

    async def service_set(self, on: bool) -> dict:
        error = None
        if on:
            error = await self._start()
        else:
            await self._systemctl("stop", UNIT_NAME)
        self.settings["autostart"] = bool(on)
        save_settings(self.settings_path, self.settings)
        status = await self.service_status()
        status["error"] = error
        return status

    async def autostart(self) -> dict:
        """Called when the frontend loads (Game Mode only)."""
        status = await self.service_status()
        if self.settings["autostart"] and status["active"] not in ("active", "activating"):
            status["error"] = await self._start()
        return status

    # app commands ---------------------------------------------------------------

    async def snapshot(self):
        return await self.client.request("snapshot")

    async def list_servers(self):
        return await self.client.request("list_servers")

    async def connect(self, server_id: str):
        return await self.client.request("connect", {"server_id": server_id})

    async def disconnect(self):
        return await self.client.request("disconnect")

    async def set_mute(self, muted: bool):
        return await self.client.request("set_self_mute", {"muted": bool(muted)})

    async def set_deaf(self, deafened: bool):
        return await self.client.request("set_self_deaf", {"deafened": bool(deafened)})

    async def join_channel(self, channel_id: int):
        return await self.client.request("join_channel", {"channel_id": int(channel_id)})
