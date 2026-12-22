# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Copyright (c) 2026 Rayek

"""Writes the cases of tests/diff (see README.md) into tests/diff/build/: each case's JSON and its home folder.

    python3.14 tests/diff/fixtures.py      (Linux or WSL: needs gcc with a static libc and openssl)

Each home holds the fake world (fakebin/: fakeworld.py under the names of the programs it stands in for, see its
docstring), its state (.fakeworld/: the scenario, the PipeWire graph, a test CA and server certificate, the Soloist
download built from a static ELF stand-in) and the account file a case starts from. The account is fake: its tokens
are accepted only by fakeworld.py.
"""

import io
import json
import shutil
import subprocess
import tarfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
BUILD = HERE / "build"
NAME = "SpotiDeck"
CLIENT = "0123456789abcdef0123456789abcdef"
ALBUM = "1DFixLWuPkv3KT3TnV35m3"
PLAYLIST = "37i9dQZF1DXcBWIGoYBM5M"
TRACK = "4uLU6hMCjMI75M1A2tKUQC"
TRACK2 = "0VjIjW4GlUZAMYd2vXMi3b"
EPISODE = "512ojhOuo1ktJprKbVcKyQ"
ROLES = ["pw-dump", "pw-cli", "flatpak", "busctl", "systemctl", "browser", "phone", "account", "fill-disk", "free-disk",
         "scenario", "set", "change", "quit-app", "kill-soloist", "freeze"]
# Spotify's Flatpak app: `bwrap` with a root of its own. It ends by itself when the sandbox goes away.
APP_C = r"""
#include <unistd.h>
int main(void) {
    for (int i = 0; i < 3000 && access("/.flatpak-info", F_OK) == 0; i++) usleep(100000);
    return 0;
}
"""
SOLOIST_C = r"""
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    char path[4096] = {0}, *home, *args[64];
    int n = 0;
    // it is installed under the home of the sandbox, wherever that is
    if (readlink("/proc/self/exe", path, sizeof path - 64) < 0 || !(home = strstr(path, "/homebrew/"))) return 127;
    strcpy(home, "/fakebin/fakeworld.py");
    args[n++] = "python3";
    args[n++] = path;
    args[n++] = "soloist";
    for (int i = 1; i < argc && n < 63; i++) args[n++] = argv[i];
    args[n] = 0;
    execv("/usr/bin/python3", args);
    return 127;
}
"""
# Python's `ignore` and the account's time values: when a token expires, the random parts Soloist writes
IGNORE = [r'"expires_at": [0-9.e+-]+', r"\A\d+\n\Z", r'"expiresAt": \d+', r"'expiresAt': \d+"]
IGNORE_KEYS = ["updatedAt", "progress", "expiresAt", "received_at", "sourceTimestamp", "timestamp_ms", "endsAt", "retryAfter",
               "remaining", "url"]


def write(path, data, mode=None):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data if isinstance(data, bytes) else data.encode())
    if mode is not None:
        path.chmod(mode)


def certificates(folder):
    """A test-only CA and a server certificate for the three hosts, made once per build."""
    if (folder / "server.pem").exists():
        return
    folder.mkdir(parents=True)
    run = lambda *a: subprocess.run(a, check=True, capture_output=True, cwd=folder)  # noqa: E731
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout",
        "ca-key.pem", "-out", "ca.pem", "-days", "30", "-subj", "/CN=SpotiDeck diff test CA",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-addext", "basicConstraints=critical,CA:TRUE")
    run("openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout",
        "server-key.pem", "-out", "server.csr", "-subj", "/CN=api.spotify.com")
    (folder / "ext.cnf").write_text("subjectAltName=DNS:api.spotify.com,DNS:accounts.spotify.com,"
                                    "DNS:soloist-builds.spotifycdn.com\nbasicConstraints=critical,CA:FALSE\n"
                                    "keyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n"
                                    "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n")
    run("openssl", "x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca-key.pem", "-CAcreateserial",
        "-out", "server.pem", "-days", "30", "-extfile", "ext.cnf")


def soloist_download(folder):
    """The Soloist release as Spotify's CDN serves it, its `soloist` a static ELF that runs fakeworld.py."""
    if (folder / "soloist.tar.gz").exists():
        return
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "soloist.c").write_text(SOLOIST_C)
    subprocess.run(["gcc", "-static", "-O2", "-o", str(folder / "soloist"), str(folder / "soloist.c")], check=True)
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as tar:
        info = tarfile.TarInfo("soloist_release/soloist")
        binary = (folder / "soloist").read_bytes()
        info.size, info.mode, info.mtime = len(binary), 0o755, 0
        tar.addfile(info, io.BytesIO(binary))
        notice = b"Soloist stand-in for tests\n"
        info = tarfile.TarInfo("soloist_release/README")
        info.size, info.mtime = len(notice), 0
        tar.addfile(info, io.BytesIO(notice))
    (folder / "soloist.tar.gz").write_bytes(data.getvalue())


