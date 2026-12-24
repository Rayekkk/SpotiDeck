# SpotiDeck guide

Everything that does not fit in the [README](../README.md). New here? Start with [Installation](../README.md#installation) and [Quick start](../README.md#quick-start).

**Use it:** [Connect Spotify](#connect-spotify) · [Every page](#using-spotideck) · [Troubleshooting](#troubleshooting) · [Updates](#updates)<br>
**Go deeper:** [What was tested](#what-was-tested) · [How it works](#how-it-works) · [Development](#development) · [Credits](#credits)

## Connect Spotify

Open SpotiDeck and choose **Connect Spotify**. The account page lists four steps:

1. **Create a Spotify app:** open the [Spotify developer dashboard](https://developer.spotify.com/dashboard),
   choose **Create app** and select **Web API**. If you sign in with another Spotify account
   than the app's owner, add that account under **User Management**.
2. **Add the redirect URI:** add exactly `http://127.0.0.1:43891/callback` in the app's
   settings and save.
3. **Enter the Client ID:** type it, or choose **Paste from phone**.
4. **Connect:** choose **Connect to Spotify** and sign in on Spotify's own page in the
   handheld's browser.

No Client Secret is used, and your password is entered only on Spotify's own page.

**Paste from phone:** scan the QR code with a phone on the same Wi-Fi. The page links to the
Spotify dashboard and to the [Soloist page](https://developer.spotify.com/dashboard/soloist)
for the player key, copies the redirect URI with one tap and takes the Client ID, the
Soloist key or both. Choose **Send** and Settings fills in by itself.

To listen on the handheld:

1. In **More → Settings → Listen on this handheld**, choose **Install player from Spotify**.
2. Get your key with **Get a player key** (or [Spotify's Soloist guide](https://developer.spotify.com/documentation/soloist/concepts/authentication)),
   paste it into **Player key** and choose **Save key**, or use **Paste from phone**.
3. Choose **Start player on this handheld**.
4. The first time, open Spotify on your phone on the same network and select **SpotiDeck**
   once to pair the player.

From then on, **Start player on this handheld** on the main page starts the player and
selects it, which pauses music playing on another device; choose a song when you are ready.
While it runs, the square button after **Next** stops it. If the player stops by itself, the main
page says why.

## Using SpotiDeck

SpotiDeck puts a Spotify player in the Quick Access menu. It controls your Spotify account
through Spotify's Web API, so it can play on the handheld itself or on any of your Spotify
Connect devices. To listen on the handheld it starts a local player only when you ask:
Spotify Soloist (recommended) or the Spotify desktop app from Flathub. A Spotify Premium
account and your own free Spotify developer app are needed.

| Feature | What you can do |
|---|---|
| [Player](#player) | Artwork, track position, previous, play/pause, next and stop, shuffle, repeat and save to Liked Songs |
| [Library and search](#library-and-search) | Playlists, Liked Songs, albums, artists, podcasts, recent and top items, up to 12 pinned collections, and search with history |
| [Queue and playlists](#queue-and-playlists) | Add songs to the queue with **X**, create playlists, and add, remove or move items in playlists you can edit |
| [Playback device](#playback-device) | Choose the handheld or any of your Spotify Connect devices |
| [Volume sliders](#volume-sliders) | Spotify and other audio separately, or one **Game / Spotify balance** slider while music plays on the handheld |
| [Listen on this handheld](#listen-on-this-handheld) | Install Soloist from Spotify, or use the Spotify (Flatpak) app; nothing starts until you ask |
| [Sleep timer](#sleep-timer) | Pause after 1 to 240 minutes, also while the Quick Access menu is closed |
| [About](#about) | See the version and download verified updates from GitHub |

**Paste from phone** brings the Client ID and the Soloist key over from a phone by QR code,
so you never type a long key on the handheld.

### Requirements in detail

| Requirement | Details |
|---|---|
| System | SteamOS in Gaming Mode with the newest stable [Decky Loader](https://decky.xyz) (tested on SteamOS 3.9.10 with Decky Loader 4.0.0) |
| Spotify | A **Premium** account and your own Spotify developer app (its **Client ID**); see [Connect Spotify](#connect-spotify) |
| Player on the handheld | **Soloist:** your own Soloist key, Linux x86_64 or AArch64. **Spotify (Flatpak):** `com.spotify.Client` from Discover, signed in |
| Audio | PipeWire with `pw-dump` and `pw-cli`, as in SteamOS |
| Internet | For Spotify; GitHub for plugin updates (when Decky starts, then once a day) |

### Buttons

| Control | Action |
|---|---|
| A | Select, open a collection or play a song |
| B | Go back one page |
| X | Add the focused song or episode to the queue |
| D-pad | Move between controls; on the track position, 10 seconds per step |

### Player

<a href="screenshots/player.png"><img src="screenshots/player.png" alt="Main page with the player, the balance slider and the menu" width="360"></a>

The main page shows the playing song, its position, previous, play/pause and next, and the
[volume sliders](#volume-sliders). **More** holds shuffle, repeat and **Save to Liked Songs**
for the song playing now, with the Queue, your library and Settings. Podcast episodes also
get 15-second rewind and forward buttons.

### Library and search

<a href="screenshots/more.png"><img src="screenshots/more.png" alt="More: queue, library, saved albums, sleep timer and settings" width="360"></a>

**Playlists** opens your playlists and Liked Songs; **More → Your library** has saved albums,
artists, podcasts, recent listening, your top songs and artists, and pinned collections. Each
item has an options button to save it, pin it (up to 12) or add it to a playlist. A song you
choose from a playlist or album plays inside it, so the rest of it plays next.

Spotify shows the songs only of playlists you own or collaborate on. A playlist you only
follow opens with **Play** and **Shuffle**, a short explanation and, while it plays, **Up next**
from the queue. A song you choose there plays inside the playlist, so the rest of it stays next.

**Search** finds songs, albums, artists, playlists and podcasts, keeps your recent searches
and loads more results on request.

### Queue and playlists

**X** on a song adds it to the queue; **More → Queue** shows what plays next, and choosing a
song there plays it within the album or playlist playing now. You can create playlists and
add, remove or move items in playlists you can edit. SpotiDeck checks that the playlist has
not changed meanwhile before it edits anything. One copy of a song that is in a playlist
twice cannot be removed here; use Spotify for that.

### Playback device

**Playback device** lists the handheld and your other Spotify Connect devices. Choosing one
shows **Connecting…** until the device confirms; it does not start music by itself.

### Volume sliders

<a href="screenshots/settings.png"><img src="screenshots/settings.png" alt="Settings: volume sliders, Spotify account and the player on this handheld" width="360"></a>

Choose the mode in **More → Settings → Volume sliders**.

**Separate** (default): **Music volume** sets the volume of the Spotify device playing now;
**Other audio** lowers everything else on the handheld (games, browser, system sounds)
without changing their own volume or mute settings. Soloist starts at the volume it had last in
this mode on this handheld, the first time at 50%. **Other audio** stays as you set it, also after a restart;
**Sign out** sets it back to 100%, and while no account is connected the main page shows its slider
as long as it is below 100%.

**Balance**: one **Game / Spotify balance** slider. In the center both play at 100%; moving
left lowers only Spotify, moving right lowers only other audio. When you choose Balance while
Spotify plays on the handheld, the slider starts at the current volume of the music; if both were
lowered, other audio goes to 100%.

| Slider position | Other audio | Spotify |
|---|---|---|
| Fully left | 100% | 0% |
| Halfway to the left | 100% | 50% |
| **Center** | **100%** | **100%** |
| Halfway to the right | 50% | 100% |
| Fully right | 0% | 100% |

Balance works only while the handheld is Spotify's playback device; otherwise the slider waits, and
SpotiDeck never changes another device's volume in this mode. Pausing the music keeps the balance.
**Stop player**, also the square button on the main page, brings other audio back to 100% at once.
When the music moves to another device or the player ends by itself, that happens while SpotiDeck is
open in the Quick Access menu, so open it if a game stays quiet.

### Listen on this handheld

<a href="screenshots/local-player.png"><img src="screenshots/local-player.png" alt="Player settings: build date, key, Paste from phone and Start player" width="360"></a>

**Soloist** is the default and recommended player: in Legion Go 2 tests it used much less
memory and power than the desktop app. Settings shows until when the installed Soloist build
is valid (Spotify builds expire after 90 days); 14 days before that, the main page asks you
to choose **Update player**, which stops the player, updates it from Spotify and starts it
again.

**Spotify (Flatpak)** is the full desktop app, for its downloads and settings. Install
**Spotify** from Discover in Desktop mode, sign in with the same account, then choose
**Spotify (Flatpak)** in **Listen on this handheld** and **Start Spotify**. Play a song in it
once; SpotiDeck links it after it hears the music on the handheld. Switching back to Soloist
asks first, because it closes the app.

The player never starts by itself: not after installing, signing in, opening the panel, a
console restart or a Decky reload. Once started, music keeps playing when you close the Quick
Access menu or start a game.

### Sleep timer

<a href="screenshots/sleep-timer.png"><img src="screenshots/sleep-timer.png" alt="Sleep timer with 15 to 90 minutes or your own time" width="360"></a>

**More → Sleep timer** pauses the music after 1 to 240 minutes, also while the Quick Access
menu is closed. It ends when you sign out or SpotiDeck stops, and does not survive a restart. A
timer that ran out more than a minute before the handheld wakes from sleep pauses nothing.

### About

**More → Settings → About** shows the installed version, author and license, Rayek's store and
the update check described in [Updates](#updates).

**Use Rayek's store** sets Decky's store channel to Rayek's store (`https://decky.rayek.workers.dev`)
after you confirm, so Decky's **Store** tab lists Rayek's plugins and offers their updates. Plugins from
the official store stay installed, but get no update offers while it is selected; switch back in
**Decky Settings → General → Store channel → Default**.

## Troubleshooting

| What you see | What to do |
|---|---|
| "Invalid redirect URI" on Spotify's page | The redirect URI in your Spotify app must be exactly `http://127.0.0.1:43891/callback`. |
| Sign-in says the account is not allowed | Add that Spotify account under **User Management** in your Spotify app. |
| Sign-in says Premium is required | Spotify allows playback control only for Premium accounts. |
| **Connect to Spotify** is unavailable | Read the sentence under it: usually the Client ID from step 3 is missing. |
| The handheld is not in **Playback device** | Choose **Start player on this handheld**; the first time, pair it from the Spotify app on your phone. |
| The QR code expired | Choose **Paste from phone** again for a new code; each code works for 5 minutes. |
| The phone cannot open the QR page | Phone and handheld must be on the same Wi-Fi, and the network must let devices reach each other. |
| "This player build has expired" | Choose **Update player**. |
| **Balance works when Spotify plays on this handheld.** | Music plays on another device or nothing plays; start the player on the handheld or choose it in **Playback device**. |
| **Other audio is unavailable on this device.** | PipeWire, `pw-dump` or `pw-cli` is missing from the session. |
| A playlist shows **Play** and **Shuffle** but no songs | Spotify lists songs only for playlists you own or collaborate on; the playlist still plays. |
| **Try again** counts down | Spotify limits requests for a moment; SpotiDeck tries again when it may. |
| Update check or download failed | Read the error and retry; GitHub may limit requests for a while. |

### Signing in from a computer's browser

The redirect URI points to the handheld itself, so sign-in normally happens in its browser.
To sign in from a computer instead, forward the callback over a trusted SSH connection and
keep it running while you sign in:

```powershell
ssh -N -o StrictHostKeyChecking=yes -o ExitOnForwardFailure=yes -L 127.0.0.1:43891:127.0.0.1:43891 HANDHELD_USER@HANDHELD_HOST
```

Start **Connect to Spotify** on the handheld and open the Spotify address it shows in the
computer's browser. Each sign-in attempt expires after five minutes.

**Reporting a problem:** include the plugin version, SteamOS version, console, the player you
use (Soloist or Spotify (Flatpak)), what the panel says, and what you did.
[CHANGELOG.md](../CHANGELOG.md) lists the changes in each version.

## Updates

1. Open **More → Settings → About → Check for updates**.
2. Choose **Update to &lt;version&gt;**. The ZIP is checked, saved to your Downloads folder and Decky's install
   window opens.
3. Confirm it. If you closed the window, **Install &lt;version&gt;** opens it again.

SpotiDeck installs nothing without your confirmation. It asks GitHub for a new release when Decky starts,
then once a day, and shows a green banner and Decky's update badge when there is one. Updating the plugin does not update Soloist: that is **Update player** (see
[Listen on this handheld](#listen-on-this-handheld)).

**Check automatically** in About turns these checks off; **Check for updates** still works. **Hide update banner**
removes only the green banner: updates stay in About and in Decky's plugin list.

**Update channel** says which versions are offered: **Stable**, the default, only full releases; **Beta** also test
versions such as `3.1.0-pre.1` before their full release. Back on **Stable** you keep the installed version until a
newer full release is out.

### How updates are checked

Only releases of the chosen channel are offered, and only a `SpotiDeck-X.Y.Z.zip` that a GitHub Actions run
in this repository uploaded to the release. Before the ZIP is saved, SpotiDeck checks its SHA-256
digest, size, contents, plugin name and version. The digest proves the file arrived intact,
not who built it; `gh attestation verify SpotiDeck-X.Y.Z.zip --repo Rayekkk/SpotiDeck` shows
that GitHub Actions built it from this repository. A failed download never leaves a
half-written ZIP behind.

### Updating from 1.x

- Your sign-in, Client ID, Soloist key and player choice are kept.
- Signing in on a phone (**Phone QR**) is gone. Sign in in the handheld's browser; bring the
  Client ID and the Soloist key over with **Paste from phone**.
- **Balance** now changes only music playing on the handheld. While music plays on another
  device, the balance slider waits and that device keeps its own volume.
- Plugin updates moved from Settings to **Settings → About**.

[CHANGELOG.md](../CHANGELOG.md) lists everything that changed.

### Uninstalling

Remove SpotiDeck in **Decky Settings → Plugins**. Soloist stops and the volume of other apps
returns to normal. Your sign-in and keys stay in `~/homebrew/settings/SpotiDeck`, the downloaded
Soloist and its pairing in `~/homebrew/data/SpotiDeck`; choose **Sign out** first to forget the
sign-in, player key, pairing, pinned collections and recent searches, then delete those folders
to remove everything. The Spotify (Flatpak) app is yours and stays installed.

## What was tested

Versions before 3.0.0: Legion Go 2, Legion Go S and AYANEO 3 on SteamOS, with Decky Loader 3.3.1 and a real Spotify
account. I tested them in Gaming Mode:

- sign-in in the handheld's browser and **Paste from phone** from a real phone;
- library, search, queue, playlists you only follow and playback devices;
- the Soloist player: start, stop, update, and that it stops with the plugin;
- the Spotify (Flatpak) player with a signed-in account;
- the balance during a game, by ear, also with DeckyEQ on;
- sleep and wake, longer listening, Decky restarts and plugin updates.

Version 3.0.0 was also checked on the Legion Go 2 with SteamOS 3.9.10 and Decky Loader 4.0.0: installation, the panel
pages, search, queue, update channel and sleep timer. I listened to the player on the handheld with a game: the
balance both ways, and the game back at full volume after **Stop player**. Not repeated with 3.0.0: signing in,
**Paste from phone** from a real phone, pairing from scratch, a second Spotify Connect device, listening through
Spotify (Flatpak), Legion Go S and AYANEO 3.

On an Odin 3 (ARM) with Armada 20261224 and Decky Loader 4.0.0: installation, the panel without an account, installing the
Soloist player, and that its ARM program starts and reports its version. Not checked there: signing in, playing music and the
volume balance.

Automated tests use simulated Spotify, player and audio backends. The backend's tests run on Linux and Windows for
every change.

Account tokens and keys stay in private files and never reach the logs or the panel, and the player never starts or
takes over playback unless you ask.

SpotiDeck controls your Spotify account and playback and changes the volume of other audio on your console. It is
provided as is, without warranty (see [LICENSE](../LICENSE)); use it at your own risk.

## How it works

### Spotify, the local player and sign-in

The panel talks to SpotiDeck's backend, which uses Spotify's Web API for the library,
search and playback commands (OAuth with PKCE, no Client Secret). Soloist is Spotify's own
player for devices: SpotiDeck downloads it from Spotify's servers (it is not in the plugin
ZIP), starts it on request as a Spotify Connect device, and follows its playback, position
and queue over a private local connection. The Spotify (Flatpak) app is controlled through
its standard media interface.

The account file (sign-in, Client ID, Soloist key) lives in `~/homebrew/settings/SpotiDeck`,
readable only by your user, and is saved atomically with a last good copy. The sign-in and
the Soloist key never reach the logs or the panel; the panel does show your Client ID. The
Soloist key is handed to Soloist on its standard input, so it does not show in process lists
such as `ps`.

**Paste from phone** serves a page only on the handheld's private network address, for five
minutes, and closes after one successful send. The page is plain HTTP, so the phone encrypts
what you paste with a one-time key that only the QR code carries (after `#`, which a browser
never sends).

### Other audio and the balance

Other audio lowers the playback streams of other apps through PipeWire. It leaves the system
volume, microphones and Spotify's own stream alone, and it skips virtual outputs such as
DeckyEQ's, because Spotify plays through them too. New streams are lowered within a fraction
of a second while it is active. App volumes are never saved at the lowered level, and when
SpotiDeck stops, updates or is turned off, every stream it lowered goes back.

## Development

Requires Node.js 24, Python 3.14 (the version Decky Loader 4.0.0 and SteamOS use) and rustup
(on Windows also WSL with python3.14, which `npm run test:rust` uses for the Linux tests). The
backend is written in Rust (`backend/`); version 2.1.0 was the last with a Python backend.

```bash
npm ci
npm run typecheck      # frontend types
npm run test:copies    # the files taken from DeckyKit-RS match its tag
npm run test:backend   # RPC contract tests
npm run test:rust      # the backend: format, clippy, tests on Windows and Linux, cargo deny
npm run test:frontend  # panel tests
npm run build          # compile and check the frontend, build bin/backend-x86_64 and bin/backend-aarch64
npm run package        # artifacts/SpotiDeck-<version>.zip and .sha256
```

`npm run check` runs all of these in order. Install the ZIP through Decky's **Install Plugin
from ZIP**. The tests use simulated Spotify, player and audio backends. `npm run dev` starts a
browser preview of the panel with fictional music; it does not play audio or connect to
Spotify.

The files, network, update and plugin protocol code, the About page and the build and check scripts come from
[DeckyKit-RS](https://github.com/Rayekkk/DeckyKit-RS), which all my plugins share, at one tag for Rust, the panel and CI.
Pushing a tag `X.Y.Z` that matches `plugin.json` and the top of the changelog runs its release workflow, which builds and
attests the ZIP and makes a draft release; I publish it after testing on hardware.

## Credits

- [Spotify Web API](https://developer.spotify.com/documentation/web-api) and [Spotify Soloist](https://developer.spotify.com/documentation/soloist) - account access, playback control and the local player
- [PipeWire](https://pipewire.org) - the audio graph behind the volume sliders
- [Decky Loader](https://github.com/SteamDeckHomebrew/decky-loader) and [Decky UI](https://github.com/SteamDeckHomebrew/decky-frontend-lib) - the plugin platform and native controls
- [decky-apple-music](https://github.com/BrielleG116/decky-apple-music) - the original interaction reference for a service-inspired Decky interface

SpotiDeck is an independent project and is not affiliated with or endorsed by Spotify AB.
Component licenses are recorded in [NOTICE](../NOTICE).

The bundled `@decky/api` is LGPL-2.1; its license and source ship in the plugin ZIP. Spotify Soloist is downloaded
separately and remains subject to Spotify's terms.
