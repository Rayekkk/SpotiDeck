// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The catalog and the library: pages, search, playlists, pins and the sleep timer. Playback
//! commands stay in the service.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::cache::Forget as _;
use crate::calls::{Control, PinChange, Pinned, Play, PlaylistChange, Section, Source, Start};
use crate::media::{
    Item, KINDS, Kind, List, Maybe, Object, cursor_value, item_id, offset_value, uri_value,
};
use crate::service::{ONLY, PROFILE_SECONDS, Service};
use crate::sp::{code, mono, now_ms, retry_after, sp, sp_retry, spe, wall};
use crate::state::{self, ChangedPlaylist, Listed, SleepTimer};
use crate::store::{DISK, not_saved};

/// Playlist items: episodes are left out unless asked for.
const ITEM_TYPES: (&str, &str) = ("additional_types", "track,episode");
const REMOVAL_UNCONFIRMED: &str = "Spotify accepted the removal, but it could not be confirmed. Leave the playlist and open it again to check.";
/// A sleep timer that ran out longer ago than this pauses nothing.
const TIMER_LATE_MS: i64 = 60_000;
const CHANGED: &str = "This playlist changed. Leave it and open it again before editing.";

/// One page of a list of the Web API.
#[derive(Deserialize)]
#[serde(default, bound = "T: serde::de::DeserializeOwned")]
struct Page<T> {
    items: List<T>,
    next: Maybe<String>,
    total: Maybe<serde_json::Number>,
    cursors: Maybe<Cursors>,
}

/// Where the next page starts in a list without offsets.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Cursors {
    after: Maybe<String>,
    before: Maybe<String>,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            items: Maybe::default(),
            next: Maybe::default(),
            total: Maybe::default(),
            cursors: Maybe::default(),
        }
    }
}

impl<T> Page<T> {
    /// How many entries it has, also the odd ones: they take a place in the list.
    fn len(&self) -> i64 {
        self.items.as_ref().map_or(0, |items| items.len() as i64)
    }

    /// Whether another page follows. An empty one is the last, whatever Spotify says.
    fn more(&self) -> bool {
        self.next.text().is_some() && self.len() > 0
    }

    /// The entries that could be read, each with its place on the page.
    fn entries(&self) -> impl Iterator<Item = (i64, &T)> {
        let items = self.items.iter().flatten().enumerate();
        items.filter_map(|(index, entry)| Some((index as i64, entry.as_ref()?)))
    }
}

/// An entry of a playlist (`item`, `track` in older answers) or of the library: the item and what the list knows of it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Entry {
    item: Maybe<Object>,
    track: Maybe<Object>,
    album: Maybe<Object>,
    show: Maybe<Object>,
    episode: Maybe<Object>,
    played_at: Maybe<String>,
}

impl Entry {
    fn object(&self) -> Option<&Object> {
        let places = [
            &self.item,
            &self.track,
            &self.album,
            &self.show,
            &self.episode,
        ];
        places.into_iter().find_map(|object| object.as_ref())
    }

    fn uri(&self) -> Option<&str> {
        self.object()?.uri.text()
    }
}

impl From<Page<Object>> for Page<Entry> {
    /// A list of bare items as one of entries.
    fn from(page: Page<Object>) -> Self {
        let items = page.items.0.map(|items| {
            let entry = |item| Entry {
                item: Maybe(Some(item)),
                ..Entry::default()
            };
            let items = items.into_iter().map(|item| Maybe(item.0.map(entry)));
            items.collect()
        });
        Self {
            items: Maybe(items),
            next: page.next,
            total: page.total,
            cursors: page.cursors,
        }
    }
}

/// `GET /me/following`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Followed {
    artists: Maybe<Page<Object>>,
}

/// A playlist's acknowledged version: the account's epoch, the current snapshot and the old ones Spotify may still report.
pub(crate) type PlaylistVersion = (u64, String, Vec<String>);

/// What an edit of a playlist needs to know of it.
#[derive(Clone)]
pub(crate) struct PlaylistInfo {
    snapshot_id: Option<String>,
    total: Option<i64>,
    editable: bool,
}

/// A pinned collection as the account file keeps it.
#[derive(Serialize)]
struct Pin {
    uri: String,
    id: String,
    kind: Option<Kind>,
    title: String,
    subtitle: String,
    image: Option<String>,
    duration: u32,
    total: Option<u32>,
    explicit: bool,
    playable: bool,
}

impl Pin {
    /// Only bounded display metadata, never what else the panel or the file has.
    fn new(value: &Pinned) -> Result<Self, Error> {
        let uri = value.uri.text().unwrap_or("");
        let uri = uri_value(uri, &["album", "playlist", "artist", "show"])?;
        let mut parts = uri.split(':').skip(1);
        let (kind, id) = (parts.next(), parts.next());
        let text = |text: &Maybe<String>, other: &str| -> String {
            text.text().unwrap_or(other).chars().take(300).collect()
        };
        let image = value.image.text();
        let image = image.filter(|i| i.starts_with("https://") && i.chars().count() <= 2048);
        Ok(Self {
            id: id.unwrap_or_default().to_owned(),
            kind: Maybe::read(json!(kind)).0,
            title: text(&value.title, "Pinned collection"),
            subtitle: text(&value.subtitle, ""),
            image: image.map(str::to_owned),
            duration: 0,
            total: None,
            explicit: false,
            playable: true,
            uri,
        })
    }

    fn item(self) -> Option<Listed> {
        let item = Item {
            id: self.id,
            uri: self.uri,
            kind: self.kind?,
            title: self.title,
            subtitle: self.subtitle,
            image: self.image,
            duration: self.duration.into(),
            total: None,
            explicit: self.explicit,
            playable: self.playable,
            details: None,
        };
        Some(item.into())
    }
}

/// Whether `user` may change the playlist: their own, or one they collaborate on.
fn editable(playlist: &Object, user: Option<&str>) -> bool {
    let owner = playlist.owner.as_ref().and_then(|owner| owner.id.text());
    playlist.collaborative.unwrap_or(false) || owner.is_some() && owner == user
}

fn page_start(start: &Start) -> Result<i64, Error> {
    match start {
        Start::At(offset) => offset_value(*offset),
        Start::After(_) => Err(spe("Invalid page number.")),
    }
}

/// `uris`, each of a track or an episode.
fn tracks_only(uris: &[String]) -> Result<Vec<String>, Error> {
    let uris = uris.iter();
    uris.map(|uri| uri_value(uri, &["track", "episode"]))
        .collect()
}

impl Service {
    pub(crate) fn catalog_identity(&self) -> u64 {
        if self.catalog_epoch.get() != self.spotify.epoch() {
            self.invalidate();
            // deliberate: a running timer goes on, as only opening a sign-in changes the epoch too. A sign-out and
            // another account end it in clear_personal_data.
            *self.timer_error.borrow_mut() = None;
            self.catalog_epoch.set(self.spotify.epoch());
        }
        self.spotify.epoch()
    }

