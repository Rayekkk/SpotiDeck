# Backend comparison with SpotiDeck 2.1.0

Each case gives the Python backend of 2.1.0 and the Rust backend the same calls in the same sandbox and compares
their answers, the files they write (bytes and modes: the account file and its last good copy, Soloist's files, the
requests Spotify received) and the programs they run, with their arguments, in order. Run in WSL or Linux, Python 3.14,
with `tools/compare/diff.py` of a DeckyKit-RS checkout next to this repository, from a checkout on a Linux file system (a Windows drive under WSL keeps no
file modes), with `gcc` (static libc), `openssl`, `unshare` and `ip`:

```sh
git archive 2.1.0 | tar -x -C ~/sd-2.1.0     # the version in plugin.json and package.json set to 3.0.0
python3.14 tests/diff/fixtures.py            # writes the cases into tests/diff/build/
python3.14 tests/diff/run.py tests/diff/build/rpc/rpc.json --diff ../DeckyKit-RS/tools/compare/diff.py --python ~/sd-2.1.0 --rust bin/backend-x86_64
python3.14 tests/diff/run.py tests/diff/build/rpc/rpc.json --diff ../DeckyKit-RS/tools/compare/diff.py --python ~/sd-2.1.0 --rust bin/backend-x86_64 --masked
```

`run.py` is diff.py with each side in a network namespace of its own (see its docstring): Spotify's three hosts are
`fakeworld.py` on 127.0.0.1:443 with a test CA, the handheld has a private LAN address for the phone page, and nothing
can leave. The fake world (`fakeworld.py`, copied into each case's home under the names of the programs it stands in
for) is the Web API, the sign-in endpoint (PKCE checked), the Soloist download (a static ELF stand-in that runs
`fakeworld.py`), Soloist itself (its WebSocket protocol; it plays nothing), PipeWire's graph (`pw-dump`, `pw-cli`),
Flatpak, the session bus and systemd, a browser and a phone. `side.py` adds a step that runs one of them with an
earlier answer on stdin. Requests and Soloist's commands are logged once each, sorted: how often a backend polls is
timing, not behaviour. Two runs at once need a `TMPDIR` each: the sandbox is made there.

- `rpc`: every method with missing, extra and wrong arguments and every refusal that needs no account (searches,
  library sections, pins, playlists, the timer, preferences, commands, audio, the player's key, start, install, update,
  open and engine, sign-in, updates); Soloist installed from the download without a key; the Flatpak engine chosen
  without the app; unload, then a call after it.
- `account`: an account file of 2.1.0 with an expired access token: the session goes on without signing in again (a
  refresh); the profile, playback, devices, queue, every library section, search, tracks, saved state, every transport
  command on a Connect device, playback of a context, a list, liked songs, an episode, playlists created, added to,
  reordered and removed from (a stale snapshot refused), the timer, a transfer and the playback that follows it.
- `errors`: Spotify's rate limit (`Retry-After`), a missing permission, no active device, a server error, then a
  revoked sign-in (signed out, the account kept).
- `signin`: the phone page (a wrong Client ID, then one saved, the page closed after it), paste cancelled and started
  twice, sign-in through Spotify's page in the browser (the callback, the token, the first refresh of the state), a
  second sign-in cancelled, sign-out.
- `soloist`: Soloist installed, its key given (`setup-api-key`), started and selected without playing, its commands
  (volume, seek, shuffle, queue, pause), the balance, Soloist killed (started again by its watch), a key change
  refused while it runs, stopped, started again, updated; the unload stops it.
- `audio`: other apps' volume lowered, raised, lowered again, the balance mode on and off, and restored by the unload
  (the restore record written before every change and cleared after); a record left by a crash.
- `flatpak`: Spotify's Flatpak app chosen: installed but not running (no MPRIS on the bus), started, opened, its
  refusals (key, install, update, a transfer to it), stopped, Soloist chosen again.
- `local`: Soloist playing here: its queue, the devices, every command to it, those that go through Spotify's Web API
  (a queue change, playback of an album) before and after Spotify names this device; a command it refuses, one it does
  not answer and one that ends its connection; playback moved to another device and back; Soloist gone for good (its
  build has expired) with the music going on elsewhere.
