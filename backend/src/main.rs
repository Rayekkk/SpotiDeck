// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! SpotiDeck - Spotify in the Quick Access Menu: the Web API for the account and its devices, Soloist or Spotify's
//! Flatpak app to play on the handheld, and a balance between Spotify and the other apps.
//!
//! Every RPC answers as SpotiDeck 2.x (Python) did, with the same files, so the account, the player key and the
//! settings carry over without signing in again.

mod audio;
mod catalog;
mod flatpak;
mod media;
mod owner;
mod paste;
mod player;
mod py;
mod router;
mod service;
mod soloist;
mod sp;
mod spotify;
mod store;
#[cfg(test)]
mod testing;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use dk::Error;
use dk::plugin::{Plugin, error, info, warn};
use dk::rpc::{Boundary, Methods, Ready, ok, with};
use dk::update::{Config, Updates};
use serde_json::{Map, Value, json};

use crate::audio::AudioMixer;
use crate::router::Player;
use crate::service::Service;
use crate::sp::sp;
use crate::spotify::Spotify;
use crate::store::Store;

const REPOSITORY: &str = "Rayekkk/SpotiDeck";
const STARTING: &str = "SpotiDeck is starting. Please reopen the panel.";

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Named fields as the map an answer is extended with.
fn extra(fields: &[(&str, Value)]) -> Map<String, Value> {
    fields
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

/// The plugin between calls (`self` of main.py's Plugin).
struct Spotideck {
    plugin_dir: PathBuf,
    home: PathBuf,
    settings: PathBuf,
    ready: Ready,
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

impl Spotideck {
    async fn start(self: &Rc<Self>) {
        let this = self.clone();
        // In its own task: a panic (a bug) fails the start like any other error, so calls never wait for it.
        let result = service::caught(async move { this.start_steps().await })
            .await
            .and_then(|r| r);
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
        let store = Rc::new(Store::new(&self.settings)?);
        match store.status {
            dk::fs::Status::Recovered => {
                warn!("SpotiDeck account file was damaged: restored the last good copy")
            }
            dk::fs::Status::Lost => {
                warn!("SpotiDeck account file was damaged: starting signed out")
            }
            _ => {}
        }
        player_off(&store)?;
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
    fn service(&self, change: Option<&str>, detail: &Value) -> Result<Rc<Service>, Error> {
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

    fn updates(&self) -> Result<Rc<Updates>, Error> {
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

    async fn unload(&self) {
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
fn player_off(store: &Store) -> Result<(), Error> {
    // A saved Start choice from an older version is not consent to take over Spotify Connect on the next boot
    // or loader restart.
    if crate::py::truthy(&store.get("player_enabled")) {
        store.keep(&[("player_enabled", json!(false))])?;
    }
    // Balance lowers other apps only while Spotify plays here.
    if store.get("audio_mode") == "balance"
        && store.get_or("audio_other_volume", json!(100)) != json!(100)
    {
        store.keep(&[("audio_other_volume", json!(100))])?;
    }
    Ok(())
}

fn uid() -> String {
    #[cfg(unix)]
    return nix::unistd::geteuid().as_raw().to_string();
    #[cfg(not(unix))]
    "unavailable".into()
}

/// `ok(service.state(), **extra)`.
fn answer(service: &Service, fields: &[(&str, Value)]) -> Result<Value, Error> {
    Ok(with(ok(Some(service.state()?)), &extra(fields)))
}

fn plugin(app: Rc<Spotideck>) -> Plugin {
    let state_of = app.clone();
    // private: errors may hold tokens, OAuth callbacks or keys, so only their type is logged.
    let rpc = Boundary::new(Some(app.ready.clone()))
        .private(true)
        .state(move || {
            let app = state_of.clone();
            async move {
                let service = app.service.borrow().clone();
                match service.filter(|_| !app.closing.get()) {
                    Some(service) => service.state(),
                    None => Ok(Value::Null),
                }
            }
        });
    let p = Plugin::new();
    let p = p.rpc(&rpc, "get_state", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move { Ok(ok(Some(app.service(None, &Value::Null)?.quick_snapshot()?))) }
        }
    });
    let p = p.rpc(&rpc, "library", &["kind"], &[("offset", json!(0))], {
        let app = app.clone();
        move |[kind, offset]| {
            let app = app.clone();
            async move {
                let page = app
                    .service(None, &Value::Null)?
                    .library(&kind, &offset)
                    .await?;
                Ok(with(ok(None), &extra(&[("page", page)])))
            }
        }
    });
    let p = p.rpc(
        &rpc,
        "search",
        &["query", "kind"],
        &[("offset", json!(0))],
        {
            let app = app.clone();
            move |[query, kind, offset]| {
                let app = app.clone();
                async move {
                    let page = app
                        .service(None, &Value::Null)?
                        .search(&query, &kind, &offset)
                        .await?;
                    Ok(with(ok(None), &extra(&[("page", page)])))
                }
            }
        },
    );
    let p = p.rpc(
        &rpc,
        "tracks",
        &["kind", "media_id"],
        &[("offset", json!(0))],
        {
            let app = app.clone();
            move |[kind, media_id, offset]| {
                let app = app.clone();
                async move {
                    let page = app
                        .service(None, &Value::Null)?
                        .tracks(&kind, &media_id, &offset)
                        .await?;
                    Ok(with(ok(None), &extra(&[("page", page)])))
                }
            }
        },
    );
    let p = p.rpc(&rpc, "devices", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let devices = app.service(None, &Value::Null)?.devices().await?;
                Ok(with(
                    ok(None),
                    &extra(&[("devices", Value::Array(devices))]),
                ))
            }
        }
    });
    let p = p.rpc(&rpc, "queue", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let items = app.service(None, &Value::Null)?.queue().await?;
                Ok(with(ok(None), &extra(&[("items", items)])))
            }
        }
    });
    let p = p.rpc(&rpc, "library_state", &["uris"], &[], {
        let app = app.clone();
        move |[uris]| {
            let app = app.clone();
            async move {
                let states = app
                    .service(None, &Value::Null)?
                    .library_state(&uris)
                    .await?;
                Ok(with(
                    ok(None),
                    &extra(&[("states", states["states"].clone())]),
                ))
            }
        }
    });
    let p = p.rpc(&rpc, "pin", &["action", "value"], &[], {
        let app = app.clone();
        move |[action, value]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("pin"), &action)?;
                service.pin(&action, &value).await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "playlist", &["action", "value"], &[], {
        let app = app.clone();
        move |[action, value]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("playlist"), &action)?;
                let result = service.playlist(&action, &value).await?;
                let fields: Vec<(String, Value)> = result
                    .as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let fields: Vec<(&str, Value)> = fields
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.clone()))
                    .collect();
                answer(&service, &fields)
            }
        }
    });
    let p = p.rpc(&rpc, "timer", &["minutes"], &[], {
        let app = app.clone();
        move |[minutes]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("timer"), &Value::Null)?;
                service.timer(&minutes).await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(
        &rpc,
        "preferences",
        &["action"],
        &[("value", Value::Null)],
        {
            let app = app.clone();
            move |[action, _value]| {
                let app = app.clone();
                async move {
                    let service = app.service(Some("preferences"), &action)?;
                    service.preferences(&action).await?;
                    answer(&service, &[])
                }
            }
        },
    );
    let p = p.rpc(&rpc, "command", &["command"], &[("value", Value::Null)], {
        let app = app.clone();
        move |[command, value]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("command"), &command)?;
                service.command(&command, &value).await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "audio", &["action", "value"], &[], {
        let app = app.clone();
        move |[action, value]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("audio"), &action)?;
                service.audio(&action, &value).await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "connect", &["client_id"], &[], {
        let app = app.clone();
        move |[client_id]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("connect"), &Value::Null)?;
                let connection = service.connect(&client_id).await?;
                answer(&service, &[("connection", connection)])
            }
        }
    });
    let p = p.rpc(&rpc, "cancel_connect", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("cancel_connect"), &Value::Null)?;
                service.cancel_connect().await;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "paste_start", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("paste_start"), &Value::Null)?;
                let paste = service.paste_start().await?;
                answer(&service, &[("paste", paste)])
            }
        }
    });
    let p = p.rpc(&rpc, "paste_cancel", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("paste_cancel"), &Value::Null)?;
                service.paste_cancel();
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "disconnect", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("disconnect"), &Value::Null)?;
                service.disconnect().await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "player", &["action"], &[("key", Value::Null)], {
        let app = app.clone();
        move |[action, key]| {
            let app = app.clone();
            async move {
                let service = app.service(Some("player"), &action)?;
                service.player_action(&action, &key).await?;
                answer(&service, &[])
            }
        }
    });
    let p = p.rpc(&rpc, "updates_check", &[], &[], {
        let app = app.clone();
        move |[]| {
            let app = app.clone();
            async move {
                // The panel decides when a check is due, so each one counts as a click (cached for 2 s only).
                let updates = app.updates()?;
                Ok(updates.check(true).await)
            }
        }
    });
    let p = p.rpc(&rpc, "updates_download", &["version"], &[], {
        let app = app.clone();
        move |[version]| {
            let app = app.clone();
            async move {
                let updates = app.updates()?;
                info!("SpotiDeck request: updates_download");
                Ok(updates.download(&crate::py::str_of_marked(&version)).await)
            }
        }
    });
    let main = app.clone();
    let unload = app.clone();
    p.on_main(move || async move { main.start().await })
        .on_unload(move || async move { unload.unload().await })
        // The loader runs this on every update too: end the player and restore the other apps' volume like the
        // unload; the account, the Soloist key and the settings stay.
        .on_uninstall(move || async move { app.unload().await })
}

fn main() {
    let plugin_dir = dk::plugin::plugin_dir().unwrap_or_default();
    let home = env_path("DECKY_USER_HOME")
        .or_else(|| env_path("HOME"))
        .unwrap_or_else(|| PathBuf::from("/"));
    let app = Rc::new(Spotideck {
        plugin_dir,
        home,
        settings: dk::plugin::settings_dir().unwrap_or_default(),
        ready: Ready::new(),
        service: RefCell::new(None),
        updates: RefCell::new(None),
        startup_error: RefCell::new(None),
        closing: Cell::new(false),
    });
    plugin(app).run()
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
        let started = player_off(&store);
        dk::fs::fault::clear();
        started.unwrap();
        assert_eq!(store.get("player_enabled"), json!(false));
        assert_eq!(store.get("audio_other_volume"), json!(100));
    }
}
