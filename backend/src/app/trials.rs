// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Every call of the panel that changes something, when something goes wrong in it.

use tokio::time::{Duration, sleep, timeout};

use super::*;
use crate::audio::tests::{PipeWire, over, stream};
use crate::spotify::tests::{Fake, PANIC, SIGN_IN_PORT, online};
use crate::store::NOT_SAVED;
use crate::store::tests::{BUG, Moment};
use crate::testing::{Scratch, block_local};
use dk::rpc::{Boundary, UNEXPECTED, on};

const LIST: &str = "0123456789abcdefABCDEF";
const SONG: &str = "spotify:track:0123456789abcdefABCDEF";
const ID: &str = "fedcba9876543210fedcba9876543210";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Trouble {
    Refused,
    /// A bug where this answer of Spotify's, or PipeWire, is awaited.
    Panic(usize),
    /// A bug in the middle of saving the settings: before and after the file has changed.
    PanicBeforeSave,
    PanicAfterSave,
    DiskFull,
}

/// A plugin that has started, with a game that plays, and what stands in for Spotify and PipeWire.
struct World {
    app: Rc<Spotideck>,
    service: Rc<Service>,
    fake: Rc<Fake>,
    pipewire: Rc<PipeWire>,
    /// Another program at the sign-in's address.
    other: RefCell<Option<std::net::TcpListener>>,
    dir: Scratch,
}

type Setup = fn(&World);

impl World {
    fn new(change: &Change) -> Self {
        let dir = Scratch::new();
        let (spotify, fake) = online(dir.path(), &change.answers);
        let store = spotify.store.clone();
        let player = Player::new(store.clone(), &dir.path().join("player"));
        let game = stream(10, 100, "Game", 1.0);
        let (mixer, pipewire) = over(store, vec![game]);
        let service = Service::new(spotify, player, Some(mixer), String::new());
        let app = Spotideck::new(PathBuf::new(), PathBuf::new(), PathBuf::new());
        *app.service.borrow_mut() = Some(service.clone());
        app.ready.set();
        let world = Self {
            app,
            service,
            fake,
            pipewire,
            other: RefCell::default(),
            dir,
        };
        (change.before)(&world);
        world
    }

    async fn close(&self) {
        self.service.close().await;
        self.service.spotify.close().await;
    }

    fn save(&self, key: &str, value: Value) {
        self.service.spotify.store.update(&[(key, value)]).unwrap();
    }

