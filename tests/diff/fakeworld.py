#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Copyright (c) 2026 Rayek

"""The world around SpotiDeck in a diff case, all fake and silent: one file, its role chosen by the name it runs as.

- `server <home>`: Spotify over HTTPS on 127.0.0.1:443 (run.py points api.spotify.com, accounts.spotify.com and
  soloist-builds.spotifycdn.com there): the Web API from `<home>/.fakeworld/scenario.json` (read on every request, so a
  step can change it), the OAuth token endpoint with PKCE checked, `/authorize` for the browser, and the Soloist
  download. Every request is logged to `<home>/.fakeworld/requests.log`, sorted (the backends read concurrently).
- `soloist ...` (through the ELF stand-in `soloist`, built by fixtures.py): `--version`, `setup-api-key` and the player
  itself, a WebSocket server speaking Soloist's protocol; it plays nothing. Its commands go to `soloist.log`.
- `pw-dump`, `pw-cli`: the PipeWire graph in `<home>/.fakeworld/pipewire.json` (`--monitor` follows its changes).
- `flatpak`, `busctl`, `systemctl`: Spotify's Flatpak app, installed when the scenario says so (`flatpak_installed`) and
  able to run (`flatpak_app`): a process with its own root (`.fakeworld/app`), its instance folder under
  /run/user/<uid>/.flatpak, and the MPRIS properties in `<home>/.fakeworld/mpris.json`. It plays nothing.
- `browser <step answer>`, `phone <step answer>`: a person signing in on the handheld's browser and pasting from a
  phone (run by side.py's `exec` steps with an earlier answer on stdin); they print only what is the same each run.
- `account`: prints the account file and its last good copy as they are now, with their modes. `fill-disk`, `free-disk`:
  the disk of the settings folder full (a small one, see run.py) and free again.
- `scenario <json>`: another scenario; `set <key> <json>`: one value of it; `change <file> <path> <json>`: one value in another file of the world, such
  as `change scenario.json routes/GET ~me~player null` (`~` is a slash within a key).
- `quit-app`: the Flatpak app closed by its user. `kill-soloist`: Soloist killed. `freeze <seconds>`: the backend stands
  still, as in a suspend.

Program runs that change something are logged to diff.py's program log; reads (pw-dump, busctl reads) are not, as
their number depends on polling.
"""

import base64
import hashlib
import json
import os
import re
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HOME = Path(os.environ.get("FAKEWORLD_HOME") or (os.environ.get("DECKY_USER_HOME", "")))
WORLD = HOME / ".fakeworld"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def log_program(argv):
    path = os.environ.get("DRL_DIFF_PROGRAMS")
    if path:
        with open(path, "a") as f:
            f.write(json.dumps(argv) + "\n")


def load(name, default=None):
    try:
        return json.loads((WORLD / name).read_text())
    except (OSError, ValueError):
        return default


def save(name, value):
    path = WORLD / name
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(value, indent=1, sort_keys=True))
    os.chmod(tmp, 0o644)
    os.replace(tmp, path)


def append_sorted(name, line):
    """Each distinct line once, sorted: how often a backend polls is timing, not behaviour."""
    path = WORLD / name
    lines = set(path.read_text().splitlines()) if path.exists() else set()
    lines.add(line)
    path.write_text("".join(f"{v}\n" for v in sorted(lines)))
    os.chmod(path, 0o644)


# ---- the Spotify server ------------------------------------------------------------------------------------------

LOCK = threading.Lock()
STATE = {"issued": 0, "codes": {}}


