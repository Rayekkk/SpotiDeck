// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! SpotiDeck - Spotify in the Quick Access Menu: the Web API for the account and its devices, Soloist or Spotify's
//! Flatpak app to play on the handheld, and a balance between Spotify and the other apps.
//!
//! Answers and files keep the form of SpotiDeck 2.x (Python), so the account, the player key and the settings carry
//! over without signing in again; what differs is in tests/diff/README.md.

mod app;
mod audio;
mod cache;
mod calls;
mod catalog;
mod flatpak;
mod media;
mod owner;
mod paste;
mod player;
mod router;
mod service;
mod soloist;
mod sp;
mod spotify;
mod state;
mod store;
#[cfg(test)]
mod testing;

use std::path::PathBuf;
use std::rc::Rc;

use dk::plugin::Plugin;
use dk::rpc::{Boundary, TypedMethods, on};
use serde_json::{Value, json};

use crate::app::Spotideck;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn plugin(app: Rc<Spotideck>) -> Plugin {
    let (state, start, unload) = (app.clone(), app.clone(), app.clone());
    // private: errors may hold tokens, OAuth callbacks or keys, so only their name is logged
    let rpc = Boundary::new(Some(app.ready.clone()))
        .private(true)
        .state(move || state.clone().state());
    Plugin::new()
        .rpc(&rpc, "get_state", &[], &[], on(&app, Spotideck::get_state))
        .rpc(
            &rpc,
            "library",
            &["kind"],
            &[("offset", json!(0))],
            on(&app, Spotideck::library),
        )
        .rpc(
            &rpc,
            "search",
            &["query", "kind"],
            &[("offset", json!(0))],
            on(&app, Spotideck::search),
        )
        .rpc(
            &rpc,
            "tracks",
            &["kind", "media_id"],
            &[("offset", json!(0))],
            on(&app, Spotideck::tracks),
        )
        .rpc(&rpc, "devices", &[], &[], on(&app, Spotideck::devices))
        .rpc(&rpc, "queue", &[], &[], on(&app, Spotideck::queue))
        .rpc(
            &rpc,
            "library_state",
            &["uris"],
            &[],
            on(&app, Spotideck::library_state),
        )
        .rpc(
            &rpc,
            "pin",
            &["action", "value"],
            &[],
            on(&app, Spotideck::pin),
        )
        .rpc(
            &rpc,
            "playlist",
            &["action", "value"],
            &[],
            on(&app, Spotideck::playlist),
        )
        .rpc(&rpc, "timer", &["minutes"], &[], on(&app, Spotideck::timer))
        .rpc(
            &rpc,
            "preferences",
            &["action"],
            &[("value", Value::Null)],
            on(&app, Spotideck::preferences),
        )
        .rpc(
            &rpc,
            "command",
            &["command"],
            &[("value", Value::Null)],
            on(&app, Spotideck::command),
        )
        .rpc(
            &rpc,
            "audio",
            &["action", "value"],
            &[],
            on(&app, Spotideck::audio),
        )
        .rpc(
            &rpc,
            "connect",
            &["client_id"],
            &[],
            on(&app, Spotideck::connect),
        )
        .rpc(
            &rpc,
            "cancel_connect",
            &[],
            &[],
            on(&app, Spotideck::cancel_connect),
        )
        .rpc(
            &rpc,
            "paste_start",
            &[],
            &[],
            on(&app, Spotideck::paste_start),
        )
        .rpc(
            &rpc,
            "paste_cancel",
            &[],
            &[],
            on(&app, Spotideck::paste_cancel),
        )
        .rpc(
            &rpc,
            "disconnect",
            &[],
            &[],
            on(&app, Spotideck::disconnect),
        )
        .rpc(
            &rpc,
            "player",
            &["action"],
            &[("key", Value::Null)],
            on(&app, Spotideck::player),
        )
        .rpc(
            &rpc,
            "updates_check",
            &[],
            &[("channel", json!("stable"))],
            on(&app, Spotideck::updates_check),
        )
        .rpc(
            &rpc,
            "updates_download",
            &["version"],
            &[("channel", json!("stable"))],
            on(&app, Spotideck::updates_download),
        )
        .on_main(move || async move { start.start().await })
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
    let settings = dk::plugin::settings_dir().unwrap_or_default();
    let app = Spotideck::new(plugin_dir, home, settings);
    plugin(app).run()
}