def flatpak_app(folder):
    if (folder / "bwrap").exists():
        return
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "app.c").write_text(APP_C)
    subprocess.run(["gcc", "-static", "-O2", "-o", str(folder / "bwrap"), str(folder / "app.c")], check=True)
    (folder / ".flatpak-info").write_text("[Application]\nname=com.spotify.Client\n")


def media(kind, id, name, **extra):
    value = {"type": kind, "id": id, "uri": f"spotify:{kind}:{id}", "name": name}
    value.update(extra)
    return value


def track(id=TRACK, name="Song", **extra):
    return media("track", id, name, duration_ms=200000, artists=[{"name": "Artist"}],
                 album={"images": [{"url": "https://i.scdn.co/image/a"}]}, **extra)


def device(id, name, active=False, volume=50):
    return {"id": id, "name": name, "type": "Computer", "is_active": active, "is_restricted": False,
            "volume_percent": volume, "supports_volume": True}


def playback(device_id="dev1", playing=True):
    return {"device": device(device_id, "Desk", True), "is_playing": playing, "progress_ms": 1000,
            "shuffle_state": False, "repeat_state": "off", "item": track(), "context": {"uri": f"spotify:album:{ALBUM}"},
            "actions": {"disallows": {}}, "timestamp": 1}


def page(items, next_url=None, total=None, **extra):
    return {"items": items, "next": next_url, "total": len(items) if total is None else total, **extra}


def routes():
    profile = {"id": "listener", "display_name": "Listener", "images": [{"url": "https://i.scdn.co/image/p"}]}
    return {
        "GET /me": {"body": profile},
        "GET /me/player": {"body": playback()},
        "GET /me/player/devices": {"body": {"devices": [device("dev1", "Desk", True), device("dev2", "Phone")]}},
        "GET /me/player/queue": {"body": {"queue": [track(TRACK2, "Next")]}},
        "GET /me/playlists": {"body": page([media("playlist", PLAYLIST, "Mine", owner={"id": "listener"},
                                                  tracks={"total": 2})])},
        "GET /me/albums": {"body": page([{"album": media("album", ALBUM, "Album", artists=[{"name": "A"}])}])},
        "GET /me/tracks": {"body": page([{"track": track()}, {"track": track(TRACK2, "Two")}])},
        "GET /me/following": {"body": {"artists": page([media("artist", ALBUM, "Band")], "https://n",
                                                       cursors={"after": ALBUM})}},
        "GET /me/player/recently-played": {"body": page([{"track": track(), "played_at": "2026-12-01T10:00:00Z"}],
                                                        "https://n", cursors={"before": "1764583200000"})},
        "GET /search": {"body": {"tracks": page([track()], "https://n", 30)}},
        f"GET /albums/{ALBUM}/tracks": {"body": page([track(), track(TRACK2, "Two")])},
        f"GET /shows/{ALBUM}/episodes": {"body": page([media("episode", TRACK, "Part 1", duration_ms=1000)])},
        f"GET /artists/{ALBUM}/albums": {"body": page([media("album", ALBUM, "Album", artists=[{"name": "A"}])])},
        f"GET /playlists/{PLAYLIST}": {"body": {"id": PLAYLIST, "uri": f"spotify:playlist:{PLAYLIST}", "name": "Mine",
                                                "owner": {"id": "listener"}, "collaborative": False,
                                                "snapshot_id": "snap1", "items": {"total": 2}}},
        f"GET /playlists/{PLAYLIST}/items": {"body": page([{"item": track()}, {"item": track(TRACK2, "Two")}])},
        "GET /me/library/contains": {"body": [True, False]},
        "POST /me/playlists": {"status": 201, "body": media("playlist", PLAYLIST, "New", snapshot_id="snap0")},
        f"PUT /playlists/{PLAYLIST}/items": {"body": {"snapshot_id": "snap2"}},
        f"POST /playlists/{PLAYLIST}/items": {"body": {"snapshot_id": "snap3"}},
    }


def pipewire(streams=True):
    objects = [{"id": 0, "type": "PipeWire:Interface:Core", "info": {"cookie": 1234567, "name": "pipewire-0"}},
               {"id": 70, "type": "PipeWire:Interface:Client", "info": {"props": {"application.name": "Game",
                                                                                "application.process.binary": "game"}}},
               {"id": 71, "type": "PipeWire:Interface:Client", "info": {"props": {"application.name": "Spotify",
                                                                                "application.process.binary": "spotify"}}}]
    if streams:
        objects += [
            {"id": 80, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Stream/Output/Audio", "object.serial": 800, "client.id": 70, "node.name": "game"},
                "params": {"Props": [{"channelVolumes": [1.0, 1.0], "softVolumes": [1.0, 1.0], "mute": False,
                                      "softMute": False, "channelMap": ["FL", "FR"]}]}}},
            {"id": 81, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Stream/Output/Audio", "object.serial": 801, "client.id": 71, "node.name": "spotify"},
                "params": {"Props": [{"channelVolumes": [1.0, 1.0], "softVolumes": [1.0, 1.0], "mute": False,
                                      "softMute": False}]}}},
            {"id": 82, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props": {
                "media.class": "Stream/Output/Audio", "object.serial": 802, "node.name": "deckyeq.playback",
                "node.link-group": "deckyeq"},
                "params": {"Props": [{"channelVolumes": [1.0, 1.0], "softVolumes": [1.0, 1.0]}]}}}]
    return objects


