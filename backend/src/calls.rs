// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What the panel's calls ask for, as types (`src/client.ts`). A value of another kind never reaches a method.

use dk::Error;
use dk::args::{Args, BAD_ARGUMENTS};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::media::{Maybe, Playback};
use crate::router::Engine;
use crate::sp::now_ms;

/// Two arguments, what to do and its value, as one enum: `("volume", 40)` is `Control::Volume(40.0)`.
pub struct Named<T> {
    pub name: String,
    pub what: T,
}

impl<T: DeserializeOwned> Args for Named<T> {
    fn fits(count: usize) -> bool {
        count == 2
    }

    fn read(values: Vec<Value>) -> Result<Self, Error> {
        let (name, value): (String, Value) = Args::read(values)?;
        let what = Map::from_iter([(name.clone(), value)]);
        // serde's own text would quote the value, which may be a key
        let what = serde_json::from_value(what.into())
            .map_err(|_| Error::new(BAD_ARGUMENTS, "an unknown action or a wrong value"))?;
        Ok(Self { name, what })
    }
}

/// What the player is told to do.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Control {
    Pause,
    Resume,
    Next,
    Previous,
    Play(Play),
    /// The address of a track or an episode to play next.
    Queue(String),
    Volume(f64),
    /// To this many milliseconds.
    Seek(f64),
    Shuffle(bool),
    Repeat(Repeat),
    /// Keep the item with this address in the library.
    Save(String),
    Unsave(String),
    /// Play on the device with this ID.
    Transfer(String),
}

impl Control {
    /// Whether something else, or on another device, may play after it.
    pub fn changes_music(&self) -> bool {
        matches!(
            self,
            Self::Pause
                | Self::Resume
                | Self::Next
                | Self::Previous
                | Self::Play(_)
                | Self::Transfer(_)
        )
    }

    /// `state` once the player has done this; what plays then is for the player to say.
    pub fn apply(&self, state: &mut Playback) {
        match self {
            Self::Volume(volume) => {
                if let Some(device) = &mut state.device {
                    device.volume = Some((*volume as i64).into());
                }
            }
            Self::Seek(position) => {
                state.progress = (*position as i64).into();
                state.updated_at = now_ms();
            }
            Self::Shuffle(on) => state.shuffle = *on,
            Self::Repeat(mode) => state.repeat = mode.name().into(),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    Off,
    /// The album or playlist from its start again.
    Context,
    Track,
}

impl Repeat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Context => "context",
            Self::Track => "track",
        }
    }
}

/// An item to play: alone, or from its place in an album, a playlist, Liked Songs or a list of tracks.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Play {
    pub uri: String,
    pub context_uri: Option<String>,
    pub source: Option<Source>,
    pub position: Option<i64>,
    pub uris: Option<Vec<String>>,
    pub position_ms: Option<i64>,
}

impl Play {
    /// The address, when nothing else is asked for.
    pub fn alone(&self) -> Option<&str> {
        let more = self.context_uri.is_some()
            || self.source.is_some()
            || self.position.is_some()
            || self.uris.is_some()
            || self.position_ms.is_some();
        (!more).then_some(&self.uri)
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Liked,
}

/// How Spotify and the other apps share the volume.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Separate,
    Balance,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Audio {
    Mode(Mode),
    /// The other apps' volume.
    Other(i64),
    /// From only the other apps (0) to only Spotify (100).
    Balance(i64),
}

/// No `Debug`: it may hold the key.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayerAction {
    Install,
    Start,
    Stop,
    Update,
    Open,
    Key(String),
    Engine(Engine),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PinChange {
    Add(Pinned),
    Remove(Pinned),
}

/// A collection to pin, as the panel shows it or as it was saved.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Pinned {
    pub uri: Maybe<String>,
    pub title: Maybe<String>,
    pub subtitle: Maybe<String>,
    pub image: Maybe<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", rename_all_fields = "camelCase")]
pub enum PlaylistChange {
    Create {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        public: bool,
    },
    Add {
        id: String,
        uris: Vec<String>,
    },
    /// `snapshot_id` is the version of the playlist the panel shows, here and below.
    Remove {
        id: String,
        uri: String,
        position: i64,
        snapshot_id: String,
    },
    Reorder {
        id: String,
        position: i64,
        insert_before: i64,
        snapshot_id: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    ClearSearchHistory,
}

impl Preference {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ClearSearchHistory => "clear_search_history",
        }
    }
}

