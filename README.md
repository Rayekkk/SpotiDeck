<p><img src="docs/banner.png" alt="SpotiDeck: Spotify player and game volume mix" width="100%"></p>

<div align="center">

[![Release](https://img.shields.io/github/v/release/Rayekkk/SpotiDeck?label=release&style=flat-square&logoColor=white&logo=github&color=C2410C)](https://github.com/Rayekkk/SpotiDeck/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Rayekkk/SpotiDeck/total?label=downloads&style=flat-square&logoColor=white&color=15803D&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0iI2ZmZiI%2BPHBhdGggZD0iTTkgMmg2djhoNWwtOCA4LTgtOGg1ek0zIDIwaDE4djJIM3oiLz48L3N2Zz4%3D)](https://github.com/Rayekkk/SpotiDeck/releases)
[![Last commit](https://img.shields.io/github/last-commit/Rayekkk/SpotiDeck?label=last%20commit&style=flat-square&logoColor=white&logo=git&color=0969DA)](https://github.com/Rayekkk/SpotiDeck/commits/main)
[![License](https://img.shields.io/github/license/Rayekkk/SpotiDeck?label=license&style=flat-square&logoColor=white&logo=opensourceinitiative&color=9A6700)](LICENSE)<br>
[![Tested on](https://img.shields.io/badge/tested_on-Legion_Go_2_%7C_Legion_Go_S_%7C_AYANEO_3-6E40C9?style=flat-square&logoColor=white)](#requirements)
[![SteamOS 3.9.5 or newer](https://img.shields.io/badge/SteamOS-3.9.5%2B-0E7490?style=flat-square&logoColor=white&logo=steam)](#requirements)

**Spotify in the Quick Access Menu of your SteamOS handheld.** Play your playlists during a game and set how loud the music is next to it. SpotiDeck plays on the handheld or controls your other Spotify devices.

[Features](#features) · [Requirements](#requirements) · [Installation](#installation) · [Quick start](#quick-start) · [Common problems](#common-problems) · [Documentation](#documentation)

</div>

<table>
<tr>
<td align="center" width="25%"><a href="docs/screenshots/player.png"><img src="docs/screenshots/player.png" alt="Main page with the player, the balance slider and the menu"></a><br><a href="docs/GUIDE.md#player">Player</a></td>
<td align="center" width="25%"><a href="docs/screenshots/more.png"><img src="docs/screenshots/more.png" alt="More: queue, library, saved albums, sleep timer and settings"></a><br><a href="docs/GUIDE.md#library-and-search">More</a></td>
<td align="center" width="25%"><a href="docs/screenshots/sleep-timer.png"><img src="docs/screenshots/sleep-timer.png" alt="Sleep timer with 15 to 90 minutes or your own time"></a><br><a href="docs/GUIDE.md#sleep-timer">Sleep timer</a></td>
<td align="center" width="25%"><a href="docs/screenshots/settings.png"><img src="docs/screenshots/settings.png" alt="Settings: volume sliders, Spotify account and the player on this handheld"></a><br><a href="docs/GUIDE.md#volume-sliders">Settings</a></td>
</tr>
</table>

## Features

| Feature | What you can do |
|---|---|
| **[Player](docs/GUIDE.md#player)** | See the artwork and track position, skip songs, shuffle, repeat and save to Liked Songs |
| **[Game and music volume](docs/GUIDE.md#volume-sliders)** | Set Spotify and other audio separately, or mix them with one **Game / Spotify balance** slider while music plays on the handheld |
| **[Library and search](docs/GUIDE.md#library-and-search)** | Open playlists, albums, artists, podcasts and your recent and top songs, pin up to 12 collections and search with history |
| **[Queue and playlists](docs/GUIDE.md#queue-and-playlists)** | Add a song to the queue with **X**, create playlists and edit the ones you own or collaborate on |
| **[Playback device](docs/GUIDE.md#playback-device)** | Play on the handheld or on any of your Spotify Connect devices |
| **[Listen on this handheld](docs/GUIDE.md#listen-on-this-handheld)** | Install Soloist from Spotify, or use the Spotify (Flatpak) app from Discover |
| **[Sleep timer](docs/GUIDE.md#sleep-timer)** | Pause the music after 1 to 240 minutes, also while the Quick Access menu is closed |
| **[Paste from phone](docs/GUIDE.md#connect-spotify)** | Scan a QR code and paste the Client ID and player key on your phone instead of typing them on the handheld |

The player on the handheld never starts by itself, and once started it keeps playing when you close the menu or start a game, until you stop it.

**Safety:** **Other audio** lowers only the playback streams of other apps, never the system volume or microphones.
App volumes are never saved at the lowered level, and every stream goes back when SpotiDeck stops, updates or is
turned off. Your account keys stay in a private file and never reach the logs or the panel.

## Requirements

| Requirement | Details |
|---|---|
| **Spotify** | A **Premium** account and your own free Spotify developer app, see [Quick start](#quick-start) |
| **Device** | A SteamOS handheld. Tested on the **Legion Go 2**, **Legion Go S** and **AYANEO 3** |
| **System** | SteamOS in Gaming Mode, tested on 3.9.5 and 3.9.10 |
| **Plugin loader** | The newest stable [Decky Loader](https://decky.xyz) |
| **Music on the handheld** | Soloist, Spotify's small player (recommended), or the Spotify app from Discover |

Version 3.0.0 has been tested only on the Legion Go 2 with SteamOS 3.9.10 so far; the Legion Go S and AYANEO 3 were tested with earlier versions.

Processors: x86_64 and ARM (aarch64). On ARM only the panel and installing the Soloist player were checked, on an Odin 3 with Armada: not signing in or playing music. Other handhelds have not been checked.

## Installation

### From Rayek's store (recommended)

1. In Gaming Mode, open **Quick Access Menu → Decky → Settings → General**.
2. Set **Store channel** to **Custom** and paste this address:

   ```
   https://decky.rayek.workers.dev
   ```

3. Open Decky's **Store** tab and install **SpotiDeck**.

Plugins from the official store stay installed, but get no update offers while this channel is selected. To go back, set **Store channel** to **Default**.

### From a ZIP file

1. Download `SpotiDeck-<version>.zip` from [Releases](https://github.com/Rayekkk/SpotiDeck/releases/latest).
2. In **Decky → Settings → General**, turn on **Developer mode**.
3. Open **Developer**, choose **Install Plugin from ZIP** and select the file.

### Updating and uninstalling

- **Update:** open **More → Settings → About → Check for updates** and choose **Update to &lt;version&gt;**. Nothing is installed without your confirmation. Your sign-in stays.
- **Uninstall:** choose **Sign out** to forget your sign-in and keys, then remove the plugin in **Decky Settings → Plugins**. [Some files stay](docs/GUIDE.md#uninstalling).

## Quick start

Connect your account:

1. In the [Spotify developer dashboard](https://developer.spotify.com/dashboard), choose **Create app** and select **Web API**.
2. In the app's settings, add exactly this redirect URI and save: `http://127.0.0.1:43891/callback`
3. In SpotiDeck, choose **Connect Spotify** and enter the app's **Client ID**, or use **Paste from phone**.
4. Choose **Connect to Spotify** and sign in on Spotify's own page.

To play music on the handheld itself:

1. In **More → Settings → Listen on this handheld**, choose **Install player from Spotify**.
2. Choose **Get a player key**, enter the key in **Player key** and choose **Save key**.
3. Choose **Start player on this handheld**. The first time, select **SpotiDeck** once in the Spotify app on your phone, on the same network.

## Common problems

| What you see | What to do |
|---|---|
| "Invalid redirect URI" on Spotify's page | The address in your Spotify app must be exactly `http://127.0.0.1:43891/callback` |
| Sign-in says the account is not allowed | Add that account under **User Management** in your Spotify app |
| The handheld is not in **Playback device** | Choose **Start player on this handheld**. The first time, pair it from your phone |
| "This player build has expired" | Choose **Update player**. Spotify's builds work for 90 days |
| A playlist shows no songs | Spotify lists songs only for playlists you own or edit. It still plays |

More answers are in the [full guide](docs/GUIDE.md#troubleshooting). Still stuck? [Open an issue](https://github.com/Rayekkk/SpotiDeck/issues) with your console, SteamOS and plugin versions, the player you use and what the panel says.

## Documentation

- [Guide](docs/GUIDE.md): [connecting Spotify](docs/GUIDE.md#connect-spotify), [every page](docs/GUIDE.md#using-spotideck)
  and its buttons, [troubleshooting](docs/GUIDE.md#troubleshooting), [what was tested](docs/GUIDE.md#what-was-tested)
- [Signing in from a computer's browser](docs/GUIDE.md#signing-in-from-a-computers-browser) over an SSH tunnel
- [Updates](docs/GUIDE.md#updates): how releases are verified, and [updating from 1.x](docs/GUIDE.md#updating-from-1x)
- [How it works](docs/GUIDE.md#how-it-works): Spotify's Web API, the local player and how other audio is lowered
- [Building from source](docs/GUIDE.md#development), [changelog](CHANGELOG.md)

## AI disclosure

Most of this code was written by AI. What I tested, and what I haven't, is listed under [Requirements](#requirements), and every release is in the [changelog](CHANGELOG.md). I'm an IT engineer, I know what this code does, and I run it on my own hardware. Bugs are on me, not the AI.

## About this project

Released under [GPL-3.0-or-later](LICENSE) with [additional terms](ADDITIONAL-TERMS.md). The logo and banner are not covered by it, see [NOTICE](NOTICE), which also lists the licenses of other code. Thanks to the [people and projects](docs/GUIDE.md#credits) it builds on. Not affiliated with or endorsed by Spotify AB.
