// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The local player the user chose, Soloist or Spotify's Flatpak app (2.x's `player_router.py`): the engine choice
//! is kept apart from the account and the mixer.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use dk::Error;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::flatpak::{FlatpakPlayer, LOCAL as FLATPAK_DEVICE};
use crate::media::{Item, LOCAL_DEVICE, LocalState};
use crate::player::Soloist;
use crate::sp::sp;
use crate::spotify::Spotify;
use crate::store::Store;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Soloist,
    Flatpak,
}

impl Engine {
    fn read(name: &Value) -> Option<Self> {
        match name.as_str()? {
            "soloist" => Some(Self::Soloist),
            "flatpak" => Some(Self::Flatpak),
            _ => None,
        }
    }
}

/// The chosen player as the panel shows it.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub engine: Engine,
    pub supported: bool,
    pub installed: bool,
    #[serde(flatten)]
    pub build: Option<Build>,
    pub has_key: bool,
    pub paired: bool,
    /// Whether the Flatpak app's Connect device is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked: Option<bool>,
    pub running: bool,
    pub ws_connected: bool,
    pub ready: bool,
    pub active: bool,
    pub recovering: bool,
    pub error: Option<String>,
}

/// How long the installed Soloist works.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Build {
    pub build_valid_until: Option<String>,
    pub build_expired: bool,
    pub build_expiring: bool,
}

pub struct Player {
    store: Rc<Store>,
    pub soloist: Rc<Soloist>,
    pub flatpak: Rc<FlatpakPlayer>,
    kind: Cell<Engine>,
    transition: Mutex<()>,
}

impl Player {
    pub fn new(store: Rc<Store>, directory: &Path) -> Rc<Self> {
        let kind = Engine::read(&store.get("player_engine")).unwrap_or_default();
        Rc::new(Self {
            soloist: Soloist::new(store.clone(), directory),
            flatpak: FlatpakPlayer::new(store.clone()),
            store,
            kind: Cell::new(kind),
            transition: Mutex::new(()),
        })
    }

    pub fn kind(&self) -> Engine {
        self.kind.get()
    }

    pub fn local_device(&self) -> &'static str {
        match self.kind.get() {
            Engine::Flatpak => FLATPAK_DEVICE,
            Engine::Soloist => LOCAL_DEVICE,
        }
    }

    pub fn status(&self) -> Status {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.status(),
            Engine::Soloist => self.soloist.status(),
        }
    }

    pub fn set_error(&self, value: Option<String>) {
        match self.kind.get() {
            Engine::Flatpak => *self.flatpak.error.borrow_mut() = value,
            Engine::Soloist => *self.soloist.error.borrow_mut() = value,
        }
    }

    /// Soloist's child; the Flatpak app is not ours.
    pub fn owned_pid(&self) -> Option<u64> {
        match self.kind.get() {
            Engine::Soloist => self
                .soloist
                .process
                .borrow()
                .as_ref()
                .map(|p| u64::from(p.pid)),
            Engine::Flatpak => None,
        }
    }

    pub fn bind_spotify(&self, spotify: Rc<Spotify>) {
        *self.flatpak.api.borrow_mut() = Some(spotify);
    }

    pub fn observe_remote(&self, state: &Value) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.observe_remote(state),
            Engine::Soloist => Ok(()),
        }
    }

    pub fn local_active(&self) -> bool {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.local_active(),
            Engine::Soloist => self.soloist.local_active(),
        }
    }

    pub fn local_snapshot(&self) -> Option<LocalState> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.local_snapshot(),
            Engine::Soloist => self.soloist.local_snapshot(),
        }
    }

    pub fn local_queue(&self) -> Option<Vec<Item>> {
        match self.kind.get() {
            Engine::Flatpak => None,
            Engine::Soloist => self.soloist.local_queue(),
        }
    }

    pub fn owned_device_id(&self) -> Option<String> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.owned_device_id(),
            Engine::Soloist => self.soloist.owned_device_id(),
        }
    }

    /// The name the panel shows for this device.
    pub fn device_name(&self) -> String {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.device_name.borrow().clone(),
            Engine::Soloist => "SpotiDeck".into(),
        }
    }

    /// Whether this engine can retry a stuck sign-in.
    pub fn can_recover_login(&self) -> bool {
        self.kind.get() == Engine::Soloist
    }

    pub async fn recover_login(&self, allowed: Rc<dyn Fn() -> bool>) -> Result<bool, Error> {
        self.soloist.recover_login(allowed).await
    }

    pub async fn local_command(&self, command: &str, value: &Value) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.local_command(command, value).await,
            Engine::Soloist => self.soloist.local_command(command, value).await,
        }
    }

    pub async fn activate_local(&self, allowed: &dyn Fn() -> bool) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.activate_local(allowed).await,
            Engine::Soloist => self.soloist.activate_local(allowed).await,
        }
    }

    pub async fn initialize(&self) {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.initialize().await,
            Engine::Soloist => self.soloist.initialize().await,
        }
    }

    pub async fn install(&self) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => Err(sp(
                "Install or update Spotify through Discover (com.spotify.Client).",
                "player",
            )),
            Engine::Soloist => self.soloist.install().await,
        }
    }

    pub async fn save_key(&self, key: &Value) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => Err(sp(
                "Spotify Flatpak uses the account signed in to the app, not a Soloist key.",
                "player",
            )),
            Engine::Soloist => self.soloist.save_key(key).await,
        }
    }

    pub async fn start(&self, persist: bool) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.start(persist, false).await,
            Engine::Soloist => self.soloist.start(persist).await,
        }
    }

    pub async fn stop(&self, persist: bool) -> Result<(), Error> {
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.stop(persist, false).await,
            Engine::Soloist => self.soloist.stop(persist).await,
        }
    }

    pub async fn set_engine(&self, kind: &Value) -> Result<(), Error> {
        let kind = Engine::read(kind)
            .ok_or_else(|| sp("Choose Soloist or Spotify Flatpak.", "invalid"))?;
        let _transition = self.transition.lock().await;
        if kind == self.kind.get() {
            return Ok(());
        }
        let enabled = self.store.get("player_enabled") == json!(true);
        match self.kind.get() {
            Engine::Flatpak => self.flatpak.stop(false, true).await?,
            Engine::Soloist => self.soloist.stop(false).await?,
        }
        if self
            .store
            .update(&[("player_engine", json!(kind))])
            .is_err()
        {
            if enabled {
                self.start(false).await?;
            }
            return Err(sp("Could not save the player choice.", "player"));
        }
        self.kind.set(kind);
        self.initialize().await;
        let status = self.status();
        if enabled && status.installed && status.has_key {
            match self.start(false).await {
                Err(e) if e.is_refusal() => self.set_error(Some(e.message().into())),
                other => other?,
            }
        }
        Ok(())
    }

    /// Sign out forgets both engines' sessions: switching back later must not start a player still signed in to
    /// the previous account.
    pub async fn forget_session(&self) -> Result<(), Error> {
        self.soloist.forget_session().await?;
        self.flatpak.forget_session().await
    }

    /// The unload, without waiting on anything but Soloist's exit: see `Soloist::abandon`.
    pub async fn abandon(
        &self,
        meanwhile: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>,
    ) {
        self.flatpak.abandon();
        self.soloist.abandon(meanwhile).await;
    }

    pub async fn open_app(&self) -> Result<(), Error> {
        if self.kind.get() != Engine::Flatpak {
            return Err(sp("Select Spotify Flatpak first.", "invalid"));
        }
        self.flatpak.start(true, true).await
    }
}
