import asyncio
import json
import os
import sys
from pathlib import Path

import decky

# Decky loads this file by absolute path without adding its directory to sys.path.
PLUGIN_ROOT = str(Path(__file__).resolve().parent)
if PLUGIN_ROOT not in sys.path:
    sys.path.insert(0, PLUGIN_ROOT)

import dk_rpc  # noqa: E402
import dk_update  # noqa: E402
from spotideck.player_router import Player  # noqa: E402
from spotideck.audio import AudioMixer  # noqa: E402
from spotideck.service import Service  # noqa: E402
from spotideck.spotify import Spotify, SpotifyError  # noqa: E402
from spotideck.storage import Store  # noqa: E402

dk_rpc.end_listener_at_eof(decky)  # else Decky 3.3.1 may SIGKILL a stop (DeckyKit DECKY-PITFALLS §1)
_ready = asyncio.Event()


def _version():
    """The installed version: Decky's, else plugin.json's (development and tests)."""
    return os.environ.get("DECKY_PLUGIN_VERSION") or json.loads(
        Path(PLUGIN_ROOT, "plugin.json").read_text(encoding="utf-8"))["version"]


def _refusal_state(plugin):
    """A refusal carries the state as it is, so the panel shows it beside the reason."""
    return plugin.service.state() if plugin.service and not plugin.closing else None


# private: errors may hold tokens, OAuth callbacks or keys, so only their type and frames are logged.
rpc = dk_rpc.boundary(decky.logger, _ready, shown=(SpotifyError,), private=True, state=_refusal_state,
                      extra=lambda e: {"code": e.code, "retry_after": e.retry_after})


async def close_gracefully(service):
    """A service's full close while the event loop still runs (a second start, a failed start)."""
    try:
        await service.spotify.close()
    finally:
        try:
            await service.player.stop(persist=False)
        finally:
            await service.close()