    pub(crate) fn check_epoch(&self, epoch: u64) -> Result<(), Error> {
        if epoch != self.spotify.epoch() || self.closed.get() {
            return Err(sp(
                "Your Spotify connection changed. Please try again.",
                "auth",
            ));
        }
        Ok(())
    }

    fn pins(&self) -> Vec<Pin> {
        let pins = List::<Pinned>::read(self.spotify.store.get("pinned_collections"));
        let pins = pins.iter().flatten().take(12);
        pins.filter_map(|pin| Pin::new(pin.as_ref()?).ok())
            .collect()
    }

    pub(crate) fn pin_uris(&self) -> Vec<String> {
        self.pins().into_iter().map(|pin| pin.uri).collect()
    }

    pub(crate) fn search_history(&self) -> Vec<String> {
        let history = List::<String>::read(self.spotify.store.get("search_history"));
        history.each().take(8).cloned().collect()
    }

    pub(crate) async fn clear_personal_data(&self) -> Result<(), Error> {
        self.cancel_timer();
        self.spotify.store.update(&[
            ("pinned_collections", json!([])),
            ("search_history", json!([])),
            ("catalog_account_id", Value::Null),
        ])?;
        self.invalidate();
        Ok(())
    }

    pub async fn pin(&self, change: PinChange) -> Result<(), Error> {
        let (PinChange::Add(pinned) | PinChange::Remove(pinned)) = &change;
        let pin = Pin::new(pinned)?;
        let _catalog = self.catalog_lock.lock().await;
        let mut pins = self.pins();
        pins.retain(|other| other.uri != pin.uri);
        if matches!(change, PinChange::Add(_)) {
            if pins.len() >= 12 {
                return Err(spe("You can pin up to 12 collections. Unpin one first."));
            }
            pins.push(pin);
        }
        let pins = [("pinned_collections", json!(pins))];
        self.spotify.store.update(&pins).map_err(not_saved)
    }

    pub fn clear_search_history(&self) -> Result<(), Error> {
        let none = [("search_history", json!([]))];
        self.spotify.store.update(&none).map_err(not_saved)
    }

    pub async fn library(
        self: &Rc<Self>,
        section: Section,
        start: Start,
    ) -> Result<state::Page, Error> {
        let epoch = self.catalog_identity();
        let path = match section {
            Section::Pinned => return self.pinned(&start),
            Section::Playlists => "/me/playlists",
            Section::Albums => "/me/albums",
            Section::Liked => "/me/tracks",
            Section::Artists => "/me/following",
            Section::Shows => "/me/shows",
            Section::Episodes => "/me/episodes",
            Section::Recent => "/me/player/recently-played",
            Section::TopTracks => "/me/top/tracks",
            Section::TopArtists => "/me/top/artists",
        };
        let artists = section == Section::Artists;
        let by_cursor = artists || section == Section::Recent;
        let top = [Section::TopTracks, Section::TopArtists].contains(&section);
        let mut params = vec![("limit", "30".to_owned())];
        let mut offset = 0;
        if by_cursor {
            if let Some(cursor) = cursor_value(&start, artists)? {
                params.push((if artists { "after" } else { "before" }, cursor));
            }
            if artists {
                params.push(("type", "artist".into()));
            }
        } else {
            offset = page_start(&start)?;
            params.push(("offset", offset.to_string()));
        }
        if top {
            params.push(("time_range", "medium_term".into()));
        }
        let key = format!("library:{section:?}:{start:?}");
        let this = self.clone();
        let load = async move {
            let api = &this.spotify;
            let page: Page<Entry> = match section {
                Section::Artists => {
                    let followed = api.get::<Followed>(path, &params).await?;
                    let artists = followed.unwrap_or_default().artists.0;
                    artists.unwrap_or_default().into()
                }
                Section::Playlists | Section::TopTracks | Section::TopArtists => {
                    let page = api.get::<Page<Object>>(path, &params).await?;
                    page.unwrap_or_default().into()
                }
                _ => api.get(path, &params).await?.unwrap_or_default(),
            };
            let playlist = |entry: &Entry| {
                let object = entry.object();
                object.is_some_and(|object| *object.kind == Some(Kind::Playlist))
            };
            let playlists = section == Section::Playlists;
            let user = match playlists && page.entries().any(|(_, entry)| playlist(entry)) {
                true => this.user_id().await?,
                false => None,
            };
            let mut items = vec![];
            for (index, entry) in page.entries() {
                let Some((object, item)) = entry.object().and_then(|o| Some((o, o.item()?))) else {
                    continue;
                };
                let liked = section == Section::Liked;
                items.push(Listed {
                    saved: (!top && section != Section::Recent).then_some(true),
                    position: liked.then_some(offset + index),
                    source: liked.then_some(Source::Liked),
                    played_at: entry.played_at.clone().0,
                    editable: playlists.then(|| editable(object, user.as_deref())),
                    ..item.into()
                });
            }
            let next = match page.more() {
                true if by_cursor => {
                    let cursors = page.cursors.0.unwrap_or_default();
                    let next = if artists {
                        cursors.after
                    } else {
                        cursors.before
                    };
                    let next = next.0.map(Start::After);
                    let next = next.filter(|next| *next != start);
                    next.filter(|next| cursor_value(next, artists).is_ok())
                }
                true => Some(Start::At(offset + page.len())),
                false => None,
            };
            Ok(state::Page {
                items,
                next,
                total: page.total.0,
                ..state::Page::default()
            })
        };
        let page = self.cached(&self.answers.pages, &key, 60.0, load).await?;
        self.check_epoch(epoch)?;
        Ok(page)
    }

    fn pinned(&self, start: &Start) -> Result<state::Page, Error> {
        let start = page_start(start)? as usize;
        let pins = self.pins();
        let total = pins.len();
        let page = pins.into_iter().skip(start).take(30);
        Ok(state::Page {
            items: page.filter_map(Pin::item).collect(),
            total: Some(total.into()),
            ..state::Page::default()
        })
    }

    /// The signed-in account's ID.
    async fn user_id(self: &Rc<Self>) -> Result<Option<String>, Error> {
        let known = self.answers.profile.get(ONLY);
        let known = known.and_then(|kept| kept.value.id);
        if let Some(id) = known.filter(|id| !id.is_empty()) {
            return Ok(Some(id));
        }
        let load = self.clone().load_profile();
        let profile = self.cached(&self.answers.profile, ONLY, PROFILE_SECONDS, load);
        Ok(profile.await?.id.filter(|id| !id.is_empty()))
    }

