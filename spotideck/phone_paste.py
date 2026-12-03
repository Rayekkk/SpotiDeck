"""Paste the Client ID and the Soloist key from a phone: a five-minute page on the handheld's private LAN address.

The page is plain HTTP, so it never sees a key in clear: the QR's address carries a one-time pad after `#`, which a
browser does not send, and the page sends each value XORed with pad bytes no other value or attempt has used.
"""
import asyncio
import base64
import html
import ipaddress
import json
import secrets
import socket
import time

from .spotify import REDIRECT, SpotifyError

LIFETIME = 300
# 144 bytes = 192 base64url characters: the longest address (http://192.168.100.200:65535/<43>#<192>, 265 bytes)
# still fits QR version 10 at error correction L, which the handheld's screen shows sharply enough to scan.
PAD_BYTES = 144
BODY_LIMIT = 2048
ATTEMPTS = 5
EXPIRED = "This page has expired. Select Paste from phone on your handheld for a new code."


def lan_address():
    """Ask the routing table for the LAN interface without sending network traffic."""
    candidates = []
    for destination in ("192.0.2.1", "198.51.100.1"):
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                probe.connect((destination, 9))
                candidates.append(probe.getsockname()[0])
        except OSError:
            pass
    try:
        candidates.extend(socket.gethostbyname_ex(socket.gethostname())[2])
    except OSError:
        pass
    private_ranges = tuple(ipaddress.ip_network(value) for value in
                           ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))
    for value in candidates:
        address = ipaddress.ip_address(value)
        if any(address in network for network in private_ranges):
            return str(address)
    raise OSError("No private Wi-Fi or Ethernet address is available.")


def _unpad(value):
    if not isinstance(value, str) or len(value) > BODY_LIMIT:
        raise ValueError
    return base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))


def _xor(data, pad):
    return bytes(a ^ b for a, b in zip(data, pad, strict=True))