- `app`: Spotify's Flatpak app running with MPRIS: linked to its Connect device, every command to it, the balance,
  playback moved to another device and back, a command it does not confirm, a silent bus, the app closed and started
  again.
- `switch`: Soloist to the Flatpak app and back while music plays, in the balance mode, then signing out.
- `suspend`: the backend stopped for longer than a state of Soloist counts as current, then for a few seconds with the
  Flatpak app: the state is read again and commands work.
- `broken`, `newer`: a damaged account file with no good copy (signed out, then written anew); an account file of a
  newer version with extra keys (kept), then uninstall.
- `files`: the account file as 1.0.0, 1.1 and 2.x wrote it, with a write of 1.1 that was killed, with keys of a newer
  version, cut in half next to its good copy, and the good copy alone: the account, pins and searches read from it, and
  the file written after a refresh, a pin and a search.
- `damaged`: 34 account files, each with one field of another type, empty or missing.
- `settings`: account files edited by hand (tabs, keys no version knows, settings of the balance, the player and the pins
  in another form), each read by the panel and then changed once; the whole file is compared after it.
- `tokens`: the refresh of the access token: a new refresh token, an access token that ends early or is never taken,
  every refusal (400, 401, 403, 404, 429, 500, 503; with and without a reason, and one that is no JSON), no network and
  its return, three reads at once, a sign-out and a new sign-in (then cancelled) during a refresh. The account file and
  its copy are compared after each.
- `disk`: a full disk (a small one of its own) during a refresh, a pin, a change of the balance mode, clearing the
  searches, saving the player key, a sign-out and a sign-in, then the same changes with room again. 2.1.0 lost the new
  refresh token here: compare it with an earlier Rust build instead.
- `later`: the same with nothing asked of the backend after the disk has room again: the token is saved within 30 s
  (an earlier Rust build saved it only with the next request).

Left out of the comparison: the backend's log, the time an access token expires (`expires_at`), positions and times in
the answers (`progress`, `updatedAt`, `sourceTimestamp`, `endsAt`, `remaining`, `retryAfter` and the like), the
sign-in address (its random state and code challenge; the PKCE verifier is checked by the fake server instead) and
Soloist's pid and port files. `run.py --masked` compares every file again whole with these left out.

