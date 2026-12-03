import _harness  # noqa: F401
import asyncio
import importlib.util
import json
import os
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, Mock, patch

import decky
import dk_net
from spotideck.player import Player
from spotideck.spotify import SpotifyError
from spotideck.storage import Store


class PluginLifecycleTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.settings = Path(self.temp.name) / "settings"
        self.runtime = Path(self.temp.name) / "runtime"
        self.folders = patch.multiple(decky, DECKY_PLUGIN_SETTINGS_DIR=str(self.settings),
                                      DECKY_PLUGIN_RUNTIME_DIR=str(self.runtime))
        self.folders.start()
        spec = importlib.util.spec_from_file_location("spotideck_plugin_under_test", Path(__file__).resolve().parent.parent / "main.py")
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)
        self.plugin = self.module.Plugin()
        await self.plugin._main()

    async def asyncTearDown(self):
        await self.plugin._unload()
        self.folders.stop()
        self.temp.cleanup()

    async def test_initial_snapshot_is_disconnected_and_has_no_fake_music(self):
        result = await self.plugin.get_state()
        self.assertTrue(result["ok"])
        self.assertFalse(result["state"]["connected"])
        self.assertIsNone(result["state"]["playback"])

    async def test_updates_work_without_spotify_and_do_not_block_snapshot(self):
        import threading
        started, release = threading.Event(), threading.Event()
        def slow_check(click):
            self.assertTrue(click)  # the panel checks only when the user asks
            started.set()
            release.wait(2)
            return {"ok": True, "no_release": True}
        with patch.object(self.plugin.updates, "check", side_effect=slow_check):
            pending = asyncio.create_task(self.plugin.updates_check())
            try:
                self.assertTrue(await asyncio.to_thread(started.wait, 1))
                snapshot = await asyncio.wait_for(self.plugin.get_state(), 0.2)
                self.assertTrue(snapshot["ok"])
                self.assertFalse(snapshot["state"]["connected"])
            finally:
                release.set()
            self.assertTrue((await pending)["no_release"])

    async def test_update_download_version_is_validated_and_unload_closes_updater(self):
        with patch.object(dk_net, "get") as get:
            result = await self.plugin.updates_download("../bad")
            self.assertFalse(result["ok"])
            get.assert_not_called()
        updater = self.plugin.updates
        await self.plugin._unload()
        self.assertTrue(updater._closed.is_set())
        self.assertFalse((await self.plugin.updates_check())["ok"])

    async def test_snapshot_rpc_keeps_local_panel_available_while_spotify_is_slow(self):
        service = self.plugin.service
        service.spotify.store.update(refresh_token="test-refresh")
        release = asyncio.Event()

        async def delayed_request(method, path, *args):
            await release.wait()
            return {"display_name": "Test listener"} if path == "/me" else None

        service.spotify.request = AsyncMock(side_effect=delayed_request)
        try:
            result = await asyncio.wait_for(self.plugin.get_state(), 0.2)
            self.assertTrue(result["ok"])
            self.assertTrue(result["state"]["connected"])
            self.assertTrue(result["state"]["playbackPending"])
            self.assertIsNone(result["state"]["playback"])
            self.assertIn("audio", result["state"])
            self.assertIn("player", result["state"])
        finally:
            release.set()

    async def test_partial_startup_failure_closes_resources_and_refuses_requests(self):
        await self.plugin._unload()
        with patch("spotideck.audio.AudioMixer.start", new=AsyncMock(side_effect=ValueError("test failure"))), \
             patch("spotideck.player.Player.stop", new=AsyncMock()) as stop:
            await self.plugin._main()
        stop.assert_awaited_once_with(persist=False)
        self.assertIsNone(self.plugin.service)
        result = await self.plugin.get_state()
        self.assertFalse(result["ok"])
        self.assertEqual(result["code"], "startup")
        await self.plugin._main()
        self.assertIsNone(self.plugin.startup_error)
        self.assertTrue((await self.plugin.get_state())["ok"])

    async def test_startup_defers_spotify_reads_until_panel_opens(self):
        await self.plugin._unload()
        Store(self.settings).update(refresh_token="test-refresh")
        release = asyncio.Event()
        started = asyncio.Event()

        async def delayed_request(method, path, *args):
            started.set()
            await release.wait()
            return {"display_name": "Test listener"} if path == "/me" else None

        with patch("spotideck.spotify.Spotify.request", new=AsyncMock(side_effect=delayed_request)) as request:
            try:
                await asyncio.wait_for(self.plugin._main(), 0.2)
                await asyncio.sleep(0)
                request.assert_not_awaited()
                self.assertFalse(self.plugin.closing)
                self.assertIsNone(self.plugin.startup_error)
                result = await asyncio.wait_for(self.plugin.get_state(), 0.2)
                await asyncio.wait_for(started.wait(), 0.2)
                self.assertTrue(result["ok"])
                self.assertTrue(result["state"]["playbackPending"])
            finally:
                release.set()
                await self.plugin._unload()

    async def test_saved_enabled_player_never_starts_or_selects_on_reload(self):
        for engine in ('soloist', 'flatpak'):
            with self.subTest(engine=engine):
                await self.plugin._unload()
                Store(self.settings).update(player_enabled=True, player_engine=engine,
                                            soloist_key='saved-key', soloist_paired=True,
                                            refresh_token='saved-refresh')
                with patch('spotideck.player.Player.start', new=AsyncMock()) as soloist_start, \
                     patch('spotideck.flatpak_player.FlatpakPlayer.start', new=AsyncMock()) as flatpak_start, \
                     patch('spotideck.flatpak_player.FlatpakPlayer.initialize', new=AsyncMock()), \
                     patch('spotideck.service.Service.start_auto_select') as select, \
                     patch('spotideck.spotify.Spotify.request', new=AsyncMock()) as request:
                    await self.plugin._main()
                    await asyncio.sleep(0)
                    self.assertIsNone(self.plugin.startup_error)
                    soloist_start.assert_not_awaited()
                    flatpak_start.assert_not_awaited()
                    select.assert_not_called()
                    request.assert_not_awaited()
                    self.assertIsNone(self.plugin.service._auto_select_task)
                saved = Store(self.settings).data
                self.assertFalse(saved['player_enabled'])
                self.assertEqual(saved['player_engine'], engine)
                self.assertEqual(saved['soloist_key'], 'saved-key')
                self.assertTrue(saved['soloist_paired'])

    async def test_balance_does_not_lower_other_apps_after_a_reload(self):
        # The player is off after a start, so nothing plays here to balance against; Separate keeps its choice.
        for mode, expected in (('balance', 100), ('separate', 40)):
            with self.subTest(mode=mode):
                await self.plugin._unload()
                Store(self.settings).update(audio_mode=mode, audio_balance=80, audio_other_volume=40)
                await self.plugin._main()
                self.assertEqual(self.plugin.service.mixer.volume, expected)
                self.assertEqual(Store(self.settings).data['audio_other_volume'], expected)

    async def test_explicit_start_selects_player_but_does_not_enable_next_reload(self):
        async def start():
            self.plugin.service.player.store.update(player_enabled=True)
        with patch.object(self.plugin.service.player, 'start', new=AsyncMock(side_effect=start)) as launch, \
             patch.object(self.plugin.service, 'start_auto_select') as select:
            result = await self.plugin.player('start')
            self.assertTrue(result['ok'])
            launch.assert_awaited_once_with()
            select.assert_called_once_with()
        await self.plugin._unload()
        with patch('spotideck.player.Player.start', new=AsyncMock()) as launch, \
             patch('spotideck.service.Service.start_auto_select') as select:
            await self.plugin._main()
            launch.assert_not_awaited()
            select.assert_not_called()
        self.assertFalse(self.plugin.service.player.store.data['player_enabled'])

    async def test_unexpected_error_is_a_refusal_that_logs_only_its_type(self):
        self.plugin.service.quick_snapshot = AsyncMock(side_effect=KeyError("private-token-value"))
        with self.assertLogs(decky.logger, "ERROR") as logs:
            result = await self.plugin.get_state()
        self.assertFalse(result["ok"])
        self.assertNotIn("private-token-value", result["error"])
        self.assertIn("KeyError", "\n".join(logs.output))
        self.assertNotIn("private-token-value", "\n".join(logs.output))

    async def test_refusal_keeps_its_code_and_retry_after_and_carries_the_state(self):
        self.plugin.service.command = AsyncMock(side_effect=SpotifyError("Please wait.", "rate_limit", 37))
        result = await self.plugin.command("next")
        self.assertEqual({k: result[k] for k in ("ok", "error", "code", "retry_after")},
                         {"ok": False, "error": "Please wait.", "code": "rate_limit", "retry_after": 37})
        self.assertFalse(result["state"]["connected"])

    async def test_changes_are_logged_by_name_without_their_values(self):
        self.plugin.service.player.save_key = AsyncMock()
        with self.assertLogs(decky.logger, "INFO") as logs:
            await self.plugin.player("key", "private-soloist-key")
        self.assertIn("player key", "\n".join(logs.output))
        self.assertNotIn("private-soloist-key", "\n".join(logs.output))

    async def test_every_change_answers_with_the_state_and_reads_answer_in_their_field(self):
        service = self.plugin.service
        service.spotify.store.update(refresh_token="test-refresh")
        service.spotify.request = AsyncMock(return_value={})  # no read may be needed to answer a change
        service.command = AsyncMock()
        service.audio = AsyncMock()
        service.timer = AsyncMock()
        service.pin = AsyncMock(return_value=["spotify:album:a"])
        service.playlist = AsyncMock(return_value={"snapshotId": "s2"})
        service.devices = AsyncMock(return_value=[{"id": "d"}])
        service.queue = AsyncMock(return_value=[{"uri": "q"}])
        service.library = AsyncMock(return_value={"items": [], "next": None, "total": 0})
        service.library_state = AsyncMock(return_value={"states": {"u": True}})
        for call in (self.plugin.command("pause"), self.plugin.audio("mode", "balance"), self.plugin.timer(15),
                     self.plugin.pin("add", {"uri": "spotify:album:a"}), self.plugin.preferences("clear_search_history"),
                     self.plugin.playlist("reorder", {"id": "p"}), self.plugin.cancel_connect()):
            result = await call
            self.assertTrue(result["ok"], result)
            self.assertTrue(result["state"]["connected"])
            self.assertIn("player", result["state"])
        self.assertEqual((await self.plugin.playlist("reorder", {"id": "p"}))["snapshotId"], "s2")
        service.spotify.request.assert_not_awaited()
        self.assertEqual((await self.plugin.devices())["devices"], [{"id": "d"}])
        self.assertEqual((await self.plugin.queue())["items"], [{"uri": "q"}])
        self.assertEqual((await self.plugin.library("liked"))["page"]["total"], 0)
        self.assertEqual((await self.plugin.library_state(["u"]))["states"], {"u": True})
        service.library.assert_awaited_with("liked", 0)

    async def test_an_unknown_player_action_is_refused(self):
        result = await self.plugin.player("__dict__")
        self.assertFalse(result["ok"])
        self.assertFalse(self.plugin.closing)

    async def test_engine_change_drops_the_previous_receiver(self):
        service = self.plugin.service
        service._local_device_id, service._local_blocked = "old-device", True
        service.balance_target = ("epoch", "old-device")
        with patch.object(service.player, "set_engine", new=AsyncMock()) as engine:
            result = await self.plugin.player("engine", "flatpak")
        self.assertTrue(result["ok"], result)
        engine.assert_awaited_once_with("flatpak")
        self.assertEqual((service._local_device_id, service._local_blocked, service.balance_target),
                         (None, False, None))

    async def test_updater_uses_the_installed_version_and_this_repository(self):
        updates = self.plugin.updates
        self.assertEqual((updates.repo, updates.folder, updates.plugin_name, updates.package_name, updates.flags),
                         ("Rayekkk/SpotiDeck", "SpotiDeck", "SpotiDeck", "spotideck", []))
        plugin_json = json.loads((Path(self.module.PLUGIN_ROOT) / "plugin.json").read_text(encoding="utf-8"))
        self.assertEqual(updates.current, plugin_json["version"])
        with patch.dict("os.environ", {"DECKY_PLUGIN_VERSION": "9.8.7"}):
            await self.plugin._main()
        self.assertEqual(self.plugin.updates.current, "9.8.7")

    def fake_soloist(self, terminate=None):
        # pid -1: never a real process, so no signal can reach one
        process = types.SimpleNamespace(pid=-1, returncode=None, wait=AsyncMock(return_value=0),
                                        terminate=Mock(side_effect=terminate), kill=Mock())
        self.plugin.service.player.soloist.process = process
        return process

    async def test_unload_never_awaits_and_ends_sign_in_player_and_attenuation(self):
        # Decky 3.3 starves the event loop during _unload: anything awaited there never finishes.
        await self.plugin.service.spotify.begin_auth("a" * 32)
        process = self.fake_soloist()
        order = []
        process.terminate.side_effect = lambda: order.append("terminate")
        self.plugin.service.mixer.abandon = Mock(side_effect=lambda: order.append("restore"))
        unload = self.plugin._unload()
        with self.assertRaises(StopIteration):
            unload.send(None)  # finished in one step, without suspending
        self.assertIsNone(self.plugin.service.spotify.server)
        self.assertEqual(order, ["terminate", "restore"])  # the volume comes back while Soloist exits
        self.assertFalse(self.plugin.service.player.status()["running"])
        result = await self.plugin.get_state()
        self.assertFalse(result["ok"])
        self.assertEqual(result["code"], "startup")

    async def test_uninstall_ends_the_player_but_keeps_the_account(self):
        self.plugin.service.player.store.update(refresh_token="fake-refresh", soloist_key="fake-key",
                                                player_engine="soloist")
        process = self.fake_soloist()
        await self.plugin._uninstall()
        process.terminate.assert_called_once_with()
        saved = Store(self.settings).data
        self.assertEqual((saved["refresh_token"], saved["soloist_key"]), ("fake-refresh", "fake-key"))

    async def test_signout_forgets_both_api_and_local_player_authentication(self):
        player = self.plugin.service.player
        (self.runtime / "session").mkdir(parents=True)
        (self.runtime / "session" / "credentials").write_text("fake-player-session")
        player.store.update(refresh_token="fake-refresh", access_token="fake-access", soloist_key="fake-key")
        result = await self.plugin.disconnect()
        self.assertTrue(result["ok"])
        self.assertFalse((self.runtime / "session").exists())
        saved = Store(self.settings).data
        self.assertIsNone(saved["refresh_token"])
        self.assertIsNone(saved["soloist_key"])
        self.assertFalse(saved["player_enabled"])

    async def test_signout_forgets_both_players_whichever_is_selected(self):
        player = self.plugin.service.player
        (self.runtime / "session").mkdir(parents=True)
        (self.runtime / "session" / "credentials").write_text("fake-player-session")
        player.store.update(refresh_token="fake-refresh", soloist_key="fake-key", soloist_paired=True,
                            player_engine="flatpak", flatpak_device_id="fake-device", flatpak_device_name="Deck")
        player.kind = "flatpak"
        result = await self.plugin.disconnect()
        self.assertTrue(result["ok"])
        self.assertFalse((self.runtime / "session").exists())
        saved = Store(self.settings).data
        self.assertEqual((saved["soloist_key"], saved["soloist_paired"]), (None, False))
        self.assertIsNone(saved["flatpak_device_id"])
        self.assertEqual(saved["player_engine"], "flatpak")  # the player choice is not account data

    async def test_player_exit_race_cannot_skip_audio_restore(self):
        self.fake_soloist(terminate=ProcessLookupError())  # Soloist exited just before the signal
        self.plugin.service.mixer.abandon = Mock()
        await self.plugin._unload()
        self.plugin.service.mixer.abandon.assert_called_once_with()

    async def test_a_failing_sign_in_close_cannot_skip_player_or_audio(self):
        process = self.fake_soloist()
        self.plugin.service.spotify.abandon = Mock(side_effect=RuntimeError("test failure"))
        self.plugin.service.mixer.abandon = Mock()
        with self.assertRaises(RuntimeError):
            await self.plugin._unload()
        process.terminate.assert_called_once_with()
        self.plugin.service.mixer.abandon.assert_called_once_with()
        self.plugin.service.spotify.abandon = Mock()  # tearDown unloads again

    async def test_second_start_on_the_same_instance_closes_the_running_service(self):
        first = self.plugin.service
        await first.spotify.begin_auth("a" * 32)
        with patch.object(first.player, "stop", new=AsyncMock()) as stop:
            await self.plugin._main()
        stop.assert_awaited_once_with(persist=False)
        self.assertIsNone(first.spotify.server)
        self.assertIsNot(self.plugin.service, first)
        self.assertTrue((await self.plugin.get_state())["ok"])

    async def test_unload_during_start_ends_the_new_service(self):
        await self.plugin._unload()
        started = asyncio.Event()
        release = asyncio.Event()

        async def slow_start():
            started.set()
            await release.wait()

        with patch("spotideck.audio.AudioMixer.start", side_effect=slow_start):
            start = asyncio.create_task(self.plugin._main())
            await asyncio.wait_for(started.wait(), 1)
            service = self.plugin.service
            with patch.object(service.player, "abandon") as abandon:
                await self.plugin._unload()
                release.set()
                await start
        abandon.assert_called_once()
        self.assertFalse((await self.plugin.get_state())["ok"])

    async def test_stop_only_terminates_the_process_it_started(self):
        player = self.plugin.service.player.soloist
        fake = types.SimpleNamespace(returncode=None, terminate=lambda: None, kill=lambda: None, wait=AsyncMock(return_value=0))
        with patch.object(fake, "terminate") as terminate, patch.object(fake, "kill") as kill:
            player.process = fake
            await player.stop()
            terminate.assert_called_once()
            kill.assert_not_called()
        self.assertFalse(player.status()["running"])

    async def test_player_starts_as_spotideck_and_reuses_saved_pairing(self):
        player = self.plugin.service.player.soloist
        player.supported = True
        player.binary.parent.mkdir(parents=True)
        player.binary.write_bytes(b"fake-player-executable")
        session = self.runtime / "session"
        session.mkdir()
        pairing = session / "credentials"
        pairing.write_text("existing-pairing")
        player.store.update(soloist_key="fake-player-key")
        fake = types.SimpleNamespace(returncode=None, terminate=lambda: None, kill=lambda: None,
                                     wait=AsyncMock(return_value=0))
        # os is shared: keep the real non-root uid, or the owner check of the player folder fails.
        with patch("spotideck.player.os.geteuid", return_value=getattr(os, "geteuid", lambda: 0)() or 1000, create=True), \
                patch("spotideck.player.dk_process.session_env", return_value={}), \
                patch("spotideck.player.asyncio.sleep", new_callable=AsyncMock), \
                patch("spotideck.player.asyncio.create_subprocess_exec", new_callable=AsyncMock, return_value=fake) as spawn:
            await player.start()
        args = spawn.await_args.args
        self.assertEqual(args[args.index("--device-name") + 1], "SpotiDeck")
        self.assertEqual(args[args.index("--data-dir") + 1], str(session))
        self.assertEqual(pairing.read_text(), "existing-pairing")
        self.assertTrue(player.store.data["player_enabled"])
        self.assertTrue(player.status()["running"])

    async def test_key_cannot_change_while_player_is_running(self):
        player = self.plugin.service.player.soloist
        player.process = types.SimpleNamespace(returncode=None)
        try:
            with self.assertRaises(SpotifyError):
                await player.save_key("another-fake-player-key")
        finally:
            player.process = None
