import asyncio
import inspect
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from spotideck.spotify import REDIRECT, SCOPES, Spotify, SpotifyError
from spotideck.storage import Store


class Base(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.store = Store(self.temp.name)
        self.calls = []
        self.response = (200, {}, {"access_token": "test-access", "refresh_token": "test-refresh", "scope": SCOPES})

        def transport(method, url, headers, payload):
            self.calls.append((method, url, payload))
            return self.response

        self.spotify = Spotify(self.store, transport)

    async def asyncTearDown(self):
        await self.spotify.close()
        self.temp.cleanup()

    async def callback(self, query):
        await self.spotify.begin_auth("a" * 32)
        state = self.spotify.pending["state"]
        with self.assertRaises(SpotifyError) as raised:
            await self.spotify.finish_auth(REDIRECT + "?state=" + state + query)
        self.assertEqual(raised.exception.code, "auth")
        return str(raised.exception)

    async def authenticated(self, expired=False):
        self.store.update(client_id="a" * 32, access_token="test-access", refresh_token="test-refresh",
                          expires_at=0 if expired else time.time() + 3600, granted_scopes=SCOPES)


class SignInTests(Base):
    async def test_sign_in_has_one_way_on_this_handheld(self):
        self.assertEqual(list(inspect.signature(Spotify.begin_auth).parameters), ["self", "client_id"])
        result = await self.spotify.begin_auth("a" * 32)
        self.assertEqual(result["redirect"], REDIRECT)
        self.assertEqual(set(result), {"url", "redirect", "expiresAt"})
        self.assertEqual(self.spotify.server.sockets[0].getsockname()[:2], ("127.0.0.1", 43891))

    async def test_new_features_require_new_scopes_without_disconnecting_old_account(self):
        self.store.update(refresh_token="old-token", granted_scopes="user-read-playback-state")
        self.assertTrue(self.spotify.needs_reauthorization)
        self.assertTrue(self.spotify.connected)
        result = await self.spotify.begin_auth("a" * 32)
        state = self.spotify.pending["state"]
        await self.spotify.finish_auth(result["redirect"] + "?state=" + state + "&code=test")
        self.assertFalse(self.spotify.needs_reauthorization)

    async def test_a_successful_sign_in_adopts_the_pasted_client_id(self):
        self.store.update(setup_client_id="b" * 32)
        await self.spotify.begin_auth("b" * 32)
        await self.spotify.finish_auth(REDIRECT + "?state=" + self.spotify.pending["state"] + "&code=test")
        self.assertEqual(self.store.data["client_id"], "b" * 32)
        self.assertIsNone(self.store.data["setup_client_id"])

    async def test_duplicate_callback_fields_do_not_consume_authorization(self):
        result = await self.spotify.begin_auth("a" * 32)
        state = self.spotify.pending["state"]
        with self.assertRaises(SpotifyError):
            await self.spotify.finish_auth(result["redirect"] + "?state=" + state + "&code=a&code=b")
        self.assertIsNotNone(self.spotify.pending)
        self.assertFalse(self.calls)

    async def test_successful_reauthorization_rejects_old_account_read_in_flight(self):
        self.store.update(client_id="a" * 32, access_token="old-access", refresh_token="old-refresh",
                          expires_at=time.time() + 3600)
        started, release = threading.Event(), threading.Event()

        def transport(method, url, headers, payload):
            if method == "GET":
                started.set()
                release.wait(3)
                return 200, {}, {"display_name": "Previous account"}
            return self.response
        self.spotify.transport = transport
        await self.spotify.begin_auth("a" * 32)
        old_epoch = self.spotify.epoch
        state = self.spotify.pending["state"]
        task = asyncio.create_task(self.spotify.request("GET", "/me"))
        try:
            self.assertTrue(await asyncio.to_thread(started.wait, 2))
            await self.spotify.finish_auth(REDIRECT + "?state=" + state + "&code=test")
            self.assertGreater(self.spotify.epoch, old_epoch)
            release.set()
            with self.assertRaises(SpotifyError) as failure:
                await task
            self.assertEqual(failure.exception.code, "auth")
        finally:
            release.set()
            await asyncio.gather(task, return_exceptions=True)

    async def test_wrong_host_header_cannot_complete_loopback_callback(self):
        await self.spotify.begin_auth("a" * 32)
        state = self.spotify.pending["state"]
        reader, writer = await asyncio.open_connection("127.0.0.1", 43891)
        try:
            writer.write((f"GET /callback?state={state}&code=test HTTP/1.1\r\nHost: attacker.invalid\r\n\r\n").encode())
            await writer.drain()
            response = await asyncio.wait_for(reader.read(), 2)
            self.assertTrue(response.startswith(b"HTTP/1.1 400"))
            self.assertIn(b"Referrer-Policy: no-referrer", response)
            self.assertIsNotNone(self.spotify.pending)
            self.assertEqual(self.calls, [])
        finally:
            writer.close()
            await writer.wait_closed()

    async def test_the_old_phone_page_is_gone(self):
        await self.spotify.begin_auth("a" * 32)
        reader, writer = await asyncio.open_connection("127.0.0.1", 43891)
        try:
            writer.write(b"GET /phone/" + b"x" * 43 + b" HTTP/1.1\r\nHost: 127.0.0.1:43891\r\n\r\n")
            await writer.drain()
            response = await asyncio.wait_for(reader.read(), 2)
            self.assertTrue(response.startswith(b"HTTP/1.1 400"))
            self.assertNotIn(b"href=", response)
        finally:
            writer.close()
            await writer.wait_closed()

    async def test_sign_in_expires_with_a_sentence_that_says_what_to_do(self):
        real_sleep = asyncio.sleep

        async def immediately(delay, *args, **kwargs):
            await real_sleep(0)

        with patch("spotideck.spotify.asyncio.sleep", side_effect=immediately) as sleep:
            await self.spotify.begin_auth("a" * 32)
            for _ in range(5):
                await real_sleep(0)
        self.assertEqual(sleep.await_args_list[0].args[0], 300)
        self.assertIsNone(self.spotify.pending)
        self.assertEqual(self.spotify.auth_error, "Sign-in expired after five minutes. Select Connect to Spotify to try again.")


class ErrorMessageTests(Base):
    """Spotify's machine-readable errors become a sentence saying what to do; nothing else of a response is shown."""

    async def test_declined_access_on_spotify(self):
        message = await self.callback("&error=access_denied")
        self.assertEqual(message, "Spotify sign-in was cancelled. Select Connect to Spotify and choose Agree on Spotify's page.")
        self.assertEqual(self.spotify.auth_error, message)
        self.assertEqual(self.calls, [])

    async def test_another_callback_error(self):
        message = await self.callback("&error=unauthorized_client")
        self.assertIn("Check that your app uses Web API", message)

    async def test_code_exchange_errors(self):
        for body, expected in (({"error": "invalid_client", "error_description": "secret-detail"}, "does not recognize this Client ID"),
                               ({"error": "invalid_grant", "error_description": "secret-detail"}, "expired or was already used"),
                               ({}, "Check the Client ID and redirect URI")):
            with self.subTest(body=body):
                self.response = (400, {}, body)
                message = await self.callback("&code=test")
                self.assertIn(expected, message)
                self.assertNotIn("secret-detail", message)
                self.assertFalse(self.spotify.connected)

    async def test_refresh_errors(self):
        for body, expected in (({"error": "invalid_grant"}, "Your Spotify sign-in expired or was revoked. Connect again in Settings."),
                               ({"error": "invalid_client"}, "Spotify no longer accepts this app's Client ID. Check the app in the "
                                                             "Spotify dashboard, then connect again.")):
            with self.subTest(body=body):
                await self.authenticated(expired=True)
                self.spotify.refresh_failure = None
                self.response = (400, {}, body)
                with self.assertRaises(SpotifyError) as raised:
                    await self.spotify.token()
                self.assertEqual(str(raised.exception), expected)
                self.assertFalse(self.spotify.connected)

    async def test_web_api_denials(self):
        cases = (({"error": {"status": 403, "message": "User not registered in the Developer Dashboard"}}, "under User Management"),
                 ({"error": {"status": 403, "message": "Check settings on developer.spotify.com/dashboard, the user may not be registered."}},
                  "under User Management"),
                 ({"error": {"status": 403, "message": "Player command failed: Premium required", "reason": "PREMIUM_REQUIRED"}},
                  "Spotify Premium is required to control playback."),
                 ({"error": {"status": 403, "message": "Forbidden"}}, "Spotify denied access."),
                 (None, "Spotify denied access."))
        for body, expected in cases:
            with self.subTest(body=body):
                await self.authenticated()
                self.response = (403, {}, body)
                with self.assertRaises(SpotifyError) as raised:
                    await self.spotify.request("PUT", "/me/player/play")
                self.assertIn(expected, str(raised.exception))
                self.assertEqual(raised.exception.code, "restricted")


if __name__ == "__main__":
    unittest.main()