Also checked outside the cases: the Rust backend killed with SIGKILL while Soloist runs leaves no Soloist behind (the
child gets SIGTERM from the kernel). Not in a case (it needs the real app or depends on timing): Soloist's sign-in
recovery after a stuck login, a sleep timer that runs out, the 30 s reassertion of other apps' volume, the updater
(shared `dk::update`, compared in DeckyLS's cases). These are tested on the device or covered by the unit tests.

Known differences from 2.1.0. The cases show those of refused calls (`rpc`, `local`), of the volume (`soloist`, `local`,
`app`, `switch`, `suspend`), of fields left out (`account`), of damaged and edited files (`damaged`, `settings`) and of
the refresh (`tokens`, `disk`, `later`). In `suspend` only the Rust backend stands still (`frozen 0` for 2.1.0, which
runs inside `side.py`), so the first answer after it differs too:

- JSON nested deeper than 128 levels, from Spotify, Soloist, PipeWire or the session bus, is refused as invalid data;
  2.1.0 read it. Integers beyond 64 bits in it are read as floats (every number SpotiDeck reads is range-checked far
  below that). A lone surrogate (`"\ud800"`) is read as U+FFFD. `NaN` and `Infinity`, which are no JSON, make an answer
  invalid; 2.1.0 refused them only from Soloist.
- Every field of Spotify's answers, of the local player's state, of PipeWire's graph and of the Flatpak app's MPRIS
  properties is optional (`backend/src/media.rs`): one of another type than expected (for the panel: `src/types.ts`)
  counts as missing, and the rest of the answer stays. 2.1.0 passed such a
  value on, showed it as Python writes it (`None`, `[1]`) or refused the whole answer with an unexpected error. So an
  artist whose name is null has an empty name, a device without a name or type is `Spotify device`, `Device`, a null
  `is_playable` counts as playable (as the panel took it before; the track is also sent when Liked Songs play), and an
  entry of `disallows` that is no boolean is left out. A size in `tracks` is used when `items` has none, and a playlist
  entry with a null `item` shows its `track`. An array where an object belongs is read by position.
- An answer of the session bus without the owner's process ID is "Cannot identify Spotify desktop.", and what busctl
  prints for a method without an answer is not read; 2.1.0 had an unexpected error or took the command for unconfirmed.
- An answer of the Web API that is no object where one belongs is "an invalid response"; 2.1.0 had an unexpected error.
- An action, a kind, a command or a value that the panel never sends (an unknown name, a number where a text belongs, a
  volume or a number of minutes as text) is an unexpected error and reaches no method; 2.1.0 refused most of them with a
  text of their own. A pin's title or subtitle that is no text counts as missing.
- A field without a value that only some lists have (`contextUri`, `snapshotId`), and a new playlist's `item` that
  cannot be read, are left out of the answer; 2.1.0 sent null, which the panel reads the same way.
- `play` without an address (`uri` missing or null) is an unexpected error; 2.1.0 took it for "resume" on the local
  player.
- Only a saved `player_enabled` that is `true` counts as on; 2.1.0 also took `1` or a text.
- Playing from Liked Songs leaves out a track whose address cannot be played; 2.1.0 refused to play at all.
- Recent searches are compared in lower case, not with `casefold()`: `straße` and `STRASSE` are two.
- `Retry-After` must be a plain number of seconds, else a minute is waited; 2.1.0 also took Python's other spellings
  (`1_0`).
- An unexpected error, also a call with a wrong number of arguments, is `Unexpected error. Details are in the Decky log.`;
  2.1.0 named Python's exception class there.
- A disk that refuses a pin, the balance mode, clearing the searches, the player key, a sign-in, a sign-out or the ID of
  another account (saved by the first read of playlists or change of one) is named, with the text of the phone page:
  `Could not save this on your handheld. Check free space and retry.`; 2.1.0 had an unexpected error, and for a sign-in
  a page in the browser without a reason.
  An unsafe path and settings beyond their limit are still unexpected errors.
- The local player's Connect device is also recognized when the Web API names what plays by another address (another
  release of the recording) with the same kind, title and artists; 2.1.0 compared only the addresses and refused what
  the player cannot do itself until the device was chosen by hand.
- The Flatpak app's Connect device that cannot be saved is used anyway and written later; 2.1.0 failed every read of the
  playback until it was saved.
- A small number reads `0.000032` in the account file and in what `pw-cli` gets, not `3.2e-05`: the same value.
- In Balance mode a player that is not running gives the other apps their volume back at the panel's next read; 2.1.0
  waited for Spotify's answer first, which never came without a network or an account. Without an account Soloist itself
  tells that the music moved to another device, which gives it back too.
- The last volume Soloist had here in Separate is kept (`music_volume` in the account file) and is its
  `--initial-volume` in Separate; 2.1.0 always started it at 50.
- A louder volume that Soloist brings back from its saved session at the first playback of its process is replaced at
  once, one time, by the one it had just before, and is not shown or saved, unless Soloist refuses that: then the jump is
  shown. A quieter one stays, and is shown and saved. 2.1.0 left the jump.
- Choosing Balance while music plays here takes the balance from the current volumes, never louder for the music; 2.1.0
  applied the saved one.
- `selectionError` that the player is still connecting ends when it has connected, any about a player that is off ends at
  the panel's next read, and `error` ends when a new key is saved; 2.1.0 kept them until the next start.
- A sign-out gives the other apps their volume back in Separate too; 2.1.0 left them lowered.
- A start stops waiting for the player when it ended for good or its app was closed; 2.1.0 waited two minutes and then
  said that it was still connecting. It says so now only of a player that is on, and that an app did not open otherwise.
