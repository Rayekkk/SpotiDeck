// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What the panel gets (`src/types.ts`).

use serde::Serialize;
use serde_json::Number;

use crate::audio;
use crate::calls::{Mode, Source, Start};
use crate::media::{Device, Item, Playback};
use crate::paste::Open;
use crate::router;

/// Everything the panel shows, also beside a refusal (`Snapshot`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub connected: bool,
    pub connecting: bool,
    pub auth_error: Option<String>,
    pub client_id: String,
    pub pasting: Option<Open>,
    pub profile: Option<Profile>,
    pub playback: Option<Playback>,
    pub playback_error: Option<String>,
    pub player: LocalPlayer,
    pub audio: Volumes,
    pub device_selection: Option<ChosenDevice>,
    pub home: String,
    /// Addresses of the pinned collections.
    pub pins: Vec<String>,
    pub sleep_timer: SleepTimer,
    pub search_history: Vec<String>,
    pub needs_reauthorization: bool,
    /// The panel asks again soon.
    pub refreshing: bool,
    pub playback_pending: bool,
    /// Seconds until Spotify is asked again.
    pub retry_after: i64,
}

#[derive(Clone, Serialize)]
pub struct Profile {
    pub id: Option<String>,
    pub name: String,
    pub image: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPlayer {
    #[serde(flatten)]
    pub status: router::Status,
    /// It is being made the playback device after its start.
    pub selecting: bool,
    pub selection_error: Option<String>,
}

#[derive(Serialize)]
pub struct Volumes {
    pub mode: Mode,
    pub balance: i64,
    #[serde(flatten)]
    pub mixer: audio::Status,
}

/// The device the user chose, until Spotify confirms it plays there.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChosenDevice {
    pub device: Device,
    pub pending: bool,
    pub error: Option<String>,
    /// Nothing plays yet: the device gets what is played next.
    pub waiting_for_track: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepTimer {
    pub active: bool,
    pub ends_at: Option<i64>,
    pub remaining: i64,
    pub error: Option<String>,
}

/// An item in a list, with what only that list knows.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listed {
    #[serde(flatten)]
    pub item: Item,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub played_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_uri: Option<String>,
}

impl From<Item> for Listed {
    fn from(item: Item) -> Self {
        Self {
            item,
            saved: None,
            position: None,
            source: None,
            played_at: None,
            editable: None,
            context_uri: None,
        }
    }
}

/// A page of a list. The last four fields are those of an album or a playlist.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    pub items: Vec<Listed>,
    pub next: Option<Start>,
    pub total: Option<Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    /// Spotify does not list this playlist's items; it still plays.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool,
}

/// What a change of a playlist left: its new version, and the new playlist itself.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedPlaylist {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<Item>,
    pub snapshot_id: Option<String>,
}
