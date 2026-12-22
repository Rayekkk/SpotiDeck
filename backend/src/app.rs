// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The plugin as the panel's calls find it: its start and end, and the service in between.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use dk::Error;
use dk::plugin::{error, info, warn};
use dk::rpc::{Ready, ok, with};
use dk::update::{Channel, Config, Updates};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::audio::AudioMixer;
use crate::calls::{
    Audio, Control, Named, PinChange, PlayerAction, PlaylistChange, Preference, Section, Start,
};
use crate::env_path;
use crate::media::Kind;
use crate::router::Player;
use crate::service::Service;
use crate::sp::sp;
use crate::spotify::Spotify;
use crate::store::Store;

const REPOSITORY: &str = "Rayekkk/SpotiDeck";
const STARTING: &str = "SpotiDeck is starting. Please reopen the panel.";

/// The plugin between calls: its start and end, and one method for each call of the panel.
pub struct Spotideck {
    plugin_dir: PathBuf,
    home: PathBuf,
    settings: PathBuf,
    pub ready: Ready,
    service: RefCell<Option<Rc<Service>>>,
    updates: RefCell<Option<Rc<Updates>>>,
    startup_error: RefCell<Option<String>>,
    closing: Cell<bool>,
}

/// A service's full close while the runtime still runs (a failed start).
async fn close_gracefully(service: &Rc<Service>) {
    service.spotify.close().await;
    let _ = service.player.stop(false).await;
    service.close().await;
}

/// The answer of a read.
fn found(name: &str, what: impl Serialize) -> Result<Value, Error> {
    let what = Map::from_iter([(name.to_owned(), json!(what))]);
    Ok(with(ok(None), &what))
}

/// The answer of a change: the new state.
fn done(service: &Service) -> Result<Value, Error> {
    Ok(ok(Some(json!(service.state()))))
}

/// `done` with the fields of `more`.
fn done_with(service: &Service, more: impl Serialize) -> Result<Value, Error> {
    let more = json!(more);
    Ok(with(done(service)?, more.as_object().expect("a struct")))
}

impl Spotideck {
    pub fn new(plugin_dir: PathBuf, home: PathBuf, settings: PathBuf) -> Rc<Self> {
        Rc::new(Self {
            plugin_dir,
            home,
            settings,
            ready: Ready::new(),
            service: RefCell::new(None),
            updates: RefCell::new(None),
            startup_error: RefCell::new(None),
            closing: Cell::new(false),
        })
    }

    pub async fn start(self: &Rc<Self>) {
        // A panic (a bug) fails the start like any other error, so calls never wait for it.
        let result = dk::caught_async(self.start_steps()).await;
        if let Err(e) = result {
            *self.startup_error.borrow_mut() = Some(
                "SpotiDeck could not initialize its settings or local services. Check the plugin installation.".into(),
            );
            error!("SpotiDeck startup failed ({})", e.name());
            let service = self.service.borrow_mut().take();
            if let Some(service) = service {
                close_gracefully(&service).await;
            }
        }
        self.ready.set();
    }

    async fn start_steps(&self) -> Result<(), Error> {
        let home = self.home.to_string_lossy().into_owned();
        let current = dk::plugin_version(&self.plugin_dir, env!("CARGO_PKG_VERSION"));
        let mut config = Config::new(REPOSITORY, "SpotiDeck", "SpotiDeck", &current, &self.home);
        config.package_name = Some("spotideck".into());
        config.flags = Some(vec![]);
        let updates = Rc::new(Updates::new(config));
        *self.updates.borrow_mut() = Some(updates);
        let runtime =
            env_path("DECKY_PLUGIN_RUNTIME_DIR").unwrap_or_else(|| self.settings.join("runtime"));
        let store = Store::new(&self.settings)?;
        match store.status {
            dk::fs::Status::Recovered => {
                warn!("SpotiDeck account file was damaged: restored the last good copy")
            }
            dk::fs::Status::Lost => {
                warn!("SpotiDeck account file was damaged: starting signed out")
            }
            _ => {}
        }
        player_off(&store);
        let player = Player::new(store.clone(), &runtime);
        let owner = player.clone();
        let mixer = AudioMixer::new(store.clone(), Box::new(move || owner.owned_pid()));
        // Set before the awaits below, so an unload arriving meanwhile ends this service too.
        let service = Service::new(
            Spotify::new(store),
            player.clone(),
            Some(mixer.clone()),
            home,
        );
        *self.service.borrow_mut() = Some(service);
        player.initialize().await;
        mixer.start().await?;
        if self.closing.get() {
            return Ok(()); // unloaded while starting: the unload has ended the service
        }
        // Spotify reads begin when the panel opens; local playback and Connect selection only after an explicit
        // player action.
        info!(
            "SpotiDeck {current} loaded (pid={} uid={})",
            std::process::id(),
            uid()
        );
        Ok(())
    }