def account(**extra):
    value = {"client_id": CLIENT, "access_token": "AT-OLD", "refresh_token": "RT-OLD", "expires_at": 0,
             "granted_scopes": "user-read-private user-read-playback-state user-modify-playback-state"}
    value.update(extra)
    return value


def home(name, scenario, *, graph=None, account_file=None, files=(), installed=False):
    folder = BUILD / name / "home"
    shutil.rmtree(folder, ignore_errors=True)
    fakebin = folder / "fakebin"
    fakebin.mkdir(parents=True)
    shutil.copy2(HERE / "fakeworld.py", fakebin / "fakeworld.py")
    (fakebin / "fakeworld.py").chmod(0o755)
    for role in ROLES:
        (fakebin / role).symlink_to("fakeworld.py")
    world = folder / ".fakeworld"
    shutil.copytree(BUILD / "tls", world / "tls")
    for leftover in ("ca-key.pem", "server.csr", "ext.cnf", "ca.srl"):
        (world / "tls" / leftover).unlink(missing_ok=True)
    shutil.copy2(BUILD / "soloist" / "soloist.tar.gz", world / "soloist.tar.gz")
    shutil.copytree(BUILD / "desktop", world / "app")
    write(world / "scenario.json", json.dumps(scenario, indent=1, sort_keys=True))
    write(world / "pipewire.json", json.dumps(graph if graph is not None else pipewire(False), indent=1))
    settings = folder / "homebrew" / "settings" / NAME
    if account_file is not None:
        text = account_file if isinstance(account_file, str) else json.dumps(account_file, indent=1)
        write(settings / "account.json", text, 0o600)
        settings.chmod(0o700)
    if installed:
        write(folder / "homebrew" / "data" / NAME / "player" / "soloist",
              (BUILD / "soloist" / "soloist").read_bytes(), 0o700)
    for path, data in files:
        write(folder / path, data)
    return folder


def call(name, *args):
    return {"call": name, "args": list(args)}


def case(name, steps, **options):
    value = {"name": NAME, "home": "home", "steps": steps, "ignore": IGNORE, "ignore_keys": IGNORE_KEYS,
             "env": {"LANG": "C.UTF-8"}}
    value.update(options)
    write(BUILD / name / f"{name}.json", json.dumps(value, indent=1, ensure_ascii=False))


def scenario(**extra):
    value = {"tokens": [], "refresh_tokens": ["RT-OLD"], "routes": routes()}
    value.update(extra)
    return value


def rpc_case():
    """Every method with missing, extra and wrong arguments and the refusals that need no account."""
    uri = f"spotify:album:{ALBUM}"
    steps = [call("get_state"), call("get_state", 1), call("library"), call("library", "nope"),
             call("library", "pinned", 0), call("library", "pinned", -1),
             call("library", "pinned", True), call("library", "artists", "bad"), call("search"),
             call("search", "", "track"), call("search", "abc", "nope"), call("search", "abc", "track", 1001),
             call("search", ["a"], "track"), call("tracks", "album", "bad"), call("tracks", "x", ALBUM),
             call("tracks", "album", ALBUM, -5), call("devices"), call("queue"),
             call("library_state", []), call("library_state", "x"), call("library_state", ["spotify:x:y"]),
             call("pin", "x", {}), call("pin", "add", []),
             call("pin", "add", {"uri": uri, "title": "T" * 400, "image": "https://i.scdn.co/image/x"}),
             call("pin", "add", {"uri": "spotify:track:" + TRACK}), call("library", "pinned"),
             call("pin", "remove", {"uri": uri}), call("playlist", "x", {}), call("playlist", "create", {"name": " "}),
             call("playlist", "create", {"name": "N", "public": 1}), call("timer", -1), call("timer", True),
             call("timer", 241), call("timer", 0), call("preferences", "x"), call("preferences", "clear_search_history"),
             call("preferences", "clear_search_history", 1, 2), call("command"), call("command", "nope"),
             call("command", "volume", 5), call("command", "transfer", "bad id!"), call("command", "save", "x"),
             call("audio", "mode", "x"), call("audio", "other", 101), call("audio", "other", True),
             call("audio", "nope", 5), call("audio", "balance", 30), call("audio", "other", 50),
             call("audio", "mode", "balance"), call("audio", "other", 40), call("audio", "balance", 30),
             call("audio", "mode", "separate"), call("connect", "bad"), call("connect"), call("cancel_connect"),
             call("paste_cancel"), call("disconnect"), call("player"), call("player", "nope"),
             call("player", "key", "short"), call("player", "key", "has a space in it"), call("player", "key", 5),
             call("player", "start"), call("player", "update"), call("player", "open"), call("player", "engine", "x"),
             call("player", "engine", "flatpak"), call("player", "start"), call("player", "key", "soloist-key-1"),
             call("player", "install"), call("player", "update"), call("player", "engine", "soloist"),
             call("player", "key", "soloist-key-1234"), call("player", "stop"), call("updates_download", "bad"),
             call("updates_download"), call("nope"), {"lifecycle": "unload"}, call("get_state")]
    home("rpc", scenario())
    case("rpc", steps)


