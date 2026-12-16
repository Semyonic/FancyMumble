"""Tests for the pure helpers in main.py. Run: python3 -m unittest discover -s tests"""

import asyncio
import json
import logging
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

# main.py imports the loader's `decky` module; a stub is enough here.
_decky = types.ModuleType("decky")
_decky.logger = logging.getLogger("decky-stub")
sys.modules.setdefault("decky", _decky)
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import main  # noqa: E402


class UnitTextTest(unittest.TestCase):
    def test_runs_appimage_in_background_with_display(self):
        text = main.unit_text("/home/deck/Applications/FancyMumble.AppImage")
        self.assertIn('ExecStart="/home/deck/Applications/FancyMumble.AppImage" --background\n', text)
        self.assertIn("Environment=DISPLAY=:0\n", text)
        self.assertIn("Restart=on-failure\n", text)

    def test_only_starts_in_game_mode(self):
        self.assertIn("ExecCondition=/usr/bin/pgrep -x gamescope-wl\n", main.unit_text("/a"))

    def test_escapes_percent_in_path(self):
        self.assertIn('ExecStart="/x/100%%.AppImage" --background', main.unit_text("/x/100%.AppImage"))


class SessionEnvTest(unittest.TestCase):
    def test_drops_library_path_and_sets_session_bus(self):
        env = main.session_env({"LD_LIBRARY_PATH": "/tmp/_MEI1", "HOME": "/home/deck"}, 1000)
        self.assertNotIn("LD_LIBRARY_PATH", env)
        self.assertEqual(env["HOME"], "/home/deck")
        self.assertEqual(env["XDG_RUNTIME_DIR"], "/run/user/1000")
        self.assertEqual(env["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/run/user/1000/bus")


class SettingsTest(unittest.TestCase):
    def test_defaults_when_file_missing(self):
        with tempfile.TemporaryDirectory() as d:
            s = main.load_settings(Path(d) / "settings.json", "/home/deck")
        self.assertEqual(s, {"appimage": "/home/deck/Applications/FancyMumble.AppImage", "autostart": True})

    def test_saved_values_win_and_unknown_keys_are_dropped(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "settings.json"
            path.write_text('{"autostart": false, "junk": 1}')
            s = main.load_settings(path, "/home/deck")
        self.assertEqual(s["autostart"], False)
        self.assertNotIn("junk", s)

    def test_save_then_load_round_trips(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "sub" / "settings.json"
            main.save_settings(path, {"appimage": "/a", "autostart": False})
            self.assertEqual(main.load_settings(path, "/home/deck"), {"appimage": "/a", "autostart": False})


class ControlClientTest(unittest.IsolatedAsyncioTestCase):
    async def test_request_reply_and_events(self):
        with tempfile.TemporaryDirectory() as d:
            path = str(Path(d) / "s.sock")

            async def handle(reader, writer):
                async for raw in reader:
                    msg = json.loads(raw)
                    reply = {"id": msg["id"], "ok": True, "result": {"cmd": msg["cmd"], "args": msg.get("args")}}
                    writer.write((json.dumps(reply) + "\n").encode())
                    if msg["cmd"] == "subscribe":
                        writer.write(b'{"event":"user-talking","data":[3,true]}\n')
                    await writer.drain()

            server = await asyncio.start_unix_server(handle, path)
            events = []

            async def on_event(name, data):
                events.append((name, data))

            client = main.ControlClient(path, on_event)
            task = asyncio.create_task(client.run())
            try:
                for _ in range(200):
                    if ("user-talking", [3, True]) in events:
                        break
                    await asyncio.sleep(0.01)
                self.assertIn(("bridge-connected", None), events)
                self.assertIn(("user-talking", [3, True]), events)
                result = await client.request("join_channel", {"channel_id": 4})
                self.assertEqual(result, {"cmd": "join_channel", "args": {"channel_id": 4}})
            finally:
                task.cancel()
                server.close()
                await server.wait_closed()

    async def _run_against(self, on_subscribe: bytes, on_event):
        """Serve `on_subscribe` after each subscribe; return (task, cleanup)."""
        d = tempfile.TemporaryDirectory()
        path = str(Path(d.name) / "s.sock")

        async def handle(reader, writer):
            async for raw in reader:
                msg = json.loads(raw)
                writer.write((json.dumps({"id": msg["id"], "ok": True, "result": {}}) + "\n").encode())
                if msg["cmd"] == "subscribe":
                    writer.write(on_subscribe)
                await writer.drain()

        server = await asyncio.start_unix_server(handle, path)
        task = asyncio.create_task(main.ControlClient(path, on_event).run())

        async def cleanup():
            task.cancel()
            server.close()
            await server.wait_closed()
            d.cleanup()

        return task, cleanup

    async def test_failed_emit_does_not_end_the_bridge(self):
        events = []

        async def on_event(name, data):
            if not events:
                events.append(("raised", name))
                raise RuntimeError("frontend gone")
            events.append((name, data))

        with mock.patch.object(main, "RECONNECT_DELAY_S", 0.01):
            _, cleanup = await self._run_against(b'{"event":"user-talking","data":[3,true]}\n', on_event)
            try:
                for _ in range(200):
                    if ("user-talking", [3, True]) in events:
                        break
                    await asyncio.sleep(0.01)
                self.assertIn(("user-talking", [3, True]), events)
            finally:
                await cleanup()

    async def test_non_object_line_is_ignored(self):
        events = []

        async def on_event(name, data):
            events.append((name, data))

        with mock.patch.object(main, "RECONNECT_DELAY_S", 0.01):
            _, cleanup = await self._run_against(b'5\n{"event":"user-talking","data":[3,true]}\n', on_event)
            try:
                for _ in range(200):
                    if ("user-talking", [3, True]) in events:
                        break
                    await asyncio.sleep(0.01)
                self.assertIn(("user-talking", [3, True]), events)
                self.assertNotIn(("bridge-disconnected", None), events)
            finally:
                await cleanup()

    async def test_request_without_connection_fails_fast(self):
        client = main.ControlClient("/nonexistent/s.sock", None)
        with self.assertRaises(ConnectionError):
            await client.request("snapshot")


if __name__ == "__main__":
    unittest.main()