    /// The running service.
    fn service(&self) -> Result<Rc<Service>, Error> {
        let service = self.service.borrow().clone();
        let running = service.filter(|_| !self.closing.get());
        running.ok_or_else(|| self.not_running())
    }

    /// The service for a change, which is logged by its name and action, never with its values.
    fn change(&self, change: &str, action: &str) -> Result<Rc<Service>, Error> {
        let service = self.service()?;
        info!("SpotiDeck request: {change} {action}");
        Ok(service)
    }

    fn updates(&self) -> Result<Rc<Updates>, Error> {
        let updates = self.updates.borrow().clone();
        updates.ok_or_else(|| self.not_running())
    }

    fn not_running(&self) -> Error {
        let failed = self.startup_error.borrow().clone();
        sp(failed.unwrap_or_else(|| STARTING.into()), "startup")
    }

    /// For the answer of a refusal: null unless the service runs.
    pub async fn state(self: Rc<Self>) -> Result<Value, Error> {
        let service = self.service();
        Ok(service.map_or(Value::Null, |s| json!(s.state())))
    }

    pub async fn get_state(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        Ok(ok(Some(json!(self.service()?.quick_snapshot()))))
    }

    pub async fn library(self: Rc<Self>, (kind, offset): (Section, Start)) -> Result<Value, Error> {
        found("page", self.service()?.library(kind, offset).await?)
    }

    pub async fn search(
        self: Rc<Self>,
        (query, kind, offset): (String, Kind, i64),
    ) -> Result<Value, Error> {
        found("page", self.service()?.search(&query, kind, offset).await?)
    }

    pub async fn tracks(
        self: Rc<Self>,
        (kind, id, offset): (Kind, String, i64),
    ) -> Result<Value, Error> {
        found("page", self.service()?.tracks(kind, &id, offset).await?)
    }

    pub async fn devices(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        found("devices", self.service()?.devices().await?)
    }

    pub async fn queue(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        found("items", self.service()?.queue().await?)
    }

    pub async fn library_state(self: Rc<Self>, (uris,): (Vec<String>,)) -> Result<Value, Error> {
        found("states", self.service()?.library_state(&uris).await?)
    }

    pub async fn pin(self: Rc<Self>, change: Named<PinChange>) -> Result<Value, Error> {
        let service = self.change("pin", &change.name)?;
        service.pin(change.what).await?;
        done(&service)
    }

    pub async fn playlist(self: Rc<Self>, change: Named<PlaylistChange>) -> Result<Value, Error> {
        let service = self.change("playlist", &change.name)?;
        let changed = service.playlist(&change.what).await?;
        done_with(&service, changed)
    }

    pub async fn timer(self: Rc<Self>, (minutes,): (i64,)) -> Result<Value, Error> {
        let service = self.change("timer", "")?;
        service.timer(minutes).await?;
        done(&service)
    }

    /// The second argument is the panel's, without a use so far.
    pub async fn preferences(
        self: Rc<Self>,
        (action, _): (Preference, Value),
    ) -> Result<Value, Error> {
        let service = self.change("preferences", action.name())?;
        match action {
            Preference::ClearSearchHistory => service.clear_search_history()?,
        }
        done(&service)
    }

    pub async fn command(self: Rc<Self>, command: Named<Control>) -> Result<Value, Error> {
        let service = self.change("command", &command.name)?;
        service.command(&command.what).await?;
        done(&service)
    }

    pub async fn audio(self: Rc<Self>, action: Named<Audio>) -> Result<Value, Error> {
        let service = self.change("audio", &action.name)?;
        service.audio(action.what).await?;
        done(&service)
    }

    pub async fn connect(self: Rc<Self>, (client_id,): (String,)) -> Result<Value, Error> {
        let service = self.change("connect", "")?;
        let connection = service.connect(&client_id).await?;
        done_with(&service, json!({ "connection": connection }))
    }

    pub async fn cancel_connect(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        let service = self.change("cancel_connect", "")?;
        service.cancel_connect().await;
        done(&service)
    }

    pub async fn paste_start(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        let service = self.change("paste_start", "")?;
        let paste = service.paste_start().await?;
        done_with(&service, json!({ "paste": paste }))
    }

    pub async fn paste_cancel(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        let service = self.change("paste_cancel", "")?;
        service.paste_cancel();
        done(&service)
    }

    pub async fn disconnect(self: Rc<Self>, (): ()) -> Result<Value, Error> {
        let service = self.change("disconnect", "")?;
        service.disconnect().await?;
        done(&service)
    }

    pub async fn player(self: Rc<Self>, action: Named<PlayerAction>) -> Result<Value, Error> {
        let service = self.change("player", &action.name)?;
        service.player_action(action.what).await?;
        done(&service)
    }

    /// The panel decides when a check is due, so each one counts as a click (cached for 2 s only).
    pub async fn updates_check(self: Rc<Self>, (channel,): (Channel,)) -> Result<Value, Error> {
        Ok(self.updates()?.check_in(channel, true).await)
    }