def account_case():
    """A signed-in account from 2.1.0 (its access token expired): a session without signing in again; the catalog,
    the transport on a Connect device, a transfer, playlists, the timer."""
    uri = f"spotify:track:{TRACK}"
    steps = [call("get_state"), {"sleep": 1.5}, call("get_state"), call("devices"), call("queue"),
             call("library", "playlists"), call("library", "albums"), call("library", "liked"),
             call("library", "artists"), call("library", "artists", ALBUM), call("library", "recent"),
             call("library", "shows"), call("search", " song ", "track"), call("search", "song", "track", 10),
             call("get_state"), call("tracks", "album", ALBUM), call("tracks", "playlist", PLAYLIST),
             call("tracks", "show", ALBUM), call("tracks", "artist", ALBUM),
             call("library_state", [uri, f"spotify:track:{TRACK2}", uri]),
             call("command", "pause"), call("command", "resume"), call("command", "volume", 40),
             call("command", "seek", 1000), call("command", "seek", 10 ** 9), call("command", "shuffle", True),
             call("command", "repeat", "track"), call("command", "next"), call("command", "previous"),
             call("command", "queue", uri), call("command", "queue", "spotify:album:" + ALBUM),
             call("command", "save", uri), call("command", "unsave", uri),
             call("command", "play", {"uri": uri, "contextUri": f"spotify:album:{ALBUM}", "position": 0}),
             call("command", "play", {"uri": uri, "uris": [uri, f"spotify:track:{TRACK2}"]}),
             call("command", "play", {"uri": uri, "source": "liked", "position": 0}),
             call("command", "play", {"uri": f"spotify:episode:{EPISODE}", "positionMs": 5000}),
             call("command", "play", {"uri": f"spotify:album:{ALBUM}"}),
             call("playlist", "create", {"name": " New ", "description": "d"}),
             call("playlist", "add", {"id": PLAYLIST, "uris": [uri]}),
             call("playlist", "reorder", {"id": PLAYLIST, "snapshotId": "snap1", "position": 0, "insertBefore": 2}),
             call("playlist", "reorder", {"id": PLAYLIST, "snapshotId": "old", "position": 0, "insertBefore": 2}),
             call("playlist", "remove", {"id": PLAYLIST, "snapshotId": "snap1", "position": 0, "uri": uri}),
             call("timer", 5), call("timer", 0), call("command", "transfer", "dev2"),
             {"exec": ["set", "routes", json.dumps({**routes(), "GET /me/player": {"body": playback("dev2")}})]},
             {"sleep": 1.5}, call("get_state"), call("devices"), call("command", "transfer", "nope"),
             {"lifecycle": "unload"}]
    home("account", scenario(), account_file=account())
    case("account", steps)


def errors_case():
    """Spotify's refusals: a rate limit, a missing permission, no active device, a revoked sign-in."""
    limited = {**routes(), "GET /me/player": {"status": 429, "headers": {"Retry-After": "7"},
                                              "body": {"error": {"status": 429, "message": "API rate limit exceeded"}}},
               "GET /me/player/devices": {"status": 403, "body": {"error": {"status": 403, "message": "Forbidden"}}},
               "GET /me/player/queue": {"status": 404, "body": {"error": {"status": 404, "message": "No device"}}},
               "GET /me/playlists": {"status": 500, "body": {}}}
    steps = [call("get_state"), {"sleep": 1.5}, call("get_state"), call("devices"), call("queue"),
             call("library", "playlists"), call("command", "pause"),
             {"exec": ["set", "token_status", "400"]}, {"exec": ["set", "revoked", "true"]},
             {"exec": ["set", "routes", json.dumps(routes())]}, call("library", "albums"), call("get_state"),
             {"lifecycle": "unload"}]
    home("errors", scenario(routes=limited), account_file=account())
    case("errors", steps)


def signin_case():
    """Signing in with a Client ID pasted from the phone page, Spotify's page in the handheld's browser, sign out."""
    steps = [call("paste_start"),
             {"exec": ["phone", "nothex", "", CLIENT, "", CLIENT, "soloist-key-5678"], "input": 1},
             call("get_state"), call("paste_cancel"), call("paste_start"), call("paste_start"), call("paste_cancel"),
             call("connect", " " + CLIENT + " "), {"exec": ["browser"], "input": 8}, {"sleep": 0.5},
             call("get_state"), {"sleep": 1.5}, call("get_state"), call("connect", CLIENT), call("connect", CLIENT),
             call("cancel_connect"), call("disconnect"), call("get_state"), {"lifecycle": "unload"}]
    home("signin", scenario())
    case("signin", steps)