    /// Makes the call as the panel does, and waits until what it started has ended.
    async fn call(&self, change: &Change) -> Value {
        let (app, name) = (&self.app, change.name);
        let args = change.args.as_array().unwrap().clone();
        let rpc = Boundary::new(Some(app.ready.clone())).private(true);
        macro_rules! call {
            ($($method:ident)*) => {
                match name {
                    $(stringify!($method) => {
                        let names = vec!["argument"; args.len()];
                        rpc.handler(name, &names, &[], on(app, Spotideck::$method))(args).await
                    })*
                    _ => panic!("{name} is not on trial"),
                }
            };
        }
        let answer = call!(
            pin playlist timer preferences command audio connect cancel_connect paste_start paste_cancel
            disconnect player search library tracks
        );
        let ended = async {
            let state = || self.service.state();
            while state().device_selection.is_some_and(|s| s.pending) || state().player.selecting {
                sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(30), ended)
            .await
            .expect("busy for ever");
        answer.unwrap()
    }

    /// What the call left: the panel's state, the settings in memory and in the file, and the game's volume.
    fn left(&self) -> Vec<String> {
        let mut state = json!(self.service.state());
        let times = [
            ("sleepTimer", "endsAt"),
            ("sleepTimer", "remaining"),
            ("pasting", "expiresAt"),
            ("playback", "updatedAt"),
        ];
        for (group, key) in times {
            if let Some(value) = state[group].get_mut(key) {
                *value = Value::Null;
            }
        }
        if let Some(playback) = state["playback"].as_object_mut() {
            playback.remove("progress");
        }
        let store = &self.service.spotify.store;
        store.save_kept();
        let settings = |store: &Store| {
            let keys = [
                "client_id",
                "access_token",
                "refresh_token",
                "granted_scopes",
                "catalog_account_id",
                "search_history",
                "pinned_collections",
                "audio_mode",
                "audio_balance",
                "audio_other_volume",
                "player_enabled",
                "player_engine",
                "soloist_key",
                "setup_client_id",
            ];
            keys.map(|key| format!("{key}: {}", store.get(key)))
                .join("\n")
        };
        let file = Store::new(&self.dir.path().join("settings")).unwrap();
        assert_eq!(
            settings(store),
            settings(&file),
            "the memory and the file differ"
        );
        vec![
            state.to_string(),
            settings(&file),
            self.pipewire.gain(10).to_string(),
        ]
    }
}

/// A call that changes something.
struct Change {
    name: &'static str,
    args: Value,
    /// What was done before it.
    before: Setup,
    /// What Spotify answers it, in order.
    answers: Vec<(u16, Value)>,
    /// How its message starts when it is refused, what makes it refuse and what takes that away; None: nothing can.
    refused: Option<(&'static str, Setup, Setup)>,
    /// How its message starts on a full disk; None: the call answers as always and nothing is lost.
    disk_full: Option<&'static str>,
}

fn playing(id: &str) -> (u16, Value) {
    let state = json!({"is_playing": true, "progress_ms": 1000, "timestamp": 1,
        "item": {"type": "track", "uri": SONG, "duration_ms": 90000},
        "device": {"id": id, "name": "Device", "is_active": true, "volume_percent": 80}});
    (200, state)
}

fn changes() -> Vec<Change> {
    let spotify: Option<(&str, Setup, Setup)> = Some((
        "Spotify could not complete this request.",
        |w| *w.fake.answers.borrow_mut() = [(500, json!({}))].into(),
        |_| {},
    ));
    let change = |name, args| Change {
        name,
        args,
        before: |_| {},
        answers: vec![],
        refused: None,
        disk_full: None,
    };
    let me = || (200, json!({"id": "me"}));
    let list = || {
        let list =
            json!({"id": LIST, "owner": {"id": "me"}, "snapshot_id": "v1", "items": {"total": 2}});
        (200, list)
    };
    let mixer: Option<(&str, Setup, Setup)> = Some((
        "PipeWire could not change",
        |w| w.pipewire.fail.borrow_mut().extend(1..=50),
        |w| w.pipewire.fail.borrow_mut().clear(),
    ));
    let pinned = json!({"uri": format!("spotify:playlist:{LIST}"), "title": "Mine"});
    vec![
        Change {
            refused: Some((
                "You can pin up to 12",
                |w| {
                    let pin = |n| json!({"uri": format!("spotify:album:{n:022}")});
                    let pins: Vec<Value> = (0..12).map(pin).collect();
                    w.save("pinned_collections", json!(pins));
                },
                |w| w.save("pinned_collections", Value::Null),
            )),
            disk_full: Some(NOT_SAVED),
            ..change("pin", json!(["add", pinned]))
        },
        Change {
            before: |w| {
                let pin = json!([{"uri": format!("spotify:playlist:{LIST}"), "title": "Mine"}]);
                w.save("pinned_collections", pin);
            },
            disk_full: Some(NOT_SAVED),
            ..change("pin", json!(["remove", pinned]))
        },
        Change {
            answers: vec![(201, json!({"id": LIST, "snapshot_id": "v1"}))],
            refused: spotify,
            ..change("playlist", json!(["create", {"name": "Mine"}]))
        },
        Change {
            answers: vec![list(), me(), (201, json!({"snapshot_id": "v2"}))],
            refused: spotify,
            disk_full: Some(NOT_SAVED), // whose account this is; nothing was sent yet
            ..change("playlist", json!(["add", {"id": LIST, "uris": [SONG]}]))
        },
        change("timer", json!([5])),
        Change {
            before: |w| w.save("search_history", json!(["jazz"])),
            disk_full: Some(NOT_SAVED),
            ..change("preferences", json!(["clear_search_history", null]))
        },
        Change {
            answers: vec![playing("phone"), (204, Value::Null)],
            refused: spotify,
            ..change("command", json!(["pause", null]))
        },
        Change {
            answers: vec![(200, Value::Null)],
            refused: spotify,
            ..change("command", json!(["save", SONG]))
        },
        Change {
            answers: vec![
                (200, json!({"devices": [{"id": "tv", "name": "TV"}]})),
                (204, Value::Null),
                playing("tv"),
            ],
            refused: spotify,
            ..change("command", json!(["transfer", "tv"]))
        },
        Change {
            refused: mixer,
            disk_full: Some("Cannot save the audio restoration state."),
            ..change("audio", json!(["other", 40]))
        },
        Change {
            // the other apps are quieter, and nothing plays here
            before: |w| w.save("audio_other_volume", json!(40)),
            disk_full: Some(NOT_SAVED),
            ..change("audio", json!(["mode", "balance"]))
        },
        Change {
            before: |w| w.save("audio_mode", json!("balance")),
            disk_full: Some(NOT_SAVED),
            ..change("audio", json!(["mode", "separate"]))
        },
        Change {
            refused: Some((
                "The sign-in port is busy.",
                |w| *w.other.borrow_mut() = std::net::TcpListener::bind("127.0.0.1:43891").ok(),
                |w| *w.other.borrow_mut() = None,
            )),
            ..change("connect", json!([ID]))
        },
        change("cancel_connect", json!([])),
        change("paste_cancel", json!([])),
        Change {
            before: |w| {
                w.save("search_history", json!(["jazz"]));
                w.save("soloist_key", json!("key"));
            },
            disk_full: Some(NOT_SAVED),
            ..change("disconnect", json!([]))
        },
        Change {
            disk_full: Some(NOT_SAVED),
            ..change("player", json!(["key", "a-soloist-key"]))
        },
        Change {
            disk_full: Some("Could not save the player choice."),
            ..change("player", json!(["engine", "flatpak"]))
        },
        change("player", json!(["stop", null])),
        change("player", json!(["start", null])), // refused always: there is none here
        change("paste_start", json!([])),         // refused always without a private network
        // three that read, and save something on the way
        Change {
            answers: vec![(
                200,
                json!({"tracks": {"items": [], "next": null, "total": 0}}),
            )],
            refused: spotify,
            ..change("search", json!(["jazz", "track", 0]))
        },
        Change {
            answers: vec![
                (
                    200,
                    json!({"items": [{"type": "playlist", "id": LIST, "uri": format!("spotify:playlist:{LIST}")}]}),
                ),
                me(),
            ],
            refused: spotify,
            disk_full: Some(NOT_SAVED),
            ..change("library", json!(["playlists", 0]))
        },
        Change {
            answers: vec![
                list(),
                me(),
                (200, json!({"items": [], "next": null, "total": 0})),
            ],
            disk_full: Some(NOT_SAVED),
            ..change("tracks", json!(["playlist", LIST, 0]))
        },
    ]
}

/// Every call, refused, with a bug in it and on a full disk: the panel reads why, nothing stays busy, the memory agrees
/// with the file, and the same call made again leaves what it leaves when nothing went wrong.
#[test]
fn a_call_that_failed_says_why_and_works_when_made_again() {
    let _port = SIGN_IN_PORT.lock().unwrap_or_else(|e| e.into_inner());
    for change in changes() {
        let (good, works, want) = block_local(async {
            let world = World::new(&change);
            let answer = world.call(&change).await;
            let left = world.left();
            world.close().await;
            (answer["error"].clone(), answer["ok"].clone(), left)
        });
        let answers = change.answers.len();
        let mut troubles: Vec<Trouble> = (0..=answers).map(Trouble::Panic).collect();
        troubles.extend([
            Trouble::PanicBeforeSave,
            Trouble::PanicAfterSave,
            Trouble::DiskFull,
        ]);
        troubles.extend(change.refused.is_some().then_some(Trouble::Refused));
        for trouble in troubles {
            let at = format!("{} {} {trouble:?}", change.name, change.args);
            block_local(async {
                let world = World::new(&change);
                let bug = Rc::new(Cell::new(false));
                match trouble {
                    Trouble::Refused => change.refused.as_ref().unwrap().1(&world),
                    Trouble::Panic(n) if n < answers => {
                        world.fake.answers.borrow_mut()[n].0 = PANIC
                    }
                    Trouble::Panic(_) => {
                        let bug = bug.clone();
                        *world.pipewire.before.borrow_mut() = Some(Box::new(move |_| {
                            bug.set(true);
                            panic!("on trial")
                        }));
                    }
                    Trouble::PanicBeforeSave => BUG.set(Some(Moment::Before)),
                    Trouble::PanicAfterSave => BUG.set(Some(Moment::After)),
                    Trouble::DiskFull => dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC),
                }
                let answer = world.call(&change).await;
                dk::fs::fault::clear();
                let saving = [Trouble::PanicBeforeSave, Trouble::PanicAfterSave].contains(&trouble);
                bug.set(bug.get() || saving && BUG.take().is_none());
                // the answer that confirms the device is awaited after the call
                let later = change.args[0] == "transfer" && trouble == Trouble::Panic(2);
                let asked = matches!(trouble, Trouble::Panic(n) if n < answers);
                let says = match trouble {
                    Trouble::Refused => change.refused.as_ref().map(|r| r.0),
                    Trouble::DiskFull => change.disk_full,
                    _ => (bug.get() || asked && !later).then_some(UNEXPECTED),
                };
                match says {
                    Some(says) => {
                        assert_eq!(answer["ok"], false, "{at}: {answer}");
                        let error = answer["error"].as_str().unwrap();
                        assert!(error.starts_with(says), "{at}: {answer}");
                    }
                    None => assert_eq!(
                        (&answer["ok"], &answer["error"]),
                        (&works, &good),
                        "{at}: {answer}"
                    ),
                }
                let left = world.left(); // the memory and the file agree
                if says.is_none() && !later {
                    assert_eq!(left, want, "{at}");
                    world.close().await;
                    return;
                }

                if trouble == Trouble::Refused {
                    change.refused.as_ref().unwrap().2(&world);
                }
                *world.pipewire.before.borrow_mut() = None;
                *world.fake.answers.borrow_mut() = change.answers.clone().into();
                let again = world.call(&change).await;
                assert_eq!(
                    (&again["ok"], &again["error"]),
                    (&works, &good),
                    "{at}, again: {again}"
                );
                assert_eq!(world.left(), want, "{at}, again");
                world.close().await;
            });
        }
    }
}