class Plugin:
    service = None
    updates = None
    startup_error = None
    closing = False

    async def _main(self):
        _ready.clear()  # requests wait while this start runs, also a second one on this instance
        # A service _unload has abandoned is ended already; one still running is closed first.
        previous = None if self.closing else self.service
        self.service, self.closing, self.startup_error = None, False, None
        try:
            if self.updates:
                self.updates.close()
            if previous:
                await close_gracefully(previous)  # Started again on this instance: the old service goes first.
            home = getattr(decky, "DECKY_USER_HOME", None) or str(Path.home())
            self.updates = dk_update.Updates(
                repo="Rayekkk/SpotiDeck", folder="SpotiDeck", plugin_name="SpotiDeck", package_name="spotideck",
                current=_version(), home=home, flags=[], logger=decky.logger)
            directory = getattr(decky, "DECKY_PLUGIN_SETTINGS_DIR", None) or os.environ.get("DECKY_PLUGIN_SETTINGS_DIR")
            if not directory:
                raise ValueError("Decky did not provide a settings directory.")
            runtime = getattr(decky, "DECKY_PLUGIN_RUNTIME_DIR", None) or os.environ.get("DECKY_PLUGIN_RUNTIME_DIR") or str(Path(directory) / "runtime")
            store = Store(directory)
            if store.status in ("recovered", "lost"):
                decky.logger.warning("SpotiDeck account file was damaged: %s", "restored the last good copy"
                                     if store.status == "recovered" else "starting signed out")
            # A saved Start choice from an older version is not consent to take
            # over Spotify Connect on the next boot or Decky reload.
            if store.data.get("player_enabled"):
                store.update(player_enabled=False)
            # Balance lowers other apps only while Spotify plays here, and the player is off after a start.
            if store.data.get("audio_mode") == "balance" and store.data.get("audio_other_volume", 100) != 100:
                store.update(audio_other_volume=100)
            player = Player(store, runtime)
            mixer = AudioMixer(store, owned_player_pid=lambda: getattr(player.process, "pid", None))
            # Set before the awaits below, so an unload arriving meanwhile ends this service too.
            self.service = Service(Spotify(store), player, mixer, home)
            await player.initialize()
            await mixer.start()
            if self.closing:
                return  # Decky unloaded us while starting; _unload has ended the service.
            # Spotify reads begin when the panel is opened. Local playback and
            # Connect selection begin only after an explicit player action.
            decky.logger.info("SpotiDeck %s loaded (pid=%s uid=%s)", self.updates.current, os.getpid(),
                              os.geteuid() if hasattr(os, "geteuid") else "unavailable")
        except Exception as error:
            self.startup_error = "SpotiDeck could not initialize its settings or local services. Check the plugin installation."
            decky.logger.error("SpotiDeck startup failed (%s)", type(error).__name__)
            service, self.service = self.service, None
            if service:
                await close_gracefully(service)
        finally:
            _ready.set()

    def _service(self, change=None, detail=None):
        """The running service; a change is logged by name and action, never with its values."""
        if not self.service or self.closing:
            raise SpotifyError(self.startup_error or "SpotiDeck is starting. Please reopen the panel.", "startup")
        if change:
            decky.logger.info("SpotiDeck request: %s %s", change, detail if isinstance(detail, str) else "")
        return self.service

    @rpc
    async def get_state(self):
        return dk_rpc.ok(await self._service().quick_snapshot())

    @rpc
    async def library(self, kind, offset=0):
        return dk_rpc.ok(page=await self._service().library(kind, offset))

    @rpc
    async def search(self, query, kind, offset=0):
        return dk_rpc.ok(page=await self._service().search(query, kind, offset))

    @rpc
    async def tracks(self, kind, media_id, offset=0):
        return dk_rpc.ok(page=await self._service().tracks(kind, media_id, offset))

    @rpc
    async def devices(self):
        return dk_rpc.ok(devices=await self._service().devices())

    @rpc
    async def queue(self):
        return dk_rpc.ok(items=await self._service().queue())

    @rpc
    async def library_state(self, uris):
        return dk_rpc.ok(states=(await self._service().library_state(uris))["states"])

    @rpc
    async def pin(self, action, value):
        service = self._service("pin", action)
        await service.pin(action, value)
        return dk_rpc.ok(service.state())

    @rpc
    async def playlist(self, action, value):
        service = self._service("playlist", action)
        result = await service.playlist(action, value)
        return dk_rpc.ok(service.state(), **(result or {}))

    @rpc
    async def timer(self, minutes):
        service = self._service("timer")
        await service.timer(minutes)
        return dk_rpc.ok(service.state())

    @rpc
    async def preferences(self, action, value=None):
        service = self._service("preferences", action)
        await service.preferences(action, value)
        return dk_rpc.ok(service.state())

    @rpc
    async def command(self, command, value=None):
        service = self._service("command", command)
        await service.command(command, value)
        return dk_rpc.ok(service.state())

    @rpc
    async def audio(self, action, value):
        service = self._service("audio", action)
        await service.audio(action, value)
        return dk_rpc.ok(service.state())

    @rpc
    async def connect(self, client_id):
        service = self._service("connect")
        connection = await service.connect(client_id)
        return dk_rpc.ok(service.state(), connection=connection)

    @rpc
    async def cancel_connect(self):
        service = self._service("cancel_connect")
        await service.cancel_connect()
        return dk_rpc.ok(service.state())

    @rpc
    async def paste_start(self):
        service = self._service("paste_start")
        paste = await service.paste_start()
        return dk_rpc.ok(service.state(), paste=paste)

    @rpc
    async def paste_cancel(self):
        service = self._service("paste_cancel")
        service.paste_cancel()
        return dk_rpc.ok(service.state())

    @rpc
    async def disconnect(self):
        service = self._service("disconnect")
        await service.disconnect()
        return dk_rpc.ok(service.state())

    @rpc
    async def player(self, action, key=None):
        service = self._service("player", action)
        await service.player_action(action, key)
        return dk_rpc.ok(service.state())

    @rpc
    async def updates_check(self):
        if not self.updates:
            raise SpotifyError(self.startup_error or "SpotiDeck is starting. Please reopen the panel.", "startup")
        return await asyncio.to_thread(self.updates.check, True)  # The panel checks only when asked to.

    @rpc
    async def updates_download(self, version):
        if not self.updates:
            raise SpotifyError(self.startup_error or "SpotiDeck is starting. Please reopen the panel.", "startup")
        decky.logger.info("SpotiDeck request: updates_download")
        return await asyncio.to_thread(self.updates.download, version)

    async def _unload(self):
        self.closing = True
        if self.updates:
            self.updates.close()
        if self.service:
            self.service.abandon()  # Never await here: Decky 3.3 starves the loop once it has closed our socket.

    async def _uninstall(self):
        # Decky runs this on every update too: end the player and restore the other apps' volume like _unload.
        # The account, the Soloist key and the settings stay.
        await self._unload()