- The phone page also ends at the time the panel counts down to; 2.1.0 did not count a sleep of the handheld.
- Playback accepted from a command is compared with the last snapshot by value; 2.1.0 compared the same object.
- A new refresh token that cannot be saved is used anyway and written later (every 30 s until it is saved, and at the
  unload); one that arrives after a new sign-in was opened, after its caller gave up, or within 2 s of the unload (which
  waits for it, 3.5 s at most with everything else) is kept. 2.1.0 lost it in all four cases.
- A refused refresh signs out only when Spotify says that the sign-in is not valid any more (400 or 401 with
  `invalid_grant` or `invalid_client`). After any other 400 or 401, also one with a body that cannot be read, the account
  stays, the panel shows `Spotify could not renew your sign-in. Please try again in a moment.` and the next refresh is
  sent after 15 s at the earliest; 2.1.0 signed out.
- What has already happened (a new refresh token, a started player) is saved also when the settings are at their limit of
  64 KB; 2.1.0 refused it, and lost the token.
- Fields of the sign-in server's answers count as missing when they have another type: a `refresh_token` that is null,
  empty or no text leaves the old one in place (2.1.0 put it there, which signed out), without a usable `expires_in` the
  access token counts for an hour, without a usable `scope` the requested ones do. A new refresh token is saved also when
  the answer has no access token; 2.1.0 went on with the old one, which Spotify may have ended. A 2xx answer is as good
  as 200, and a 403 is explained by its body like one of the Web API.
- Damaged fields of the account file (the case `damaged`): without a Client ID or a refresh token that is a text the
  account counts as signed out and Spotify is not asked, and nothing is removed from the file; 2.1.0 sent what was there
  (`None`, `5`), a refusal that signs out. An `expires_at` that is no number means a refresh; 2.1.0 had an unexpected
  error in every request until the next sign-in. A saved `clientId` that is no text is not shown, and a Soloist key that
  is no text counts as missing. A saved account ID that is a number does not clear pins and searches; 2.1.0 took it for
  another account's.
- A Client ID typed or pasted, and a header of the browser or the phone, keep U+001C to U+001F at their ends, which
  Python takes for spaces; such an ID is refused.
- The phone page's own requests are all that is read: an object with a whole `offset` and both values in URL-safe base64
  without padding, as the page sends them. 2.1.0 skipped other characters in them and took padding.
- A saved pin is read like a new one: one that has no valid address, or is damaged in another field, is left out or
  shown with that field's default, and the next pin saves it that way; 2.1.0 passed it on as it was.
- A start that cannot save "the player is off" goes on and saves it later; 2.1.0 did not start.
- Until a changed gain of another app is confirmed, its restore record also holds the gain before it (`previous`,
  `previousMute`; 2.1.0 skips them when it reads the file), so a failed or interrupted change is still restored. 2.1.0
  took such a stream for another mixer's and left it quiet. After a change that worked the file is the same.
- A stream with an empty or missing `softVolumes` (nobody has set its volume yet) counts as playing with its
  `channelVolumes` and `mute`, and is lowered and restored like any other; 2.1.0 skipped it. A damaged list or one of
  another length still leaves the stream out.
- `updates_check` and `updates_download` take the update channel as one more argument (`stable` without it), and a version
  that is not a text is an unexpected error.
- Spotify's Flatpak app is started in its own process group; 2.1.0 started it in its own session (no terminal either
  way).
- A process found by the owner check is signalled by its pid after the check; 2.1.0 pinned it with a pidfd first.
- A sleep timer that ran out more than a minute ago (the handheld slept) pauses nothing, and opening a sign-in does not
  end a running one; 2.1.0 paused whatever played after wake, and ended the timer.
- After a refused change of a playlist, or of a song chosen in Liked Songs, that had changed elsewhere, the next read asks
  Spotify again; 2.1.0 showed the old list for up to two minutes.
- Refusals that sent the user to a page or a button the panel does not have (`Refresh the playlist`, `Refresh playback`,
  `Check Devices`, `Start it again` for a player that runs) say what the panel can do, and the one about a song that is
  in a playlist twice is in plain words.
