// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! SpotiDeck - Spotify in the Quick Access Menu: the Web API for the account and its devices, Soloist or Spotify's
//! Flatpak app to play on the handheld, and a balance between Spotify and the other apps.
//!
//! Every RPC answers as SpotiDeck 2.x (Python) did, with the same files, so the account, the player key and the
//! settings carry over without signing in again.

mod app;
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

use std::path::PathBuf;
use std::rc::Rc;

use dk::Error;
use dk::plugin::{Plugin, info};
use dk::rpc::{Boundary, Methods, ok, with};
use serde_json::{Map, Value, json};

use crate::app::Spotideck;
use crate::service::Service;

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
                Ok(updates.download(&crate::py::str_of(&version)).await)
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
    let settings = dk::plugin::settings_dir().unwrap_or_default();
    let app = Spotideck::new(plugin_dir, home, settings);
    plugin(app).run()
}
