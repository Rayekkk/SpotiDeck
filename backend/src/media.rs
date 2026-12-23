// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's objects: as the Web API and the local player send them, read field by field, and as the panel shows them.

use std::collections::BTreeMap;
use std::ops::Deref;

use dk::Error;
use serde::de::{DeserializeOwned, Deserializer, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

use crate::calls::Start;
use crate::router::Engine;
use crate::sp::{now_ms, spe};

/// The names of `Kind`, in its order.
pub const KINDS: &[&str] = &["track", "album", "playlist", "artist", "show", "episode"];
pub const LOCAL_DEVICE: &str = "local:soloist";

/// A field that Spotify may leave out, send as null or, one day, in another shape: None then, so that it never costs
/// the rest of the answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Maybe<T>(pub Option<T>);

/// A list whose odd entries are None: they keep their place, which counts as a position in the list.
pub type List<T> = Maybe<Vec<Maybe<T>>>;

impl<T> Default for Maybe<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Deref for Maybe<T> {
    type Target = Option<T>;

    fn deref(&self) -> &Option<T> {
        &self.0
    }
}

impl<T: DeserializeOwned> Maybe<T> {
    pub fn read(data: Value) -> Self {
        Self(serde_json::from_value(data).ok())
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Maybe<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::read)
    }
}

impl Maybe<String> {
    /// The text, None also when it is empty: Spotify sends "" for what a local file or a removed item lacks.
    pub fn text(&self) -> Option<&str> {
        self.as_deref().filter(|text| !text.is_empty())
    }
}

