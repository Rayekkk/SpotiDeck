// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The catalog and the library (2.x's `catalog.py`): pages, search, playlists, pins and the sleep timer. Playback
//! commands stay in the service.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::media::{
    KINDS, Kind, List, Maybe, Object, cursor_value, item_id, offset_value, uri_value,
};
use crate::service::Service;
use crate::sp::{code, get, is_sp, mono, now_ms, retry_after, sp, sp_retry, spe, wall};

/// Playlist items: episodes are left out unless asked for.
const ITEM_TYPES: (&str, &str) = ("additional_types", "track,episode");
const REMOVAL_UNCONFIRMED: &str = "Spotify accepted the removal, but it could not be confirmed. Refresh the playlist before trying again.";
const CHANGED: &str = "This playlist changed. Refresh it before editing.";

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

/// What an edit of a playlist needs to know of it.
#[derive(Serialize, Deserialize)]
struct PlaylistInfo {
    snapshot_id: Option<String>,
    total: Option<i64>,
    editable: bool,
}

/// The account's ID in the profile the panel shows.
fn id_of(profile: &Value) -> Option<String> {
    let id = profile["id"].as_str().filter(|id| !id.is_empty());
    id.map(str::to_owned)
}

/// Whether `user` may change the playlist: their own, or one they collaborate on.
fn editable(playlist: &Object, user: Option<&str>) -> bool {
    let owner = playlist.owner.as_ref().and_then(|owner| owner.id.text());
    playlist.collaborative.unwrap_or(false) || owner.is_some() && owner == user
}

