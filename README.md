<p><img src="docs/banner.png" alt="SpotiDeck: Spotify player and game volume mix" width="100%"></p>

<div align="center">

[![Release](https://img.shields.io/github/v/release/Rayekkk/SpotiDeck?label=release&style=flat-square&logoColor=white&logo=github&color=C2410C)](https://github.com/Rayekkk/SpotiDeck/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Rayekkk/SpotiDeck/total?label=downloads&style=flat-square&logoColor=white&color=15803D&logo=data%3Aimage%2Fsvg%2Bxml%3Bbase64%2CPHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgZmlsbD0iI2ZmZiI%2BPHBhdGggZD0iTTkgMmg2djhoNWwtOCA4LTgtOGg1ek0zIDIwaDE4djJIM3oiLz48L3N2Zz4%3D)](https://github.com/Rayekkk/SpotiDeck/releases)
[![Last commit](https://img.shields.io/github/last-commit/Rayekkk/SpotiDeck?label=last%20commit&style=flat-square&logoColor=white&logo=git&color=0969DA)](https://github.com/Rayekkk/SpotiDeck/commits/main)
[![License](https://img.shields.io/github/license/Rayekkk/SpotiDeck?label=license&style=flat-square&logoColor=white&logo=opensourceinitiative&color=9A6700)](LICENSE)<br>
[![Tested on](https://img.shields.io/badge/tested_on-Legion_Go_2_%7C_Legion_Go_S_%7C_AYANEO_3-6E40C9?style=flat-square&logoColor=white)](#requirements)
[![SteamOS 3.9.5 or newer](https://img.shields.io/badge/SteamOS-3.9.5%2B-0E7490?style=flat-square&logoColor=white&logo=steam)](#requirements)

**Spotify in the Quick Access Menu of your SteamOS handheld.** Play your playlists during a game and set how loud the music is next to it. SpotiDeck plays on the handheld or controls your other Spotify devices.

[Features](#features) · [Requirements](#requirements) · [Installation](#installation) · [Quick start](#quick-start) · [Common problems](#common-problems) · **[Full guide](docs/GUIDE.md)**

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

- **[Player](docs/GUIDE.md#player):** artwork, track position, shuffle, repeat and Liked Songs.
- **[Game and music volume](docs/GUIDE.md#volume-sliders):** one balance slider, or a separate slider for each.
- **[Library and search](docs/GUIDE.md#library-and-search):** playlists, albums, artists, podcasts and your recent and top songs.
- **[Queue and playlists](docs/GUIDE.md#queue-and-playlists):** add a song to the queue with **X**, and edit your own playlists.
- **[Playback device](docs/GUIDE.md#playback-device):** the handheld or any of your Spotify Connect devices.
- **[Sleep timer](docs/GUIDE.md#sleep-timer):** pauses the music after 1 to 240 minutes.
- **[Paste from phone](docs/GUIDE.md#connect-spotify):** scan a QR code instead of typing long keys on the handheld.

The player on the handheld never starts by itself.

## Requirements

| Requirement | Details |
|---|---|
| **Spotify** | A **Premium** account and your own free Spotify developer app, see [Quick start](#quick-start) |
| **Device** | A SteamOS handheld. Tested on the **Legion Go 2**, **Legion Go S** and **AYANEO 3** |
| **System** | SteamOS in Gaming Mode, tested on 3.9.5 |
| **Plugin loader** | [Decky Loader](https://decky.xyz) |
| **Music on the handheld** | Soloist, Spotify's small player (recommended), or the Spotify app from Discover |

Not checked yet: other handhelds.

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

## AI disclosure

Most of this code was written by AI. What I tested, and what I haven't, is listed under [Requirements](#requirements), and every release is in the [changelog](CHANGELOG.md). I'm an IT engineer, I know what this code does, and I run it on my own hardware. Bugs are on me, not the AI.

## About this project

Released under the [BSD 3-Clause](LICENSE) license; other licenses are listed in [NOTICE](NOTICE). Thanks to the [people and projects](docs/GUIDE.md#credits) it builds on. Not affiliated with or endorsed by Spotify AB.