impl<T> List<T> {
    /// The entries that could be read.
    pub fn each(&self) -> impl Iterator<Item = &T> {
        self.iter().flatten().filter_map(|entry| entry.as_ref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Track,
    Album,
    Playlist,
    Artist,
    Show,
    Episode,
}

impl Kind {
    pub fn name(self) -> &'static str {
        KINDS[self as usize]
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Image {
    url: Maybe<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Named {
    name: Maybe<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Album {
    images: List<Image>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Owner {
    pub id: Maybe<String>,
    display_name: Maybe<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Count {
    total: Maybe<Number>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct ResumePoint {
    fully_played: Maybe<bool>,
    resume_position_ms: Maybe<Number>,
}

/// A track, album, playlist, artist, show or episode of the Web API; each kind has its own part of these fields.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Object {
    #[serde(rename = "type")]
    pub kind: Maybe<Kind>,
    pub id: Maybe<String>,
    pub uri: Maybe<String>,
    name: Maybe<String>,
    images: List<Image>,
    artists: List<Named>,
    album: Maybe<Album>,
    show: Maybe<Named>,
    publisher: Maybe<String>,
    pub owner: Maybe<Owner>,
    /// How many items a playlist has; some answers still call them `tracks`.
    items: Maybe<Count>,
    tracks: Maybe<Count>,
    total_episodes: Maybe<Number>,
    duration_ms: Maybe<Number>,
    explicit: Maybe<bool>,
    is_playable: Maybe<bool>,
    is_local: Maybe<bool>,
    resume_point: Maybe<ResumePoint>,
    pub snapshot_id: Maybe<String>,
    pub collaborative: Maybe<bool>,
}

/// A media item as the panel shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub uri: String,
    pub kind: Kind,
    pub title: String,
    pub subtitle: String,
    pub image: Option<String>,
    pub duration: Number,
    pub total: Option<Number>,
    pub explicit: bool,
    pub playable: bool,
    #[serde(flatten)]
    pub details: Option<Details>,
}

/// What only one kind of item has.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum Details {
    Episode {
        resume_position: Number,
        fully_played: bool,
    },
    Playlist {
        snapshot_id: Option<String>,
        owner_id: Option<String>,
        collaborative: bool,
    },
}

/// The title of an item that has none.
const UNTITLED: &str = "Unavailable item";

impl Item {
    /// Whether both are the same music. Spotify may give one recording two addresses (another release of it), with
    /// other albums and lengths: then the kind, the title and the artists tell.
    pub fn same_music(&self, other: &Self) -> bool {
        let same_address = !self.uri.is_empty() && self.uri == other.uri;
        let names = |item: &Self| (item.kind, item.title.clone(), item.subtitle.clone());
        same_address || self.title != UNTITLED && names(self) == names(other)
    }

    /// What the Flatpak app says it plays, made from the Web API's form so that both look the same.
    pub fn playing(
        uri: &str,
        title: &Maybe<String>,
        artists: &List<String>,
        cover: Maybe<String>,
        duration: f64,
    ) -> Option<Self> {
        let named = |name: &String| Named {
            name: Maybe(Some(name.clone())),
        };
        let artists = artists.each().map(|name| Maybe(Some(named(name))));
        let images = Maybe(Some(vec![Maybe(Some(Image { url: cover }))]));
        let mut address = uri.split(':').skip(1).map(str::to_owned);
        Object {
            kind: Maybe::read(address.next().into()),
            id: Maybe(address.next()),
            uri: Maybe(Some(uri.to_owned())),
            name: Maybe(Some(title.text().unwrap_or("Spotify").to_owned())),
            artists: Maybe(Some(artists.collect())),
            images: images.clone(),
            album: Maybe(Some(Album { images })),
            duration_ms: Maybe(Number::from_f64(duration)),
            ..Object::default()
        }
        .item()
    }
}

/// The first https image.
pub fn image(images: &List<Image>) -> Option<String> {
    let mut urls = images.each().filter_map(|image| image.url.as_ref());
    urls.find(|url| url.starts_with("https://")).cloned()
}

impl Object {
    pub fn count(&self) -> Option<&Number> {
        let places = [&self.items, &self.tracks];
        places.into_iter().find_map(|c| c.as_ref()?.total.as_ref())
    }

    /// The item for the panel, or None for a kind it does not show (also an entry Spotify left empty).
    pub fn item(&self) -> Option<Item> {
        let kind = (*self.kind)?;
        let or = |text: Option<&str>, other: &str| text.unwrap_or(other).to_owned();
        let resume = self.resume_point.as_ref();
        let owner = self.owner.as_ref();
        let show = self.show.as_ref();
        let subtitle = match kind {
            Kind::Track | Kind::Album => {
                let names = self.artists.each();
                let names: Vec<&str> = names.map(|a| a.name.text().unwrap_or("")).collect();
                names.join(", ")
            }
            Kind::Playlist => format!(
                "Playlist · {}",
                or(owner.and_then(|o| o.display_name.text()), "Spotify")
            ),
            Kind::Artist => "Artist".into(),
            Kind::Show => or(self.publisher.text(), "Podcast"),
            Kind::Episode => or(show.and_then(|s| s.name.text()), "Podcast episode"),
        };
        let details = match kind {
            Kind::Episode => {
                let fully_played = resume.is_some_and(|r| r.fully_played.unwrap_or(false));
                let position = resume.filter(|_| !fully_played);
                let position = position.and_then(|r| r.resume_position_ms.clone().0);
                Some(Details::Episode {
                    resume_position: position.unwrap_or(0.into()),
                    fully_played,
                })
            }
            Kind::Playlist => Some(Details::Playlist {
                snapshot_id: self.snapshot_id.clone().0,
                owner_id: owner.and_then(|o| o.id.clone().0),
                collaborative: self.collaborative.unwrap_or(false),
            }),
            _ => None,
        };
        Some(Item {
            id: or(self.id.text(), ""),
            uri: or(self.uri.text(), ""),
            kind,
            title: or(self.name.text(), UNTITLED),
            subtitle,
            image: match kind {
                Kind::Track => self.album.as_ref().and_then(|album| image(&album.images)),
                _ => image(&self.images),
            },
            duration: self.duration_ms.clone().0.unwrap_or(0.into()),
            total: match kind {
                Kind::Show => self.total_episodes.clone().0,
                _ => self.count().cloned(),
            },
            explicit: self.explicit.unwrap_or(false),
            playable: self.uri.text().is_some()
                && self.is_playable.unwrap_or(true)
                && !self.is_local.unwrap_or(false),
            details,
        })
    }
}

/// A place in a list that the panel asks for.
pub fn offset_value(offset: i64) -> Result<i64, Error> {
    match offset {
        0..=100_000 => Ok(offset),
        _ => Err(spe("Invalid page number.")),
    }
}

/// The Spotify ID the panel asks for.
pub fn item_id(id: &str) -> Result<String, Error> {
    match crate::sp::is_spotify_id(id) {
        true => Ok(id.to_owned()),
        false => Err(spe("Invalid Spotify item.")),
    }
}

/// The address of an item of one of `kinds`.
pub fn uri_value(uri: &str, kinds: &[&str]) -> Result<String, Error> {
    if let Some(rest) = uri.strip_prefix("spotify:")
        && let Some((kind, id)) = rest.split_once(':')
        && kinds.contains(&kind)
        && crate::sp::is_spotify_id(id)
    {
        return Ok(uri.to_owned());
    }
    Err(spe("This Spotify item cannot be played here."))
}

/// Where the next page of a list without offsets starts: an artist's ID or a time, None for the first page.
pub fn cursor_value(start: &Start, artist: bool) -> Result<Option<String>, Error> {
    match start {
        Start::At(0) => Ok(None),
        Start::After(id) if artist => item_id(id).map(Some),
        Start::After(time) if crate::sp::full_match(time, 1, 16, |b| b.is_ascii_digit()) => {
            Ok(Some(time.clone()))
        }
        _ if artist => Err(spe("Invalid Spotify item.")),
        _ => Err(spe("Invalid history cursor.")),
    }
}

/// A Spotify Connect device as the Web API lists it.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct ConnectDevice {
    id: Maybe<String>,
    name: Maybe<String>,
    #[serde(rename = "type")]
    kind: Maybe<String>,
    is_active: Maybe<bool>,
    is_restricted: Maybe<bool>,
    volume_percent: Maybe<Number>,
    supports_volume: Maybe<bool>,
}

/// A device as the panel shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub active: bool,
    pub restricted: bool,
    pub volume: Option<Number>,
    pub supports_volume: bool,
}

impl ConnectDevice {
    /// The device for the panel; one without an ID cannot be chosen or controlled, so there is none.
    pub fn device(&self) -> Option<Device> {
        let or = |text: &Maybe<String>, other: &str| text.clone().0.unwrap_or(other.to_owned());
        Some(Device {
            id: self.id.text()?.to_owned(),
            name: or(&self.name, "Spotify device"),
            kind: or(&self.kind, "Device"),
            active: self.is_active.unwrap_or(false),
            restricted: self.is_restricted.unwrap_or(false),
            volume: self.volume_percent.clone().0,
            supports_volume: self
                .supports_volume
                .unwrap_or(self.volume_percent.is_some()),
        })
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Context {
    uri: Maybe<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Actions {
    disallows: Maybe<BTreeMap<String, Maybe<bool>>>,
}

/// `GET /me/player`.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct PlayerState {
    item: Maybe<Object>,
    is_playing: Maybe<bool>,
    progress_ms: Maybe<Number>,
    shuffle_state: Maybe<bool>,
    repeat_state: Maybe<String>,
    device: Maybe<ConnectDevice>,
    context: Maybe<Context>,
    actions: Maybe<Actions>,
    timestamp: Maybe<Number>,
}

/// What plays, as the panel shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Playback {
    pub track: Option<Item>,
    pub playing: bool,
    pub progress: Number,
    pub shuffle: bool,
    pub repeat: String,
    pub device: Option<Device>,
    pub context_uri: Option<String>,
    pub disallows: BTreeMap<String, bool>,
    pub source_timestamp: Option<Number>,
    pub updated_at: i64,
    /// None for a Connect device that Spotify names.
    #[serde(flatten)]
    pub origin: Option<Origin>,
}

/// Whose state it is, when it is not the account's own. `revision` is the local player's count of its changes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum Origin {
    Soloist {
        revision: i64,
    },
    Flatpak {
        revision: i64,
    },
    /// A device chosen while nothing plays.
    Selection,
}

impl Playback {
    /// Nothing yet, on a device chosen for what plays next.
    pub fn chosen(device: &Device) -> Self {
        Self {
            device: Some(Device {
                active: false,
                ..device.clone()
            }),
            origin: Some(Origin::Selection),
            ..PlayerState::default().playback()
        }
    }

    /// The local player's own count of changes, None when the music does not play on this handheld.
    pub fn revision(&self) -> Option<i64> {
        match self.origin? {
            Origin::Soloist { revision } | Origin::Flatpak { revision } => Some(revision),
            Origin::Selection => None,
        }
    }

    /// Whether it only shows the device chosen for what plays next.
    pub fn is_choice(&self) -> bool {
        self.origin == Some(Origin::Selection)
    }

    /// Whether Spotify plays on this handheld (Soloist or Flatpak): the only music the balance may change.
    pub fn plays_here(&self) -> bool {
        self.revision().is_some()
    }

    pub fn device_id(&self) -> Option<&str> {
        self.device.as_ref().map(|device| &*device.id)
    }

    pub fn uri(&self) -> Option<&str> {
        self.track.as_ref().map(|track| &*track.uri)
    }

    /// How far the music is at `now`, at most at its end.
    pub fn progress_at(&self, now: i64) -> Number {
        let passed = match self.playing {
            true => now.saturating_sub(self.updated_at).max(0),
            false => 0,
        };
        let progress = match self.progress.as_i64() {
            Some(ms) => ms.saturating_add(passed).into(),
            None => {
                let ms = self.progress.as_f64().unwrap_or(0.0) + passed as f64;
                Number::from_f64(ms).unwrap_or(0.into())
            }
        };
        let end = self.track.as_ref().map(|track| &track.duration);
        let past = |end: &&Number| end.as_f64() != Some(0.0) && end.as_f64() < progress.as_f64();
        end.filter(past).cloned().unwrap_or(progress)
    }
}

impl PlayerState {
    pub fn playback(&self) -> Playback {
        let actions = self.actions.as_ref();
        let disallows = actions.and_then(|a| a.disallows.as_ref()).into_iter();
        let disallows = disallows
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), (**v)?)));
        Playback {
            track: self.item.as_ref().and_then(Object::item),
            playing: self.is_playing.unwrap_or(false),
            progress: self.progress_ms.clone().0.unwrap_or(0.into()),
            shuffle: self.shuffle_state.unwrap_or(false),
            repeat: self.repeat_state.clone().0.unwrap_or("off".into()),
            device: self.device.as_ref().and_then(ConnectDevice::device),
            context_uri: self.context.as_ref().and_then(|c| c.uri.clone().0),
            disallows: disallows.collect(),
            source_timestamp: self.timestamp.clone().0,
            updated_at: now_ms(),
            origin: None,
        }
    }
}