    pub async fn search(
        self: &Rc<Self>,
        query: &str,
        kind: Kind,
        offset: i64,
    ) -> Result<state::Page, Error> {
        let epoch = self.catalog_identity();
        let offset = offset_value(offset)?;
        let query = query.trim().to_owned();
        if !(1..=200).contains(&query.chars().count()) || offset > 1000 {
            return Err(spe("Enter a search of 1–200 characters."));
        }
        let kind = kind.name();
        let key = format!("search:{query}:{kind}:{offset}");
        let (spotify, q) = (self.spotify.clone(), query.clone());
        let load = async move {
            let params = [
                ("q", q),
                ("type", kind.to_owned()),
                ("limit", "10".into()),
                ("offset", offset.to_string()),
            ];
            // one list for each kind searched, named in the plural
            let found = spotify
                .get::<HashMap<String, Maybe<Page<Object>>>>("/search", &params)
                .await?;
            let page = found.unwrap_or_default().remove(&format!("{kind}s"));
            let page = page.and_then(|page| page.0).unwrap_or_default();
            let end = offset + page.len();
            let items = page.entries().filter_map(|(_, object)| object.item());
            Ok(state::Page {
                items: items.map(Listed::from).collect(),
                next: (page.more() && end <= 1000).then_some(Start::At(end)),
                total: page.total.0,
                ..state::Page::default()
            })
        };
        let page = self.cached(&self.answers.pages, &key, 120.0, load).await?;
        self.check_epoch(epoch)?;
        if offset == 0 {
            let history = self.search_history();
            let same = query.to_lowercase();
            let mut updated = vec![query];
            let others = history.iter().filter(|q| q.to_lowercase() != same);
            updated.extend(others.cloned());
            updated.truncate(8);
            if updated != history {
                // A full disk must not cost the results: the history is saved later.
                self.spotify
                    .store
                    .keep(&[("search_history", json!(updated))]);
            }
        }
        Ok(page)
    }

    async fn playlist_info(self: &Rc<Self>, id: &str, fresh: bool) -> Result<PlaylistInfo, Error> {
        let (this, id) = (self.clone(), id.to_owned());
        let key = id.clone();
        let load = async move {
            let fields = "id,uri,name,owner(id),collaborative,snapshot_id,items(total)";
            let playlist: Object = this
                .spotify
                .get(&format!("/playlists/{id}"), &[("fields", fields.into())])
                .await?
                .unwrap_or_default();
            let mut total = playlist.count().and_then(serde_json::Number::as_i64);
            let mut snapshot = playlist.snapshot_id.clone().0;
            let known = this
                .playlist_versions
                .borrow()
                .iter()
                .find(|(k, _)| *k == id)
                .map(|(_, v)| v.clone());
            if let Some((_, current, stale)) = known.filter(|(e, _, _)| *e == this.spotify.epoch())
            {
                if snapshot.as_ref().is_some_and(|s| stale.contains(s)) {
                    // Spotify's playlist metadata can keep an old snapshot long after item reads and changes show the
                    // new contents: keep our acknowledged version and take the count from the items.
                    let params = [
                        ("offset", "0".into()),
                        ("limit", "1".into()),
                        (ITEM_TYPES.0, ITEM_TYPES.1.into()),
                    ];
                    let items: Option<Page<Entry>> = this
                        .spotify
                        .get(&format!("/playlists/{id}/items"), &params)
                        .await?;
                    let count = items.unwrap_or_default().total.0;
                    total = count.and_then(|t| t.as_i64()).filter(|t| *t >= 0);
                    if total.is_none() {
                        return Err(sp_retry(
                            "Spotify could not confirm this playlist's size. Please try again in a moment.",
                            "pending",
                            1,
                        ));
                    }
                    snapshot = Some(current);
                } else if snapshot.as_ref() != Some(&current) {
                    this.remember_playlist_version(&id, snapshot.as_deref(), Some(&current));
                }
            }
            let user = this.user_id().await?;
            Ok(PlaylistInfo {
                snapshot_id: snapshot,
                total,
                editable: editable(&playlist, user.as_deref()),
            })
        };
        match fresh {
            true => load.await,
            false => self.cached(&self.answers.playlists, &key, 30.0, load).await,
        }
    }