def soloist_case():
    """The local player: installed from Spotify's download, its key given, started (selected, never played), its
    commands, the balance, killed (started again by the watch), stopped, started again; it ends with the plugin."""
    uri = f"spotify:track:{TRACK}"
    steps = [call("player", "key", "soloist-key-1234"), call("player", "install"), call("get_state"), {"sleep": 1},
             call("player", "start"), {"sleep": 4}, call("get_state"), call("devices"), call("queue"),
             call("command", "volume", 30), call("command", "seek", 5000), call("command", "shuffle", True),
             call("command", "queue", uri), call("command", "pause"), call("audio", "mode", "balance"),
             call("audio", "balance", 30), {"sleep": 0.5}, call("get_state"),
             {"exec": ["kill-soloist"]}, {"sleep": 4}, call("get_state"),
             call("player", "key", "soloist-key-9999"),
             call("player", "stop"), {"sleep": 1}, call("get_state"), call("player", "start"), {"sleep": 6},
             call("get_state"),
             call("player", "update"), {"sleep": 4}, call("get_state"), {"lifecycle": "unload"}]
    home("soloist", scenario(), graph=pipewire(), account_file=account())
    case("soloist", steps)


def audio_case():
    """Other apps' volume: lowered, restored, lowered again and restored by the unload; a restore left by a crash."""
    ledger = [{"id": 80, "cookie": 1234567, "serial": 800, "fingerprint": "0" * 64, "kind": "soft",
               "channels": [1.0, 1.0], "mute": False, "last": [0.5, 0.5], "lastMute": False}]
    steps = [call("get_state"), call("audio", "other", 30), call("get_state"), call("audio", "other", 100),
             call("audio", "other", 20), call("audio", "mode", "balance"), call("audio", "mode", "separate"),
             call("audio", "other", 25), {"sleep": 0.3}, {"lifecycle": "unload"}]
    home("audio", scenario(), graph=pipewire(), account_file={"audio_restore": ledger, "audio_other_volume": 60})
    case("audio", steps)


def flatpak_case():
    """Spotify's Flatpak app chosen: installed but not running (no MPRIS on the bus), started, opened, stopped."""
    steps = [call("player", "engine", "flatpak"), call("get_state"), call("player", "start"), {"sleep": 1.2},
             call("get_state"), call("player", "open"), call("player", "key", "soloist-key-1234"),
             call("player", "install"), call("player", "update"), call("command", "transfer", "local:flatpak"),
             call("player", "stop"), call("player", "engine", "soloist"), call("get_state"), {"lifecycle": "unload"}]
    home("flatpak", scenario(flatpak_installed=True), account_file=account())
    case("flatpak", steps)


def world(file, path, value):
    return {"exec": ["change", file, path, json.dumps(value)]}


def plays_on(id, name):
    """What the Web API says when `name` plays the local player's song."""
    return world("scenario.json", "routes/GET ~me~player", {"body": {**playback(id), "device": device(id, name, True)}})


def local_case():
    """Soloist playing: its queue and devices, what only the Web API can do (refused until Spotify knows the player's
    device, then sent to it), commands it rejects, never answers or hangs up on, the playback moved to another device
    and back, and its end for good."""
    uri = f"spotify:track:{TRACK}"
    album = {"uri": uri, "contextUri": f"spotify:album:{ALBUM}", "position": 0}
    steps = [call("player", "start"), {"sleep": 4}, call("get_state"), call("command", "resume"), call("get_state"),
             call("devices"), call("queue"), call("command", "repeat", "context"), call("command", "repeat", "track"),
             call("command", "repeat", "off"), call("command", "shuffle", False), call("command", "next"),
             call("command", "previous"), call("command", "volume", 0), call("command", "seek", 123456),
             call("command", "volume", 101), call("command", "seek", "5"),
             call("command", "play", album), call("command", "queue", f"spotify:episode:{EPISODE}"),
             plays_on("solo1", "SpotiDeck"), call("command", "play", album),
             call("command", "queue", f"spotify:episode:{EPISODE}"), {"sleep": 2}, call("get_state"), {"sleep": 2},
             call("get_state"), call("devices"), call("command", "play", {"uri": uri}),
             world("scenario.json", "soloist_answers", {"pause": "reject", "skip_next": "ignore",
                                                        "skip_prev": "hang up"}),
             call("command", "pause"), call("get_state"), call("command", "next"), call("get_state"), {"sleep": 2},
             call("get_state"), call("command", "previous"), {"sleep": 2}, call("get_state"),
             world("scenario.json", "soloist_answers", {}), call("command", "pause"),
             call("command", "transfer", "dev2"), plays_on("dev2", "Phone"), {"sleep": 2}, call("get_state"),
             call("devices"), call("queue"), call("command", "volume", 20),
             call("command", "transfer", "local:soloist"), plays_on("solo1", "SpotiDeck"), {"sleep": 2},
             call("get_state"), call("devices"), world("scenario.json", "soloist", {"exit": 10}),
             {"exec": ["kill-soloist"]}, call("command", "pause"), {"sleep": 4}, call("get_state"), call("devices"),
             call("queue"), {"lifecycle": "unload"}]
    home("local", scenario(), graph=pipewire(), installed=True,
         account_file=account(soloist_key="soloist-key-1234", soloist_paired=True))
    case("local", steps, ignore_keys=[*IGNORE_KEYS, "revision"])