class PhonePaste:
    """One paste session at a time. `save(client_id, key)` stores what was sent (None when left empty) or raises
    SpotifyError with a sentence for the phone; nothing is stored unless every sent value is accepted."""

    def __init__(self, save):
        self.save = save
        self.server = None
        self.session = None
        self.expiry_task = None
        self.tasks = set()
        self.writers = set()

    def status(self):
        return {"expiresAt": self.session["expires_at"]} if self.session else None

    async def start(self):
        self.cancel()
        try:
            address = await asyncio.to_thread(lan_address)
            # Port 0: the system picks a free one. The QR carries it, so nothing has to be registered or kept free.
            server = await asyncio.start_server(self._handle, address, 0, limit=16384)
        except OSError:
            raise SpotifyError("Connect this handheld to Wi-Fi or Ethernet to paste from your phone.", "setup") from None
        port = server.sockets[0].getsockname()[1]
        pad, path = secrets.token_bytes(PAD_BYTES), "/" + secrets.token_urlsafe(32)
        self.server = server
        self.session = {"host": f"{address}:{port}", "path": path, "pad": pad, "used": 0, "attempts": 0,
                        "deadline": time.monotonic() + LIFETIME, "expires_at": int(time.time() * 1000) + LIFETIME * 1000}
        self.expiry_task = asyncio.create_task(self._expire())
        fragment = base64.urlsafe_b64encode(pad).rstrip(b"=").decode("ascii")
        return {"url": f"http://{address}:{port}{path}#{fragment}", "expiresAt": self.session["expires_at"]}

    async def _expire(self):
        await asyncio.sleep(LIFETIME)
        self.cancel()

    def cancel(self):
        """Stop listening now; a request already being answered finishes by itself, without saving."""
        self.session = None
        server, self.server = self.server, None
        if server:
            server.close()
        task, self.expiry_task = self.expiry_task, None
        if task and task is not asyncio.current_task():
            task.cancel()

    def abandon(self):
        """cancel() and drop open connections, without awaiting (Decky's unload); returns the tasks to await."""
        self.cancel()
        for writer in tuple(self.writers):
            writer.close()
        tasks = tuple(task for task in self.tasks if task is not asyncio.current_task())
        for task in tasks:
            task.cancel()
        return tasks

    async def close(self):
        await asyncio.gather(*self.abandon(), return_exceptions=True)

    async def _handle(self, reader, writer):
        task = asyncio.current_task()
        self.tasks.add(task)
        self.writers.add(writer)
        status, kind, body = "400 Bad Request", "json", {"error": "The page sent an invalid request. Reload it and try again."}
        nonce = None
        try:
            head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            lines = head.decode("ascii").split("\r\n")
            method, target, protocol = lines[0].split(" ", 2)
            headers = {}
            for line in lines[1:]:
                if ":" in line:
                    name, value = line.split(":", 1)
                    headers.setdefault(name.strip().lower(), []).append(value.strip())
            session = self.session
            if (not session or time.monotonic() > session["deadline"] or protocol not in ("HTTP/1.0", "HTTP/1.1")
                    or headers.get("host") != [session["host"]]
                    or not secrets.compare_digest(target.encode("ascii"), session["path"].encode("ascii"))):
                status, body = "404 Not Found", {"error": EXPIRED}
            elif method == "GET":
                nonce = secrets.token_urlsafe(18)
                status, kind, body = "200 OK", "html", self._page(nonce, session["used"])
            elif method == "POST":
                lengths = headers.get("content-length", [])
                if len(lengths) != 1 or not lengths[0].isdigit() or int(lengths[0]) > BODY_LIMIT:
                    status, body = "413 Content Too Large", {"error": "The page sent too much data."}
                else:
                    raw = await asyncio.wait_for(reader.readexactly(int(lengths[0])), 5)
                    status, body = await self._submit(session, raw)
            else:
                status, body = "405 Method Not Allowed", {"error": "Use the page on your phone."}
        except (ValueError, UnicodeError, asyncio.TimeoutError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            pass
        finally:
            await self._respond(writer, status, kind, body, nonce)
            self.tasks.discard(task)
            self.writers.discard(writer)

    async def _submit(self, session, raw):
        session["attempts"] += 1
        if session["attempts"] > ATTEMPTS:
            self.cancel()
            return "429 Too Many Requests", {"error": "Too many attempts. Select Paste from phone on your handheld for a new code."}
        try:
            data = json.loads(raw)
            offset = data["offset"]
            sealed = [_unpad(data["clientId"]), _unpad(data["key"])]
            if type(offset) is not int:
                raise ValueError
        except (ValueError, KeyError, TypeError, UnicodeError):
            return "400 Bad Request", {"error": "The page sent an invalid request. Reload it and try again.", "offset": session["used"]}
        if offset != session["used"]:
            return "409 Conflict", {"error": "This page is out of date. Reload it and try again.", "offset": session["used"]}
        need = len(sealed[0]) + len(sealed[1])
        if not need:
            return "400 Bad Request", {"error": "Enter a Client ID, a player key or both.", "offset": offset}
        if offset + need > len(session["pad"]):
            return "400 Bad Request", {"error": "This is too long for this code. Select Paste from phone on your handheld for a new code.",
                                       "offset": offset}
        # Spent even if the values are refused: they have crossed the network once.
        session["used"] += need
        pad = session["pad"][offset:offset + need]
        try:
            client_id = _xor(sealed[0], pad[:len(sealed[0])]).decode("utf-8").strip() or None
            key = _xor(sealed[1], pad[len(sealed[0]):]).decode("utf-8").strip() or None
        except UnicodeError:
            return "400 Bad Request", {"error": "The page sent an invalid request. Reload it and try again.", "offset": session["used"]}
        if self.session is not session:
            return "404 Not Found", {"error": EXPIRED}
        try:
            await self.save(client_id, key)
        except SpotifyError as error:
            return "400 Bad Request", {"error": str(error), "offset": session["used"]}
        if self.session is session:
            self.cancel()  # one successful paste per code
        saved = "Client ID and player key saved." if client_id and key else "Client ID saved." if client_id else "Player key saved."
        return "200 OK", {"message": saved + " Return to your handheld."}

    async def _respond(self, writer, status, kind, body, nonce):
        if kind == "html":
            payload = body.encode("utf-8")
            policy = (f"default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; connect-src 'self'; "
                      "form-action 'none'; base-uri 'none'; frame-ancestors 'none'")
            content = "text/html; charset=utf-8"
        else:
            payload = json.dumps(body).encode("utf-8")
            policy, content = "default-src 'none'; frame-ancestors 'none'", "application/json"
        try:
            if not writer.is_closing():
                writer.write((f"HTTP/1.1 {status}\r\nContent-Type: {content}\r\nCache-Control: no-store\r\n"
                              f"Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: {policy}\r\n"
                              f"Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n").encode("ascii") + payload)
                await writer.drain()
        except (ConnectionError, OSError):
            pass
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except (ConnectionError, OSError):
                pass

    @staticmethod
    def _page(nonce, used):
        redirect = html.escape(REDIRECT, quote=True)
        return PAGE.replace("{nonce}", nonce).replace("{redirect}", redirect).replace("{used}", str(int(used)))


# navigator.clipboard needs a secure context, which a LAN http:// page is not: Copy selects the field and uses
# document.execCommand('copy'), which phone browsers still allow on a tap; the field also stays selectable by hand.
PAGE = """<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>SpotiDeck</title><style nonce="{nonce}">
body{font:17px/1.45 system-ui,sans-serif;background:#121212;color:#fff;margin:0 auto;padding:20px;max-width:560px}
h1{font-size:24px;margin:0 0 12px}h2{font-size:17px;margin:22px 0 6px}p{margin:6px 0;color:#d6d6d6}
a{color:#1ed760}label{display:block;margin:14px 0 4px;font-weight:600}
input{box-sizing:border-box;width:100%;padding:12px;font:15px ui-monospace,monospace;border-radius:8px;border:1px solid #555;background:#242424;color:#fff}
.row{display:flex;gap:8px}.row input{flex:1}
button{padding:12px 18px;border:0;border-radius:24px;font-weight:700;font-size:16px;background:#2a2a2a;color:#fff}
#send{display:block;width:100%;margin-top:20px;background:#1ed760;color:#000}button:disabled{opacity:.5}
#status{min-height:1.4em;margin-top:14px;font-weight:600}.error{color:#ff8a8a}.done{color:#1ed760}
</style>
<h1>SpotiDeck</h1>
<p>Paste your Client ID, your player key or both. They are encrypted on this phone and sent only to your handheld.</p>
<h2>1. Create a Spotify app</h2>
<p>Open the <a href="https://developer.spotify.com/dashboard" target="_blank" rel="noreferrer">Spotify developer dashboard</a> and create an app with Web API selected.</p>
<h2>2. Add the redirect URI</h2>
<p>In the app's settings, add this exact redirect URI and save:</p>
<div class="row"><input id="redirect" value="{redirect}" readonly aria-label="Redirect URI"><button id="copy" type="button">Copy</button></div>
<h2>3. Paste your keys</h2>
<label for="client">Client ID</label><input id="client" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="32 letters and digits">
<label for="key">Soloist player key</label><input id="key" autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="Only to play on the handheld">
<p>Get the player key on the <a href="https://developer.spotify.com/dashboard/soloist" target="_blank" rel="noreferrer">Soloist page of the Spotify developer dashboard</a>.</p>
<button id="send" type="button">Send</button>
<p id="status" role="status"></p>
<script nonce="{nonce}">
(() => {
  const $ = id => document.getElementById(id);
  const say = (text, kind) => { $('status').textContent = text; $('status').className = kind || ''; };
  let offset = {used};
  let pad = new Uint8Array(0);
  try {
    const text = location.hash.slice(1).replace(/-/g, '+').replace(/_/g, '/');
    pad = Uint8Array.from(atob(text + '==='.slice((text.length + 3) % 4)), c => c.charCodeAt(0));
  } catch (error) { pad = new Uint8Array(0); }
  if (!pad.length) say('This address is incomplete. Scan the code on your handheld again.', 'error');
  const encode = bytes => btoa(String.fromCharCode(...bytes)).replace(/\\+/g, '-').replace(/\\//g, '_').replace(/=+$/, '');
  $('copy').addEventListener('click', async () => {
    const field = $('redirect');
    try {
      if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(field.value); return say('Copied.', 'done'); }
    } catch (error) { /* fall back to the selection below */ }
    field.focus(); field.select(); field.setSelectionRange(0, field.value.length);
    let copied = false;
    try { copied = document.execCommand('copy'); } catch (error) { copied = false; }
    say(copied ? 'Copied.' : 'Copy is not available here. The address is selected: copy it from the field.', copied ? 'done' : 'error');
  });
  $('send').addEventListener('click', async () => {
    const client = $('client').value.trim(), key = $('key').value.trim();
    if (!client && !key) return say('Enter a Client ID, a player key or both.', 'error');
    if (client && !/^[a-fA-F0-9]{32}$/.test(client)) return say('A Client ID has 32 letters and digits. Copy it again from your Spotify app.', 'error');
    if (key && /\\s/.test(key)) return say('A player key has no spaces. Copy it again from the Spotify dashboard.', 'error');
    const values = [client, key].map(value => new TextEncoder().encode(value));
    if (!pad.length) return say('This address is incomplete. Scan the code on your handheld again.', 'error');
    if (offset + values[0].length + values[1].length > pad.length)
      return say('This is too long for this code. Select Paste from phone on your handheld for a new code.', 'error');
    let at = offset;
    const sealed = values.map(value => { const out = value.map((byte, i) => byte ^ pad[at + i]); at += value.length; return encode(out); });
    $('send').disabled = true;
    say('Sending…');
    try {
      const response = await fetch(location.pathname, { method: 'POST', cache: 'no-store', referrerPolicy: 'no-referrer',
        headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ offset, clientId: sealed[0], key: sealed[1] }) });
      const answer = await response.json();
      if (response.ok) { $('client').value = $('key').value = ''; return say(answer.message, 'done'); }
      if (typeof answer.offset === 'number') offset = answer.offset;
      say(answer.error || 'Your handheld refused this. Try again.', 'error');
    } catch (error) {
      say('Your handheld did not answer. Check that it is on the same Wi-Fi, then try again.', 'error');
    }
    $('send').disabled = false;
  });
})();
</script></html>
"""