/// An item as Soloist describes it.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Entity {
    entity_type: Maybe<Kind>,
    uri: Maybe<String>,
    decorations: Maybe<Decorations>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Decorations {
    identity: Maybe<Named>,
    playback: Maybe<EntityPlayback>,
    visual_identity: Maybe<VisualIdentity>,
    creators: List<Related>,
    /// The track's album or the episode's show.
    parent: Maybe<Box<Related>>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct EntityPlayback {
    duration_ms: Maybe<Number>,
    content_ratings: List<String>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct VisualIdentity {
    cover: List<Image>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Related {
    entity: Maybe<Entity>,
}

impl Related {
    fn decorations(&self) -> Option<&Decorations> {
        self.entity.as_ref()?.decorations.as_ref()
    }
}

impl Decorations {
    fn cover(&self) -> List<Image> {
        let visual = self.visual_identity.as_ref();
        visual.map(|v| v.cover.clone()).unwrap_or_default()
    }
}

impl Entity {
    /// The item for the panel, made from the Web API's form so that both look the same.
    pub fn item(&self) -> Option<Item> {
        let own = self.decorations.clone().0.unwrap_or_default();
        let parent = own.parent.as_ref().and_then(|p| p.decorations());
        let playback = own.playback.clone().0.unwrap_or_default();
        let named = |d: &Decorations| d.identity.clone().0.unwrap_or_default();
        let creators = own.creators.each().map(|creator| {
            let decorations = creator.decorations();
            Maybe(Some(decorations.map(named).unwrap_or_default()))
        });
        let cover = own.cover();
        let album = match cover.as_ref().is_some_and(|c| !c.is_empty()) {
            true => cover.clone(),
            false => parent.map(Decorations::cover).unwrap_or_default(),
        };
        let id = self.uri.as_ref().and_then(|uri| uri.rsplit(':').next());
        Object {
            kind: self.entity_type.clone(),
            id: Maybe(id.map(str::to_owned)),
            uri: self.uri.clone(),
            name: named(&own).name,
            duration_ms: playback.duration_ms,
            explicit: Maybe(Some(
                playback.content_ratings.each().any(|r| r == "explicit"),
            )),
            artists: Maybe(Some(creators.collect())),
            images: cover,
            album: Maybe(Some(Album { images: album })),
            show: Maybe(parent.map(named)),
            ..Object::default()
        }
        .item()
    }
}

/// Where the player was at `timestamp_ms`, and how fast it moves on from there.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Position {
    pub position_ms: Maybe<f64>,
    pub timestamp_ms: Maybe<f64>,
    pub speed: Maybe<f64>,
}

impl Position {
    pub fn now(position_ms: f64, speed: f64) -> Self {
        Self {
            position_ms: Maybe(Some(position_ms)),
            timestamp_ms: Maybe(Some(now_ms() as f64)),
            speed: Maybe(Some(speed)),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct PlayOptions {
    pub shuffle: Maybe<bool>,
    pub repeat: Maybe<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Playing,
    Buffering,
    #[serde(other)]
    Stopped,
}

/// The local player's state: Soloist's `playback_state`, or the same made of the Flatpak app's MPRIS properties. The
/// last four fields are added by `snapshot()` of soloist.rs and `convert_state` of flatpak.rs.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct LocalState {
    pub is_active: Maybe<bool>,
    #[serde(deserialize_with = "item_of_entity")]
    pub item: Option<Item>,
    pub status: Maybe<Status>,
    pub volume: Maybe<Number>,
    pub position: Maybe<Position>,
    pub options: Maybe<PlayOptions>,
    /// Without this list every action is allowed.
    pub available_actions: Maybe<BTreeMap<String, IgnoredAny>>,
    pub context: Maybe<Context>,
    #[serde(skip)]
    pub device_name: String,
    #[serde(skip)]
    pub source: Engine,
    #[serde(skip)]
    pub received_at: i64,
    #[serde(skip)]
    pub revision: i64,
}

fn item_of_entity<'de, D: Deserializer<'de>>(entity: D) -> Result<Option<Item>, D::Error> {
    let entity = Maybe::<Entity>::deserialize(entity)?;
    Ok(entity.as_ref().and_then(Entity::item))
}

/// An entry of Soloist's queue.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Upcoming {
    pub item: Maybe<Entity>,
}

/// What Spotify calls each action it disallows, and what the local player calls it when it is available.
const ACTIONS: [(&str, &str); 8] = [
    ("pausing", "pause"),
    ("resuming", "play"),
    ("seeking", "seek"),
    ("skipping_next", "skip_next"),
    ("skipping_prev", "skip_prev"),
    ("toggling_shuffle", "shuffle"),
    ("toggling_repeat_context", "set_repeat"),
    ("toggling_repeat_track", "set_repeat"),
];

impl LocalState {
    pub fn playing(&self) -> bool {
        *self.status == Some(Status::Playing)
    }

    pub fn playback(&self, device_id: &str) -> Playback {
        let options = self.options.clone().0.unwrap_or_default();
        let position = self.position.as_ref().and_then(|p| *p.position_ms);
        let disallows = self.available_actions.as_ref().map(|available| {
            let missing = ACTIONS.iter().filter(|(_, a)| !available.contains_key(*a));
            missing
                .map(|(name, _)| ((*name).to_owned(), true))
                .collect()
        });
        Playback {
            track: self.item.clone(),
            playing: self.playing(),
            progress: (position.unwrap_or(0.0) as i64).into(),
            shuffle: options.shuffle.unwrap_or(false),
            repeat: options.repeat.0.unwrap_or("off".into()),
            device: Some(Device {
                id: device_id.to_owned(),
                name: match self.device_name.is_empty() {
                    true => "SpotiDeck".into(),
                    false => self.device_name.clone(),
                },
                kind: "Computer".into(),
                active: true,
                restricted: false,
                volume: self.volume.clone().0,
                supports_volume: self.volume.is_some(),
            }),
            context_uri: self.context.as_ref().and_then(|c| c.uri.clone().0),
            disallows: disallows.unwrap_or_default(),
            source_timestamp: Some(self.received_at.into()),
            updated_at: now_ms(),
            origin: Some(match self.source {
                Engine::Soloist => Origin::Soloist {
                    revision: self.revision,
                },
                Engine::Flatpak => Origin::Flatpak {
                    revision: self.revision,
                },
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sp::tests::{any_json, generated, odd};
    use proptest::prelude::*;
    use serde_json::json;

    /// The item of a Web API object as the panel gets it, null for none.
    fn shown(data: Value) -> Value {
        json!(Maybe::<Object>::read(data).as_ref().and_then(Object::item))
    }

    #[test]
    fn each_kind_of_item_is_shown_with_its_own_facts() {
        let track = json!({"type": "track", "id": "a", "uri": "spotify:track:a", "name": "T",
                           "artists": [{"name": "X"}, {"name": "Y"}],
                           "album": {"images": [{"url": "http://no"}, {"url": "https://yes"}]},
                           "images": [{"url": "https://not-the-album"}],
                           "duration_ms": 1000, "explicit": true, "is_playable": true, "popularity": 5});
        assert_eq!(
            shown(track),
            json!({"id": "a", "uri": "spotify:track:a", "kind": "track", "title": "T", "subtitle": "X, Y",
                   "image": "https://yes", "duration": 1000, "total": null, "explicit": true, "playable": true})
        );
        let playlist = json!({"type": "playlist", "id": "p", "uri": "spotify:playlist:p", "name": "P",
                              "images": [{"url": "https://p", "height": null}], "snapshot_id": "v", "collaborative": true,
                              "owner": {"id": "me", "display_name": null}, "items": {"total": 3}, "tracks": {"total": 9}});
        assert_eq!(
            shown(playlist),
            json!({"id": "p", "uri": "spotify:playlist:p", "kind": "playlist", "title": "P",
                   "subtitle": "Playlist · Spotify", "image": "https://p", "duration": 0, "total": 3, "explicit": false,
                   "playable": true, "snapshotId": "v", "ownerId": "me", "collaborative": true})
        );
        let old = shown(json!({"type": "playlist", "tracks": {"total": 9}, "items": null}));
        assert_eq!(
            (&old["total"], &old["snapshotId"]),
            (&json!(9), &json!(null))
        );
        let show =
            shown(json!({"type": "show", "publisher": "P", "total_episodes": 4, "name": "S"}));
        assert_eq!(
            (&show["subtitle"], &show["total"]),
            (&json!("P"), &json!(4))
        );
        assert_eq!(shown(json!({"type": "artist"}))["subtitle"], "Artist");
        assert_eq!(shown(json!({"type": "user", "name": "U"})), Value::Null);
        assert_eq!(shown(Value::Null), Value::Null);
    }

    #[test]
    fn an_episode_goes_on_where_it_stopped_unless_it_was_heard_whole() {
        for (point, position, played) in [
            (
                json!({"fully_played": false, "resume_position_ms": 5}),
                5,
                false,
            ),
            (
                json!({"fully_played": true, "resume_position_ms": 5}),
                0,
                true,
            ),
            (
                json!({"fully_played": null, "resume_position_ms": null}),
                0,
                false,
            ),
            (json!(null), 0, false),
        ] {
            let episode =
                shown(json!({"type": "episode", "resume_point": point, "show": {"name": "S"}}));
            assert_eq!(episode["subtitle"], "S");
            assert_eq!(episode["resumePosition"], json!(position), "{point}");
            assert_eq!(episode["fullyPlayed"], json!(played), "{point}");
        }
    }

    #[test]
    fn local_files_and_unavailable_tracks_are_listed_but_cannot_play() {
        // as Spotify lists a file from the user's own disk in a playlist
        let local = json!({"type": "track", "id": null, "uri": "spotify:local:A:B:Song:200", "name": "Song",
                           "artists": [{"id": null, "name": "A", "type": "artist", "uri": null}], "is_local": true,
                           "album": {"id": null, "images": [], "name": "B"}, "duration_ms": 200000, "explicit": false});
        let item = shown(local);
        assert_eq!(
            (&item["id"], &item["playable"]),
            (&json!(""), &json!(false))
        );
        assert_eq!(
            (&item["title"], &item["subtitle"]),
            (&json!("Song"), &json!("A"))
        );
        let gone = shown(
            json!({"type": "track", "uri": "spotify:track:a", "name": "", "is_playable": false}),
        );
        assert_eq!(
            (&gone["title"], &gone["playable"]),
            (&json!("Unavailable item"), &json!(false))
        );
        let no_address = shown(json!({"type": "track", "uri": null, "is_playable": true}));
        assert_eq!(
            (&no_address["uri"], &no_address["playable"]),
            (&json!(""), &json!(false))
        );
        let unknown =
            shown(json!({"type": "track", "uri": "spotify:track:a", "is_playable": null}));
        assert_eq!(unknown["playable"], true);
    }

    #[test]
    fn a_field_of_another_shape_is_left_out_alone() {
        let item = shown(
            json!({"type": "track", "uri": "spotify:track:a", "name": ["T"], "explicit": 1, "album": "A",
                   "artists": ["odd", {"name": 3}, null, {"name": "X"}], "duration_ms": 1000.5}),
        );
        assert_eq!(
            item,
            json!({"id": "", "uri": "spotify:track:a", "kind": "track", "title": "Unavailable item",
                   "subtitle": ", X", "image": null, "duration": 1000.5, "total": null, "explicit": false,
                   "playable": true})
        );
    }

    #[test]
    fn only_whole_values_are_taken_from_the_panel() {
        assert_eq!(
            offset_value(-1).unwrap_err().message(),
            "Invalid page number."
        );
        assert_eq!(offset_value(30).unwrap(), 30);
        assert!(uri_value("spotify:track:0123456789abcdefABCDEF", KINDS).is_ok());
        assert!(uri_value("spotify:user:0123456789abcdefABCDEF", KINDS).is_err());
        assert_eq!(cursor_value(&Start::At(0), true).unwrap(), None);
        assert!(cursor_value(&Start::At(1), false).is_err());
        let after = |text: &str| cursor_value(&Start::After(text.into()), false);
        assert_eq!(after("17").unwrap(), Some("17".into()));
        assert!(after("").is_err() && after("x").is_err());
        let id = "0123456789abcdefABCDEF";
        let artist = |start| cursor_value(&start, true).map_err(|e| e.message().to_owned());
        assert_eq!(artist(Start::After(id.into())), Ok(Some(id.into())));
        assert_eq!(artist(Start::At(1)), Err("Invalid Spotify item.".into()));
        let history = cursor_value(&Start::At(1), false).unwrap_err();
        assert_eq!(history.message(), "Invalid history cursor.");
    }

    #[test]
    fn what_the_flatpak_app_plays_looks_like_spotifys() {
        let item = |uri: &str, title: Value| {
            let cover = Maybe(Some("https://cover".to_owned()));
            let artists = List::read(json!(["A", "B"]));
            json!(Item::playing(
                uri,
                &Maybe::read(title),
                &artists,
                cover,
                9.0
            ))
        };
        assert_eq!(
            item("spotify:track:abc", json!("T")),
            json!({"id": "abc", "uri": "spotify:track:abc", "kind": "track", "title": "T", "subtitle": "A, B",
                   "image": "https://cover", "duration": 9.0, "total": null, "explicit": false, "playable": true})
        );
        let episode = item("spotify:episode:abc", Value::Null);
        assert_eq!(
            [&episode["kind"], &episode["title"], &episode["image"]],
            ["episode", "Spotify", "https://cover"]
        );
        assert_eq!(item("spotify:ad:abc", json!("Ad")), Value::Null);
    }

    #[test]
    fn a_chosen_device_waits_for_what_plays_next() {
        let state = json!({"item": {"type": "track", "uri": "spotify:track:a"},
                           "device": {"id": "d", "name": "D", "is_active": true}});
        let playing = Maybe::<PlayerState>::read(state).0.unwrap().playback();
        assert_eq!(
            (playing.device_id(), playing.uri()),
            (Some("d"), Some("spotify:track:a"))
        );
        assert!(!playing.is_choice());

        let device = playing.device.unwrap();
        let chosen = Playback::chosen(&device);
        assert!(chosen.is_choice() && !chosen.plays_here());
        assert_eq!((chosen.device_id(), chosen.uri()), (Some("d"), None));
        let waiting = Device {
            active: false,
            ..device
        };
        assert_eq!(chosen.device, Some(waiting));
    }

    #[test]
    fn the_progress_moves_on_while_it_plays_and_ends_with_the_track() {
        for (playing, progress, duration, passed, expected) in [
            (true, json!(100), 1000, 50, 150.0),
            (true, json!(100.5), 1000, 50, 150.5),
            (false, json!(100), 1000, 50, 100.0),
            (true, json!(100), 1000, -50, 100.0), // the clock was set back
            (true, json!(100), 1000, 5000, 1000.0),
            (true, json!(100), 0, 5000, 5100.0), // an unknown length
        ] {
            let state = json!({"item": {"type": "track", "duration_ms": duration}, "is_playing": playing,
                               "progress_ms": progress});
            let state = Maybe::<PlayerState>::read(state).0.unwrap().playback();
            let now = state.progress_at(state.updated_at + passed);
            assert_eq!(
                now.as_f64(),
                Some(expected),
                "{progress} of {duration}, {passed} later"
            );
        }
    }

    #[test]
    fn what_plays_is_read_with_its_device() {
        let state = |data: Value| json!(Maybe::<PlayerState>::read(data).0.unwrap().playback());
        let mut playing = state(json!({
            "item": {"type": "track", "uri": "spotify:track:a", "name": "T"}, "is_playing": true, "progress_ms": 5,
            "shuffle_state": true, "repeat_state": "context", "context": {"uri": "spotify:album:a"}, "timestamp": 1,
            "device": {"id": "d", "name": "D", "type": "Speaker", "is_active": true, "is_restricted": false,
                       "volume_percent": null},
            "actions": {"disallows": {"seeking": true, "pausing": false, "resuming": null}}}));
        assert!(playing["updatedAt"].take().is_i64());
        assert_eq!(playing["track"].take()["title"], "T");
        assert_eq!(
            playing,
            json!({"track": null, "playing": true, "progress": 5, "shuffle": true, "repeat": "context",
                   "device": {"id": "d", "name": "D", "type": "Speaker", "active": true, "restricted": false,
                              "volume": null, "supportsVolume": false},
                   "contextUri": "spotify:album:a", "disallows": {"seeking": true, "pausing": false},
                   "sourceTimestamp": 1, "updatedAt": null})
        );
        // an advertisement: Spotify names no item and no context
        let ad = state(
            json!({"item": null, "is_playing": true, "progress_ms": null, "context": null, "actions": null,
                               "device": {"id": null, "name": "Private"}}),
        );
        assert_eq!((&ad["track"], &ad["device"]), (&json!(null), &json!(null)));
        assert_eq!((&ad["progress"], &ad["repeat"]), (&json!(0), &json!("off")));
        assert_eq!(ad["disallows"], json!({}));
    }

    #[test]
    fn the_local_players_item_looks_like_spotifys() {
        let named = |name: &str| json!({"entity": {"decorations": {"identity": {"name": name}}}});
        let mut state = json!({
            "status": "playing", "volume": 55, "position": {"position_ms": 5.5},
            "options": {"shuffle": true, "repeat": "track"}, "context": {"uri": "spotify:album:a"},
            "available_actions": {"pause": {}, "play": {}, "seek": {}, "shuffle": {}, "set_repeat": {}},
            "item": {"uri": "spotify:track:abc", "entity_type": "track", "decorations": {
                "identity": {"name": "T"}, "playback": {"duration_ms": 9, "content_ratings": ["explicit"]},
                "visual_identity": {"cover": []}, "creators": [named("A"), named("B")], "parent": named("P")}}});
        state["item"]["decorations"]["parent"]["entity"]["decorations"]["visual_identity"] =
            json!({"cover": [{"url": "https://parent"}]});
        let shown = |state: &Value| {
            let mut state = Maybe::<LocalState>::read(state.clone()).0.unwrap();
            (state.received_at, state.revision) = (1, 2);
            let mut shown = json!(state.playback(LOCAL_DEVICE));
            assert!(shown["updatedAt"].take().is_i64());
            shown
        };
        assert_eq!(
            shown(&state),
            json!({"track": {"id": "abc", "uri": "spotify:track:abc", "kind": "track", "title": "T",
                             "subtitle": "A, B", "image": "https://parent", "duration": 9, "total": null,
                             "explicit": true, "playable": true},
                   "playing": true, "progress": 5, "shuffle": true, "repeat": "track",
                   "device": {"id": LOCAL_DEVICE, "name": "SpotiDeck", "type": "Computer", "active": true,
                              "restricted": false, "volume": 55, "supportsVolume": true},
                   "contextUri": "spotify:album:a", "disallows": {"skipping_next": true, "skipping_prev": true},
                   "sourceTimestamp": 1, "updatedAt": null, "source": "soloist", "revision": 2})
        );
        state["item"]["entity_type"] = json!("episode");
        state["item"]["decorations"]["visual_identity"]["cover"] = json!([{"url": "https://own"}]);
        state["available_actions"] = Value::Null;
        let episode = shown(&state);
        assert_eq!(episode["track"]["subtitle"], "P");
        assert_eq!(episode["track"]["image"], "https://own");
        assert_eq!(episode["disallows"], json!({}));
    }

    fn items() -> impl Strategy<Value = Value> {
        let image = json!([{"url": "https://image"}]);
        let artists = json!([{"name": "A"}, {"name": "B"}]);
        prop_oneof![
            odd(
                json!({"type": "track", "id": "a", "uri": "spotify:track:a", "name": "T", "artists": artists,
                       "album": {"images": image}, "duration_ms": 1000, "is_playable": true, "is_local": false})
            ),
            odd(
                json!({"type": "episode", "id": "a", "uri": "spotify:episode:a", "name": "E", "images": image,
                       "show": {"name": "S"}, "resume_point": {"fully_played": false, "resume_position_ms": 5}})
            ),
            odd(
                json!({"type": "playlist", "id": "a", "uri": "spotify:playlist:a", "name": "P", "images": image,
                       "owner": {"id": "me", "display_name": "Me"}, "items": {"total": 3}, "snapshot_id": "v"})
            ),
            odd(
                json!({"type": "show", "id": "a", "uri": "spotify:show:a", "name": "S", "images": image,
                       "publisher": "P", "total_episodes": 4})
            ),
        ]
    }

    /// What the panel relies on in every item (src/types.ts).
    fn usable(item: &Value) -> Result<(), TestCaseError> {
        if item.is_null() {
            return Ok(());
        }
        for key in ["id", "uri", "title", "subtitle"] {
            prop_assert!(item[key].is_string(), "{key} {item}");
        }
        prop_assert!(
            item["kind"]
                .as_str()
                .is_some_and(|kind| KINDS.contains(&kind))
        );
        prop_assert!(item["duration"].is_number() && item["playable"].is_boolean());
        prop_assert!(item["total"].is_null() || item["total"].is_number());
        let image = &item["image"];
        prop_assert!(image.is_null() || image.as_str().is_some_and(|i| i.starts_with("https://")));
        Ok(())
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn an_odd_field_never_costs_the_item(item in items(), any in any_json()) {
            let known = item["type"].as_str().is_some_and(|kind| KINDS.contains(&kind));
            let item = shown(item);
            usable(&item)?;
            prop_assert_eq!(!item.is_null(), known);
            prop_assert_eq!(shown(any), Value::Null); // no known type
        }

        #[test]
        fn images_after_a_damaged_one_are_found(
            before in prop::collection::vec(any_json(), 0..4),
            after in prop::collection::vec(any_json(), 0..4),
        ) {
            let images = [before, vec![json!({"url": "https://image"})], after].concat();
            prop_assert_eq!(image(&List::read(json!(images))), Some("https://image".into()));
        }

        #[test]
        fn an_odd_playback_is_shown(
            state in odd(json!({
                "item": {"type": "track", "id": "a", "uri": "spotify:track:a", "name": "T", "artists": [{"name": "A"}]},
                "is_playing": true, "progress_ms": 5, "shuffle_state": false, "repeat_state": "off",
                "device": {"id": "d", "name": "D", "type": "Computer", "is_active": true, "volume_percent": 40},
                "context": {"uri": "spotify:album:a"}, "actions": {"disallows": {"seeking": true}}, "timestamp": 1})),
            any in any_json(),
        ) {
            let _ = Maybe::<PlayerState>::read(any).as_ref().map(PlayerState::playback);
            let state = json!(Maybe::<PlayerState>::read(state).0.unwrap().playback());
            prop_assert!(state["progress"].is_number() && state["repeat"].is_string());
            usable(&state["track"])?;
            let device = &state["device"];
            prop_assert!(device.is_null() || device["id"] != "" && device["name"].is_string());
        }

        #[test]
        fn an_odd_local_playback_is_shown(
            state in odd(json!({
                "status": "playing", "volume": 55, "position": {"position_ms": 5},
                "options": {"shuffle": true, "repeat": "off"}, "available_actions": {"pause": true},
                "context": {"uri": "spotify:album:a"},
                "item": {"uri": "spotify:track:a", "entity_type": "track", "decorations": {
                    "identity": {"name": "T"}, "playback": {"duration_ms": 9, "content_ratings": ["explicit"]},
                    "visual_identity": {"cover": [{"url": "https://image"}]},
                    "creators": [{"entity": {"decorations": {"identity": {"name": "A"}}}}],
                    "parent": {"entity": {"decorations": {"identity": {"name": "P"}}}}}}})),
            any in any_json(),
        ) {
            let _ = Maybe::<LocalState>::read(any).as_ref().map(|s| s.playback(LOCAL_DEVICE));
            let state = json!(Maybe::<LocalState>::read(state).0.unwrap().playback(LOCAL_DEVICE));
            prop_assert!(state["progress"].is_number() && state["revision"].is_i64());
            prop_assert_eq!(&state["device"]["id"], LOCAL_DEVICE);
            usable(&state["track"])?;
        }

        #[test]
        fn only_whole_values_from_the_panel_are_taken(
            any in any::<String>(),
            n in -2i64..200_000,
            kind in "track|album|show|user|",
            id in "[a-zA-Z0-9]{21,23}|[a-zA-Z0-9:/?ż]{20,22}",
        ) {
            prop_assert_eq!(offset_value(n).is_ok(), (0..=100_000).contains(&n));
            prop_assert_eq!(cursor_value(&Start::At(n), false).is_ok(), n == 0);
            for text in [any, n.to_string(), id.clone()] {
                if let Ok(Some(cursor)) = cursor_value(&Start::After(text.clone()), false) {
                    prop_assert!(text == cursor && cursor.bytes().all(|b| b.is_ascii_digit()));
                }
                prop_assert!(uri_value(&text, KINDS).is_err());
            }
            let whole = id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric());
            prop_assert_eq!(item_id(&id).is_ok(), whole);
            let uri = format!("spotify:{kind}:{id}");
            prop_assert_eq!(uri_value(&uri, KINDS).is_ok(), whole && KINDS.contains(&kind.as_str()));
        }
    }
}