def scrub_body(body: bytes, content: str):
    if "x-www-form-urlencoded" in content:
        form = dict(urllib.parse.parse_qsl(body.decode(errors="replace"), keep_blank_values=True))
        if "code_verifier" in form:
            form["code_verifier"] = "<verifier>"
        return json.dumps(form, sort_keys=True)
    try:
        return json.dumps(json.loads(body), sort_keys=True)
    except ValueError:
        return body.decode(errors="replace")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def answer(self, status, body=None, headers=None, raw=None, content="application/json"):
        data = raw if raw is not None else (b"" if body is None else json.dumps(body).encode())
        self.send_response(status)
        if data:
            self.send_header("Content-Type", content)
        for key, value in (headers or {}).items():
            self.send_header(key, str(value))
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)
        self.close_connection = True

    def handle_any(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        host = (self.headers.get("Host") or "").split(":")[0]
        url = urllib.parse.urlsplit(self.path)
        query = urllib.parse.parse_qsl(url.query, keep_blank_values=True)
        auth = self.headers.get("Authorization") or ""
        scenario = load("scenario.json", {})
        if url.path == "/api/token":
            time.sleep(scenario.get("token_delay", 0))
        with LOCK:
            shown_query = "&".join(f"{k}={v}" for k, v in query if k not in ("code_challenge", "state"))
            append_sorted("requests.log", f"{self.command} {host}{url.path}?{shown_query} auth={auth[7:] if auth else '-'}"
                                          f" body={scrub_body(body, self.headers.get('Content-Type') or '')}")
            if host == "soloist-builds.spotifycdn.com":
                return self.answer(200, raw=(WORLD / "soloist.tar.gz").read_bytes(), content="application/gzip")
            if host == "accounts.spotify.com" and url.path == "/authorize":
                params = dict(query)
                code = f"CODE-{len(STATE['codes']) + 1}"
                STATE["codes"][code] = params.get("code_challenge")
                target = params["redirect_uri"] + "?" + urllib.parse.urlencode({"code": code, "state": params.get("state", "")})
                return self.answer(302, headers={"Location": target})
            if host == "accounts.spotify.com" and url.path == "/api/token":
                return self.token(dict(urllib.parse.parse_qsl(body.decode())), scenario)
            if host != "api.spotify.com" or not url.path.startswith("/v1/"):
                return self.answer(404, {"error": "not here"})
            valid = [] if scenario.get("revoked") else scenario.get("tokens", []) + [
                f"AT-{n}" for n in range(1, STATE["issued"] + 1)]
            if not auth.startswith("Bearer ") or auth[7:] not in valid:
                return self.answer(401, {"error": {"status": 401, "message": "The access token expired"}})
            key = f"{self.command} {url.path[3:]}"
            routes = scenario.get("routes", {})
            route = routes.get(key)
            if isinstance(route, list):  # answers in turn, the last one repeated
                count = STATE.setdefault(key, 0)
                STATE[key] = count + 1
                route = route[min(count, len(route) - 1)]
            if route is None:
                if self.command == "GET":
                    return self.answer(404, {"error": {"status": 404, "message": "Service not found"}})
                return self.answer(204)
            return self.answer(route.get("status", 200), route.get("body"), route.get("headers"))

    def token(self, form, scenario):
        grant = form.get("grant_type")
        if scenario.get("token_drop"):  # the network gone: the connection ends without an answer
            self.close_connection = True
            return None
        if scenario.get("token_status"):
            raw = scenario["token_raw"].encode() if "token_raw" in scenario else None
            return self.answer(scenario["token_status"], scenario.get("token_body", {"error": "invalid_grant"}),
                               scenario.get("token_headers"), raw)
        if grant == "authorization_code":
            challenge = STATE["codes"].pop(form.get("code"), None)
            verifier = form.get("code_verifier", "")
            expected = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
            if challenge is None or challenge != expected:
                return self.answer(400, {"error": "invalid_grant", "error_description": "Invalid authorization code"})
        elif grant == "refresh_token":
            if form.get("refresh_token") not in scenario.get("refresh_tokens", []) + [
                    f"RT-{n}" for n in range(1, STATE["issued"] + 1)]:
                return self.answer(400, {"error": "invalid_grant", "error_description": "Refresh token revoked"})
        else:
            return self.answer(400, {"error": "unsupported_grant_type"})
        STATE["issued"] += 1
        n = STATE["issued"]
        answer = {"access_token": f"AT-{n}", "token_type": "Bearer", "expires_in": 3600,
                  "scope": scenario.get("scope", "user-read-private user-read-playback-state")}
        if grant == "authorization_code" or scenario.get("rotate"):
            answer["refresh_token"] = f"RT-{n}"
        return self.answer(200, answer)

    do_GET = do_POST = do_PUT = do_DELETE = handle_any


def server(home):
    global HOME, WORLD
    HOME = Path(home)
    WORLD = HOME / ".fakeworld"
    httpd = ThreadingHTTPServer(("127.0.0.1", 443), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(WORLD / "tls" / "server.pem", WORLD / "tls" / "server-key.pem")
    httpd.socket = context.wrap_socket(httpd.socket, server_side=True)
    (WORLD / "tls" / "ready").touch()
    httpd.serve_forever()


# ---- Soloist ------------------------------------------------------------------------------------------------------

def soloist(args):
    log_program(["soloist"] + [a if not a.startswith("/") else "<path>" for a in args])
    if args == ["--version"]:
        print("soloist 2.0.0.1 build 1796303251 (20261203) (g9ed23c064a) (linux/x86_64)")
        return 0
    data = Path(args[args.index("--data-dir") + 1])
    if args[0] == "setup-api-key":
        key = sys.stdin.read()
        (data / "api-key").write_text(hashlib.sha256(key.encode()).hexdigest() + "\n")
        os.chmod(data / "api-key", 0o600)
        return 0
    scenario = load("scenario.json", {}).get("soloist", {})
    if scenario.get("exit") is not None:
        return scenario["exit"]
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(4)
    (data / "ws.addr").write_text("127.0.0.1\n")
    (data / "ws.port").write_text(f"{listener.getsockname()[1]}\n")
    (data / "soloist.pid").write_text(f"{os.getpid()}\n")
    (data / ".device_id").write_text("0123456789abcdef0123456789abcdef01234567\n")

    def stop(signum, _frame):
        append_sorted("soloist.log", f"exit {signal.Signals(signum).name}")
        os._exit(0)

    signal.signal(signal.SIGTERM, stop)
    player = {"active": False, "status": "paused", "volume": int(args[args.index("--initial-volume") + 1]),
              "position": 0, "shuffle": False, "repeat": "off"}
    while True:
        connection, _ = listener.accept()
        threading.Thread(target=soloist_session, args=(connection, player, scenario), daemon=True).start()


def ws_send(connection, value):
    data = json.dumps(value).encode()
    head = bytes((0x81, len(data))) if len(data) < 126 else bytes((0x81, 126)) + struct.pack("!H", len(data))
    connection.sendall(head + data)


def ws_receive(stream):
    head = stream.read(2)
    if len(head) < 2:
        return None
    size = head[1] & 0x7F
    if size == 126:
        size = struct.unpack("!H", stream.read(2))[0]
    elif size == 127:
        size = struct.unpack("!Q", stream.read(8))[0]
    mask = stream.read(4)
    payload = bytes(b ^ mask[i % 4] for i, b in enumerate(stream.read(size)))
    opcode = head[0] & 0x0F
    if opcode == 8:
        return None
    if opcode == 9:
        return {"ping": True}
    return json.loads(payload)


def soloist_state(player):
    item = {"uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "entity_type": "track", "decorations": {
        "identity": {"name": "Local Song"}, "playback": {"duration_ms": 200000},
        "creators": [{"entity": {"decorations": {"identity": {"name": "Local Artist"}}}}]}}
    return {"type": "playback_state", "is_active": player["active"], "status": player["status"], "item": item,
            "position": {"position_ms": player["position"], "timestamp_ms": 0,
                         "speed": 1 if player["status"] == "playing" else 0},
            "volume": player["volume"], "options": {"shuffle": player["shuffle"], "repeat": player["repeat"]},
            "available_actions": {"pause": {}, "play": {}, "seek": {}, "skip_next": {}, "skip_prev": {},
                                  "shuffle": {}, "set_repeat": {}}}


def soloist_session(connection, player, scenario):
    stream = connection.makefile("rb")
    request = b""
    while not request.endswith(b"\r\n\r\n"):
        request += stream.read(1)
    key = re.search(rb"Sec-WebSocket-Key: (\S+)", request).group(1).decode()
    accept = base64.b64encode(hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
    connection.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
    logged_in = scenario.get("logged_in", True)
    # Soloist tells a new client who is signed in and what plays, unasked.
    ws_send(connection, {"type": "auth_state", "logged_in": logged_in, "is_active": player["active"],
                         "device_name": "SpotiDeck"})
    if logged_in:
        ws_send(connection, soloist_state(player))
    try:
        while (message := ws_receive(stream)) is not None:
            if message.get("ping"):
                continue
            command = message.get("command")
            fields = {k: v for k, v in message.items() if k not in ("type", "command")}
            if command not in ("get_auth_state", "get_state", "get_queue"):
                append_sorted("soloist.log", f"{command} {json.dumps(fields, sort_keys=True)}")
            if command == "get_auth_state":
                ws_send(connection, {"type": "auth_state", "logged_in": logged_in, "is_active": player["active"],
                                     "device_name": "SpotiDeck"})
            elif command == "get_state":
                if logged_in:
                    ws_send(connection, soloist_state(player))
            elif command == "get_queue":
                ws_send(connection, {"type": "queue_changed", "previous": [], "upcoming": [{"item": {
                    "uri": "spotify:track:0000000000000000000002", "entity_type": "track",
                    "decorations": {"identity": {"name": "Next Song"}}}}]})
            elif (answer := load("scenario.json", {}).get("soloist_answers", {}).get(command)) is not None:
                if answer == "hang up":
                    return
                if answer == "reject":
                    ws_send(connection, {"type": "error", "message": "rejected"})
            else:
                if command == "activate":
                    player["active"] = True
                elif command in ("play", "resume"):
                    player["status"] = "playing"  # a fake: nothing is played
                elif command == "pause":
                    player["status"] = "paused"
                elif command == "set_volume":
                    player["volume"] = fields.get("volume", player["volume"])
                elif command == "seek":
                    player["position"] = fields.get("position_ms", 0)
                # the new state first, then the result: a client that answers on the result has the state already
                ws_send(connection, soloist_state(player))
                ws_send(connection, {"type": "command_result", "command": command})
    except (OSError, ValueError):
        pass
    finally:
        connection.close()


# ---- PipeWire -----------------------------------------------------------------------------------------------------

def pw_dump(args):
    objects = load("pipewire.json", [])
    print(json.dumps(objects, indent=2), flush=True)
    if "--monitor" not in args:
        return 0
    seen = (WORLD / "pipewire.json").stat().st_mtime_ns
    while True:
        time.sleep(0.05)
        now = (WORLD / "pipewire.json").stat().st_mtime_ns
        if now != seen:
            seen = now
            print(json.dumps(load("pipewire.json", [])), flush=True)


def pw_cli(args):
    log_program(["pw-cli"] + args)
    if args[:1] != ["set-param"] or len(args) != 4:
        return 1
    node, props = int(args[1]), json.loads(args[3])
    objects = load("pipewire.json", [])
    for item in objects:
        if item.get("id") == node and item.get("type") == "PipeWire:Interface:Node":
            values = item["info"]["params"]["Props"][0]
            if "softVolumes" in props:
                values["softVolumes"] = props["softVolumes"]
                values["softMute"] = props.get("softMute", values.get("softMute", False))
            if "channelVolumes" in props:
                values["channelVolumes"] = props["channelVolumes"]
                values["softVolumes"] = list(props["channelVolumes"])
                values["softMute"] = values.get("mute", False)
            save("pipewire.json", objects)
            return 0
    print(f"remote 0: error id:{node} seq:1 res:-2 (No such file or directory): no global {node}", file=sys.stderr)
    return 1


# ---- Flatpak ------------------------------------------------------------------------------------------------------

INSTANCE = Path(f"/run/user/{os.getuid()}/.flatpak/1234567")
TRACKS = {"4uLU6hMCjMI75M1A2tKUQC": "Song", "0VjIjW4GlUZAMYd2vXMi3b": "Two"}


def metadata(track):
    return {"mpris:trackid": f"/com/spotify/track/{track}", "mpris:length": 200000000,
            "mpris:artUrl": "https://i.scdn.co/image/a", "xesam:title": TRACKS[track], "xesam:artist": ["Artist"],
            "xesam:url": f"https://open.spotify.com/track/{track}"}


def flatpak(args):
    log_program(["flatpak"] + args)
    scenario = load("scenario.json", {})
    if args[:1] == ["info"]:
        return 0 if scenario.get("flatpak_installed") else 1
    if args[:1] == ["run"] and scenario.get("flatpak_app"):
        world = load("mpris.json", {"starts": 0})
        save("mpris.json", {"starts": world["starts"] + 1, "PlaybackStatus": "Paused", "LoopStatus": "None",
                            "Shuffle": False, "Volume": 0.5, "Position": 1000000, "CanControl": True, "CanPlay": True,
                            "CanPause": True, "CanSeek": True, "CanGoNext": True, "CanGoPrevious": True,
                            "Metadata": metadata("4uLU6hMCjMI75M1A2tKUQC"), **scenario.get("mpris", {})})
        silent = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
        app = subprocess.Popen(["unshare", "--user", "--map-current-user", "--root", str(WORLD / "app"), "/bwrap"],
                               start_new_session=True, **silent)
        while Path(f"/proc/{app.pid}/comm").read_text().strip() != "bwrap":
            time.sleep(0.01)
        INSTANCE.mkdir(parents=True, exist_ok=True)
        (INSTANCE / "info").write_text("[Application]\nname=com.spotify.Client\n")
        (INSTANCE / "pid").write_text(f"{app.pid}\n")
    if args[:1] == ["kill"] and args[1:] == [INSTANCE.name]:
        quit_app([])
    return 0


def quit_app(_args):
    (INSTANCE / "pid").rename(INSTANCE / "ended")
    os.utime(INSTANCE / "ended")
    os.kill(int((INSTANCE / "ended").read_text()), signal.SIGKILL)
    return 0


def app_pid():
    """The app's pid, also in the second after its end: a look at it in progress goes on, as it does by chance."""
    if (INSTANCE / "pid").exists():
        return int((INSTANCE / "pid").read_text())
    ended = INSTANCE / "ended"
    return int(ended.read_text()) if ended.exists() and time.time() - ended.stat().st_mtime < 1 else None


def kill_soloist(_args):
    os.kill(int((HOME / "homebrew/data/SpotiDeck/session/soloist.pid").read_text()), signal.SIGKILL)
    return 0


def typed(value):
    """A property as busctl --json=short prints it."""
    kinds = {bool: "b", int: "x", float: "d", str: "s", list: "as", dict: "a{sv}"}
    data = {k: typed(v) for k, v in value.items()} if isinstance(value, dict) else value
    return {"type": kinds[type(value)], "data": data}


def busctl(args):
    destination, _object, _interface, method, *values = args[4:]
    if method not in ("GetNameOwner", "GetAll", "GetConnectionUnixProcessID"):
        log_program(["busctl"] + args)
    world = load("mpris.json", {})
    owner = f":1.{world.get('starts', 0)}"
    pid = app_pid()
    if pid is None or destination not in ("org.freedesktop.DBus", owner) or world.get("silent"):
        print("Call failed: The name is not activatable", file=sys.stderr)
        return 1
    if method == "GetNameOwner":
        print(json.dumps({"type": "s", "data": [owner]}))
    elif method == "GetConnectionUnixProcessID":
        print(json.dumps({"type": "u", "data": [pid]}))
    elif method == "GetAll":
        shown = {k: typed(v) for k, v in world.items() if k not in ("starts", "refuses")}
        print(json.dumps({"type": "a{sv}", "data": [shown]}))
    elif method in world.get("refuses", []):
        print("Call failed: Connection timed out", file=sys.stderr)
        return 1
    else:
        track, other = TRACKS
        changes = {"Play": {"PlaybackStatus": "Playing"}, "Pause": {"PlaybackStatus": "Paused"},
                   "Next": {"Metadata": metadata(other)}, "Previous": {"Metadata": metadata(track)}, "Raise": {}}
        if method == "Set":
            _signature, _interface, name, kind, text = values
            read = {"d": float, "b": lambda t: t == "true", "s": str}
            changes["Set"] = {name: read[kind](text)}
        if method == "SetPosition":
            changes["SetPosition"] = {"Position": int(values[2])}
        save("mpris.json", {**world, **changes[method]})
    return 0


def systemctl(args):
    log_program(["systemctl"] + args)
    print("PATH=/usr/bin")
    if load("scenario.json", {}).get("flatpak_app"):
        print("DISPLAY=:0")
    return 0


# ---- people -------------------------------------------------------------------------------------------------------

def browser(_args):
    """Opens the sign-in address from connect's answer, lets the fake Spotify redirect, follows to the callback."""
    answer = json.loads(sys.stdin.read())
    url = answer["res"]["connection"]["url"]
    opener = urllib.request.build_opener(NoRedirect)
    context = ssl.create_default_context()
    try:
        opener.open(urllib.request.Request(url), timeout=5)
    except urllib.error.HTTPError as redirect:
        target = redirect.headers["Location"]
    else:
        print("no redirect")
        return 1
    del context
    try:
        with urllib.request.urlopen(target, timeout=10) as response:
            print(response.status, hashlib.sha256(response.read()).hexdigest()[:16])
    except urllib.error.HTTPError as e:
        print(e.code, hashlib.sha256(e.read()).hexdigest()[:16])
    return 0


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def phone(args):
    """Scans the QR (paste_start's answer), opens the page and sends the values given as arguments, sealed."""
    answer = json.loads(sys.stdin.read())
    url = answer["res"]["paste"]["url"]
    address, fragment = url.split("#", 1)
    pad = base64.urlsafe_b64decode(fragment + "=" * (-len(fragment) % 4))
    with urllib.request.urlopen(address, timeout=5) as response:
        page = response.read().decode()
    offset = int(re.search(r"let offset = (\d+);", page).group(1))
    print("page", response.status, "offset", offset, "headers", response.headers["Content-Security-Policy"][:20])
    for client, key in zip(args[0::2], args[1::2]):
        values = [client.encode(), key.encode()]
        sealed, at = [], offset
        for value in values:
            sealed.append(base64.urlsafe_b64encode(bytes(b ^ pad[at + i] for i, b in enumerate(value))).rstrip(b"=").decode())
            at += len(value)
        body = json.dumps({"offset": offset, "clientId": sealed[0], "key": sealed[1]}).encode()
        request = urllib.request.Request(address, data=body, method="POST", headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                result = json.loads(response.read())
                print(response.status, json.dumps(result, sort_keys=True))
        except urllib.error.HTTPError as e:
            result = json.loads(e.read())
            print(e.code, json.dumps(result, sort_keys=True))
        except urllib.error.URLError:
            print("closed")
            break
        offset = result.get("offset", offset + sum(len(v) for v in values))
    return 0


def account(_args):
    folder = HOME / "homebrew/settings/SpotiDeck"
    for name in ("account.json", "account.json.last-good"):
        path = folder / name
        print(name, f"{oct(path.stat().st_mode & 0o7777)} {path.read_text()}" if path.exists() else "none")
    return 0


def fill_disk(_args):
    with open(HOME / "homebrew/settings/SpotiDeck/filler", "wb", buffering=0) as f:
        try:
            while f.write(b"x" * 4096):
                pass
        except OSError as e:
            print(e.strerror)
    return 0


def free_disk(_args):
    (HOME / "homebrew/settings/SpotiDeck/filler").unlink()
    return 0


def scenario(args):
    save("scenario.json", json.loads(args[0]))
    return 0


def set_scenario(args):
    scenario = load("scenario.json", {})
    scenario[args[0]] = json.loads(args[1])
    save("scenario.json", scenario)
    print("set", args[0])
    return 0


def change(args):
    whole = load(args[0])
    *path, last = [key.replace("~", "/") for key in args[1].split("/")]
    at = whole
    for key in path:
        at = at[int(key) if isinstance(at, list) else key]
    at[int(last) if isinstance(at, list) else last] = json.loads(args[2])
    save(args[0], whole)
    print("changed", args[1])
    return 0


def freeze(args):
    """Stops the backend, a child of side.py as this program is, and lets it go on after args[0] seconds."""
    siblings = [p for p in Path(f"/proc/{os.getppid()}/task").glob("*/children")]
    pids = [int(pid) for p in siblings for pid in p.read_text().split()]
    backend = [pid for pid in pids if Path(f"/proc/{pid}/comm").read_text().strip() == "backend"]
    for pid in backend:
        os.kill(pid, signal.SIGSTOP)
    time.sleep(float(args[0]))
    for pid in backend:
        os.kill(pid, signal.SIGCONT)
    print("frozen", len(backend))
    return 0


ROLES = {"pw-dump": pw_dump, "pw-cli": pw_cli, "flatpak": flatpak, "busctl": busctl, "systemctl": systemctl,
         "soloist": soloist, "browser": browser, "phone": phone, "account": account,
         "fill-disk": fill_disk, "free-disk": free_disk, "scenario": scenario, "set": set_scenario, "change": change,
         "quit-app": quit_app, "kill-soloist": kill_soloist, "freeze": freeze}

if __name__ == "__main__":
    role = os.path.basename(sys.argv[0])
    args = sys.argv[1:]
    if role in ("fakeworld.py", "fakeworld"):
        role, args = args[0], args[1:]
    if role == "server":
        server(args[0])
    else:
        sys.exit(ROLES[role](args) or 0)