def app_case():
    """Spotify's Flatpak app playing (MPRIS): linked to its Connect device, every command, what only the Web API can
    do, the balance, the playback moved away and back, a command it does not confirm, a silent bus, the app closed by
    its user, started again and stopped."""
    uri = f"spotify:track:{TRACK}"
    steps = [call("player", "engine", "flatpak"), call("player", "start"), {"sleep": 3}, call("get_state"),
             call("devices"), call("command", "resume"), {"sleep": 1.5}, call("get_state"), call("queue"),
             plays_on("app1", "Living room"), {"sleep": 11}, call("get_state"), {"sleep": 1}, call("get_state"),
             call("devices"), call("command", "volume", 30), call("command", "volume", 7),
             call("command", "shuffle", True), call("command", "repeat", "context"),
             call("command", "repeat", "track"), call("command", "repeat", "off"), call("command", "seek", 5000),
             call("command", "next"), call("get_state"), call("command", "previous"), call("command", "pause"),
             call("get_state"), call("command", "resume"), call("command", "queue", uri),
             call("command", "play", {"uri": uri}), call("audio", "mode", "balance"), call("audio", "balance", 30),
             {"sleep": 1}, call("get_state"), call("audio", "mode", "separate"),
             call("command", "transfer", "dev2"), plays_on("dev2", "Phone"), {"sleep": 2}, call("get_state"),
             call("devices"), call("command", "transfer", "app1"), plays_on("app1", "Living room"), {"sleep": 2},
             call("get_state"), world("mpris.json", "refuses", ["Pause"]), call("command", "pause"),
             call("get_state"), world("mpris.json", "silent", True), {"sleep": 2}, call("get_state"),
             call("command", "next"), world("mpris.json", "silent", False), {"sleep": 2}, call("get_state"),
             call("player", "open"), {"exec": ["quit-app"]}, {"sleep": 2}, call("get_state"), call("devices"),
             call("command", "next"), call("player", "start"), {"sleep": 3}, call("get_state"),
             call("player", "stop"), call("get_state"), {"lifecycle": "unload"}]
    home("app", scenario(flatpak_installed=True, flatpak_app=True), graph=pipewire(), account_file=account())
    case("app", steps, ignore_keys=[*IGNORE_KEYS, "revision"])


def switch_case():
    """The engine changed while one plays: Soloist, the Flatpak app, Soloist again; the balance stays on."""
    steps = [call("player", "start"), {"sleep": 4}, call("command", "resume"), call("audio", "mode", "balance"),
             call("audio", "balance", 40), call("get_state"), call("player", "engine", "flatpak"), {"sleep": 3},
             call("get_state"), call("command", "resume"), {"sleep": 1.5}, call("get_state"), call("devices"),
             call("command", "volume", 45), call("player", "engine", "soloist"), {"sleep": 5}, call("get_state"),
             call("command", "resume"), call("devices"), call("queue"), call("player", "engine", "flatpak"),
             call("command", "pause"), {"sleep": 3}, call("get_state"), call("disconnect"), call("get_state"),
             {"lifecycle": "unload"}]
    home("switch", scenario(flatpak_installed=True, flatpak_app=True), graph=pipewire(), installed=True,
         account_file=account(soloist_key="soloist-key-1234"))
    case("switch", steps, ignore_keys=[*IGNORE_KEYS, "revision"])


def suspend_case():
    """The backend standing still while Soloist, then the Flatpak app plays: the state from before is not shown and
    commands go on after it."""
    steps = [call("player", "start"), {"sleep": 4}, call("command", "resume"), call("get_state"),
             {"sleep": 1}, {"exec": ["freeze", "34"]}, call("get_state"), {"sleep": 3}, call("get_state"), call("command", "volume", 35),
             call("command", "pause"), call("get_state"), call("player", "engine", "flatpak"), {"sleep": 3},
             call("command", "resume"), {"sleep": 1.5}, call("get_state"), {"sleep": 1},
             {"exec": ["freeze", "8"]}, {"sleep": 2}, call("get_state"), call("command", "volume", 35), {"lifecycle": "unload"}, {"exec": ["quit-app"]}]
    home("suspend", scenario(flatpak_installed=True, flatpak_app=True), graph=pipewire(), installed=True,
         account_file=account(soloist_key="soloist-key-1234"))
    case("suspend", steps, ignore_keys=[*IGNORE_KEYS, "revision"])