    pub async fn updates_download(
        self: Rc<Self>,
        (version, channel): (String, Channel),
    ) -> Result<Value, Error> {
        let updates = self.updates()?;
        info!("SpotiDeck request: updates_download");
        Ok(updates.download_from(channel, &version).await)
    }

    pub async fn unload(&self) {
        self.closing.set(true);
        if let Some(updates) = self.updates.borrow().clone() {
            updates.close();
        }
        let service = self.service.borrow().clone();
        if let Some(service) = service {
            service.abandon().await;
        }
    }
}

/// After a start the player is off. Never an error on a full disk, which would keep the whole plugin from starting.
fn player_off(store: &Store) {
    // A saved Start choice from an older version is not consent to take over Spotify Connect on the next boot
    // or loader restart.
    if store.get("player_enabled") == true {
        store.keep(&[("player_enabled", json!(false))]);
    }
    // Balance lowers other apps only while Spotify plays here.
    if store.get("audio_mode") == "balance"
        && store.get_or("audio_other_volume", json!(100)) != json!(100)
    {
        store.keep(&[("audio_other_volume", json!(100))]);
    }
}

fn uid() -> String {
    #[cfg(unix)]
    return nix::unistd::geteuid().as_raw().to_string();
    #[cfg(not(unix))]
    "unavailable".into()
}

#[cfg(test)]
mod trials;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_does_not_stop_the_start() {
        let dir = crate::testing::Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        store
            .update(&[
                ("player_enabled", json!(true)),
                ("audio_mode", json!("balance")),
                ("audio_other_volume", json!(40)),
            ])
            .unwrap();
        dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
        crate::testing::block_local(async { player_off(&store) });
        dk::fs::fault::clear();
        assert_eq!(store.get("player_enabled"), json!(false));
        assert_eq!(store.get("audio_other_volume"), json!(100));
    }

    /// The account files of 1.0.0, 1.1 and 2.x to 3.0.0, each with a key of a version still to come.
    #[test]
    fn the_settings_of_every_released_version_are_read_and_the_rest_of_the_file_stays() {
        const FIRST: &str = r#"{"client_id":"0123456789abcdef0123456789abcdef","access_token":"AT","refresh_token":"RT","expires_at":1764583200.123456,"granted_scopes":"user-read-private","catalog_account_id":"me","search_history":["Song","żółw"],"pinned_collections":[{"uri":"spotify:album:0123456789abcdefABCDEF","id":"0123456789abcdefABCDEF","kind":"album","title":"Płyta","subtitle":"A","image":null,"duration":0,"total":null,"explicit":false,"playable":true}],"soloist_key":"key","player_enabled":false,"soloist_paired":true,"audio_restore":[],"audio_other_volume":80,"audio_mode":"separate","audio_balance":30,"future":{"x":[1,null,2.50]}}"#;
        let with = |more: &str| FIRST.replace(r#","future""#, &format!(r#"{more},"future""#));
        let flatpak =
            r#","player_engine":"flatpak","flatpak_device_id":"dev2","flatpak_device_name":"TV""#;
        let last = format!(r#"{flatpak},"setup_client_id":"fedcba9876543210fedcba9876543210""#);
        for (file, engine) in [
            (FIRST.to_owned(), "soloist"),
            (with(flatpak), "flatpak"),
            (with(&last), "flatpak"),
        ] {
            let dir = crate::testing::Scratch::new();
            let settings = dir.path().join("settings");
            std::fs::create_dir(&settings).unwrap();
            std::fs::write(settings.join("account.json"), &file).unwrap();
            let store = Store::new(&settings).unwrap();
            player_off(&store);
            let player = Player::new(store.clone(), &dir.path().join("player"));
            let mixer = AudioMixer::new(store.clone(), Box::new(|| None));
            let service = Service::new(Spotify::new(store), player, Some(mixer), String::new());
            crate::testing::block_local(async {
                let state = json!(service.state());
                assert_eq!(state["connected"], true, "{state}");
                assert_eq!(state["searchHistory"], json!(["Song", "żółw"]));
                assert_eq!(state["player"]["engine"], engine);
                assert_eq!(state["audio"]["otherVolume"], 80, "{state}");
                assert_eq!(state["audio"]["balance"], 30, "{state}");
                let pinned = service.library(crate::calls::Section::Pinned, Start::At(0));
                assert_eq!(json!(pinned.await.unwrap())["items"][0]["title"], "Płyta");
                service.clear_search_history().unwrap();
            });
            let saved = std::fs::read_to_string(settings.join("account.json")).unwrap();
            let want: Value =
                serde_json::from_str(&file.replace(r#"["Song","żółw"]"#, "[]")).unwrap();
            assert_eq!(saved, dk::json::dumps(&want, Some(1)) + "\n");
        }
    }
}
