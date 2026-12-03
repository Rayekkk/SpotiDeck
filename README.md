<div align="center">
<img src="SpotiDeck.png" alt="SpotiDeck - Spotify player for Decky" width="800">

[![Release](https://img.shields.io/github/v/release/Rayekkk/SpotiDeck?style=for-the-badge&label=release&color=C2410C&labelColor=141417)](https://github.com/Rayekkk/SpotiDeck/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Rayekkk/SpotiDeck/total?style=for-the-badge&label=downloads&color=15803D&labelColor=141417)](https://github.com/Rayekkk/SpotiDeck/releases)
[![Requires](https://img.shields.io/badge/requires-Decky_Loader-0969DA?style=for-the-badge&labelColor=141417)](https://decky.xyz)
[![License](https://img.shields.io/github/license/Rayekkk/SpotiDeck?style=for-the-badge&label=license&color=424A53&labelColor=141417)](LICENSE)

**Your Spotify library and game audio balance in one Steam overlay.**
Play your music, browse playlists and adjust the mix without leaving Gaming Mode.

[Features](#features) · [Requirements](#requirements) · [Installation](#installation) · [Spotify setup](#spotify-setup) · [Usage](#usage) · [Plugin updates](#plugin-updates) · [How it works](#how-it-works) · [Troubleshooting](#troubleshooting) · [Development](#development) · [License](#license) · [AI disclaimer](#ai-disclaimer)

</div>

---

## Features

| | |
|---|---|
| **Compact Spotify player** | Album artwork, track position, previous/play-pause/next and Spotify-style sliders inside QAM |
| **Your music library** | Browse playlists, Liked Songs and saved albums, with track lists and playlist playback |
| **Artists and podcasts** | Followed artists, albums and singles, saved shows and episodes, podcast search and resume positions |
| **Quick access** | Pin up to 12 collections, revisit recently played tracks and your top tracks/artists, and reuse recent searches |
| **Search and queue** | Find songs, albums and playlists; add tracks to the queue without interrupting playback |
| **Playlist editing** | Create playlists, add tracks or episodes, remove unique items and move items in playlists you can edit |
| **Playback options** | Shuffle, repeat and save the current track to Liked Songs |
| **Sleep timer** | Pause after 1–240 minutes, including while QAM is closed |
| **Paste from phone** | A locally generated QR code opens a page on the handheld where a phone on the same network pastes the Client ID and Soloist key |
| **Playback devices** | Start and select the handheld on request; switch to another available Spotify Connect device when needed |
| **Separate audio controls** | Adjust Spotify and all other handheld audio independently |
| **Game / Spotify balance** | One slider with both sources at full volume in the centre; moving either way lowers only the opposite source |
| **Controller navigation** | Native Decky controls with A to select, B to return and X to queue supported track rows |
| **Local playback** | Choose Spotify Soloist or the Spotify Flatpak app in Settings; keep the same controller-friendly QAM |
| **Live player state** | Local Soloist events or Spotify desktop's MPRIS interface update playback state |
| **Player recovery** | After a manual start, retry a previously paired player if the network is not ready, without automatically playing music |
| **Saved preferences** | Retains the volume mode and balance position across plugin restarts |
| **Plugin updates** | Check GitHub for a newer release and download its verified installation ZIP to your Downloads folder |

---

## Requirements

| Requirement | Details |
|---|---|
| System | SteamOS with [Decky Loader](https://decky.xyz) and a working desktop audio session |
| Tested handheld | Lenovo Legion Go 2 on **SteamOS 3.10** and **Decky Loader 3.2.8** |
| Spotify account | Spotify Premium and an internet connection |
| Account connection | Your own Spotify Web API app **Client ID** |
| Local playback | **Soloist:** your own API key, Linux x86_64 or AArch64. **Spotify Flatpak:** `com.spotify.Client`, `busctl` and a signed-in desktop app |
| Other audio / Balance | PipeWire with `pw-dump` and `pw-cli`; Balance also requires a Spotify device with remote volume control |

---

## Installation

1. Install [Decky Loader](https://decky.xyz) if it is not already installed.
2. Download **SpotiDeck-&lt;version&gt;.zip** from the [latest release](https://github.com/Rayekkk/SpotiDeck/releases/latest), or build it from source below.
3. In Gaming Mode, open **Quick Access Menu → Decky → Settings**, turn on **Developer mode** under **General**, then open **Developer**.
4. Choose **Install Plugin from ZIP File** and select the archive.
5. Open the plugin and complete [Spotify setup](#spotify-setup).

The package contains one `SpotiDeck` folder. Open **SpotiDeck** in the Decky menu after
installation.

<details>
<summary><b>Building from source</b></summary>

<br>

Requires Node.js 22+. Clone the repository and build the plugin:

```bash
git clone https://github.com/Rayekkk/SpotiDeck.git
cd SpotiDeck
npm ci
npm run build
npm run package
```

Run **build before package**. Packaging checks the existing frontend build and creates
`artifacts/SpotiDeck-<version>.zip` with its `.sha256`. Install that archive through Decky;
a checkout containing `node_modules` is not an installation package.

The ZIP contains the backend, the built panel with its source map, and the licences (and
for `@decky/api` the source) of bundled dependencies under `third_party/`. Credentials,
the browser preview, Python caches and the Soloist executable are excluded.

</details>

---

## Spotify setup

**Soloist is the default and recommended player.** Both players provide responsive
playback controls. In our Legion Go 2 tests, Soloist used much less memory and less
power; the difference depends on the device and playback settings. Spotify (Flatpak)
is an optional alternative for using the full desktop app and its downloads.
An explicitly selected player is preserved across restarts and plugin updates.

### Alternative player: Spotify Flatpak

1. Install **Spotify** (`com.spotify.Client`) from Discover in Desktop mode and sign in
   with the same Spotify account connected to SpotiDeck.
2. In **More → Settings → Listen on this handheld**, select **Spotify (Flatpak)**.
3. Use **Open Spotify** to manage the app. Choose this computer in Spotify and play a
   song once; SpotiDeck links the Connect device after verifying local playback.
4. Return to the game. Play/pause, skipping, seeking, volume and balance are available
   in QAM. Search, playlists and queue operations continue to use Spotify's Web API.

Downloads and audio quality are managed in the Spotify app. Downloaded content can
play offline; SpotiDeck's online catalog and queue do not become an offline library.
Closing QAM keeps Spotify running; **Stop Spotify** or switching to Soloist closes it.
Selecting Soloist again preserves its saved key and pairing. The Flatpak package is
maintained by the Flathub community, independently of Spotify.

### Soloist setup

There are two separate credentials:

| Credential | What it enables |
|---|---|
| **Web API Client ID** | Account sign-in, library browsing, search and playback controls |
| **Soloist API key** | Playing Spotify audio directly on the handheld |

Each user supplies their own credentials. The Soloist key is only needed for local
playback; SpotiDeck can also control an existing Spotify Connect device.

### Connect your account

In the plugin, open **Connect Spotify**, or **More → Settings** if already connected. Settings lists the same steps:

1. **Create a Spotify app:** open the [Spotify developer dashboard](https://developer.spotify.com/dashboard), choose **Create app** and select Web API.
   If you sign in with another Spotify account than the app's owner, add it under **User Management**.
2. **Add the redirect URI:** add exactly `http://127.0.0.1:43891/callback` in the app's settings and save.
   If Spotify shows "Invalid redirect URI", the address in your app does not match this one exactly.
3. **Enter the Client ID:** type it, or choose **Paste from phone** (below).
4. **Connect:** select **Connect to Spotify** and finish signing in on Spotify's page in the handheld's browser.

No Client Secret is used. Your Spotify password is entered on Spotify's own sign-in page.
The callback points to the handheld, so sign-in happens in its browser; a browser on
another computer needs the SSH forwarding option below. Spotify ends a sign-in after six
months; Settings then asks you to connect again. After updating from an earlier alpha,
reconnect once when Settings asks for updated permissions.

### Paste from phone

Typing a 32-character Client ID or a Soloist key on the handheld is slow. Choose
**Paste from phone** next to the Client ID or the player key and scan the QR code with a
phone on the same Wi-Fi. The page links to the Spotify dashboard, copies the redirect URI
and takes the Client ID, the Soloist key or both; select **Send** and Settings fills in by itself.

The page is served by the handheld only on its private LAN address, for five minutes, and
closes after one successful send, on **Cancel** and when SpotiDeck stops. It is plain HTTP,
so the phone encrypts what you paste with a one-time key that only the QR code carries
(after `#`, which a browser never sends). A Soloist key cannot be replaced while the player runs.

### Play on the handheld

1. In **Settings → Listen on this handheld**, choose **Install player from Spotify**.
2. Generate your personal key using [Spotify's Soloist authentication guide](https://developer.spotify.com/documentation/soloist/concepts/authentication).
3. Paste it into **Player key** and choose **Save key** (or use **Paste from phone**), then **Start player**.
4. Open the Spotify app on the same local network and select **SpotiDeck** once to pair the local player.
5. On later sessions, use **Start player on this handheld** on the main page, or **Start player** in Settings. This starts and selects the local receiver; choose Play or a song when ready.

The local player stays off after a console restart or Decky reload, even if it was
running before. Installation, saved credentials and opening the plugin do not start
Soloist or transfer playback from your phone. The regular Play button controls the
currently selected Spotify device. Once started, local playback continues when QAM closes.

The executable is downloaded separately from Spotify's servers. It is not included in
the plugin ZIP. Your Soloist key is saved in the handheld's private settings; while the
player runs it is also on Soloist's command line (see [How it works](#how-it-works)).

<details>
<summary><b>Optional sign-in from a Windows browser</b></summary>

<br>

Use a trusted SSH connection to forward the callback to the handheld. Replace the account
and hostname, then keep this command running while signing in:

```powershell
ssh -N -o StrictHostKeyChecking=yes -o ExitOnForwardFailure=yes -L 127.0.0.1:43891:127.0.0.1:43891 HANDHELD_USER@HANDHELD_HOST
```

Start **Connect to Spotify** in the installed plugin and open its newly generated
Spotify authorization URL in the Windows browser. Keep the tunnel open until the plugin
confirms the connection. Each sign-in attempt expires after five minutes.

The browser preview (`npm run dev`) does not configure the handheld or complete its sign-in flow.

</details>

---

## Usage

The main page contains the current track, seek bar, playback buttons and audio sliders.
**Playlists**, **Search**, **Playback device** and **More** appear underneath.

| Control | Action |
|---|---|
| **A** | Select a menu item, open a collection or play a track |
| **B** | Return to the previous plugin page |
| **X** | Add a supported, focused track row to the queue |
| **D-pad** | Navigate native controls and adjust a focused slider |

Open **More** for shuffle, repeat, saving the current track, Queue, Saved albums and
Settings. Search runs when submitted and offers **Load more** for additional results.

**More → Your library** contains artists, podcasts, recent listening, personal top items
and pinned collections. Each collection or track has an options button for saving,
pinning or playlist actions. Selected playlist and album tracks retain their original
playback context. Starting from Liked Songs queues up to the next 100 available tracks.

Playlist edits check current access and revision before changing anything. Removing one
occurrence of a duplicated track is blocked because the documented API removes by URI;
use Spotify to remove that particular occurrence. Browsing contents of playlists you do
not own or collaborate on remains limited by Spotify's development-mode API.

Set or cancel the **Sleep timer** under More. It continues while QAM is closed and is
cancelled when the account changes or the plugin unloads. It does not survive a reboot.

### Volume modes

Open **More → Settings → Volume sliders** and select **Separate** or **Balance**.

**Separate** is the default. **Music volume** controls the selected Spotify device.
**Other audio** controls the handheld's remaining playback streams, including games,
browsers and system sounds, while preserving their individual volume and mute settings.

**Balance** starts in the centre with **both sources at 100%**. Move left to lower only
Spotify; move right to lower only other audio. The labels show the resulting source
volumes, not a percentage split of one shared volume.

| Slider position | Other audio | Spotify |
|---|---|---|
| Fully left | 100% | 0% |
| Halfway from centre to left | 100% | 50% |
| **Centre** | **100%** | **100%** |
| Halfway from centre to right | 50% | 100% |
| Fully right | 0% | 100% |

Later selections reuse the saved balance position. Switching back to Separate keeps the
current levels. Spotify volume follows the selected Connect device; Other audio always
controls this handheld. For Other audio, 100% means no additional attenuation of the
application's own volume.

Closing QAM keeps music and the local mixer running. Unloading the plugin stops its
local player and restores the audio streams it still controls. Saved preferences remain
available on the next load.

---

## Plugin updates

Open **More → Settings → Plugin updates** and choose **Check for updates**. The plugin
compares its installed version with the latest stable release in this repository.
If a newer version has a verified installation ZIP, choose **Download VERSION**.

The ZIP is saved to the handheld user's Downloads folder; the panel shows its full path.
Install it through **Decky Settings → Developer → Install Plugin from ZIP File**. Checking and
downloading do not restart playback or replace the running plugin automatically.

Release downloads verify GitHub's SHA-256 digest, size, plugin identity and version before
publishing the completed file. Checks run only when requested. If no release has been
published yet, the panel says so. These controls update SpotiDeck; **Update player from
Spotify** separately updates the Soloist audio engine.

---

## How it works

| Component | Role |
|---|---|
| **Decky interface** | React panel using native Steam focus groups, buttons, text inputs and sliders |
| **Spotify Web API** | OAuth PKCE sign-in, library data, search and playback commands |
| **Spotify Soloist** | Optional local audio engine exposed as a Spotify Connect device |
| **PipeWire mixer** | Temporary volume adjustments for playback streams other than Spotify |

The panel opens with local settings and available cached playback immediately. Spotify
profile, playback and saved balance updates run in the background, so a slow profile
request does not block the menus or an already available player. During startup the
visible panel checks progress about once per second, then returns to a 15-second interval.
Transient failures use a short retry delay; Spotify's longer rate limits are respected.

Accepted pause/resume, seek and volume commands update the panel immediately, with
protection against older status responses. Changes made in another Spotify app can take
until the next refresh to appear when controlling a remote Connect device. For the local
Soloist player, a private loopback WebSocket receives playback, position and queue events.
Library and search results are cached and paginated.

Selecting a playback device sends one command and shows **Connecting** until the
receiver confirms the change. The list refreshes automatically. If the current session
contains no music, a remote choice shows **Selected · Choose a song to play**; the next
explicit playback action targets that device without starting music merely to select it.

Other-audio adjustments leave the system output volume, microphones and Spotify streams
alone. New playback streams are lowered within a fraction of a second while attenuation
is active. Streams of virtual outputs such as DeckyEQ are left alone, because Spotify plays
through them too. Normal application volumes are not saved at the reduced level, so a game closed
while muted is not permanently remembered as muted by the plugin.

Tokens, the Soloist key and settings live outside the plugin's code directory, with
private file permissions and atomic saves. Signing out clears account credentials and
local-player pairing and stops local playback; the music cache may remain. SpotiDeck hands
the Soloist key to Soloist on its standard input (`soloist setup-api-key`), so the key does
not appear in process listings such as `ps`. Only a Soloist build older than 1.4, which
cannot read it that way, gets the key as a startup argument.

---

## Troubleshooting

<details>
<summary><b>Sign-in does not finish, or Spotify rejects the account</b></summary>

<br>

Check the Client ID, the exact redirect URI and the account's access to your developer
app. Complete sign-in on the handheld or through the callback tunnel above. Start a new
attempt if the five-minute window has expired.

Spotify applies Premium and user-access limits to development-mode apps. See the
[official development-mode guide](https://developer.spotify.com/documentation/web-api/tutorials/february-2026-migration-guide)
for the current rules.

</details>

<details>
<summary><b>Nothing is playing, or the local device is missing</b></summary>

<br>

In Settings, check that the local player is installed and has a saved key. Use
**Start player on this handheld** on the main page to start it. Pair it once through
the Spotify app on the same network. After each manual start, SpotiDeck selects it;
**Playback device** also lets you choose it manually. An account connection alone
does not start music.

To replace a stopped or outdated Soloist build, stop the player, choose **Update player
from Spotify**, then start it again. Downloads come from
[Spotify's official build service](https://developer.spotify.com/documentation/soloist/reference/downloads-and-updates).

</details>

<details>
<summary><b>Other audio or Balance is unavailable</b></summary>

<br>

Other audio requires the handheld user's working PipeWire session, `pw-dump` and
`pw-cli`. Balance additionally needs an available Spotify device that supports remote
volume control. At the centre, both sources should read 100%.

The Other audio slider affects local playback streams, not another Connect device or the
hardware master volume. Apps that also manipulate PipeWire soft gains are outside the
verified configuration.

</details>

<details>
<summary><b>A playlist opens but its tracks cannot be loaded</b></summary>

<br>

Spotify can restrict playlist access for development-mode apps. The panel reports the
read error; try a playlist owned by your account. The playlist playback action remains
available when Spotify permits playback.

SpotiDeck supports music tracks, albums, playlists, artists and podcasts. Offline
downloads, lyrics, quality selection and the Spotify Home feed are not implemented.

</details>

---

## Development

Requires Node.js 22+ and Python 3.14.

```bash
npm ci
npm run check          # everything below in order
npm run typecheck
npm run test:backend   # Python unittest, warnings as errors
npm run test:frontend  # Vitest panel tests
npm run build          # rollup, then scripts/check-build.mjs
npm run package        # artifacts/SpotiDeck-<version>.zip and .sha256
```

The backend suite uses isolated settings and mocked service/audio calls. Frontend tests
exercise navigation, pending requests, playback state and both volume modes.

Run `npm run dev` and open [the local preview](http://127.0.0.1:5173/). It renders the same
App component in a QAM-sized frame with fictional music and simulated playback. It does
not play audio or connect to your Spotify account.

---

## Credits

- [Decky Loader](https://github.com/SteamDeckHomebrew/decky-loader) and [Decky UI](https://github.com/SteamDeckHomebrew/decky-frontend-lib) - the plugin platform and native controls
- [Spotify Web API](https://developer.spotify.com/documentation/web-api) and [Spotify Soloist](https://developer.spotify.com/documentation/soloist) - account access, playback control and the local audio engine
- [decky-apple-music](https://github.com/BrielleG116/decky-apple-music) - the original interaction reference for a service-inspired Decky interface

Built by Rayek. SpotiDeck is an independent implementation and is not affiliated with
or endorsed by Spotify AB.

---

## License

BSD-3-Clause - see [LICENSE](LICENSE). Bundled dependency notices and source information are listed
in [NOTICE](NOTICE). Spotify Soloist is downloaded separately and remains subject to
Spotify's terms.

---

## AI disclaimer

This project was built with substantial help from AI coding assistants. Most of the code,
tests and documentation were written by AI agents (first OpenAI Codex, later Anthropic's
Claude Code) working under my direction: I defined what each feature should do, made the
design and safety decisions, reviewed the results and chose what was released.

The AI was used to:

- write the Python backend, the Spotify Web API, Soloist and PipeWire integration and the
  Decky panel;
- build the automated test suites (about 425 tests; the backend's run on Linux and Windows);
- audit the code for bugs, security issues and wasted work, with every finding checked by
  independent review passes and, where possible, reproduced before it was fixed;
- research Spotify's Web API, Soloist and the Spotify Flatpak app, and write this
  documentation.

Nothing here is untested AI output. I tested the plugin on my Legion Go 2 in the real QAM:
sign-in, library reads, transport and seeking, A/B/D-pad navigation, and the game/Spotify
balance by ear during gameplay. Features were held back until they behaved correctly on the
real device, and two rules were kept as hard requirements: account tokens and keys stay in
private files and never reach logs or the panel, and the player never starts or takes over
playback unless you ask.

Even so, this plugin controls your Spotify account and playback and changes the volume of
other audio on your console. It is provided as is, without warranty (see
[License](#license)); use it at your own risk.
