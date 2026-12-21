// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The catalog and the library (2.x's `catalog.py`): pages, search, playlists, pins and the sleep timer. Playback
//! commands stay in the service.

use std::rc::Rc;
use std::time::Duration;

use crate::py::{str_of_marked, truthy};
use dk::Error;
use serde_json::{Map, Value, json};

use crate::media::{KINDS, cursor_value, item_id, iterate, media1, offset_value, or, uri_value};
use crate::service::Service;
use crate::sp::{code, get, int, is_sp, mono, now_ms, oget, retry_after, sp, sp_retry, spe, wall};

/// Playlist items: episodes are left out unless asked for.
const ITEM_TYPES: (&str, &str) = ("additional_types", "track,episode");
const CHANGED: &str = "This playlist changed. Refresh it before editing.";

/// `wrapper.get("item", wrapper.get("track"))` of a playlist entry.
fn entry_item(wrapper: &Value) -> Value {
    match wrapper.as_object() {
        Some(map) => map
            .get("item")
            .or_else(|| map.get("track"))
            .cloned()
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

/// `{**data, key: value, ...}` of a dict (TypeError for anything else, as `**` raises).
fn merged(data: &Value, values: &[(&str, Value)]) -> Result<Value, Error> {
    let Some(map) = data.as_object() else {
        return Err(crate::sp::type_error(format!(
            "'{}' object is not a mapping",
            crate::sp::type_name(data)
        )));
    };
    let mut map = map.clone();
    for (k, v) in values {
        map.insert((*k).into(), v.clone());
    }
    Ok(Value::Object(map))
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
            let title = str_of_marked(or(get(value, "title"), &json!("Pinned collection")));
            let subtitle = str_of_marked(or(get(value, "subtitle"), &json!("")));
            let image = get(value, "image")
                .as_str()
                .filter(|i| i.starts_with("https://") && i.chars().count() <= 2048)
                .map_or(Value::Null, |i| json!(i));
            pins.push(
                json!({"uri": uri, "id": id, "kind": kind, "title": crate::py::head(&title, 300),
                             "subtitle": crate::py::head(&subtitle, 300), "image": image,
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
        crate::sp::hashable(kind)?;
        let Some((kind, path)) = kind
            .as_str()
            .and_then(|k| paths.iter().find(|(n, _)| *n == k))
            .copied()
        else {
            return Err(spe("Invalid library section."));
        };
        let mut params: Vec<(String, Value)> = vec![("limit".into(), json!(30))];
        let cursor_kind = ["artists", "recent"].contains(&kind);
        let mut page_offset = 0;
        if cursor_kind {
            if let Some(cursor) = cursor_value(offset, kind == "artists")? {
                params.push((
                    if kind == "artists" { "after" } else { "before" }.into(),
                    json!(cursor),
                ));
            }
            if kind == "artists" {
                params.push(("type".into(), json!("artist")));
            }
        } else {
            page_offset = offset_value(offset)?;
            params.push(("offset".into(), json!(page_offset)));
        }
        if kind.starts_with("top_") {
            params.push(("time_range".into(), json!("medium_term")));
        }
        let (this, offset_raw) = (self.clone(), offset.clone());
        let key = format!("library:{kind}:{}", str_of_marked(offset));
        let result = self
            .cached(
                &key,
                move || async move {
                    let params: Vec<(&str, Value)> = params
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.clone()))
                        .collect();
                    let mut data = this.spotify.request("GET", path, &params, None).await?;
                    if kind == "artists" {
                        data = or(oget(&data, "artists")?, &json!({})).clone();
                    }
                    let raw = iterate(or(oget(&data, "items")?, &json!([])))?;
                    let profile = this.cache_get("profile");
                    let mut user = profile.map_or(Value::Null, |(_, p)| get(&p, "id").clone());
                    if kind == "playlists"
                        && !truthy(&user)
                        && raw
                            .iter()
                            .any(|e| e.is_object() && get(e, "type") == "playlist")
                    {
                        let loader = this.clone();
                        let profile = this
                            .cached("profile", move || loader.profile_load(), 3600.0)
                            .await?;
                        user = oget(&profile, "id")?.clone();
                    }
                    let wrapper = match kind {
                        "albums" => Some("album"),
                        "liked" | "recent" => Some("track"),
                        "shows" => Some("show"),
                        "episodes" => Some("episode"),
                        _ => None,
                    };
                    let mut items = vec![];
                    for (index, entry) in raw.iter().enumerate() {
                        if !entry.is_object() {
                            continue;
                        }
                        let mut item = media1(match wrapper {
                            Some(w) => get(entry, w),
                            None => entry,
                        })?;
                        if !truthy(&item) {
                            continue;
                        }
                        if [
                            "albums",
                            "liked",
                            "shows",
                            "episodes",
                            "artists",
                            "playlists",
                        ]
                        .contains(&kind)
                        {
                            item["saved"] = json!(true);
                        }
                        if kind == "liked" {
                            item["position"] = json!(page_offset + index as i64);
                            item["source"] = json!("liked");
                        }
                        if kind == "recent" {
                            item["playedAt"] = get(entry, "played_at").clone();
                        }
                        if kind == "playlists" {
                            let owned =
                                truthy(&user) && crate::py::eq(get(&item, "ownerId"), &user);
                            item["editable"] = json!(truthy(get(&item, "collaborative")) || owned);
                        }
                        items.push(item);
                    }
                    let mut next = Value::Null;
                    if truthy(oget(&data, "next")?) && !raw.is_empty() {
                        if cursor_kind {
                            let cursors = or(oget(&data, "cursors")?, &json!({})).clone();
                            let candidate =
                                oget(&cursors, if kind == "artists" { "after" } else { "before" })?
                                    .clone();
                            if truthy(&candidate)
                                && !crate::py::eq(&candidate, &offset_raw)
                                && let Ok(Some(cursor)) = cursor_value(
                                    &json!(str_of_marked(&candidate)),
                                    kind == "artists",
                                )
                            {
                                next = json!(cursor);
                            }
                        } else {
                            next = json!(page_offset + raw.len() as i64);
                        }
                    }
                    Ok(json!({"items": items, "next": next, "total": oget(&data, "total")?}))
                },
                60.0,
            )
            .await?;
        self.check_epoch(epoch)?;
        Ok(result)
    }

    pub async fn search(
        self: &Rc<Self>,
        query: &Value,
        kind: &Value,
        offset: &Value,
    ) -> Result<Value, Error> {
        let epoch = self.catalog_identity();
        let offset = offset_value(offset)?;
        let stripped = query.as_str().map(|q| crate::py::strip(q).to_owned());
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
                        ("q", json!(q)),
                        ("type", json!(k)),
                        ("limit", json!(10)),
                        ("offset", json!(offset)),
                    ];
                    let response = this
                        .spotify
                        .request("GET", "/search", &params, None)
                        .await?;
                    let data = or(oget(&response, &format!("{k}s"))?, &json!({})).clone();
                    let raw = iterate(or(oget(&data, "items")?, &json!([])))?;
                    let mut items = vec![];
                    for entry in &raw {
                        let item = media1(entry)?;
                        if truthy(&item) {
                            items.push(item);
                        }
                    }
                    let end = offset + raw.len() as i64;
                    let next = match truthy(oget(&data, "next")?) && !raw.is_empty() && end <= 1000
                    {
                        true => json!(end),
                        false => Value::Null,
                    };
                    Ok(json!({"items": items, "next": next, "total": oget(&data, "total")?}))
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
            let folded = crate::py::casefold(&query);
            let mut updated = vec![json!(query)];
            updated.extend(
                history
                    .iter()
                    .filter(|v| crate::py::casefold(v.as_str().unwrap_or("")) != folded)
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

    async fn playlist_info(self: &Rc<Self>, id: &str, fresh: bool) -> Result<Value, Error> {
        let (this, id) = (self.clone(), id.to_owned());
        let key = format!("playlist_info:{id}");
        let load = move || async move {
            let fields = json!("id,uri,name,owner(id),collaborative,snapshot_id,items(total)");
            let mut data = this
                .spotify
                .request(
                    "GET",
                    &format!("/playlists/{id}"),
                    &[("fields", fields)],
                    None,
                )
                .await?;
            let known = this
                .playlist_versions
                .borrow()
                .iter()
                .find(|(k, _)| *k == id)
                .map(|(_, v)| v.clone());
            if let Some((epoch, current, stale)) =
                known.filter(|(e, _, _)| *e == this.spotify.epoch())
            {
                let snapshot = oget(&data, "snapshot_id")?.clone();
                let _ = epoch;
                if stale.iter().any(|s| crate::py::eq(s, &snapshot)) {
                    // Spotify's playlist metadata can keep an old snapshot long after item reads and changes show the
                    // new contents: keep our acknowledged version and take the count from the items.
                    let params = [
                        ("offset", json!(0)),
                        ("limit", json!(1)),
                        (ITEM_TYPES.0, json!(ITEM_TYPES.1)),
                    ];
                    let count = this
                        .spotify
                        .request("GET", &format!("/playlists/{id}/items"), &params, None)
                        .await?;
                    let total = get(&count, "total");
                    let Some(total) = int(total).filter(|t| *t >= 0) else {
                        return Err(sp_retry(
                            "Spotify could not confirm this playlist's size. Refresh it before editing.",
                            "pending",
                            1,
                        ));
                    };
                    data = merged(
                        &data,
                        &[
                            ("snapshot_id", json!(current)),
                            ("items", json!({"total": total})),
                        ],
                    )?;
                } else if !crate::py::eq(&snapshot, &json!(current)) {
                    this.remember_playlist_version(&id, &snapshot, &json!(current));
                }
            }
            let loader = this.clone();
            let profile = this
                .cached("profile", move || loader.profile_load(), 3600.0)
                .await?;
            let user = oget(&profile, "id")?.clone();
            let owner = or(oget(&data, "owner")?, &json!({})).clone();
            let owned = truthy(&user) && crate::py::eq(oget(&owner, "id")?, &user);
            let editable = truthy(oget(&data, "collaborative")?) || owned;
            merged(&data, &[("editable", json!(editable))])
        };
        match fresh {
            true => load().await,
            false => self.cached(&key, load, 30.0).await,
        }
    }

    fn remember_playlist_version(&self, id: &str, snapshot: &Value, previous: &Value) {
        let Some(snapshot) = snapshot
            .as_str()
            .filter(|s| !s.is_empty() && s.chars().count() <= 512)
        else {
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
        let mut stale: Vec<Value> = known.as_ref().map_or(vec![], |(_, _, s)| s.clone());
        if truthy(previous) && previous != snapshot && !stale.contains(previous) {
            stale.push(previous.clone());
        }
        if let Some((_, current, _)) = &known
            && current != snapshot
            && !stale.contains(&json!(current))
        {
            stale.push(json!(current));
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

    async fn confirm_playlist_removal(&self, id: &str, uri: &str, epoch: u64) -> Result<(), Error> {
        let path = format!("/playlists/{id}/items");
        for delay in [0.0, 0.2, 0.5] {
            if delay > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            let (mut index, mut present) = (0usize, false);
            while index <= 100_000 {
                let params = [
                    ("offset", json!(index)),
                    ("limit", json!(50)),
                    (ITEM_TYPES.0, json!(ITEM_TYPES.1)),
                ];
                let data = self.spotify.request("GET", &path, &params, None).await?;
                self.check_epoch(epoch)?;
                let Some(raw) = data
                    .as_object()
                    .and_then(|d| d.get("items"))
                    .and_then(Value::as_array)
                else {
                    return Err(sp(
                        "Spotify accepted the removal, but it could not be confirmed. Refresh the playlist before trying again.",
                        "unconfirmed",
                    ));
                };
                if raw
                    .iter()
                    .any(|w| get(&entry_item(w), "uri") == uri && entry_item(w).is_object())
                {
                    present = true;
                }
                if present {
                    break;
                }
                if !truthy(get(&data, "next")) {
                    return Ok(());
                }
                if raw.is_empty() {
                    break;
                }
                index += raw.len();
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
        crate::sp::hashable(kind)?;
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
                    let mut params: Vec<(&str, Value)> =
                        vec![("limit", json!(if kind == "artist" { 10 } else { 30 })), ("offset", json!(offset))];
                    if kind == "artist" {
                        params.push(("include_groups", json!("album,single,appears_on,compilation")));
                    }
                    let mut info = json!({});
                    let context = match ["album", "playlist"].contains(&kind.as_str()) {
                        true => json!(format!("spotify:{kind}:{id}")),
                        false => Value::Null,
                    };
                    // Since 2026-02-11 Spotify lists the items only of playlists the user owns or collaborates on
                    // (403 otherwise; its own playlists can be missing even in metadata). Those still play whole.
                    let hidden = json!({"items": [], "next": null, "total": null, "contextUri": context,
                                        "editable": false, "restricted": true});
                    if kind == "playlist" {
                        params.push((ITEM_TYPES.0, json!(ITEM_TYPES.1)));
                        match this.playlist_info(&id, false).await {
                            Ok(found) => info = found,
                            Err(e) if is_sp(&e) && code(&e) == "pending" => return Err(e),
                            Err(e) if is_sp(&e) && this.denied(&e) => return Ok(hidden),
                            Err(e) if is_sp(&e) => {}
                            Err(e) => return Err(e),
                        }
                        if truthy(&info) && !truthy(get(&info, "editable")) {
                            return merged(&hidden, &[("snapshotId", get(&info, "snapshot_id").clone())]);
                        }
                    }
                    let data = match this.spotify.request("GET", &path, &params, None).await {
                        Ok(data) => data,
                        Err(e) if kind == "playlist" && is_sp(&e) && this.denied(&e) => return Ok(hidden),
                        Err(e) => return Err(e),
                    };
                    let raw = iterate(or(oget(&data, "items")?, &json!([])))?;
                    let mut values = vec![];
                    for (index, entry) in raw.iter().enumerate() {
                        if !entry.is_object() {
                            continue;
                        }
                        let source = match kind == "playlist" {
                            true => entry_item(entry),
                            false => entry.clone(),
                        };
                        let mut item = media1(&source)?;
                        if truthy(&item) {
                            item["position"] = json!(offset + index as i64);
                            if !context.is_null() {
                                item["contextUri"] = context.clone();
                            }
                            values.push(item);
                        }
                    }
                    let next = match truthy(oget(&data, "next")?) && !raw.is_empty() {
                        true => json!(offset + raw.len() as i64),
                        false => Value::Null,
                    };
                    let mut result = json!({"items": values, "next": next, "total": oget(&data, "total")?,
                                            "contextUri": context});
                    if kind == "playlist" {
                        result["snapshotId"] = get(&info, "snapshot_id").clone();
                        result["editable"] = info.get("editable").cloned().unwrap_or(json!(false));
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
                    let flags = this
                        .spotify
                        .request(
                            "GET",
                            "/me/library/contains",
                            &[("uris", json!(values.join(",")))],
                            None,
                        )
                        .await?;
                    let valid = flags.as_array().is_some_and(|f| {
                        f.len() == values.len() && f.iter().all(Value::is_boolean)
                    });
                    if !valid {
                        return Err(spe("Spotify returned invalid library state."));
                    }
                    let states: Map<String, Value> = values
                        .iter()
                        .cloned()
                        .zip(flags.as_array().expect("checked above").iter().cloned())
                        .collect();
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
        let mut body = if truthy(context) {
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
            let position = offset_value(get(value, "position"))?;
            let epoch = self.spotify.epoch();
            let (mut uris, mut index, mut pages): (Vec<String>, i64, u32) = (vec![], position, 0);
            // The Web API takes at most 100 explicit tracks: read forward across the panel's pages, so a choice near
            // a page boundary still has a queue.
            while uris.len() < 100 && pages < 4 {
                let params = [
                    ("offset", json!(index)),
                    ("limit", json!(50.min(100 - uris.len()))),
                ];
                let data = self
                    .spotify
                    .request("GET", "/me/tracks", &params, None)
                    .await?;
                self.check_epoch(epoch)?;
                let raw = iterate(or(oget(&data, "items")?, &json!([])))?;
                if pages == 0 {
                    let first = raw.first();
                    let matches = first.is_some_and(|f| {
                        f.is_object() && get(or(get(f, "track"), &json!({})), "uri") == uri.as_str()
                    });
                    if !matches {
                        return Err(sp(
                            "Liked Songs changed. Refresh the list and choose the track again.",
                            "conflict",
                        ));
                    }
                }
                for entry in &raw {
                    let item = media1(match entry.is_object() {
                        true => get(entry, "track"),
                        false => &Value::Null,
                    })?;
                    if truthy(&item) && truthy(&item["playable"]) {
                        uris.push(uri_value(&item["uri"], &["track"])?);
                    }
                }
                index += raw.len() as i64;
                pages += 1;
                if raw.is_empty() || !truthy(oget(&data, "next")?) {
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
            let Some(position) = int(position).filter(|p| (0..=604_800_000).contains(p)) else {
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
                .is_some_and(|n| (1..=100).contains(&crate::py::strip(n).chars().count()))
                && description
                    .as_str()
                    .is_some_and(|d| d.chars().count() <= 300)
                && public.is_boolean();
            if !valid {
                return Err(spe("Enter a playlist name of 1–100 characters."));
            }
            let body = json!({"name": crate::py::strip(name.as_str().expect("checked above")),
                              "description": description, "public": public});
            let data = self
                .spotify
                .request("POST", "/me/playlists", &[], Some(&body))
                .await?;
            self.check_epoch(epoch)?;
            if data.is_object() && truthy(get(&data, "id")) {
                let id = str_of_marked(get(&data, "id"));
                self.remember_playlist_version(&id, get(&data, "snapshot_id"), &Value::Null);
            }
            self.invalidate_after_command("library", &Value::Null);
            let snapshot = match truthy(&data) {
                true => oget(&data, "snapshot_id")?.clone(),
                false => Value::Null,
            };
            return Ok(json!({"item": media1(&data)?, "snapshotId": snapshot}));
        }
        let id = item_id(get(value, "id"))?;
        let info = self.playlist_info(&id, true).await?;
        self.check_epoch(epoch)?;
        if !truthy(&info["editable"]) {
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
            let snapshot = get(value, "snapshotId");
            let valid = snapshot
                .as_str()
                .is_some_and(|s| (1..=512).contains(&s.chars().count()))
                && crate::py::eq(snapshot, get(&info, "snapshot_id"));
            if !valid {
                return Err(sp(CHANGED, "conflict"));
            }
            let snapshot = snapshot.as_str().expect("checked above").to_owned();
            let position = offset_value(get(value, "position"))?;
            let items = or(get(&info, "items"), or(get(&info, "tracks"), &json!({}))).clone();
            let total = oget(&items, "total")?;
            let Some(total) = int(total).filter(|t| position < *t) else {
                return Err(sp(CHANGED, "conflict"));
            };
            if action == "remove" {
                let uri = uri_value(get(value, "uri"), &["track", "episode"])?;
                // The API documents removal by URI, which removes every occurrence: an ambiguous duplicate is refused
                // rather than sending an undocumented positions property that may be ignored.
                let (mut index, mut occurrences, mut selected) = (0i64, 0, Value::Null);
                while index < total {
                    let params = [
                        ("offset", json!(index)),
                        ("limit", json!(50)),
                        (ITEM_TYPES.0, json!(ITEM_TYPES.1)),
                    ];
                    let entry = self.spotify.request("GET", &path, &params, None).await?;
                    self.check_epoch(epoch)?;
                    let raw = iterate(or(oget(&entry, "items")?, &json!([])))?;
                    if raw.is_empty() {
                        return Err(sp(CHANGED, "conflict"));
                    }
                    for (relative, wrapper) in raw.iter().enumerate() {
                        let found = entry_item(wrapper);
                        let found_uri = match found.is_object() {
                            true => get(&found, "uri").clone(),
                            false => Value::Null,
                        };
                        if found_uri == uri.as_str() {
                            occurrences += 1;
                        }
                        if index + relative as i64 == position {
                            selected = found_uri;
                        }
                    }
                    if occurrences > 1 {
                        return Err(sp(
                            "This track occurs more than once. Remove the selected copy in Spotify; its API cannot safely remove just this occurrence.",
                            "unsupported",
                        ));
                    }
                    index += raw.len() as i64;
                }
                let latest = self.playlist_info(&id, true).await?;
                self.check_epoch(epoch)?;
                if selected != uri.as_str()
                    || occurrences != 1
                    || get(&latest, "snapshot_id") != snapshot.as_str()
                {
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
        let snapshot = match truthy(&data) {
            true => oget(&data, "snapshot_id")?.clone(),
            false => Value::Null,
        };
        self.remember_playlist_version(&id, &snapshot, get(&info, "snapshot_id"));
        self.invalidate_after_command("library", &Value::Null);
        if let Some(uri) = removed
            && let Err(e) = self.confirm_playlist_removal(&id, &uri, epoch).await
        {
            if !is_sp(&e) || ["auth", "unconfirmed"].contains(&code(&e)) {
                return Err(e);
            }
            return Err(sp_retry(
                "Spotify accepted the removal, but it could not be confirmed. Refresh the playlist before trying again.",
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
        let Some(minutes) = int(minutes).filter(|m| (0..=240).contains(m)) else {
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
                let remaining = int(&this.timer_status()["remaining"]).unwrap_or(0);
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
        assert_eq!(
            entry_item(&json!({"item": null, "track": {"uri": "x"}})),
            Value::Null
        );
        assert_eq!(
            entry_item(&json!({"track": {"uri": "x"}})),
            json!({"uri": "x"})
        );
        assert_eq!(entry_item(&json!(5)), Value::Null);
        assert!(merged(&json!([1]), &[]).is_err());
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
                r#"DELETE /playlists/{LIST}/items {{"items": [{{"uri": "{SONG}"}}], "snapshot_id": "v1"}}"#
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