    fn remember_playlist_version(&self, id: &str, snapshot: Option<&str>, previous: Option<&str>) {
        let Some(snapshot) = snapshot.filter(|s| !s.is_empty() && s.chars().count() <= 512) else {
            return;
        };
        let epoch = self.spotify.epoch();
        let known = self
            .playlist_versions
            .borrow()
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.clone());
        let known = known.filter(|(e, _, _)| *e == epoch);
        let (current, mut stale) = known.map_or((None, vec![]), |(_, c, s)| (Some(c), s));
        for old in [previous, current.as_deref()].into_iter().flatten() {
            if !old.is_empty() && !stale.iter().any(|s| s == old) {
                stale.push(old.to_owned());
            }
        }
        stale.retain(|v| v != snapshot);
        let start = stale.len().saturating_sub(64);
        let stale = stale[start..].to_vec();
        let mut versions = self.playlist_versions.borrow_mut();
        let value = (epoch, snapshot.to_owned(), stale);
        match versions.iter_mut().find(|(k, _)| k == id) {
            Some(entry) => entry.1 = value,
            None => versions.push((id.to_owned(), value)),
        }
        if versions.len() > 64 {
            versions.remove(0);
        }
    }

    /// Up to 50 entries of a playlist from `index` on.
    async fn playlist_page(&self, path: &str, index: i64) -> Result<Page<Entry>, Error> {
        let params = [
            ("offset", index.to_string()),
            ("limit", "50".into()),
            (ITEM_TYPES.0, ITEM_TYPES.1.into()),
        ];
        Ok(self.spotify.get(path, &params).await?.unwrap_or_default())
    }

    async fn confirm_playlist_removal(&self, id: &str, uri: &str, epoch: u64) -> Result<(), Error> {
        let path = format!("/playlists/{id}/items");
        for delay in [0.0, 0.2, 0.5] {
            if delay > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            let mut index = 0;
            while index <= 100_000 {
                let page = self.playlist_page(&path, index).await?;
                self.check_epoch(epoch)?;
                if page.items.is_none() {
                    return Err(sp(REMOVAL_UNCONFIRMED, "unconfirmed"));
                }
                if page.entries().any(|(_, entry)| entry.uri() == Some(uri)) {
                    break;
                }
                if page.next.text().is_none() {
                    return Ok(());
                }
                if page.len() == 0 {
                    break;
                }
                index += page.len();
            }
        }
        Err(sp(
            "Spotify accepted the removal, but it is not confirmed yet. Leave the playlist and open it again to check.",
            "unconfirmed",
        ))
    }

    /// Spotify refused a playlist the user does not own, not a missing permission of this app.
    fn denied(&self, error: &Error) -> bool {
        ["restricted", "not_found"].contains(&code(error)) && !self.spotify.needs_reauthorization()
    }

    pub async fn tracks(
        self: &Rc<Self>,
        kind: Kind,
        id: &str,
        offset: i64,
    ) -> Result<state::Page, Error> {
        let epoch = self.catalog_identity();
        let (id, offset) = (item_id(id)?, offset_value(offset)?);
        let path = match kind {
            Kind::Album => format!("/albums/{id}/tracks"),
            Kind::Playlist => format!("/playlists/{id}/items"),
            Kind::Artist => format!("/artists/{id}/albums"),
            Kind::Show => format!("/shows/{id}/episodes"),
            _ => return Err(spe("This item has no track list.")),
        };
        let key = format!("tracks:{kind:?}:{id}:{offset}");
        let load = self.clone().load_tracks(kind, id, path, offset);
        let page = self.cached(&self.answers.pages, &key, 60.0, load).await?;
        self.check_epoch(epoch)?;
        Ok(page)
    }

    async fn load_tracks(
        self: Rc<Self>,
        kind: Kind,
        id: String,
        path: String,
        offset: i64,
    ) -> Result<state::Page, Error> {
        // The artist discography has its own ten-item cap; the other collections still take thirty-item pages, easier
        // with a controller.
        let limit = if kind == Kind::Artist { 10 } else { 30 };
        let mut params = vec![("limit", limit.to_string()), ("offset", offset.to_string())];
        if kind == Kind::Artist {
            let groups = "album,single,appears_on,compilation";
            params.push(("include_groups", groups.into()));
        }
        let context = [Kind::Album, Kind::Playlist].contains(&kind);
        let mut shown = state::Page {
            context_uri: context.then(|| format!("spotify:{}:{id}", kind.name())),
            ..state::Page::default()
        };
        let page: Result<Option<Page<Entry>>, Error> = if kind == Kind::Playlist {
            // Since 2026-02-11 Spotify lists the items only of playlists the user owns or collaborates on (403
            // otherwise; its own playlists can be missing even in metadata). Those still play whole.
            let hidden = |shown| state::Page {
                editable: Some(false),
                restricted: true,
                ..shown
            };
            params.push((ITEM_TYPES.0, ITEM_TYPES.1.into()));
            let info = match self.playlist_info(&id, false).await {
                Ok(info) => Some(info),
                Err(e) if !e.is_refusal() || ["pending", DISK].contains(&code(&e)) => {
                    return Err(e);
                }
                Err(e) if self.denied(&e) => return Ok(hidden(shown)),
                Err(_) => None,
            };
            shown.editable = Some(info.as_ref().is_some_and(|info| info.editable));
            let known = info.is_some();
            shown.snapshot_id = info.and_then(|info| info.snapshot_id);
            if known && shown.editable == Some(false) {
                return Ok(hidden(shown));
            }
            match self.spotify.get(&path, &params).await {
                Err(e) if self.denied(&e) => {
                    shown.snapshot_id = None;
                    return Ok(hidden(shown));
                }
                page => page,
            }
        } else {
            let page = self.spotify.get::<Page<Object>>(&path, &params).await;
            page.map(|page| page.map(Page::from))
        };
        let page = page?.unwrap_or_default();
        for (index, entry) in page.entries() {
            if let Some(item) = entry.object().and_then(Object::item) {
                shown.items.push(Listed {
                    position: Some(offset + index),
                    context_uri: shown.context_uri.clone(),
                    ..item.into()
                });
            }
        }
        shown.next = page.more().then(|| Start::At(offset + page.len()));
        shown.total = page.total.0;
        Ok(shown)
    }

    /// Which of the items with these addresses are in the library.
    pub async fn library_state(&self, uris: &[String]) -> Result<BTreeMap<String, bool>, Error> {
        let epoch = self.catalog_identity();
        if !(1..=40).contains(&uris.len()) {
            return Err(spe("Choose from 1 to 40 library items."));
        }
        let mut values: Vec<String> = vec![];
        for uri in uris {
            let uri = uri_value(uri, KINDS)?;
            if !values.contains(&uri) {
                values.push(uri);
            }
        }
        let key = values.join(",");
        let (spotify, joined) = (self.spotify.clone(), key.clone());
        let load = async move {
            let flags = spotify
                .request("GET", "/me/library/contains", &[("uris", joined)], None)
                .await?;
            let flags = serde_json::from_value::<Vec<bool>>(flags).ok();
            let Some(flags) = flags.filter(|flags| flags.len() == values.len()) else {
                return Err(spe("Spotify returned invalid library state."));
            };
            Ok(values.into_iter().zip(flags).collect())
        };
        let saved = self.cached(&self.answers.saved, &key, 30.0, load).await?;
        self.check_epoch(epoch)?;
        Ok(saved)
    }

    /// The body of Spotify's play request for `play`.
    pub(crate) async fn play_body(&self, play: &Play) -> Result<Value, Error> {
        let kinds = ["track", "album", "playlist", "episode", "artist"];
        let uri = uri_value(&play.uri, &kinds)?;
        let single = uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:");
        let context = play.context_uri.as_deref().filter(|uri| !uri.is_empty());
        let mut body = if let Some(context) = context {
            let context = uri_value(context, &["album", "playlist"])?;
            if !single {
                return Err(spe("Choose a track from this collection."));
            }
            let offset = match play.position {
                Some(position) => json!({"position": offset_value(position)?}),
                None => json!({"uri": uri}),
            };
            json!({"context_uri": context, "offset": offset})
        } else if play.source == Some(Source::Liked) {
            uri_value(&uri, &["track"])?;
            let position = offset_value(play.position.unwrap_or(-1))?;
            let epoch = self.spotify.epoch();
            let (mut uris, mut index, mut pages): (Vec<String>, i64, u32) = (vec![], position, 0);
            // The Web API takes at most 100 explicit tracks: read forward across the panel's pages, so a choice near
            // a page boundary still has a queue.
            while uris.len() < 100 && pages < 4 {
                let params = [
                    ("offset", index.to_string()),
                    ("limit", 50.min(100 - uris.len()).to_string()),
                ];
                let page: Page<Entry> = self
                    .spotify
                    .get("/me/tracks", &params)
                    .await?
                    .unwrap_or_default();
                self.check_epoch(epoch)?;
                let first = page.entries().find(|(index, _)| *index == 0);
                if pages == 0 && first.and_then(|(_, entry)| entry.uri()) != Some(uri.as_str()) {
                    self.answers.pages.clear(); // the list opened again must be the new one
                    return Err(sp(
                        "Liked Songs changed. Leave the list, open it again and choose the song.",
                        "conflict",
                    ));
                }
                for (_, entry) in page.entries() {
                    let item = entry.object().and_then(Object::item);
                    let item = item.filter(|item| item.playable);
                    // an entry with an address that cannot be played costs only itself
                    uris.extend(item.and_then(|item| uri_value(&item.uri, &["track"]).ok()));
                }
                index += page.len();
                pages += 1;
                if !page.more() {
                    break;
                }
            }
            uris.truncate(100);
            json!({"uris": uris})
        } else if let Some(values) = &play.uris {
            if !(1..=100).contains(&values.len()) {
                return Err(spe("Choose up to 100 tracks to play."));
            }
            let values = tracks_only(values)?;
            let Some(position) = values.iter().position(|v| *v == uri) else {
                return Err(spe("The selected track is not in this queue."));
            };
            json!({"uris": values, "offset": {"position": position}})
        } else if single {
            json!({"uris": [uri]})
        } else {
            json!({"context_uri": uri})
        };
        if let Some(position) = play.position_ms {
            if !(0..=604_800_000).contains(&position) {
                return Err(spe("Invalid episode playback position."));
            }
            body["position_ms"] = json!(position);
        }
        Ok(body)
    }

    pub async fn playlist(
        self: &Rc<Self>,
        change: &PlaylistChange,
    ) -> Result<ChangedPlaylist, Error> {
        let result = self.change_playlist(change).await;
        if result.as_ref().is_err_and(|e| code(e) == "conflict") {
            self.invalidate_after(None); // the playlist opened again must be the new one
        }
        result
    }

    async fn change_playlist(
        self: &Rc<Self>,
        change: &PlaylistChange,
    ) -> Result<ChangedPlaylist, Error> {
        let epoch = self.catalog_identity();
        let _catalog = self.catalog_lock.lock().await;
        let id = match change {
            PlaylistChange::Create {
                name,
                description,
                public,
            } => return self.create_playlist(name, description, *public).await,
            PlaylistChange::Add { id, .. }
            | PlaylistChange::Remove { id, .. }
            | PlaylistChange::Reorder { id, .. } => item_id(id)?,
        };
        let info = self.playlist_info(&id, true).await?;
        self.check_epoch(epoch)?;
        if !info.editable {
            return Err(sp(
                "You can edit only your playlists or playlists you collaborate on.",
                "restricted",
            ));
        }
        let path = format!("/playlists/{id}/items");
        let changed = || sp(CHANGED, "conflict");
        // The change was chosen in this version of the playlist and at this place: how many items it has.
        let shown = |snapshot: &str, position: i64| {
            if snapshot.is_empty() || info.snapshot_id.as_deref() != Some(snapshot) {
                return Err(changed());
            }
            let position = offset_value(position)?;
            info.total.filter(|t| position < *t).ok_or_else(changed)
        };
        let mut removed = None;
        let (method, body) = match change {
            PlaylistChange::Create { .. } => unreachable!("returned above"),
            PlaylistChange::Add { uris, .. } => {
                if !(1..=100).contains(&uris.len()) {
                    return Err(spe("Choose from 1 to 100 tracks or episodes."));
                }
                ("POST", json!({"uris": tracks_only(uris)?}))
            }
            PlaylistChange::Remove {
                uri,
                position,
                snapshot_id,
                ..
            } => {
                let total = shown(snapshot_id, *position)?;
                let uri = uri_value(uri, &["track", "episode"])?;
                self.only_occurrence(&path, &uri, *position, total, epoch)
                    .await?;
                let latest = self.playlist_info(&id, true).await?;
                self.check_epoch(epoch)?;
                if latest.snapshot_id.as_ref() != Some(snapshot_id) {
                    return Err(changed());
                }
                let body = json!({"items": [{"uri": uri}], "snapshot_id": snapshot_id});
                removed = Some(uri);
                ("DELETE", body)
            }
            PlaylistChange::Reorder {
                position,
                insert_before,
                snapshot_id,
                ..
            } => {
                let total = shown(snapshot_id, *position)?;
                let target = offset_value(*insert_before)?;
                if target > total {
                    return Err(spe("Invalid playlist position."));
                }
                if target == *position || target == position + 1 {
                    return Ok(ChangedPlaylist {
                        item: None,
                        snapshot_id: Some(snapshot_id.clone()),
                    });
                }
                let body = json!({"range_start": position, "range_length": 1, "insert_before": target,
                                  "snapshot_id": snapshot_id});
                ("PUT", body)
            }
        };
        self.check_epoch(epoch)?;
        let data = self
            .spotify
            .request(method, &path, &[], Some(&body))
            .await?;
        self.check_epoch(epoch)?;
        let answer = Maybe::<Object>::read(data).0.unwrap_or_default();
        let snapshot = answer.snapshot_id.0;
        self.remember_playlist_version(&id, snapshot.as_deref(), info.snapshot_id.as_deref());
        self.invalidate_after(None);
        if let Some(uri) = removed
            && let Err(e) = self.confirm_playlist_removal(&id, &uri, epoch).await
        {
            if !e.is_refusal() || ["auth", "unconfirmed"].contains(&code(&e)) {
                return Err(e);
            }
            return Err(sp_retry(
                REMOVAL_UNCONFIRMED,
                "unconfirmed",
                retry_after(&e),
            ));
        }
        Ok(ChangedPlaylist {
            item: None,
            snapshot_id: snapshot,
        })
    }

    async fn create_playlist(
        &self,
        name: &str,
        description: &str,
        public: bool,
    ) -> Result<ChangedPlaylist, Error> {
        let epoch = self.spotify.epoch();
        let name = name.trim();
        if !(1..=100).contains(&name.chars().count()) || description.chars().count() > 300 {
            return Err(spe("Enter a playlist name of 1–100 characters."));
        }
        let body = json!({"name": name, "description": description, "public": public});
        let data = self
            .spotify
            .request("POST", "/me/playlists", &[], Some(&body))
            .await?;
        self.check_epoch(epoch)?;
        // the playlist exists now, whatever the answer looks like
        let made = Maybe::<Object>::read(data).0.unwrap_or_default();
        if let Some(id) = made.id.text() {
            self.remember_playlist_version(id, made.snapshot_id.as_deref(), None);
        }
        self.invalidate_after(None);
        Ok(ChangedPlaylist {
            item: made.item(),
            snapshot_id: made.snapshot_id.0,
        })
    }

    /// Checks that the playlist has `uri` at `position` and nowhere else. The API documents removal by URI, which removes
    /// every occurrence: an ambiguous duplicate is refused rather than sending an undocumented positions property that
    /// may be ignored.
    async fn only_occurrence(
        &self,
        path: &str,
        uri: &str,
        position: i64,
        total: i64,
        epoch: u64,
    ) -> Result<(), Error> {
        let mut found = vec![];
        let mut index = 0;
        while index < total {
            let page = self.playlist_page(path, index).await?;
            self.check_epoch(epoch)?;
            if page.len() == 0 {
                return Err(sp(CHANGED, "conflict"));
            }
            let here = page.entries().filter(|(_, entry)| entry.uri() == Some(uri));
            found.extend(here.map(|(place, _)| index + place));
            if found.len() > 1 {
                return Err(sp(
                    "This song is in the playlist more than once. One copy cannot be removed here; use Spotify for that.",
                    "unsupported",
                ));
            }
            index += page.len();
        }
        match found == [position] {
            true => Ok(()),
            false => Err(sp(CHANGED, "conflict")),
        }
    }

    pub(crate) fn timer_status(&self) -> SleepTimer {
        let remaining = match (self.timer_deadline.get(), self.timer_ends.get()) {
            (Some(deadline), Some(ends)) => {
                let left = (deadline - mono()).min((ends as f64 - wall() * 1000.0) / 1000.0);
                left.ceil().max(0.0) as i64
            }
            _ => 0,
        };
        let task = self.timer_task.borrow();
        SleepTimer {
            active: task.as_ref().is_some_and(|task| !task.is_finished()),
            ends_at: self.timer_ends.get(),
            remaining,
            error: self.timer_error.borrow().clone(),
        }
    }

    pub(crate) fn cancel_timer(&self) {
        if let Some(task) = self.timer_task.borrow_mut().take() {
            task.abort();
        }
        self.timer_deadline.set(None);
        self.timer_ends.set(None);
        *self.timer_error.borrow_mut() = None;
    }

    /// Pauses the music after `minutes`; 0 ends the running timer.
    pub async fn timer(self: &Rc<Self>, minutes: i64) -> Result<(), Error> {
        if !(0..=240).contains(&minutes) {
            return Err(spe(
                "Choose a sleep timer from 1 to 240 minutes, or 0 to cancel.",
            ));
        }
        // its own lock: catalog_lock is held across Spotify requests
        let _lock = self.timer_lock.lock().await;
        self.close_timer().await;
        if minutes > 0 {
            self.timer_deadline
                .set(Some(mono() + minutes as f64 * 60.0));
            self.timer_ends.set(Some(now_ms() + minutes * 60_000));
            let run = self.clone().run_timer();
            *self.timer_task.borrow_mut() = Some(tokio::task::spawn_local(run));
        }
        Ok(())
    }

    async fn run_timer(self: Rc<Self>) {
        let this = &self;
        let result = dk::caught_async(async {
            while !this.closed.get() && this.timer_status().remaining > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            // It ran out while the handheld slept: what plays now was started since, perhaps on a phone.
            let late = |ends| now_ms() - ends > TIMER_LATE_MS;
            if !this.closed.get() && !this.timer_ends.get().is_some_and(late) {
                // No automatic retries: after a timed-out pause the user may resume on another device on purpose.
                this.answers.playback.forget(ONLY);
                this.command(&Control::Pause).await?;
            }
            Ok(())
        })
        .await;
        if let Err(e) = result {
            *self.timer_error.borrow_mut() = Some(match e.is_refusal() {
                true => e.message().to_owned(),
                false => "The sleep timer could not pause Spotify.".into(),
            });
        }
        let current = self.timer_task.borrow().as_ref().map(JoinHandle::id);
        if current == tokio::task::try_id() {
            self.timer_task.borrow_mut().take();
            self.timer_deadline.set(None);
            self.timer_ends.set(None);
        }
    }

    pub(crate) async fn close_timer(&self) {
        let task = self.timer_task.borrow_mut().take();
        self.cancel_timer();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sp::tests::{any_json, few};
    use proptest::prelude::*;

    #[test]
    fn playlist_entries_read_item_then_track() {
        let uri = |entry: Value| {
            let entry = Maybe::<Entry>::read(entry).0?;
            entry.uri().map(str::to_owned)
        };
        let (x, y) = (json!({"uri": "x"}), json!({"uri": "y"}));
        assert_eq!(uri(json!({"item": x, "track": y})), Some("x".into()));
        assert_eq!(uri(json!({"track": y})), Some("y".into()));
        assert_eq!(uri(json!({"item": null, "track": y})), Some("y".into()));
        assert_eq!(uri(json!({"item": null, "track": null})), None);
        assert_eq!(uri(json!(5)), None);
    }

    fn service(dir: &crate::testing::Scratch) -> Rc<Service> {
        let store = crate::store::Store::new(&dir.path().join("settings")).unwrap();
        let player = crate::router::Player::new(store.clone(), &dir.path().join("player"));
        Service::new(
            crate::spotify::Spotify::new(store),
            player,
            None,
            String::new(),
        )
    }

    #[test]
    fn the_sleep_timer_does_not_wait_for_a_playlist_change() {
        let dir = crate::testing::Scratch::new();
        let service = service(&dir);
        crate::testing::block_local(async {
            let _playlist_change = service.catalog_lock.lock().await;
            for (minutes, active) in [(5, true), (0, false)] {
                let set = tokio::time::timeout(Duration::from_secs(2), service.timer(minutes));
                set.await.expect("the timer waited").unwrap();
                assert_eq!(service.timer_status().active, active);
            }
        });
    }

    #[test]
    fn two_timers_set_at_once_leave_one_running() {
        let dir = crate::testing::Scratch::new();
        let service = service(&dir);
        crate::testing::block_local(async {
            service.timer(1).await.unwrap();
            // a running timer holds the service
            let one = Rc::strong_count(&service);
            let (a, b) = tokio::join!(service.timer(5), service.timer(10));
            a.unwrap();
            b.unwrap();
            assert_eq!(Rc::strong_count(&service), one);
            service.timer(0).await.unwrap();
        });
    }

    use crate::calls::Named;
    use crate::calls::tests::read;
    use crate::spotify::tests::{Fake, online};

    const LIST: &str = "0123456789abcdefABCDEF";
    const SONG: &str = "spotify:track:0123456789abcdefABCDEF";
    const OTHER: &str = "spotify:track:ABCDEF0123456789abcdef";

    fn signed_in(
        dir: &crate::testing::Scratch,
        answers: &[(u16, Value)],
    ) -> (Rc<Service>, Rc<Fake>) {
        let (spotify, fake) = online(dir.path(), answers);
        let player = crate::router::Player::new(spotify.store.clone(), &dir.path().join("player"));
        (Service::new(spotify, player, None, String::new()), fake)
    }

    /// The track played from Liked Songs, where the panel shows it at `position`.
    fn liked(position: i64) -> Play {
        Play {
            uri: SONG.into(),
            source: Some(Source::Liked),
            position: Some(position),
            ..Play::default()
        }
    }

    fn me() -> (u16, Value) {
        (200, json!({"id": "me", "display_name": "Me"}))
    }

    fn list(owner: &str, snapshot: &str) -> (u16, Value) {
        (
            200,
            json!({"id": LIST, "owner": {"id": owner}, "snapshot_id": snapshot, "items": {"total": 2}}),
        )
    }

    /// A page of tracks, each under `key` as Spotify lists them.
    fn songs(key: &str, uris: &[&str]) -> (u16, Value) {
        let items: Vec<Value> = uris
            .iter()
            .map(|uri| json!({key: {"type": "track", "uri": uri, "is_playable": true}}))
            .collect();
        (
            200,
            json!({"items": items, "next": null, "total": uris.len()}),
        )
    }

    #[test]
    fn a_playlist_of_someone_else_is_shown_closed_without_asking_for_its_items() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = signed_in(&dir, &[list("other", "v1"), me(), (403, json!({}))]);
        crate::testing::block_local(async {
            let page = service.tracks(Kind::Playlist, LIST, 0).await.unwrap();
            assert!(page.restricted);
            let context = format!("spotify:playlist:{LIST}");
            assert_eq!(page.context_uri, Some(context));
            assert_eq!(fake.sent.borrow().len(), 2);
            // Spotify hides some playlists even in metadata: the same page
            let hidden = "ABCDEF0123456789abcdef";
            let page = service.tracks(Kind::Playlist, hidden, 0).await;
            assert!(page.unwrap().restricted);
            assert_eq!(fake.sent.borrow().len(), 3);
        });
    }

    #[test]
    fn a_track_is_removed_once_and_only_from_the_version_shown() {
        let remove = |answers: &[(u16, Value)]| {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = signed_in(&dir, answers);
            let value = json!({"id": LIST, "uri": SONG, "position": 0, "snapshotId": "v1"});
            let change: Named<PlaylistChange> = read(json!(["remove", value])).unwrap();
            let result = crate::testing::block_local(service.playlist(&change.what));
            let result = result.map(|changed| json!(changed));
            (result.map_err(|e| code(&e).to_owned()), fake.writes())
        };
        let mine = |snapshot| list("me", snapshot);
        let both = || songs("item", &[SONG, OTHER]);
        let removed = || (200, json!({"snapshot_id": "v2"}));
        let sent = || {
            vec![format!(
                r#"DELETE /playlists/{LIST}/items {{"items":[{{"uri":"{SONG}"}}],"snapshot_id":"v1"}}"#
            )]
        };
        let gone = songs("item", &[OTHER]);
        assert_eq!(
            remove(&[mine("v1"), me(), both(), mine("v1"), removed(), gone]),
            (Ok(json!({"snapshotId": "v2"})), sent())
        );
        // Spotify still lists it: reported, and not removed a second time
        let lagging = [
            mine("v1"),
            me(),
            both(),
            mine("v1"),
            removed(),
            both(),
            both(),
            both(),
        ];
        assert_eq!(remove(&lagging), (Err("unconfirmed".into()), sent()));

        let nothing = |error: &str| (Err(error.to_owned()), vec![]);
        assert_eq!(remove(&[mine("v9"), me()]), nothing("conflict"));
        let changed = [mine("v1"), me(), both(), mine("v9")];
        assert_eq!(remove(&changed), nothing("conflict"));
        let twice = [mine("v1"), me(), songs("item", &[SONG, SONG])];
        assert_eq!(remove(&twice), nothing("unsupported"));
        assert_eq!(remove(&[list("other", "v1"), me()]), nothing("restricted"));
    }

    #[test]
    fn a_changed_liked_list_does_not_play_another_track() {
        let dir = crate::testing::Scratch::new();
        let pages = [
            songs("track", &[SONG, OTHER]),
            songs("track", &[OTHER, SONG]),
        ];
        let (service, fake) = signed_in(&dir, &pages);
        let chosen = liked(4);
        crate::testing::block_local(async {
            let body = service.play_body(&chosen).await.unwrap();
            assert_eq!(body, json!({"uris": [SONG, OTHER]}));
            let e = service.play_body(&chosen).await.unwrap_err();
            assert_eq!(code(&e), "conflict");
        });
        assert!(fake.sent.borrow()[0].contains("offset=4"));
    }

    #[test]
    fn a_list_that_changed_is_new_when_it_is_opened_again() {
        let dir = crate::testing::Scratch::new();
        let answers = [
            list("me", "v1"),
            me(),
            songs("item", &[SONG, OTHER]),
            list("me", "v2"),
            list("me", "v2"),
            songs("item", &[OTHER]),
            songs("track", &[SONG]),
            songs("track", &[OTHER]),
            songs("track", &[OTHER]),
        ];
        let (service, _) = signed_in(&dir, &answers);
        let value = json!({"id": LIST, "uri": SONG, "position": 0, "snapshotId": "v1"});
        let change: Named<PlaylistChange> = read(json!(["remove", value])).unwrap();
        crate::testing::block_local(async {
            let open = async || service.tracks(Kind::Playlist, LIST, 0).await.unwrap();
            assert_eq!(open().await.items.len(), 2);
            let e = service.playlist(&change.what).await.err().unwrap();
            assert_eq!(code(&e), "conflict");
            let page = open().await;
            assert_eq!(page.snapshot_id.as_deref(), Some("v2"));
            assert_eq!(page.items.len(), 1);

            let open = async || service.library(Section::Liked, Start::At(0)).await.unwrap();
            assert_eq!(open().await.items[0].item.uri, SONG);
            service.play_body(&liked(0)).await.unwrap_err();
            assert_eq!(open().await.items[0].item.uri, OTHER);
        });
    }

    #[test]
    fn another_account_does_not_get_the_last_ones_pins_and_searches() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = signed_in(&dir, &[me()]);
        let store = service.spotify.store.clone();
        let pin = json!({"uri": format!("spotify:playlist:{LIST}"), "title": "Mine", "extra": "x"});
        crate::testing::block_local(async {
            let pin: Named<PinChange> = read(json!(["add", pin])).unwrap();
            service.pin(pin.what).await.unwrap();
            assert!(store.get("pinned_collections")[0].get("extra").is_none());
            store
                .update(&[
                    ("catalog_account_id", json!("someone else")),
                    ("search_history", json!(["jazz"])),
                ])
                .unwrap();
            service.clone().load_profile().await.unwrap();
        });
        assert_eq!(store.get("pinned_collections"), json!([]));
        assert_eq!(store.get("search_history"), json!([]));
        assert_eq!(store.get("catalog_account_id"), json!("me"));
    }

    /// Nor does the first profile after a damaged ID in the file cost the user anything.
    #[test]
    fn only_the_id_of_another_account_clears_pins_and_searches() {
        for (id, kept) in [
            (json!("me"), true),
            (json!("someone else"), false),
            (Value::Null, true),
            (json!(""), true),
            (json!(false), true),
            (json!(0), true),
            (json!(5), true),
            (json!([]), true),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, _) = signed_in(&dir, &[me()]);
            let store = service.spotify.store.clone();
            let saved = [
                ("catalog_account_id", id.clone()),
                ("search_history", json!(["jazz"])),
                ("pinned_collections", json!([{"uri": SONG}])),
            ];
            store.update(&saved).unwrap();
            crate::testing::block_local(service.load_profile()).unwrap();
            let left =
                ["search_history", "pinned_collections"].map(|key| store.get(key) != json!([]));
            assert_eq!(left, [kept; 2], "{id}");
            assert_eq!(store.get("catalog_account_id"), json!("me"), "{id}");
        }
    }

    #[test]
    fn a_search_shows_its_results_on_a_full_disk_and_saves_the_history_later() {
        let dir = crate::testing::Scratch::new();
        let track = json!({"type": "track", "uri": SONG, "is_playable": true});
        let found = json!({"tracks": {"items": [track], "total": 1, "next": null}});
        let (service, fake) = signed_in(&dir, &[(200, found)]);
        let saved = || {
            let settings = dir.path().join("settings");
            crate::store::Store::new(&settings)
                .unwrap()
                .get("search_history")
        };
        crate::testing::block_local(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            let page = service.search("song", Kind::Track, 0).await;
            dk::fs::fault::clear();
            assert_eq!(fake.sent.borrow().len(), 1);
            let page = page.unwrap();
            assert_eq!(page.items[0].item.uri, SONG);
            assert_eq!(page.total, Some(1.into()));
            assert_eq!(service.search_history(), ["song"]);
            assert_eq!(saved(), Value::Null);
            service.spotify.abandon();
            assert_eq!(saved(), json!(["song"]));
        });
    }

    #[test]
    fn liked_songs_play_without_an_entry_that_cannot() {
        let dir = crate::testing::Scratch::new();
        let entry = |uri: Value| json!({"track": {"type": "track", "uri": uri, "is_playable": 0}});
        let odd = [
            json!("spotify:track:short"),
            json!("spotify:local:A:B:C:1"),
            json!(5),
        ];
        let mut entries = vec![entry(json!(SONG))];
        entries.extend(odd.map(entry));
        let (service, _) = signed_in(&dir, &[(200, json!({"items": entries, "next": null}))]);
        crate::testing::block_local(async {
            let body = service.play_body(&liked(0)).await.unwrap();
            assert_eq!(body, json!({"uris": [SONG]}));
        });
    }

    #[test]
    fn an_odd_entry_takes_its_place_but_not_the_list() {
        let dir = crate::testing::Scratch::new();
        let song =
            json!({"type": "track", "uri": SONG, "name": "Song", "artists": 7, "album": "gone"});
        let page = json!({"items": [null, 5, {"track": null}, {"track": {"type": "ad"}}, {"track": song}],
                          "next": "https://next", "total": 90});
        let (service, _) = signed_in(&dir, &[(200, page), (200, json!([]))]);
        crate::testing::block_local(async {
            let liked = service.library(Section::Liked, Start::At(30)).await;
            let liked = liked.unwrap();
            assert_eq!(liked.items.len(), 1);
            assert_eq!(liked.items[0].position, Some(34));
            assert_eq!(liked.next, Some(Start::At(35)));
            assert_eq!(liked.total, Some(90.into()));
            let error = service.library(Section::Albums, Start::At(0)).await;
            let error = error.err().unwrap();
            assert!(error.message().contains("invalid response"), "{error:?}");
        });
    }

    #[test]
    fn a_repeated_search_moves_up_in_the_history_whatever_its_case() {
        let dir = crate::testing::Scratch::new();
        let nothing = || {
            (
                200,
                json!({"tracks": {"items": [], "next": null, "total": 0}}),
            )
        };
        let (service, _) = signed_in(&dir, &[nothing(), nothing(), nothing()]);
        crate::testing::block_local(async {
            for query in ["Żółć", "jazz", " ŻÓŁĆ\t"] {
                service.search(query, Kind::Track, 0).await.unwrap();
            }
        });
        assert_eq!(service.search_history(), ["ŻÓŁĆ", "jazz"]);
    }

    #[test]
    fn a_page_read_before_a_change_is_not_kept_after_it() {
        for account_changes in [true, false] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = signed_in(&dir, &[songs("track", &[SONG])]);
            crate::testing::block_local(async {
                fake.gate.forget_permits(usize::MAX);
                let reader = service.clone();
                let read = tokio::task::spawn_local(async move {
                    let page = reader.tracks(Kind::Album, LIST, 0).await;
                    page.map(|_| ()).map_err(|e| code(&e).to_owned())
                });
                fake.asked.notified().await;
                if account_changes {
                    service.spotify.close().await;
                } else {
                    service.invalidate_after(None);
                }
                fake.gate.add_permits(1);
                let shown = read.await.unwrap();
                assert_eq!(shown.is_err(), account_changes, "{shown:?}");
                let key = format!("tracks:Album:{LIST}:0");
                assert!(service.answers.pages.get(&key).is_none());
            });
        }
    }

    async fn timer_ends(service: &Service) {
        let ended = async {
            while service.timer_task.borrow().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
        ended.expect("the timer did not end");
    }

    #[test]
    fn a_sleep_timer_that_ran_out_long_ago_pauses_nothing() {
        // seconds that pass while the handheld sleeps, with a timer of one minute
        for (asleep, pauses) in [(90.0, true), (150.0, false), (36_000.0, false)] {
            let dir = crate::testing::Scratch::new();
            let playing = json!({"is_playing": true, "device": {"id": "phone", "is_active": true}});
            let (service, fake) = signed_in(&dir, &[(200, playing), (204, Value::Null)]);
            let clock = crate::sp::tests::Clock;
            crate::testing::block_local(async {
                service.timer(1).await.unwrap();
                clock.pass(0.0, asleep);
                timer_ends(&service).await;
            });
            assert_eq!(fake.writes().len(), usize::from(pauses), "{asleep}");
            let timer = service.timer_status();
            assert!(!timer.active && timer.error.is_none(), "{asleep}");
        }
    }

    #[test]
    fn a_sleep_timer_outlives_a_cancelled_sign_in_but_not_another_account() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = signed_in(&dir, &[me()]);
        let last = [("catalog_account_id", json!("someone else"))];
        service.spotify.store.update(&last).unwrap();
        let port = &crate::spotify::tests::SIGN_IN_PORT;
        let _port = port.lock().unwrap_or_else(|e| e.into_inner());
        crate::testing::block_local(async {
            service.timer(5).await.unwrap();
            service.connect(&"a".repeat(32)).await.unwrap();
            service.cancel_connect().await;
            assert!(service.state().sleep_timer.active);
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(service.state().sleep_timer.active);
            service.clone().load_profile().await.unwrap();
            assert!(!service.state().sleep_timer.active);
        });
    }

    #[test]
    fn the_sleep_timer_pauses_the_device_that_plays() {
        let dir = crate::testing::Scratch::new();
        let playing = json!({"is_playing": true, "device": {"id": "phone", "is_active": true}});
        let (service, fake) = signed_in(&dir, &[(200, playing), (204, Value::Null)]);
        crate::testing::block_local(async {
            service.timer(1).await.unwrap();
            service.timer_deadline.set(Some(crate::sp::mono()));
            timer_ends(&service).await;
        });
        assert_eq!(fake.writes(), ["PUT /me/player/pause?device_id=phone"]);
        assert!(service.timer_error.borrow().is_none());
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn songs_next_to_damaged_entries_are_listed(
            entries in prop::collection::vec(
                prop_oneof![
                    Just((true, json!({"track": {"type": "track", "uri": SONG}}))),
                    any_json().prop_map(|v| (false, v)),
                    any_json().prop_map(|v| (false, json!({"track": v}))),
                ],
                0..8,
            ),
            next in any_json(),
            any in any_json(),
        ) {
            let items: Vec<&Value> = entries.iter().map(|(_, e)| e).collect();
            let page = json!({"items": items, "next": next, "total": 9});
            let dir = crate::testing::Scratch::new();
            let (service, _) = signed_in(&dir, &[(200, page), (200, any)]);
            crate::testing::block_local(async {
                let page = service.library(Section::Liked, Start::At(0)).await.unwrap();
                let shown: Vec<_> = page.items.iter().map(|item| item.position.unwrap() as usize).collect();
                let good: Vec<_> = (0..entries.len()).filter(|i| entries[*i].0).collect();
                prop_assert_eq!(shown, good);
                let _ = service.library(Section::Albums, Start::At(0)).await;
                Ok(())
            })?;
        }
    }
}
