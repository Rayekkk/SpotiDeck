// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The local player the user chose, Soloist or Spotify's Flatpak app (2.x's `player_router.py`): the engine choice
//! is kept apart from the account and the mixer.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use dk::Error;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::flatpak::{FlatpakPlayer, LOCAL as FLATPAK_DEVICE};
use crate::media::LOCAL_DEVICE;
use crate::player::Soloist;
use crate::sp::sp;
use crate::spotify::Spotify;
use crate::store::Store;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Soloist,
    Flatpak,
}

pub struct Player {
    store: Rc<Store>,
    pub soloist: Rc<Soloist>,
    pub flatpak: Rc<FlatpakPlayer>,
    kind: Cell<Kind>,
    transition: Mutex<()>,
}

impl Player {
    pub fn new(store: Rc<Store>, directory: &Path) -> Rc<Self> {
        let kind = match store.get("player_engine") == json!("flatpak") {
            true => Kind::Flatpak,
            false => Kind::Soloist,
        };
        Rc::new(Self {
            soloist: Soloist::new(store.clone(), directory),
            flatpak: FlatpakPlayer::new(store.clone()),
            store,
            kind: Cell::new(kind),
            transition: Mutex::new(()),
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind.get()
    }

    pub fn local_device(&self) -> &'static str {
        match self.kind.get() {
            Kind::Flatpak => FLATPAK_DEVICE,
            Kind::Soloist => LOCAL_DEVICE,
        }
    }

    pub fn status(&self) -> Value {
        let mut status = match self.kind.get() {
            Kind::Flatpak => self.flatpak.status(),
            Kind::Soloist => self.soloist.status(),
        };
        status["engine"] = json!(match self.kind.get() {
            Kind::Flatpak => "flatpak",
            Kind::Soloist => "soloist",
        });
        status
    }

    pub fn set_error(&self, value: Option<String>) {
        match self.kind.get() {
            Kind::Flatpak => *self.flatpak.error.borrow_mut() = value,
            Kind::Soloist => *self.soloist.error.borrow_mut() = value,
        }
    }

    /// `getattr(player.process, "pid", None)`: Soloist's child; the Flatpak app is not ours.
    pub fn owned_pid(&self) -> Option<u64> {
        match self.kind.get() {
            Kind::Soloist => self
                .soloist
                .process
                .borrow()
                .as_ref()
                .map(|p| u64::from(p.pid)),
            Kind::Flatpak => None,
        }
    }

    pub fn bind_spotify(&self, spotify: Rc<Spotify>) {
        *self.flatpak.api.borrow_mut() = Some(spotify);
    }

    pub fn observe_remote(&self, state: &Value) -> Result<(), Error> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.observe_remote(state),
            Kind::Soloist => Ok(()),
        }
    }

    pub fn local_active(&self) -> bool {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.local_active(),
            Kind::Soloist => self.soloist.local_active(),
        }
    }

    pub fn local_snapshot(&self) -> Option<Value> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.local_snapshot(),
            Kind::Soloist => self.soloist.local_snapshot(),
        }
    }

    pub fn local_queue(&self) -> Option<Value> {
        match self.kind.get() {
            Kind::Flatpak => None,
            Kind::Soloist => self.soloist.local_queue(),
        }
    }

    pub fn owned_device_id(&self) -> Value {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.owned_device_id(),
            Kind::Soloist => self
                .soloist
                .owned_device_id()
                .map_or(Value::Null, Value::String),
        }
    }

    /// The name shown for the Flatpak app's device (`getattr(player, "device_name", ...)`).
    pub fn device_name(&self) -> Value {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.device_name.borrow().clone(),
            Kind::Soloist => json!("Spotify (Flatpak)"),
        }
    }

    /// Whether this engine can retry a stuck sign-in (`recover_login`, Soloist only).
    pub fn can_recover_login(&self) -> bool {
        self.kind.get() == Kind::Soloist
    }

    pub async fn recover_login(&self, allowed: Rc<dyn Fn() -> bool>) -> Result<bool, Error> {
        self.soloist.recover_login(allowed).await
    }

    pub async fn local_command(&self, command: &str, value: &Value) -> Result<Value, Error> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.local_command(command, value).await,
            Kind::Soloist => self.soloist.local_command(command, value).await,
        }
    }

    pub async fn activate_local(&self, allowed: &dyn Fn() -> bool) -> Result<Value, Error> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.activate_local(allowed).await,
            Kind::Soloist => self.soloist.activate_local(allowed).await,
        }
    }

    pub async fn initialize(&self) {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.initialize().await,
            Kind::Soloist => self.soloist.initialize().await,
        }
    }

    pub async fn install(&self) -> Result<(), Error> {
        match self.kind.get() {
            Kind::Flatpak => Err(sp(
                "Install or update Spotify through Discover (com.spotify.Client).",
                "player",
            )),
            Kind::Soloist => self.soloist.install().await,
        }
    }

    pub async fn save_key(&self, key: &Value) -> Result<(), Error> {
        match self.kind.get() {
            Kind::Flatpak => Err(sp(
                "Spotify Flatpak uses the account signed in to the app, not a Soloist key.",
                "player",
            )),
            Kind::Soloist => self.soloist.save_key(key).await,
        }
    }

    pub async fn start(&self, persist: bool) -> Result<(), Error> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.start(persist, false).await,
            Kind::Soloist => self.soloist.start(persist).await,
        }
    }

    pub async fn stop(&self, persist: bool) -> Result<(), Error> {
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.stop(persist, false).await,
            Kind::Soloist => self.soloist.stop(persist).await,
        }
    }

    pub async fn set_engine(&self, kind: &Value) -> Result<(), Error> {
        let kind = match kind.as_str() {
            Some("soloist") => Kind::Soloist,
            Some("flatpak") => Kind::Flatpak,
            _ => return Err(sp("Choose Soloist or Spotify Flatpak.", "invalid")),
        };
        let _transition = self.transition.lock().await;
        if kind == self.kind.get() {
            return Ok(());
        }
        let enabled = self.store.get("player_enabled") == json!(true);
        match self.kind.get() {
            Kind::Flatpak => self.flatpak.stop(false, true).await?,
            Kind::Soloist => self.soloist.stop(false).await?,
        }
        let name = match kind {
            Kind::Flatpak => "flatpak",
            Kind::Soloist => "soloist",
        };
        if self
            .store
            .update(&[("player_engine", json!(name))])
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
        if enabled && status["installed"] == json!(true) && status["hasKey"] == json!(true) {
            match self.start(false).await {
                Err(e) if crate::sp::is_sp(&e) => self.set_error(Some(e.message().into())),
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
        if self.kind.get() != Kind::Flatpak {
            return Err(sp("Select Spotify Flatpak first.", "invalid"));
        }
        self.flatpak.start(true, true).await
    }
}
