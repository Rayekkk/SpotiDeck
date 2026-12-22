// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The plugin as the panel's calls find it: its start and end, and the service in between.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use dk::Error;
use dk::plugin::{error, info, warn};
use dk::rpc::Ready;
use dk::update::{Config, Updates};
use serde_json::{Value, json};

use crate::audio::AudioMixer;
use crate::env_path;
use crate::router::Player;
use crate::service::Service;
use crate::sp::sp;
use crate::spotify::Spotify;
use crate::store::Store;

const REPOSITORY: &str = "Rayekkk/SpotiDeck";
const STARTING: &str = "SpotiDeck is starting. Please reopen the panel.";

/// The plugin between calls (`self` of main.py's Plugin).
pub struct Spotideck {
    plugin_dir: PathBuf,
    home: PathBuf,
    settings: PathBuf,
    pub ready: Ready,
    pub service: RefCell<Option<Rc<Service>>>,
    updates: RefCell<Option<Rc<Updates>>>,
    startup_error: RefCell<Option<String>>,
    pub closing: Cell<bool>,
}

/// A service's full close while the runtime still runs (a failed start).
async fn close_gracefully(service: &Rc<Service>) {
    service.spotify.close().await;
    let _ = service.player.stop(false).await;
    service.close().await;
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

    /// The running service; a change is logged by name and action, never with its values.
    pub fn service(&self, change: Option<&str>, detail: &Value) -> Result<Rc<Service>, Error> {
        let service = self.service.borrow().clone();
        let Some(service) = service.filter(|_| !self.closing.get()) else {
            let text = self
                .startup_error
                .borrow()
                .clone()
                .unwrap_or_else(|| STARTING.into());
            return Err(sp(text, "startup"));
        };
        if let Some(change) = change {
            info!(
                "SpotiDeck request: {change} {}",
                detail.as_str().unwrap_or("")
            );
        }
        Ok(service)
    }

    pub fn updates(&self) -> Result<Rc<Updates>, Error> {
        match self.updates.borrow().clone() {
            Some(updates) => Ok(updates),
            None => {
                let text = self
                    .startup_error
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| STARTING.into());
                Err(sp(text, "startup"))
            }
        }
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
    if crate::py::truthy(&store.get("player_enabled")) {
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
}
