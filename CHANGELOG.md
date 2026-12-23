# Changelog

## [3.0.0] - Unreleased

### ✨ Added

- **Updates:** **Update channel** in About, Stable or Beta. Beta also offers test versions before their full release.

### 🔧 Changed

**Player**
- In **Separate** the Soloist player starts at the volume you last had in that mode on this handheld, not always 50%.
- The main page says why the player on this handheld stopped and how to pair it, and stops waiting when it has ended.

**Volume**
- Choosing **Balance** while Spotify plays here sets the slider to the current volume; the music no longer jumps to 100%.
- **Sign out** brings other apps back to full volume in **Separate** too. While no account is connected, **Other audio**
  stays on the main page as long as it is below 100%.
- **Music volume** says when a device does not allow volume control from here, and shows — instead of a made-up 50%.

**Library**
- **X** adds songs and episodes to the queue in **Your library** too.
- A song chosen from **Up next** plays inside its playlist, so the rest of it stays next.
- Saving or pinning an item no longer takes you back to the top of a long playlist, search or library list.

**Panel**
- **Sign out** says what else it removes before you confirm, and has a **Cancel** button.
- On a full disk, pinning, changing the balance mode, clearing the search history, saving the player key, signing in
  or out and opening or changing playlists after a new account say to check free space, not an unexpected error.
- An unexpected error says `Unexpected error. Details are in the Decky log.`, without an internal error name.

**Search**
- Recent searches that differ only in special letters, such as `straße` and `STRASSE`, count as two.

**Plugin**
- The license is GPL-3.0-or-later with additional terms instead of BSD 3-Clause; older versions keep theirs.
- The backend is a native program instead of Python. Your Spotify sign-in, the player key and every setting carry over
  without signing in again, and no function of the panel is gone.

### 🐛 Fixed

**Sign-in**
- A renewed sign-in is no longer lost on a full disk, when Decky restarts or the plugin updates during the renewal, or
  when you open a new sign-in and cancel it. Before, SpotiDeck could ask you to connect again later.
- SpotiDeck signs you out only when Spotify says your sign-in is no longer valid. After any other error the account
  stays, the panel shows the error and SpotiDeck tries again.
- An incomplete answer from Spotify when it renews your sign-in no longer signs you out, and one damaged value in the
  saved account no longer stops the library until you connect again.
- **Paste from phone** on a full disk says to check free space, and you can send again from the same page.
- The **Paste from phone** page stops working after five minutes also when the handheld slept meanwhile.

**Library**
- One entry Spotify sends in an unexpected form no longer keeps the whole list from opening, and an artist without a
  name is no longer shown as `None`.
- A list shows a change also when you go back to it before Spotify has answered, and that answer no longer takes you
  one page further back.

**Player**
- Installing or updating the player on a full disk says to check free space instead of your connection.
- **Start** and **Stop** work on a full disk too, instead of showing an error after the player started or stopped.
- On a full disk the panel shows what the Spotify app (Flatpak) plays also before the app is linked, not an error.
- The message that the player is still connecting goes away once it has connected, and the one to check your key once
  you save a new key.
- Playing from a list works also when Spotify knows the current song under another release, instead of asking you to
  refresh playback until you chose this handheld in **Devices**.
- The first song after the Soloist player starts no longer jumps back to an earlier volume, louder than the one you set.
- After Decky crashed while the player was on, the player starts again without restarting the device.
- A playback command Spotify cannot do right now says so, instead of blaming Premium, your app or the playlist.

**Balance**
- A game gets its own volume back also after a volume change that failed or was cut short, instead of staying quiet.
- A game gets its own volume back also when the player stops by itself while Spotify cannot be reached, and when it
  stops or the music moves to another device after your sign-in ended.
- An app whose own volume was never changed gets quieter too, in **Balance** and **Separate**, instead of staying loud.
- A game that just started gets quieter also when the first try to change its volume fails, instead of staying loud.

**Search**
- Search shows its results on a full disk too; the search history is saved once there is space again.

**Plugin**
- SpotiDeck starts on a full disk also when the player was on, or the balance lowered other apps, before the restart.

## [2.1.0] - 2026-12-08

### ✨ Added

- **Updates:** a new version is found by itself (when Decky starts, then once a day) and shown in a green banner at
  the top of the plugin.
- **Updates:** Decky's own update badge and **Update** button appear for the plugin, whichever store is selected.

### 🔧 Changed

- **Updates:** **Update to &lt;version&gt;** downloads the release and opens Decky's install window; no more installing
  the ZIP by hand.
- **Panel:** while music is paused on this handheld the panel checks for changes every 5 seconds instead of every
  second, and **Devices** refreshes its list every 10 seconds instead of every 3.

### 🐛 Fixed

- **Balance:** Sign out and **Stop** bring other apps back to full volume at once, also without internet.
- **Queue:** a song from **Up next** is no longer sent a second time when Spotify refuses it (for example its request
  limit); its message is shown.
- **Flatpak:** the Spotify (Flatpak) state no longer freezes after an unexpected reply from the app.

## [2.0.0] - 2026-12-03

### ✨ Added

**Player**
- Settings shows until when the Soloist build is valid, and the main page asks you to update it 14 days before it expires.
- **Update player** stops a running player for the update and starts it again.
- **Set up this handheld as a player** on the main page while this handheld has no player; it opens the player settings.