def broken_case():
    """A damaged account file with no good copy (signed out), and one of a newer version with extra keys."""
    home("broken", scenario(), account_file="{not json")
    case("broken", [call("get_state"), call("audio", "other", 50), call("get_state"), {"lifecycle": "unload"}])
    home("newer", scenario(), account_file=account(version=9, future={"x": 1}, player_enabled=True,
                                                   audio_mode="balance", audio_other_volume=40))
    case("newer", [call("get_state"), {"sleep": 1.5}, call("get_state"), {"lifecycle": "uninstall"}])


def start(files, **world):
    """The backend started again with these files, in another world."""
    return [{"exec": ["scenario", json.dumps(scenario(**world))]}, {"restart": files}]


def saved(**fields):
    """An account file as 2.x and the Rust backend write it."""
    return {"account.json": json.dumps(fields, indent=1, ensure_ascii=False) + "\n"}


def files_case():
    """The account files of every released version, and files with a damaged field: what is read, and what is written."""
    pins = [{"uri": f"spotify:album:{ALBUM}", "id": ALBUM, "kind": "album", "title": "Płyta", "subtitle": "A",
             "image": "https://i.scdn.co/image/x", "duration": 0, "total": None, "explicit": False, "playable": True}]
    first = account(expires_at=1764583200.123456, catalog_account_id="listener", search_history=["Song", "żółw"],
                    pinned_collections=pins, soloist_key="soloist-key-1234", player_enabled=False, soloist_paired=True,
                    audio_restore=[], audio_other_volume=80, audio_mode="separate", audio_balance=30)
    flatpak = {**first, "player_engine": "flatpak", "flatpak_device_id": "dev2", "flatpak_device_name": "Phone"}
    second = {**flatpak, "setup_client_id": None}
    old = [{"account.json": json.dumps(value, ensure_ascii=False)} for value in (first, flatpak)]  # 1.0.0, 1.1.x
    old[1][".account-abc123"] = "a write of 1.1 that was killed"
    new = saved(**second)  # 2.x and later
    copy = {"account.json.last-good": new["account.json"]}
    steps = []
    for files in (*old, {**new, **copy}, saved(**second, version=9, future={"x": [1, None]}), copy,
                  {"account.json": new["account.json"][:200], **copy}):
        steps += [*start(files, rotate=True), call("library", "albums"), call("library", "pinned"), {"sleep": 1.5},
                  call("get_state"), {"sleep": 1}, {"exec": ["account"]},
                  call("pin", "add", {"uri": f"spotify:artist:{ALBUM}"}), call("search", "new", "track"),
                  {"exec": ["account"]}]
    home("files", scenario())
    case("files", [*steps, {"lifecycle": "unload"}])
    steps = []
    for field, values in {
        "client_id": [None, 5, ""], "access_token": [None, 5, "", ["AT-OLD"]], "refresh_token": [None, 0, "", False],
        "expires_at": [None, "soon", True, -5, 1e300, []], "granted_scopes": [None, 5, "", ["user-read-private"]],
        "search_history": [None, "x", [1, "a", None]], "catalog_account_id": [5, "", False, "other"],
        "pinned_collections": [{}, [5, {"uri": 5}, {"title": "x"}, *pins]], "setup_client_id": [5, "", CLIENT[::-1]],
    }.items():
        for value in values:
            # what another account must not see, and this one must not lose
            own = {"search_history": ["Song"], "pinned_collections": pins} if field == "catalog_account_id" else {}
            steps += [*start(saved(**{**account(**own), field: value})), call("library", "albums"),
                      call("library", "pinned"), call("get_state"), {"sleep": 1}, {"exec": ["account"]}]
    home("damaged", scenario())
    case("damaged", [*steps, {"lifecycle": "unload"}])


def settings_case():
    """Settings changed by hand, each followed by what the panel does: it reads the state and makes one change."""
    pin = {"uri": f"spotify:album:{ALBUM}", "title": "Płyta", "mine": [1, None]}
    kept = {"zażółć": {"b": 1, "a": 2.50}, "notes": "mine"}  # keys no version knows
    volume, mode, key, pinned = (("audio", "other", 30), ("audio", "mode", "balance"),
                                 ("player", "key", "a-new-soloist-key"), ("pin", "add", {"uri": f"spotify:show:{ALBUM}"}))
    steps = []
    for fields, change in (
        ({}, volume), ({}, mode), ({}, key), ({}, pinned),
        *(({"audio_other_volume": value}, volume) for value in (40.0, 40.6, "40", True, 150, -1, None, [])),
        *(({"audio_mode": value, "audio_other_volume": 40}, ("audio", "mode", "separate"))
          for value in ("balance", "Balance", "", 5, None)),
        *(({"audio_balance": value, "audio_mode": "balance"}, ("audio", "balance", 60))
          for value in (30.5, "30", True, 101, None)),
        *(({"audio_restore": value}, volume) for value in (None, {}, "x", [5, {}], [{"id": 10}])),
        *(({"player_enabled": value}, volume) for value in (True, 1, 0, "yes", "", None, [])),
        *(({"player_engine": value}, key) for value in ("soloist", "flatpak", "Flatpak", 5, None)),
        *(({"soloist_key": value}, pinned) for value in (" a-soloist-key ", "", 5, None)),
        *(({"soloist_paired": value}, pinned) for value in (True, 1, "x", None)),
        *(({"flatpak_device_id": value, "player_engine": "flatpak"}, pinned) for value in ("dev2", 5, None)),
        *(({"pinned_collections": value}, pinned) for value in ([pin], [pin, pin], [pin] * 14, None, "x")),
    ):
        text = json.dumps({**kept, **fields, **account()}, ensure_ascii=False, indent="\t")
        steps += [*start({"account.json": text}), call("get_state"), {"sleep": 1.5}, call("get_state"),
                  call("library", "pinned"), call(*change), {"exec": ["account"]}, call("get_state")]
    home("settings", scenario(), graph=pipewire())
    case("settings", [*steps, {"lifecycle": "unload"}])