/// A part of the library.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Playlists,
    Albums,
    Liked,
    Artists,
    Shows,
    Episodes,
    Recent,
    TopTracks,
    TopArtists,
    Pinned,
}

/// Where a page of a list starts: at a number, or after what a list without numbers ended with.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Start {
    At(i64),
    After(String),
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// The arguments of a call, in the form the panel sends them.
    pub fn read<A: Args>(args: Value) -> Result<A, Error> {
        A::read(args.as_array().expect("a list").clone())
    }

    pub fn control(command: &str, value: Value) -> Result<Control, Error> {
        read::<Named<Control>>(json!([command, value])).map(|command| command.what)
    }

    #[test]
    fn an_unknown_action_or_value_is_no_call() {
        for (command, value) in [
            ("eject", Value::Null),
            ("shuffle", json!("yes")),
            ("shuffle", Value::Null),
            ("repeat", json!("all")),
            ("volume", json!("40")),
            ("volume", json!(true)),
            ("play", json!(SONG)),
            ("play", json!({"uri": SONG, "source": "albums"})),
            ("play", json!({"uri": SONG, "position": 1.5})),
        ] {
            let refused = control(command, value.clone()).err();
            let refused = refused.unwrap_or_else(|| panic!("{command} {value}"));
            assert_eq!(refused.name(), BAD_ARGUMENTS);
            assert!(!refused.message().contains(&value.to_string()));
        }
        assert!(read::<Named<PlayerAction>>(json!(["key", 12345678])).is_err());
        assert!(read::<Named<Audio>>(json!(["mode", "loud"])).is_err());
        assert!(read::<Named<Audio>>(json!(["balance", 40.5])).is_err());
        assert!(read::<Named<PinChange>>(json!(["toggle", {}])).is_err());
        assert!(read::<(Section, Start)>(json!(["everything", 0])).is_err());
        assert!(read::<(Section, Start)>(json!(["liked", true])).is_err());
    }

    const SONG: &str = "spotify:track:0123456789abcdefABCDEF";

    /// The calls of src/ as they are made there.
    #[test]
    fn what_the_panel_sends_is_understood() {
        let alone = |play: Value| match control("play", play).unwrap() {
            Control::Play(play) => play.alone().is_some(),
            _ => false,
        };
        assert!(alone(json!({ "uri": SONG })));
        assert!(!alone(
            json!({"uri": SONG, "source": "liked", "position": 4})
        ));
        assert!(!alone(
            json!({"uri": SONG, "contextUri": "spotify:album:x", "position": 0, "positionMs": 9})
        ));
        for command in ["pause", "resume", "next", "previous"] {
            assert!(control(command, Value::Null).unwrap().changes_music());
        }
        assert!(matches!(
            control("volume", json!(40)),
            Ok(Control::Volume(40.0))
        ));
        assert!(matches!(
            control("repeat", json!("context")),
            Ok(Control::Repeat(Repeat::Context))
        ));
        let start: (Section, Start) = read(json!(["recent", "1700000000000"])).unwrap();
        assert_eq!(
            start,
            (Section::Recent, Start::After("1700000000000".into()))
        );
        for change in [
            json!(["create", {"name": "Mine"}]),
            json!(["add", {"id": "a", "uris": [SONG]}]),
            json!(["remove", {"id": "a", "uri": SONG, "position": 0, "snapshotId": "v1"}]),
            json!(["reorder", {"id": "a", "position": 0, "insertBefore": 2, "snapshotId": "v1"}]),
        ] {
            assert!(
                read::<Named<PlaylistChange>>(change.clone()).is_ok(),
                "{change}"
            );
        }
        for action in ["install", "start", "stop", "update", "open"] {
            assert!(
                read::<Named<PlayerAction>>(json!([action, null])).is_ok(),
                "{action}"
            );
        }
    }
}