impl Service {
    pub(crate) fn catalog_identity(&self) -> u64 {
        if self.catalog_epoch.get() != self.spotify.epoch() {
            self.invalidate();
            self.cancel_timer();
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

    fn pins(&self) -> Vec<Value> {
        let values = self.spotify.store.get_or("pinned_collections", json!([]));
        match values.as_array() {
            Some(list) => list
                .iter()
                .take(12)
                .filter(|v| v.is_object() && get(v, "uri").is_string())
                .cloned()
                .collect(),
            None => vec![],
        }
    }

    pub fn feature_snapshot(&self) -> Value {
        self.catalog_identity();
        let history = self.spotify.store.get_or("search_history", json!([]));
        let history: Vec<Value> = match history.as_array() {
            Some(list) => list
                .iter()
                .take(8)
                .filter(|v| v.is_string())
                .cloned()
                .collect(),
            None => vec![],
        };
        let pins: Vec<Value> = self.pins().iter().map(|v| v["uri"].clone()).collect();
        json!({"pins": pins, "sleepTimer": self.timer_status(), "searchHistory": history,
               "needsReauthorization": self.spotify.needs_reauthorization()})
    }

    pub async fn clear_personal_data(&self) -> Result<(), Error> {
        self.cancel_timer();
        self.spotify.store.update(&[
            ("pinned_collections", json!([])),
            ("search_history", json!([])),
            ("catalog_account_id", Value::Null),
        ])?;
        self.invalidate();
        Ok(())
    }

    pub async fn pin(&self, action: &Value, value: &Value) -> Result<Value, Error> {
        if !crate::sp::one_of(action, &["add", "remove"]) || !value.is_object() {
            return Err(spe("Invalid pinned item."));
        }
        let uri = uri_value(get(value, "uri"), &["album", "playlist", "artist", "show"])?;
        let _catalog = self.catalog_lock.lock().await;
        let mut pins: Vec<Value> = self
            .pins()
            .into_iter()
            .filter(|v| v["uri"] != uri.as_str())
            .collect();
        if action == "add" {
            if pins.len() >= 12 {
                return Err(spe("You can pin up to 12 collections. Unpin one first."));
            }
            let mut parts = uri.split(':').skip(1);
            let (kind, id) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            // Only bounded display metadata is stored, never arbitrary caller properties.
            let text = |key: &str, other: &str| -> String {
                let text = get(value, key).as_str().filter(|text| !text.is_empty());
                text.unwrap_or(other).chars().take(300).collect()
            };
            let image = get(value, "image")
                .as_str()
                .filter(|i| i.starts_with("https://") && i.chars().count() <= 2048)
                .map_or(Value::Null, |i| json!(i));
            pins.push(
                json!({"uri": uri, "id": id, "kind": kind, "title": text("title", "Pinned collection"),
                             "subtitle": text("subtitle", ""), "image": image,
                             "duration": 0, "total": null, "explicit": false, "playable": true}),
            );
        }
        self.spotify
            .store
            .update(&[("pinned_collections", Value::Array(pins.clone()))])?;
        self.cache_pop("library:pinned:0");
        Ok(Value::Array(
            pins.iter().map(|v| v["uri"].clone()).collect(),
        ))
    }

    pub async fn preferences(&self, action: &Value) -> Result<Value, Error> {
        if action != "clear_search_history" {
            return Err(spe("Unknown preference."));
        }
        self.spotify
            .store
            .update(&[("search_history", json!([]))])?;
        Ok(self.feature_snapshot())
    }

    pub async fn library(self: &Rc<Self>, kind: &Value, offset: &Value) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        if kind == "pinned" {
            let start = offset_value(offset)? as usize;
            let pins = self.pins();
            let page: Vec<Value> = pins.iter().skip(start).take(30).cloned().collect();
            return Ok(json!({"items": page, "next": null, "total": pins.len()}));
        }
        let paths = [
            ("playlists", "/me/playlists"),
            ("albums", "/me/albums"),
            ("liked", "/me/tracks"),
            ("artists", "/me/following"),
            ("shows", "/me/shows"),
            ("episodes", "/me/episodes"),
            ("recent", "/me/player/recently-played"),
            ("top_tracks", "/me/top/tracks"),
            ("top_artists", "/me/top/artists"),
        ];
        let Some((kind, path)) = kind
            .as_str()
            .and_then(|k| paths.iter().find(|(n, _)| *n == k))
            .copied()
        else {
            return Err(spe("Invalid library section."));
        };
        let mut params = vec![("limit", "30".to_owned())];
        let cursor_kind = ["artists", "recent"].contains(&kind);
        let mut page_offset = 0;
        if cursor_kind {
            if let Some(cursor) = cursor_value(offset, kind == "artists")? {
                params.push((if kind == "artists" { "after" } else { "before" }, cursor));
            }
            if kind == "artists" {
                params.push(("type", "artist".into()));
            }
        } else {
            page_offset = offset_value(offset)?;
            params.push(("offset", page_offset.to_string()));
        }
        if kind.starts_with("top_") {
            params.push(("time_range", "medium_term".into()));
        }
        let (this, asked) = (self.clone(), offset.as_str().map(str::to_owned));
        let key = format!("library:{kind}:{offset}");
        let result = self
            .cached(
                &key,
                move || async move {
                    let api = &this.spotify;
                    let page: Page<Entry> = match kind {
                        "artists" => {
                            let followed = api.get::<Followed>(path, &params).await?;
                            let artists = followed.unwrap_or_default().artists.0;
                            artists.unwrap_or_default().into()
                        }
                        "playlists" | "top_tracks" | "top_artists" => {
                            let page = api.get::<Page<Object>>(path, &params).await?;
                            page.unwrap_or_default().into()
                        }
                        _ => api.get(path, &params).await?.unwrap_or_default(),
                    };
                    let playlists = kind == "playlists"
                        && page.entries().any(|(_, e)| {
                            e.object().is_some_and(|o| *o.kind == Some(Kind::Playlist))
                        });
                    let user = match this.cache_get("profile").and_then(|(_, p)| id_of(&p)) {
                        None if playlists => this.user_id().await?,
                        known => known,
                    };
                    let mut items = vec![];
                    for (index, entry) in page.entries() {
                        let Some(object) = entry.object() else {
                            continue;
                        };
                        let Some(item) = object.item() else {
                            continue;
                        };
                        let mut item = json!(item);
                        if !["recent", "top_tracks", "top_artists"].contains(&kind) {
                            item["saved"] = json!(true);
                        }
                        if kind == "liked" {
                            item["position"] = json!(page_offset + index);
                            item["source"] = json!("liked");
                        }
                        if kind == "recent" {
                            item["playedAt"] = json!(*entry.played_at);
                        }
                        if kind == "playlists" {
                            item["editable"] = json!(editable(object, user.as_deref()));
                        }
                        items.push(item);
                    }
                    let next = match page.more() {
                        true if cursor_kind => {
                            let cursors = page.cursors.0.unwrap_or_default();
                            let artist = kind == "artists";
                            let next = if artist {
                                cursors.after
                            } else {
                                cursors.before
                            };
                            let next = next.0.filter(|next| Some(next) != asked.as_ref());
                            json!(next.and_then(|next| cursor_value(&json!(next), artist).ok()?))
                        }
                        true => json!(page_offset + page.len()),
                        false => Value::Null,
                    };
                    Ok(json!({"items": items, "next": next, "total": *page.total}))
                },
                60.0,
            )
            .await?;
        self.check_epoch(epoch)?;
        Ok(result)
    }

    /// The signed-in account's ID.
    async fn user_id(self: &Rc<Self>) -> Result<Option<String>, Error> {
        let loader = self.clone();
        let load = move || loader.profile_load();
        Ok(id_of(&self.cached("profile", load, 3600.0).await?))
    }

    pub async fn search(
        self: &Rc<Self>,
        query: &Value,
        kind: &Value,
        offset: &Value,
    ) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        let offset = offset_value(offset)?;
        let stripped = query.as_str().map(|q| q.trim().to_owned());
        let valid = kind.as_str().is_some_and(|k| KINDS.contains(&k))
            && stripped
                .as_ref()
                .is_some_and(|q| (1..=200).contains(&q.chars().count()))
            && offset <= 1000;
        if !valid {
            return Err(spe("Enter a search of 1–200 characters."));
        }
        let (query, kind) = (
            stripped.expect("checked above"),
            kind.as_str().expect("checked above").to_owned(),
        );
        let this = self.clone();
        let (q, k) = (query.clone(), kind.clone());
        let result = self
            .cached(
                &format!("search:{query}:{kind}:{offset}"),
                move || async move {
                    let params = [
                        ("q", q),
                        ("type", k.clone()),
                        ("limit", "10".into()),
                        ("offset", offset.to_string()),
                    ];
                    // one list for each kind searched, named in the plural
                    let found = this
                        .spotify
                        .get::<HashMap<String, Maybe<Page<Object>>>>("/search", &params)
                        .await?;
                    let page = found.unwrap_or_default().remove(&format!("{k}s"));
                    let page = page.and_then(|page| page.0).unwrap_or_default();
                    let items: Vec<_> = page.entries().filter_map(|(_, o)| o.item()).collect();
                    let end = offset + page.len();
                    let next = (page.more() && end <= 1000).then_some(end);
                    Ok(json!({"items": items, "next": next, "total": *page.total}))
                },
                120.0,
            )
            .await?;
        self.check_epoch(epoch)?;
        if offset == 0 {
            let history = self.feature_snapshot()["searchHistory"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let same = query.to_lowercase();
            let mut updated = vec![json!(query)];
            updated.extend(
                history
                    .iter()
                    .filter(|v| v.as_str().unwrap_or("").to_lowercase() != same)
                    .cloned(),
            );
            updated.truncate(8);
            if updated != history {
                // A full disk must not cost the results: the history is saved later.
                self.spotify
                    .store
                    .keep(&[("search_history", Value::Array(updated))])?;
            }
        }
        Ok(result)
    }

    async fn playlist_info(self: &Rc<Self>, id: &str, fresh: bool) -> Result<PlaylistInfo, Error> {
        let (this, id) = (self.clone(), id.to_owned());
        let key = format!("playlist_info:{id}");
        let load = move || async move {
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
                            "Spotify could not confirm this playlist's size. Refresh it before editing.",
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
            Ok(json!(PlaylistInfo {
                snapshot_id: snapshot,
                total,
                editable: editable(&playlist, user.as_deref()),
            }))
        };
        let info = match fresh {
            true => load().await?,
            false => self.cached(&key, load, 30.0).await?,
        };
        serde_json::from_value(info).map_err(|e| Error::new("ValueError", e.to_string()))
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
            "Spotify accepted the removal, but it is not confirmed yet. Refresh the playlist before trying again.",
            "unconfirmed",
        ))
    }

    /// Spotify refused a playlist the user does not own, not a missing permission of this app.
    fn denied(&self, error: &Error) -> bool {
        ["restricted", "not_found"].contains(&code(error)) && !self.spotify.needs_reauthorization()
    }

    pub async fn tracks(
        self: &Rc<Self>,
        kind: &Value,
        id: &Value,
        offset: &Value,
    ) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        let (id, offset) = (item_id(id)?, offset_value(offset)?);
        let path = match kind.as_str() {
            Some("album") => format!("/albums/{id}/tracks"),
            Some("playlist") => format!("/playlists/{id}/items"),
            Some("artist") => format!("/artists/{id}/albums"),
            Some("show") => format!("/shows/{id}/episodes"),
            _ => return Err(spe("This item has no track list.")),
        };
        let kind = kind.as_str().expect("checked above").to_owned();
        let this = self.clone();
        let key = format!("tracks:{kind}:{id}:{offset}");
        let result = self
            .cached(
                &key,
                move || async move {
                    // The artist discography has its own ten-item cap; the other collections still take thirty-item
                    // pages, easier with a controller.
                    let limit = if kind == "artist" { 10 } else { 30 };
                    let mut params = vec![("limit", limit.to_string()), ("offset", offset.to_string())];
                    if kind == "artist" {
                        params.push(("include_groups", "album,single,appears_on,compilation".into()));
                    }
                    let mut info = None;
                    let context = match ["album", "playlist"].contains(&kind.as_str()) {
                        true => json!(format!("spotify:{kind}:{id}")),
                        false => Value::Null,
                    };
                    // Since 2026-02-11 Spotify lists the items only of playlists the user owns or collaborates on
                    // (403 otherwise; its own playlists can be missing even in metadata). Those still play whole.
                    let hidden = json!({"items": [], "next": null, "total": null, "contextUri": context,
                                        "editable": false, "restricted": true});
                    if kind == "playlist" {
                        params.push((ITEM_TYPES.0, ITEM_TYPES.1.into()));
                        match this.playlist_info(&id, false).await {
                            Ok(found) => info = Some(found),
                            Err(e) if is_sp(&e) && code(&e) == "pending" => return Err(e),
                            Err(e) if is_sp(&e) && this.denied(&e) => return Ok(hidden),
                            Err(e) if is_sp(&e) => {}
                            Err(e) => return Err(e),
                        }
                        if let Some(info) = info.as_ref().filter(|info| !info.editable) {
                            let mut hidden = hidden;
                            hidden["snapshotId"] = json!(info.snapshot_id);
                            return Ok(hidden);
                        }
                    }
                    let page = match kind == "playlist" {
                        true => this.spotify.get(&path, &params).await,
                        false => {
                            let page = this.spotify.get::<Page<Object>>(&path, &params).await;
                            page.map(|page| page.map(Page::<Entry>::from))
                        }
                    };
                    let page = match page {
                        Ok(page) => page.unwrap_or_default(),
                        Err(e) if kind == "playlist" && is_sp(&e) && this.denied(&e) => return Ok(hidden),
                        Err(e) => return Err(e),
                    };
                    let mut values = vec![];
                    for (index, entry) in page.entries() {
                        let Some(item) = entry.object().and_then(Object::item) else {
                            continue;
                        };
                        let mut item = json!(item);
                        item["position"] = json!(offset + index);
                        if !context.is_null() {
                            item["contextUri"] = context.clone();
                        }
                        values.push(item);
                    }
                    let next = page.more().then_some(offset + page.len());
                    let mut result = json!({"items": values, "next": next, "total": *page.total,
                                            "contextUri": context});
                    if kind == "playlist" {
                        result["snapshotId"] = json!(info.as_ref().and_then(|i| i.snapshot_id.as_ref()));
                        result["editable"] = json!(info.is_some_and(|info| info.editable));
                    }
                    Ok(result)
                },
                60.0,
            )
            .await?;
        self.check_epoch(epoch)?;
        Ok(result)
    }

    pub async fn library_state(self: &Rc<Self>, uris: &Value) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        let Some(list) = uris.as_array().filter(|l| (1..=40).contains(&l.len())) else {
            return Err(spe("Choose from 1 to 40 library items."));
        };
        let mut values: Vec<String> = vec![];
        for v in list {
            let uri = uri_value(v, KINDS)?;
            if !values.contains(&uri) {
                values.push(uri);
            }
        }
        let this = self.clone();
        let joined = values.join(",");
        let result = self
            .cached(
                &format!("saved:{joined}"),
                move || async move {
                    let uris = [("uris", values.join(","))];
                    let api = &this.spotify;
                    let flags = api
                        .request("GET", "/me/library/contains", &uris, None)
                        .await?;
                    let flags = serde_json::from_value::<Vec<bool>>(flags).ok();
                    let Some(flags) = flags.filter(|flags| flags.len() == values.len()) else {
                        return Err(spe("Spotify returned invalid library state."));
                    };
                    let flags = flags.into_iter().map(Value::Bool);
                    let states: Map<String, Value> = values.into_iter().zip(flags).collect();
                    Ok(json!({"states": states}))
                },
                30.0,
            )
            .await?;
        self.check_epoch(epoch)?;
        Ok(result)
    }

    pub(crate) async fn play_body(&self, value: &Value) -> Result<Value, Error> {
        let Some(map) = value.as_object() else {
            return Err(spe("Choose an item to play."));
        };
        let uri = uri_value(
            get(value, "uri"),
            &["track", "album", "playlist", "episode", "artist"],
        )?;
        let single = uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:");
        let context = get(value, "contextUri");
        let mut body = if !(context.is_null() || context == "") {
            let context = uri_value(context, &["album", "playlist"])?;
            if !single {
                return Err(spe("Choose a track from this collection."));
            }
            let offset = match map.get("position") {
                Some(position) => json!({"position": offset_value(position)?}),
                None => json!({"uri": uri}),
            };
            json!({"context_uri": context, "offset": offset})
        } else if get(value, "source") == "liked" {
            uri_value(&json!(uri), &["track"])?;
            let position = offset_value(get(value, "position"))?;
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
                    return Err(sp(
                        "Liked Songs changed. Refresh the list and choose the track again.",
                        "conflict",
                    ));
                }
                for (_, entry) in page.entries() {
                    let item = entry.object().and_then(Object::item);
                    let uri = item
                        .filter(|item| item.playable)
                        .map(|item| json!(item.uri));
                    // an entry with an address that cannot be played costs only itself
                    uris.extend(uri.and_then(|uri| uri_value(&uri, &["track"]).ok()));
                }
                index += page.len();
                pages += 1;
                if !page.more() {
                    break;
                }
            }
            uris.truncate(100);
            json!({"uris": uris})
        } else if let Some(values) = map.get("uris") {
            let Some(values) = values.as_array().filter(|v| (1..=100).contains(&v.len())) else {
                return Err(spe("Choose up to 100 tracks to play."));
            };
            let values = values
                .iter()
                .map(|v| uri_value(v, &["track", "episode"]))
                .collect::<Result<Vec<String>, Error>>()?;
            let Some(position) = values.iter().position(|v| *v == uri) else {
                return Err(spe("The selected track is not in this queue."));
            };
            json!({"uris": values, "offset": {"position": position}})
        } else if single {
            json!({"uris": [uri]})
        } else {
            json!({"context_uri": uri})
        };
        if let Some(position) = map.get("positionMs") {
            let Some(position) = position.as_i64().filter(|p| (0..=604_800_000).contains(p)) else {
                return Err(spe("Invalid episode playback position."));
            };
            body["position_ms"] = json!(position);
        }
        Ok(body)
    }

    pub async fn playlist(self: &Rc<Self>, action: &Value, value: &Value) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        if !crate::sp::one_of(action, &["create", "add", "remove", "reorder"]) || !value.is_object()
        {
            return Err(spe("Invalid playlist action."));
        }
        let _catalog = self.catalog_lock.lock().await;
        if action == "create" {
            let name = get(value, "name");
            let description = value.get("description").cloned().unwrap_or(json!(""));
            let public = value.get("public").cloned().unwrap_or(json!(false));
            let valid = name
                .as_str()
                .is_some_and(|n| (1..=100).contains(&n.trim().chars().count()))
                && description
                    .as_str()
                    .is_some_and(|d| d.chars().count() <= 300)
                && public.is_boolean();
            if !valid {
                return Err(spe("Enter a playlist name of 1–100 characters."));
            }
            let body = json!({"name": name.as_str().expect("checked above").trim(),
                              "description": description, "public": public});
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
            self.invalidate_after_command("library", &Value::Null);
            return Ok(json!({"item": made.item(), "snapshotId": *made.snapshot_id}));
        }
        let id = item_id(get(value, "id"))?;
        let info = self.playlist_info(&id, true).await?;
        self.check_epoch(epoch)?;
        if !info.editable {
            return Err(sp(
                "You can edit only your playlists or playlists you collaborate on.",
                "restricted",
            ));
        }
        let path = format!("/playlists/{id}/items");
        let mut removed = None;
        let (method, body) = if action == "add" {
            let Some(uris) = get(value, "uris")
                .as_array()
                .filter(|u| (1..=100).contains(&u.len()))
            else {
                return Err(spe("Choose from 1 to 100 tracks or episodes."));
            };
            let uris = uris
                .iter()
                .map(|v| uri_value(v, &["track", "episode"]))
                .collect::<Result<Vec<String>, Error>>()?;
            ("POST", json!({"uris": uris}))
        } else {
            let snapshot = get(value, "snapshotId").as_str().unwrap_or("").to_owned();
            if !(1..=512).contains(&snapshot.chars().count())
                || info.snapshot_id.as_ref() != Some(&snapshot)
            {
                return Err(sp(CHANGED, "conflict"));
            }
            let position = offset_value(get(value, "position"))?;
            let Some(total) = info.total.filter(|total| position < *total) else {
                return Err(sp(CHANGED, "conflict"));
            };
            if action == "remove" {
                let uri = uri_value(get(value, "uri"), &["track", "episode"])?;
                // The API documents removal by URI, which removes every occurrence: an ambiguous duplicate is refused
                // rather than sending an undocumented positions property that may be ignored.
                let (mut index, mut occurrences, mut selected) = (0, 0, false);
                while index < total {
                    let page = self.playlist_page(&path, index).await?;
                    self.check_epoch(epoch)?;
                    if page.len() == 0 {
                        return Err(sp(CHANGED, "conflict"));
                    }
                    for (relative, entry) in page.entries() {
                        if entry.uri() == Some(uri.as_str()) {
                            occurrences += 1;
                            selected |= index + relative == position;
                        }
                    }
                    if occurrences > 1 {
                        return Err(sp(
                            "This track occurs more than once. Remove the selected copy in Spotify; its API cannot safely remove just this occurrence.",
                            "unsupported",
                        ));
                    }
                    index += page.len();
                }
                let latest = self.playlist_info(&id, true).await?;
                self.check_epoch(epoch)?;
                if !selected || occurrences != 1 || latest.snapshot_id.as_ref() != Some(&snapshot) {
                    return Err(sp(CHANGED, "conflict"));
                }
                let body = json!({"items": [{"uri": uri}], "snapshot_id": snapshot});
                removed = Some(uri);
                ("DELETE", body)
            } else {
                let target = offset_value(get(value, "insertBefore"))?;
                if target > total {
                    return Err(spe("Invalid playlist position."));
                }
                if target == position || target == position + 1 {
                    return Ok(json!({"snapshotId": snapshot}));
                }
                (
                    "PUT",
                    json!({"range_start": position, "range_length": 1, "insert_before": target,
                               "snapshot_id": snapshot}),
                )
            }
        };
        self.check_epoch(epoch)?;
        let data = self
            .spotify
            .request(method, &path, &[], Some(&body))
            .await?;
        self.check_epoch(epoch)?;
        let changed = Maybe::<Object>::read(data).0.unwrap_or_default();
        let snapshot = changed.snapshot_id.0;
        self.remember_playlist_version(&id, snapshot.as_deref(), info.snapshot_id.as_deref());
        self.invalidate_after_command("library", &Value::Null);
        if let Some(uri) = removed
            && let Err(e) = self.confirm_playlist_removal(&id, &uri, epoch).await
        {
            if !is_sp(&e) || ["auth", "unconfirmed"].contains(&code(&e)) {
                return Err(e);
            }
            return Err(sp_retry(
                REMOVAL_UNCONFIRMED,
                "unconfirmed",
                retry_after(&e),
            ));
        }
        Ok(json!({"snapshotId": snapshot}))
    }

    pub fn timer_status(&self) -> Value {
        let remaining = match (self.timer_deadline.get(), self.timer_ends.get()) {
            (Some(deadline), Some(ends)) => {
                let left = (deadline - mono()).min((ends as f64 - wall() * 1000.0) / 1000.0);
                left.ceil().max(0.0) as i64
            }
            _ => 0,
        };
        let active = self
            .timer_task
            .borrow()
            .as_ref()
            .is_some_and(|(_, t)| !t.is_finished());
        json!({"active": active, "endsAt": self.timer_ends.get(), "remaining": remaining,
               "error": *self.timer_error.borrow()})
    }

    pub(crate) fn cancel_timer(&self) {
        if let Some((_, task)) = self.timer_task.borrow_mut().take() {
            task.abort();
        }
        self.timer_deadline.set(None);
        self.timer_ends.set(None);
        *self.timer_error.borrow_mut() = None;
    }

    pub async fn timer(self: &Rc<Self>, minutes: &Value) -> Result<Value, Error> {
        self.catalog_identity();
        let Some(minutes) = minutes.as_i64().filter(|m| (0..=240).contains(m)) else {
            return Err(spe(
                "Choose a sleep timer from 1 to 240 minutes, or 0 to cancel.",
            ));
        };
        // its own lock: catalog_lock is held across Spotify requests
        let _lock = self.timer_lock.lock().await;
        let previous = self.timer_task.borrow_mut().take();
        self.cancel_timer();
        if let Some((_, task)) = previous {
            task.abort();
            let _ = task.await;
        }
        if minutes > 0 {
            self.timer_deadline
                .set(Some(mono() + minutes as f64 * 60.0));
            self.timer_ends.set(Some(now_ms() + minutes * 60_000));
            let id = self.timer_task_id();
            let (this, epoch) = (self.clone(), self.spotify.epoch());
            let task = tokio::task::spawn_local(async move { this.run_timer(epoch, id).await });
            *self.timer_task.borrow_mut() = Some((id, task));
        }
        Ok(self.timer_status())
    }

    fn timer_task_id(&self) -> u64 {
        // the generation is not a task id: a counter of its own keeps the timer's identity
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    async fn run_timer(self: Rc<Self>, epoch: u64, id: u64) {
        let this = self.clone();
        let result = crate::service::caught(async move {
            while !this.closed.get() && epoch == this.spotify.epoch() {
                let remaining = this.timer_status()["remaining"].as_i64().unwrap_or(0);
                if remaining <= 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(remaining.min(1) as u64)).await;
            }
            if !this.closed.get() && epoch == this.spotify.epoch() {
                // No automatic retries: after a timed-out pause the user may resume on another device on purpose.
                this.cache_pop("playback");
                this.command(&json!("pause"), &Value::Null).await?;
            }
            Ok::<(), Error>(())
        })
        .await
        .and_then(|r| r);
        if let Err(e) = result {
            *self.timer_error.borrow_mut() = Some(match is_sp(&e) {
                true => e.message().to_owned(),
                false => "The sleep timer could not pause Spotify.".into(),
            });
        }
        let current = self
            .timer_task
            .borrow()
            .as_ref()
            .is_some_and(|(n, _)| *n == id);
        if current {
            self.timer_task.borrow_mut().take();
            self.timer_deadline.set(None);
            self.timer_ends.set(None);
        }
    }

    pub(crate) async fn catalog_close(&self) {
        let task = self.timer_task.borrow_mut().take();
        self.cancel_timer();
        if let Some((_, task)) = task {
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
        let store = Rc::new(crate::store::Store::new(&dir.path().join("settings")).unwrap());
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
                let minutes = json!(minutes);
                let set = tokio::time::timeout(Duration::from_secs(2), service.timer(&minutes));
                let status = set.await.expect("the timer waited").unwrap();
                assert_eq!(status["active"], json!(active));
            }
        });
    }

    #[test]
    fn two_timers_set_at_once_leave_one_running() {
        let dir = crate::testing::Scratch::new();
        let service = service(&dir);
        crate::testing::block_local(async {
            service.timer(&json!(1)).await.unwrap();
            // a running timer holds the service
            let one = Rc::strong_count(&service);
            let (five, ten) = (json!(5), json!(10));
            let (a, b) = tokio::join!(service.timer(&five), service.timer(&ten));
            a.unwrap();
            b.unwrap();
            assert_eq!(Rc::strong_count(&service), one);
            service.timer(&json!(0)).await.unwrap();
        });
    }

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
        let kind = json!("playlist");
        crate::testing::block_local(async {
            let page = service.tracks(&kind, &json!(LIST), &json!(0)).await;
            let page = page.unwrap();
            assert_eq!(page["restricted"], json!(true));
            assert_eq!(
                page["contextUri"],
                json!(format!("spotify:playlist:{LIST}"))
            );
            assert_eq!(fake.sent.borrow().len(), 2);
            // Spotify hides some playlists even in metadata: the same page
            let hidden = json!("ABCDEF0123456789abcdef");
            let page = service.tracks(&kind, &hidden, &json!(0)).await.unwrap();
            assert_eq!(page["restricted"], json!(true));
            assert_eq!(fake.sent.borrow().len(), 3);
        });
    }

    #[test]
    fn a_track_is_removed_once_and_only_from_the_version_shown() {
        let remove = |answers: &[(u16, Value)]| {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = signed_in(&dir, answers);
            let value = json!({"id": LIST, "uri": SONG, "position": 0, "snapshotId": "v1"});
            let result = crate::testing::block_local(service.playlist(&json!("remove"), &value));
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
        let chosen = json!({"uri": SONG, "source": "liked", "position": 4});
        crate::testing::block_local(async {
            let body = service.play_body(&chosen).await.unwrap();
            assert_eq!(body, json!({"uris": [SONG, OTHER]}));
            let e = service.play_body(&chosen).await.unwrap_err();
            assert_eq!(code(&e), "conflict");
        });
        assert!(fake.sent.borrow()[0].contains("offset=4"));
    }

    #[test]
    fn another_account_does_not_get_the_last_ones_pins_and_searches() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = signed_in(&dir, &[me()]);
        let store = service.spotify.store.clone();
        let pin = json!({"uri": format!("spotify:playlist:{LIST}"), "title": "Mine", "extra": "x"});
        crate::testing::block_local(async {
            service.pin(&json!("add"), &pin).await.unwrap();
            assert!(store.get("pinned_collections")[0].get("extra").is_none());
            store
                .update(&[
                    ("catalog_account_id", json!("someone else")),
                    ("search_history", json!(["jazz"])),
                ])
                .unwrap();
            service.clone().profile_load().await.unwrap();
        });
        assert_eq!(store.get("pinned_collections"), json!([]));
        assert_eq!(store.get("search_history"), json!([]));
        assert_eq!(store.get("catalog_account_id"), json!("me"));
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
            let (query, kind) = (json!("song"), json!("track"));
            let page = service.search(&query, &kind, &json!(0)).await;
            dk::fs::fault::clear();
            assert_eq!(fake.sent.borrow().len(), 1);
            let page = page.unwrap();
            assert_eq!(page["items"][0]["uri"], json!(SONG));
            assert_eq!(page["total"], json!(1));
            let history = service.feature_snapshot()["searchHistory"].clone();
            assert_eq!(history, json!(["song"]));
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
            let chosen = json!({"uri": SONG, "source": "liked", "position": 0});
            let body = service.play_body(&chosen).await.unwrap();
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
            let liked = service.library(&json!("liked"), &json!(30)).await.unwrap();
            assert_eq!(liked["items"].as_array().unwrap().len(), 1, "{liked}");
            assert_eq!(liked["items"][0]["position"], 34);
            assert_eq!((&liked["next"], &liked["total"]), (&json!(35), &json!(90)));
            let error = service.library(&json!("albums"), &json!(0)).await;
            let error = error.unwrap_err();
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
                let (query, kind) = (json!(query), json!("track"));
                service.search(&query, &kind, &json!(0)).await.unwrap();
            }
        });
        let history = service.feature_snapshot()["searchHistory"].clone();
        assert_eq!(history, json!(["ŻÓŁĆ", "jazz"]));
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
                    let (album, id, first) = (json!("album"), json!(LIST), json!(0));
                    let page = reader.tracks(&album, &id, &first).await;
                    page.map(|_| ()).map_err(|e| code(&e).to_owned())
                });
                fake.asked.notified().await;
                if account_changes {
                    service.spotify.close().await;
                } else {
                    service.invalidate_after_command("library", &Value::Null);
                }
                fake.gate.add_permits(1);
                let shown = read.await.unwrap();
                assert_eq!(shown.is_err(), account_changes, "{shown:?}");
                let key = format!("tracks:album:{LIST}:0");
                assert!(service.cache_get(&key).is_none());
            });
        }
    }

    #[test]
    fn the_sleep_timer_pauses_the_device_that_plays() {
        let dir = crate::testing::Scratch::new();
        let playing = json!({"is_playing": true, "device": {"id": "phone", "is_active": true}});
        let (service, fake) = signed_in(&dir, &[(200, playing), (204, Value::Null)]);
        crate::testing::block_local(async {
            service.timer(&json!(1)).await.unwrap();
            service.timer_deadline.set(Some(crate::sp::mono()));
            let pause = async {
                while service.timer_task.borrow().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let ended = tokio::time::timeout(Duration::from_secs(5), pause).await;
            ended.expect("the timer did not end");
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
                let page = service.library(&json!("liked"), &json!(0)).await.unwrap();
                let shown: Vec<&Value> = page["items"].as_array().unwrap().iter().map(|i| &i["position"]).collect();
                let good: Vec<Value> = (0..entries.len()).filter(|i| entries[*i].0).map(|i| json!(i)).collect();
                prop_assert_eq!(shown, good.iter().collect::<Vec<_>>());
                let _ = service.library(&json!("albums"), &json!(0)).await;
                Ok(())
            })?;
        }
    }
}