def tokens_case():
    """The refresh of the access token: every answer of Spotify, no network, reads and a sign-out at the same time."""
    read, shown = call("library", "albums"), {"exec": ["account"]}
    steps = [*start(saved(**account()), rotate=True), read, shown,
             # an access token that ends before its time, then one that Spotify never takes
             *start(saved(**account(expires_at=4000000000)), rotate=True), read, shown,
             *start(saved(**account(expires_at=4000000000)), revoked=True), read, shown]
    for status, body in ((400, {"error": "invalid_grant"}), (400, {"error": "invalid_client"}),
                         (401, {"error": "invalid_client"}), (400, {}), (403, {}), (404, {}), (429, {}), (500, {}),
                         (503, {"error": "server_error"})):
        headers = {"Retry-After": "7"} if status == 429 else {}
        steps += [*start(saved(**account()), token_status=status, token_body=body, token_headers=headers), read, read,
                  call("get_state"), shown]
    # refusals that do not say the sign-in has ended; each is tried again after its pause
    for status, body in ((400, '{"error": "invalid_request"}'), (400, '{"error": {"message": "invalid_grant"}}'),
                         (401, ""), (401, "{}"), (400, "<html>invalid_grant</html>")):
        steps += [*start(saved(**account()), token_status=status, token_raw=body), read, read, call("get_state"), shown,
                  {"exec": ["set", "token_status", "0"]}, {"sleep": 15.1}, read, shown]
    steps += [*start(saved(**account()), token_drop=True), read, read, shown, {"exec": ["set", "token_drop", "false"]},
              {"sleep": 2.1}, read, shown]
    slow = {"rotate": True, "token_delay": 1}
    steps += [*start(saved(**account()), **slow), {"parallel": [read, call("queue"), call("devices")]}, shown,
              *start(saved(**account()), **slow), {"parallel": [read, {"after": 0.4, **call("disconnect")}]}, shown,
              call("get_state"),
              *start(saved(**account()), **slow), {"parallel": [read, {"after": 0.4, **call("connect", CLIENT)}]}, shown,
              call("cancel_connect"), read, shown, {"lifecycle": "unload"}]
    home("tokens", scenario())
    case("tokens", steps)


def disk_case():
    """A full disk: a new refresh token is used and saved when there is room; every change is refused, then works."""
    read, shown = call("library", "albums"), {"exec": ["account"]}
    changes = [call("pin", "add", {"uri": f"spotify:album:{ALBUM}", "title": "Płyta"}), call("audio", "mode", "balance"),
               call("audio", "mode", "separate"), call("preferences", "clear_search_history"),
               call("player", "key", "a-new-soloist-key"), call("disconnect")]
    steps = [{"exec": ["fill-disk"]}, read, call("library", "liked"), shown, *changes, call("connect", CLIENT),
             {"exec": ["browser"], "input": 11}, call("cancel_connect"), call("get_state"), {"sleep": 1}, shown,
             {"exec": ["free-disk"]}]
    for change in changes:
        steps += [change, shown]
    home("disk", scenario(rotate=True), graph=pipewire(),
         account_file=saved(**account(search_history=["Song"]))["account.json"])
    case("disk", steps, small_disk=True)
    # nothing asks the backend for anything once the disk has room again
    steps = [{"exec": ["fill-disk"]}, read, shown, {"exec": ["free-disk"]}, {"sleep": 31}, shown, {"lifecycle": "unload"}]
    home("later", scenario(rotate=True), account_file=saved(**account())["account.json"])
    case("later", steps, small_disk=True)


def main():
    BUILD.mkdir(exist_ok=True)
    certificates(BUILD / "tls")
    soloist_download(BUILD / "soloist")
    flatpak_app(BUILD / "desktop")
    for build in (rpc_case, account_case, errors_case, signin_case, soloist_case, audio_case, flatpak_case,
                  local_case, app_case, switch_case, suspend_case, broken_case, files_case, settings_case,
                  tokens_case, disk_case):
        build()
    print("cases written to", BUILD)


if __name__ == "__main__":
    main()
