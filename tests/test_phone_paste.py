import asyncio
import base64
import json
import re
import tempfile
import unittest
import urllib.parse
from types import SimpleNamespace
from unittest.mock import patch

from spotideck import phone_paste
from spotideck.phone_paste import PAD_BYTES, PhonePaste, lan_address
from spotideck.service import Service
from spotideck.spotify import REDIRECT, Spotify, SpotifyError
from spotideck.storage import Store


def seal(values, pad, offset):
    """What the phone page does: each value XORed with the next unused pad bytes."""
    sealed = []
    for value in values:
        data = value.encode("utf-8")
        mask = pad[offset:offset + len(data)].ljust(len(data), b"\0")  # past the pad only in the too-long test
        sealed.append(base64.urlsafe_b64encode(bytes(b ^ m for b, m in zip(data, mask))).rstrip(b"=").decode())
        offset += len(data)
    return sealed


class PhonePasteTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.saved = []
        self.refusal = None

        async def save(client_id, key):
            if self.refusal:
                raise SpotifyError(self.refusal, "player")
            self.saved.append((client_id, key))

        self.paste = PhonePaste(save)
        with patch("spotideck.phone_paste.lan_address", return_value="127.0.0.1"):
            self.answer = await self.paste.start()
        url = urllib.parse.urlsplit(self.answer["url"])
        self.port, self.path = url.port, url.path
        self.host = f"127.0.0.1:{self.port}"
        self.pad = base64.urlsafe_b64decode(url.fragment + "=" * (-len(url.fragment) % 4))

    async def asyncTearDown(self):
        await self.paste.close()

    async def send(self, method="GET", target=None, host=None, body=b"", headers=""):
        reader, writer = await asyncio.open_connection("127.0.0.1", self.port)
        try:
            length = f"Content-Length: {len(body)}\r\n" if method == "POST" and "Content-Length" not in headers else ""
            writer.write(f"{method} {target or self.path} HTTP/1.1\r\nHost: {host or self.host}\r\n{length}{headers}\r\n".encode() + body)
            await writer.drain()
            raw = await asyncio.wait_for(reader.read(), 2)
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass
        head, _, payload = raw.partition(b"\r\n\r\n")
        return head.decode(), payload

    async def post(self, client_id="", key="", offset=0):
        body = json.dumps({"offset": offset, "clientId": seal([client_id], self.pad, offset)[0],
                           "key": seal([key], self.pad, offset + len(client_id.encode()))[0]}).encode()
        head, payload = await self.send("POST", body=body, headers="Content-Type: application/json\r\n")
        return head.split(" ", 2)[1], json.loads(payload)

    def test_the_qr_address_carries_the_pad_only_after_the_hash(self):
        url = urllib.parse.urlsplit(self.answer["url"])
        self.assertEqual(url.scheme, "http")
        self.assertEqual(len(self.pad), PAD_BYTES)
        self.assertRegex(self.path, r"^/[A-Za-z0-9_-]{43}$")
        self.assertEqual(self.paste.status(), {"expiresAt": self.answer["expiresAt"]})
        # The longest LAN address still fits QR version 10 at error correction L (271 bytes).
        longest = f"http://192.168.100.200:65535{self.path}#{url.fragment}"
        self.assertLessEqual(len(longest), 271)

    async def test_page_is_self_contained_and_locked_down(self):
        head, page = await self.send()
        self.assertTrue(head.startswith("HTTP/1.1 200 OK"))
        for header in ("Cache-Control: no-store", "Referrer-Policy: no-referrer", "X-Content-Type-Options: nosniff"):
            self.assertIn(header, head)
        policy = re.search(r"Content-Security-Policy: (.*)", head).group(1)
        self.assertTrue(policy.startswith("default-src 'none'"))
        nonce = re.search(r"script-src 'nonce-([^']+)'", policy).group(1)
        text = page.decode()
        self.assertIn(f'<script nonce="{nonce}">', text)
        self.assertIn(f'<style nonce="{nonce}">', text)
        self.assertNotIn(" src=", text)
        self.assertIn(f'value="{REDIRECT}"', text)
        self.assertIn('href="https://developer.spotify.com/dashboard"', text)
        self.assertIn('href="https://developer.spotify.com/dashboard/soloist"', text)
        self.assertIn("document.execCommand('copy')", text)
        self.assertNotIn(base64.urlsafe_b64encode(self.pad).decode()[:20], text)
        self.assertNotEqual(nonce, re.search(r"nonce-([^']+)", (await self.send())[0]).group(1))

    async def test_only_its_own_host_and_secret_path_answer(self):
        for target, host in ((self.path + "x", None), ("/" + "x" * 43, None), ("/", None),
                             (None, "attacker.invalid"), (None, f"127.0.0.1:{self.port + 1}")):
            with self.subTest(target=target, host=host):
                head, payload = await self.send(target=target, host=host)
                self.assertTrue(head.startswith("HTTP/1.1 404"))
                self.assertNotIn(b"<script", payload)
        head, _ = await self.send("PUT")
        self.assertTrue(head.startswith("HTTP/1.1 405"))
        self.assertEqual(self.saved, [])

    async def test_values_are_decrypted_with_disjoint_pad_bytes_and_saved_once(self):
        status, answer = await self.post("ab" * 16, "player-key-1234")
        self.assertEqual(status, "200")
        self.assertEqual(answer["message"], "Client ID and player key saved. Return to your handheld.")
        self.assertEqual(self.saved, [("ab" * 16, "player-key-1234")])
        self.assertIsNone(self.paste.status())
        self.assertIsNone(self.paste.server)
        with self.assertRaises(OSError):
            await asyncio.open_connection("127.0.0.1", self.port)

    async def test_a_refused_attempt_spends_its_pad_bytes(self):
        self.refusal = "Stop the player on your handheld before replacing its key."
        status, answer = await self.post("", "player-key-1234")
        self.assertEqual((status, answer["error"]), ("400", self.refusal))
        self.assertEqual(answer["offset"], len("player-key-1234"))
        self.refusal = None
        status, answer = await self.post("", "player-key-1234", offset=0)  # the same bytes again: refused
        self.assertEqual((status, answer["offset"]), ("409", 15))
        status, answer = await self.post("", "player-key-1234", offset=15)
        self.assertEqual((status, answer["message"]), ("200", "Player key saved. Return to your handheld."))
        self.assertEqual(self.saved, [(None, "player-key-1234")])

    async def test_the_page_resumes_at_the_unused_pad_after_a_reload(self):
        self.refusal = "refused"
        await self.post("", "abcdefgh")
        _, page = await self.send()
        self.assertIn(b"let offset = 8;", page)

    async def test_too_long_empty_and_malformed_requests_save_nothing(self):
        head, _ = await self.send("POST", body=b"x" * 10, headers=f"Content-Length: {phone_paste.BODY_LIMIT + 1}\r\n")
        self.assertTrue(head.startswith("HTTP/1.1 413"))
        status, answer = await self.post("", "k" * (PAD_BYTES + 1))
        self.assertEqual(status, "400")
        self.assertIn("too long", answer["error"])
        status, answer = await self.post()
        self.assertIn("Enter a Client ID", answer["error"])
        # Each counts as an attempt: five in all, the limit.
        for body in (b"{", b'{"offset": 0, "clientId": "!!", "key": ""}', b'{"offset": true, "clientId": "YQ", "key": ""}'):
            with self.subTest(body=body):
                head, _ = await self.send("POST", body=body)
                self.assertTrue(head.startswith("HTTP/1.1 400"))
        self.assertEqual(self.saved, [])

    async def test_attempts_are_limited(self):
        for _ in range(phone_paste.ATTEMPTS):
            await self.post(offset=0)
        status, answer = await self.post(offset=0)
        self.assertEqual(status, "429")
        self.assertIsNone(self.paste.server)

    async def test_cancel_and_unload_close_the_page_at_once(self):
        self.paste.cancel()
        with self.assertRaises(OSError):
            await asyncio.open_connection("127.0.0.1", self.port)
        with patch("spotideck.phone_paste.lan_address", return_value="127.0.0.1"):
            port = urllib.parse.urlsplit((await self.paste.start())["url"]).port
        self.paste.abandon()  # no await: Decky's unload
        self.assertIsNone(self.paste.server)
        self.assertIsNone(self.paste.status())
        with self.assertRaises(OSError):
            await asyncio.open_connection("127.0.0.1", port)

    async def test_the_page_closes_after_five_minutes(self):
        self.paste.cancel()
        real_sleep = asyncio.sleep

        async def immediately(delay, *args, **kwargs):
            await real_sleep(0)

        with patch("spotideck.phone_paste.asyncio.sleep", side_effect=immediately) as sleep, \
                patch("spotideck.phone_paste.lan_address", return_value="127.0.0.1"):
            port = urllib.parse.urlsplit((await self.paste.start())["url"]).port
            for _ in range(5):
                await real_sleep(0)
        self.assertEqual(sleep.await_args_list[0].args[0], 300)
        self.assertIsNone(self.paste.status())
        with self.assertRaises(OSError):
            await asyncio.open_connection("127.0.0.1", port)

    async def test_without_a_private_network_it_does_not_start(self):
        self.paste.cancel()
        with patch("spotideck.phone_paste.lan_address", side_effect=OSError()):
            with self.assertRaises(SpotifyError) as raised:
                await self.paste.start()
        self.assertEqual(raised.exception.code, "setup")
        self.assertIsNone(self.paste.server)
        self.assertIsNone(self.paste.status())