**Library**
- Playlists you only follow open with **Play**, **Shuffle**, a short explanation and, while one plays, **Up next**.

**Sign-in**
- **Paste from phone** shows a QR code: on a phone on the same Wi-Fi you paste the Client ID and the Soloist key, encrypted on the phone, and Settings fills in by itself.

**Updates**
- An About page (Settings → About) with the version, author, Rayek's store and plugin updates, which moved there from Settings.

### 🔧 Changed

**Sign-in**
- The account page lists the steps in order (create the app, add the redirect URI, enter the Client ID, connect), and says in one sentence why Connect is unavailable.

**Audio**
- Balance changes only music playing on this handheld, never another Spotify device's volume; its slider waits until music plays here.

**Player**
- Switching from a running Spotify (Flatpak) app to Soloist asks first, because it closes the app.
- The D-pad moves the track position by 10 seconds instead of 1.
- **Check installation** for Spotify (Flatpak) is now **Start Spotify**, which is what it does.

**Library**
- Choosing a song in the queue plays it inside the album or playlist playing now, so the rest of it stays next.

**Panel**
- While Spotify limits requests, **Try again** counts down to when it can try.
- Texts say "Quick Access menu" instead of "QAM", and counts use the singular for one item.

### 🐛 Fixed

**Player**
- Soloist stops together with SpotiDeck when Decky reloads, updates or turns off the plugin, instead of playing on.
- Downloading Soloist has a time limit and no longer holds up Stop or turning SpotiDeck off.
- A running Spotify (Flatpak) player costs much less CPU (about 0.7% of a core instead of 6.6% on Legion Go 2).
- The Soloist key no longer shows in the process list (`ps`) while the player runs.

**Audio**
- The other apps' volume comes back when SpotiDeck is turned off or updated.
- With DeckyEQ on, lowering other apps no longer lowers Spotify too.
- Lowering other apps costs almost no CPU now (about 0.1% of a core instead of 13% on Legion Go 2), and a new game sound is lowered within a fraction of a second instead of playing loud for up to 5 seconds.

**Sign-in**
- A damaged account file no longer stops SpotiDeck from starting: it starts from the last good copy, or signed out.
- Sign out forgets both players, Soloist and Spotify (Flatpak), not only the selected one.
- Sign-in errors say what to do: access declined on Spotify's page, an unknown Client ID, an expired sign-in, an account missing from the app's User Management, or no Premium.

**Library**
- Podcast episodes in your playlists are no longer left out.

**Panel**
- When SpotiDeck does not answer, the panel shows an error with **Try again** after 20 seconds instead of loading forever.
- Going back puts the focus on the row you came from, also after **Current track options**; when that row is gone, on the page's main control.
- When SpotiDeck cannot start, the plugin updater stays under **Try again**, so a fix can still be downloaded.

### 🗑️ Removed
- **Sign-in:** signing in on a phone (**Phone QR**) with the handheld's own certificate; sign in in the handheld's browser and bring the keys over with **Paste from phone**.

## [1.1.1] - 2026-09-15

### ✨ Added
- **Player:** **Start player on this handheld** on the main page starts and selects the local player when you ask for it.

### 🔧 Changed
- **Player:** the local player stays off after a console restart or Decky reload until you start it; your key, pairing and player choice are kept.

### 🐛 Fixed
- **Player:** installing, setting up or opening SpotiDeck no longer starts Soloist or takes playback away from another device.
- **Panel:** Spotify status is read when you open the panel, not as soon as Decky loads the plugin.

## [1.1.0] - 2026-09-07

### ✨ Added
- **Player:** Spotify (Flatpak) as an alternative local player, with the same QAM controls, volume and balance.
- **Player:** open or stop the Spotify app from Settings.

### 🔧 Changed
- **Player:** Soloist stays the default and recommended player; Settings explains its lower memory and power use.
- **Player:** your player choice survives restarts, and switching players keeps the Soloist key and pairing.
- **Player:** switching from Flatpak back to Soloist closes the Spotify app; closing QAM alone keeps music playing.
- **Panel:** the Decky menu shows SpotiDeck's own icon instead of the Spotify logo.

### 🐛 Fixed
- **Player:** returning to SpotiDeck after choosing another device starts an enabled Soloist player again without starting music.
- **Player:** a Soloist process left behind by a Decky reload is stopped (after checking it is SpotiDeck's own), so the new player can start.

## [1.0.0] - 2026-09-06

### ✨ Added

**Playback**
- Compact player in QAM with artwork, seek bar, previous/play-pause/next, shuffle, repeat and save to Liked Songs.
- Choose any Spotify Connect device; the panel shows Connecting until the device confirms.
- Sleep timer from 1 to 240 minutes that keeps running while QAM is closed.

**Library**
- Playlists, Liked Songs, saved albums, artists, podcasts, recent listening and top items, with up to 12 pinned collections.
- Search with history and Load more; X adds the focused track to the queue.
- Create playlists and add, remove or reorder items; edits are refused if the playlist changed meanwhile.

**Player**
- Optional Spotify Soloist player on the handheld, downloaded from Spotify with your own key; it is selected without starting music.

**Audio**
- Separate Spotify and Other audio sliders, or one Game / Spotify balance slider with both at 100% in the centre.

**Sign-in**
- Sign in with your own Client ID on the handheld, through an SSH tunnel, or from a phone by QR code.

**Updates**
- Check GitHub for a newer release and download its verified ZIP to your Downloads folder.