class SaveTests(unittest.IsolatedAsyncioTestCase):
    """Service.save_pasted: all sent values are valid or nothing is stored."""

    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.store = Store(self.temp.name)
        self.keys = []
        self.running = False

        async def save_key(key):
            if len(key) < 8:
                raise SpotifyError("Paste a valid personal Spotify Soloist key.", "player")
            self.keys.append(key)

        player = SimpleNamespace(status=lambda: {"running": self.running}, save_key=save_key)
        self.service = Service(Spotify(self.store), player)

    async def asyncTearDown(self):
        await self.service.paste.close()
        self.temp.cleanup()

    async def test_client_id_is_kept_apart_from_the_signed_in_one(self):
        self.store.update(client_id="a" * 32)
        await self.service.save_pasted("b" * 32, None)
        self.assertEqual(self.store.data["client_id"], "a" * 32)
        self.assertEqual(self.service.state()["clientId"], "b" * 32)
        self.assertEqual(self.keys, [])

    async def test_one_invalid_value_stores_nothing(self):
        for client_id, key, running in (("x" * 32, "valid-player-key", False), ("b" * 32, "short", False),
                                        ("b" * 32, "valid-player-key", True)):
            with self.subTest(client_id=client_id, key=key, running=running):
                self.running = running
                with self.assertRaises(SpotifyError):
                    await self.service.save_pasted(client_id, key)
                self.assertIsNone(self.store.data.get("setup_client_id"))
                self.assertEqual(self.keys, [])

    async def test_state_shows_the_session_but_never_the_values(self):
        self.store.update(soloist_key="secret-player-key")
        with patch("spotideck.phone_paste.lan_address", return_value="127.0.0.1"):
            answer = await self.service.paste_start()
        state = self.service.state()
        self.assertEqual(state["pasting"], {"expiresAt": answer["expiresAt"]})
        self.assertNotIn(urllib.parse.urlsplit(answer["url"]).fragment, json.dumps(state))
        self.assertNotIn("secret-player-key", json.dumps(state))
        self.service.paste_cancel()
        self.assertIsNone(self.service.state()["pasting"])


class LanAddressTests(unittest.TestCase):
    def test_only_a_private_address_is_offered_to_the_phone(self):
        class Probe:
            def __init__(self, *args):
                pass

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

            def connect(self, address):
                pass

            def getsockname(self):
                return "100.64.0.7", 5000  # carrier-grade NAT or a VPN: not the home network

        with patch("spotideck.phone_paste.socket.socket", Probe):
            with patch("spotideck.phone_paste.socket.gethostbyname_ex", return_value=("deck", [], ["8.8.8.8", "192.168.1.20"])):
                self.assertEqual(lan_address(), "192.168.1.20")
            with patch("spotideck.phone_paste.socket.gethostbyname_ex", return_value=("deck", [], ["8.8.8.8"])):
                with self.assertRaises(OSError):
                    lan_address()


if __name__ == "__main__":
    unittest.main()
