// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's objects as the panel shows them (2.x's `catalog.py` helpers, `local_state.py` and `device()`/`playback()`
//! of `service.py`), with Python's own outcome for odd data: `x or default` keeps a truthy value of any type, and a
//! `.get` on a truthy non-object is an `AttributeError`.

use crate::py::{str_of_marked, truthy};
use dk::Error;
use serde_json::{Map, Value, json};

use crate::sp::{attribute_error, get, int, now_ms, oget, or_empty, spe, type_error, type_name};

pub const KINDS: &[&str] = &["track", "album", "playlist", "artist", "show", "episode"];
pub const LOCAL_DEVICE: &str = "local:soloist";

/// `a or b`.
pub fn or<'a>(a: &'a Value, b: &'a Value) -> &'a Value {
    if truthy(a) { a } else { b }
}

/// The items Python's `for x in value` gives (a dict its keys, a str its characters); a number is not iterable.
pub fn iterate(value: &Value) -> Result<Vec<Value>, Error> {
    match value {
        Value::Array(items) => Ok(items.clone()),
        Value::Object(map) => Ok(map.keys().map(|k| Value::String(k.clone())).collect()),
        Value::String(s) if crate::py::json::non_finite(s).is_none() => {
            Ok(s.chars().map(|c| Value::String(c.into())).collect())
        }
        other => Err(type_error(format!(
            "'{}' object is not iterable",
            type_name(other)
        ))),
    }
}

/// `image(data)`: the first https image.
pub fn image(data: &Value) -> Result<Value, Error> {
    let images = oget(data, "images")?;
    for item in iterate(or(images, &json!([])))? {
        if let Some(url) = item.get("url").and_then(Value::as_str)
            && url.starts_with("https://")
        {
            return Ok(Value::String(url.into()));
        }
    }
    Ok(Value::Null)
}

/// `media(data, album)`: a track, album, playlist, artist, show or episode, or None.
pub fn media(data: &Value, album: &Value) -> Result<Value, Error> {
    let Some(map) = data.as_object() else {
        return Ok(Value::Null);
    };
    let kind = match map.get("type").and_then(Value::as_str) {
        Some(kind) if KINDS.contains(&kind) => kind,
        _ => return Ok(Value::Null),
    };
    let empty = json!({});
    let parent = or(or(get(data, "album"), album), &empty);
    let mut names = vec![];
    for artist in iterate(or(get(data, "artists"), &json!([])))? {
        if artist.is_object() {
            names.push(str_of_marked(artist.get("name").unwrap_or(&json!(""))));
        }
    }
    let mut subtitle = names.join(", ");
    match kind {
        "playlist" => {
            let owner = or(get(data, "owner"), &empty);
            subtitle = format!(
                "Playlist · {}",
                str_of_marked(or(oget(owner, "display_name")?, &json!("Spotify")))
            );
        }
        "artist" => subtitle = "Artist".into(),
        "show" => subtitle = str_of_marked(or(get(data, "publisher"), &json!("Podcast"))),
        "episode" => {
            let show = or(or(get(data, "show"), album), &empty);
            subtitle = str_of_marked(or(oget(show, "name")?, &json!("Podcast episode")));
        }
        _ => {}
    }
    let count = or(or(get(data, "items"), get(data, "tracks")), &empty);
    let resume = or(get(data, "resume_point"), &empty);
    let uri = get(data, "uri");
    // `bool(uri) and is_playable and not is_local`: Python's `and` gives the first falsy operand itself
    let playable = if !truthy(uri) {
        Value::Bool(false)
    } else {
        let is_playable = map.get("is_playable").cloned().unwrap_or(Value::Bool(true));
        match truthy(&is_playable) {
            false => is_playable,
            true => Value::Bool(!truthy(map.get("is_local").unwrap_or(&Value::Bool(false)))),
        }
    };
    let mut result = Map::new();
    result.insert(
        "id".into(),
        str_of_marked(or(get(data, "id"), &json!(""))).into(),
    );
    result.insert("uri".into(), str_of_marked(or(uri, &json!(""))).into());
    result.insert("kind".into(), kind.into());
    result.insert(
        "title".into(),
        str_of_marked(or(get(data, "name"), &json!("Unavailable item"))).into(),
    );
    result.insert("subtitle".into(), subtitle.into());
    result.insert(
        "image".into(),
        image(if kind != "track" { data } else { parent })?,
    );
    result.insert(
        "duration".into(),
        or(get(data, "duration_ms"), &json!(0)).clone(),
    );
    result.insert(
        "total".into(),
        match count {
            Value::Object(c) => c.get("total").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        },
    );
    result.insert("explicit".into(), truthy(get(data, "explicit")).into());
    result.insert("playable".into(), playable);
    if kind == "show" {
        result.insert("total".into(), get(data, "total_episodes").clone());
    }
    if kind == "episode" {
        let fully = oget(resume, "fully_played")?;
        let position = match truthy(fully) {
            true => json!(0),
            false => or_empty(resume)
                .and_then(|r| r.get("resume_position_ms").cloned())
                .unwrap_or(json!(0)),
        };
        result.insert("resumePosition".into(), position);
        result.insert("fullyPlayed".into(), truthy(fully).into());
    }
    if kind == "playlist" {
        result.insert("snapshotId".into(), get(data, "snapshot_id").clone());
        let owner = or(get(data, "owner"), &empty);
        result.insert("ownerId".into(), oget(owner, "id")?.clone());
        result.insert(
            "collaborative".into(),
            truthy(get(data, "collaborative")).into(),
        );
    }
    Ok(Value::Object(result))
}

/// `media(data)`.
pub fn media1(data: &Value) -> Result<Value, Error> {
    media(data, &Value::Null)
}

/// `offset_value(value)`.
pub fn offset_value(value: &Value) -> Result<i64, Error> {
    match int(value) {
        Some(n) if (0..=100_000).contains(&n) => Ok(n),
        _ => Err(spe("Invalid page number.")),
    }
}

/// `item_id(value)`.
pub fn item_id(value: &Value) -> Result<String, Error> {
    match value.as_str() {
        Some(id) if crate::sp::is_spotify_id(id) => Ok(id.to_owned()),
        _ => Err(spe("Invalid Spotify item.")),
    }
}

/// `uri_value(value, kinds)`.
pub fn uri_value(value: &Value, kinds: &[&str]) -> Result<String, Error> {
    if let Some(uri) = value.as_str()
        && let Some(rest) = uri.strip_prefix("spotify:")
        && let Some((kind, id)) = rest.split_once(':')
        && kinds.contains(&kind)
        && crate::sp::is_spotify_id(id)
    {
        return Ok(uri.to_owned());
    }
    Err(spe("This Spotify item cannot be played here."))
}

/// `cursor_value(value, artist)`: None for the first page.
pub fn cursor_value(value: &Value, artist: bool) -> Result<Option<String>, Error> {
    if int(value) == Some(0) {
        return Ok(None);
    }
    if artist {
        return item_id(value).map(Some);
    }
    match value.as_str() {
        Some(s) if crate::sp::full_match(s, 1, 16, |b| b.is_ascii_digit()) => {
            Ok(Some(s.to_owned()))
        }
        _ => Err(spe("Invalid history cursor.")),
    }
}

/// `device(data)` of the Web API.
pub fn device(data: &Value) -> Value {
    let Some(map) = data.as_object() else {
        return Value::Null;
    };
    let Some(id) = map.get("id").filter(|id| truthy(id)) else {
        return Value::Null;
    };
    let volume = get(data, "volume_percent").clone();
    let supports = map
        .get("supports_volume")
        .cloned()
        .unwrap_or(Value::Bool(!volume.is_null()));
    json!({"id": id, "name": map.get("name").cloned().unwrap_or(json!("Spotify device")),
           "type": map.get("type").cloned().unwrap_or(json!("Device")),
           "active": truthy(get(data, "is_active")), "restricted": truthy(get(data, "is_restricted")),
           "volume": volume, "supportsVolume": supports})
}

/// `playback(data)` of `GET /me/player`.
pub fn playback(data: &Value) -> Result<Value, Error> {
    if !truthy(data) {
        return Ok(Value::Null);
    }
    let Some(map) = data.as_object() else {
        return Err(attribute_error(data, "get"));
    };
    let actions = or(get(data, "actions"), &Value::Null);
    let disallows = or(oget(actions, "disallows")?, &json!({})).clone();
    Ok(
        json!({"track": media1(get(data, "item"))?, "playing": truthy(get(data, "is_playing")),
              "progress": or(get(data, "progress_ms"), &json!(0)), "shuffle": truthy(get(data, "shuffle_state")),
              "repeat": map.get("repeat_state").cloned().unwrap_or(json!("off")),
              "device": device(get(data, "device")),
              "contextUri": oget(get(data, "context"), "uri")?,
              "disallows": disallows,
              "sourceTimestamp": get(data, "timestamp"), "updatedAt": now_ms()}),
    )
}

/// `local_media(entity)`: a Soloist (or MPRIS) entity as Web API media.
pub fn local_media(entity: &Value) -> Result<Value, Error> {
    if !entity.is_object() {
        return Ok(Value::Null);
    }
    let empty = json!({});
    let decorations = or(get(entity, "decorations"), &empty);
    let parent = or(
        oget(or(oget(decorations, "parent")?, &empty), "entity")?,
        &empty,
    );
    let parent_decorations = or(oget(parent, "decorations")?, &empty);
    let kind = get(entity, "entity_type").clone();
    let uri = entity.get("uri").cloned().unwrap_or(json!(""));
    let id = match &uri {
        Value::String(s) => Value::String(s.rsplit(':').next().unwrap_or("").to_owned()),
        other => return Err(attribute_error(other, "rsplit")),
    };
    let creators = or(oget(decorations, "creators")?, &json!([])).clone();
    let playback = or(oget(decorations, "playback")?, &empty);
    let no_ratings = json!([]);
    let ratings = or(oget(playback, "content_ratings")?, &no_ratings);
    let explicit = match ratings {
        Value::Array(list) => list.iter().any(|v| v == "explicit"),
        Value::String(s) => s.contains("explicit"),
        Value::Object(m) => m.contains_key("explicit"),
        other => {
            return Err(type_error(format!(
                "argument of type '{}' is not iterable",
                type_name(other)
            )));
        }
    };
    let mut artists = vec![];
    for v in iterate(&creators)? {
        if v.is_object() {
            let entity = or(get(&v, "entity"), &empty);
            let decorations = or(oget(entity, "decorations")?, &empty);
            let identity = or(oget(decorations, "identity")?, &empty);
            let name = or_empty(identity)
                .ok_or_else(|| attribute_error(identity, "get"))?
                .get("name")
                .cloned()
                .unwrap_or(json!(""));
            artists.push(json!({"name": name}));
        }
    }
    let visual = or(oget(decorations, "visual_identity")?, &empty);
    let cover = or_empty(visual)
        .ok_or_else(|| attribute_error(visual, "get"))?
        .get("cover")
        .cloned()
        .unwrap_or(json!([]));
    let parent_visual = or(oget(parent_decorations, "visual_identity")?, &empty);
    let parent_cover = or_empty(parent_visual)
        .ok_or_else(|| attribute_error(parent_visual, "get"))?
        .get("cover")
        .cloned()
        .unwrap_or(json!([]));
    let album_cover = or(oget(visual, "cover")?, &parent_cover).clone();
    let identity = or(oget(decorations, "identity")?, &empty);
    let parent_identity = or(oget(parent_decorations, "identity")?, &empty);
    let data = json!({"type": kind, "id": id, "uri": uri, "name": oget(identity, "name")?,
                      "duration_ms": or_empty(playback).and_then(|p| p.get("duration_ms").cloned()).unwrap_or(json!(0)),
                      "explicit": explicit, "artists": artists, "images": cover,
                      "album": {"images": album_cover},
                      "show": {"name": oget(parent_identity, "name")?}});
    media1(&data)
}

/// `local_playback(data, device_id)`: the local player's state as the Web API's playback.
pub fn local_playback(data: &Value, device_id: &Value) -> Result<Value, Error> {
    let item = local_media(get(data, "item"))?;
    let now = now_ms();
    let options = or(get(data, "options"), &Value::Null);
    let mut disallows = Map::new();
    if let Some(available) = get(data, "available_actions").as_object() {
        for (key, action) in [
            ("pausing", "pause"),
            ("resuming", "play"),
            ("seeking", "seek"),
            ("skipping_next", "skip_next"),
            ("skipping_prev", "skip_prev"),
            ("toggling_shuffle", "shuffle"),
            ("toggling_repeat_context", "set_repeat"),
            ("toggling_repeat_track", "set_repeat"),
        ] {
            if !available.contains_key(action) {
                disallows.insert(key.into(), Value::Bool(true));
            }
        }
    }
    let volume = get(data, "volume").clone();
    let context = get(data, "context");
    let position = or(get(data, "position"), &Value::Null);
    let options_map = or_empty(options).ok_or_else(|| attribute_error(options, "get"))?;
    let progress = or_empty(position)
        .ok_or_else(|| attribute_error(position, "get"))?
        .get("position_ms")
        .cloned()
        .unwrap_or(json!(0));
    Ok(
        json!({"track": item, "playing": get(data, "status") == "playing",
              "progress": progress,
              "shuffle": truthy(options_map.get("shuffle").unwrap_or(&Value::Null)),
              "repeat": options_map.get("repeat").cloned().unwrap_or(json!("off")),
              "device": {"id": device_id, "name": or(get(data, "device_name"), &json!("SpotiDeck")),
                         "type": "Computer", "active": true, "restricted": false,
                         "volume": volume, "supportsVolume": volume.is_number() || crate::sp::real(&volume).is_some() && volume.is_string()},
              "contextUri": context.as_object().map_or(Value::Null, |c| c.get("uri").cloned().unwrap_or(Value::Null)),
              "disallows": disallows,
              "sourceTimestamp": data.get("received_at").cloned().unwrap_or(json!(now)), "updatedAt": now,
              "source": if get(data, "source") == "flatpak" { "flatpak" } else { "soloist" },
              "revision": data.get("revision").cloned().unwrap_or(json!(0))}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sp::tests::{any_json, generated, odd};
    use proptest::prelude::*;

    #[test]
    fn media_reads_like_pythons() {
        let track = json!({"type": "track", "id": "a", "uri": "spotify:track:a", "name": "T",
                           "artists": [{"name": "X"}, "odd", {"name": 3}],
                           "album": {"images": [{"url": "http://no"}, {"url": "https://yes"}]},
                           "duration_ms": 1000, "is_playable": 0});
        assert_eq!(
            media1(&track).unwrap(),
            json!({"id": "a", "uri": "spotify:track:a", "kind": "track", "title": "T", "subtitle": "X, 3",
                   "image": "https://yes", "duration": 1000, "total": null, "explicit": false, "playable": 0})
        );
        assert_eq!(media1(&json!({"type": "user"})).unwrap(), Value::Null);
        let episode = json!({"type": "episode", "resume_point": {"resume_position_ms": 5}, "show": {"name": "S"}});
        let item = media1(&episode).unwrap();
        assert_eq!(
            (
                &item["subtitle"],
                &item["resumePosition"],
                &item["playable"]
            ),
            (&json!("S"), &json!(5), &json!(false))
        );
        assert_eq!(
            media1(&json!({"type": "episode", "resume_point": 5}))
                .unwrap_err()
                .name(),
            "AttributeError"
        );
        assert_eq!(
            media1(&json!({"type": "track", "artists": 7}))
                .unwrap_err()
                .message(),
            "'int' object is not iterable"
        );
    }

    #[test]
    fn values_are_checked_like_pythons() {
        assert_eq!(
            offset_value(&json!(true)).unwrap_err().message(),
            "Invalid page number."
        );
        assert_eq!(offset_value(&json!(30)).unwrap(), 30);
        assert!(uri_value(&json!("spotify:track:0123456789abcdefABCDEF"), KINDS).is_ok());
        assert!(uri_value(&json!("spotify:user:0123456789abcdefABCDEF"), KINDS).is_err());
        assert_eq!(cursor_value(&json!(0), true).unwrap(), None);
        assert!(cursor_value(&json!(false), false).is_err());
        assert_eq!(
            cursor_value(&json!("17"), false).unwrap(),
            Some("17".into())
        );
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

    /// What the panel relies on in every item, or the error the caller turns into a sentence.
    fn shown(item: Result<Value, Error>) -> Result<(), TestCaseError> {
        match item {
            Ok(Value::Null) => {}
            Ok(item) => {
                for key in ["id", "uri", "title", "subtitle"] {
                    prop_assert!(item[key].is_string(), "{key} {item}");
                }
                prop_assert!(crate::sp::one_of(&item["kind"], KINDS));
                let image = &item["image"];
                prop_assert!(
                    image.is_null() || image.as_str().is_some_and(|i| i.starts_with("https://"))
                );
            }
            Err(e) => prop_assert!(["AttributeError", "TypeError"].contains(&e.name()), "{e:?}"),
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn odd_items_are_shown_or_refused(item in items(), any in any_json()) {
            shown(media1(&item))?;
            shown(media(&item, &any))?;
            prop_assert_eq!(media1(&any).unwrap(), Value::Null); // no known type
        }

        #[test]
        fn images_after_a_damaged_one_are_found(
            before in prop::collection::vec(any_json(), 0..4),
            after in prop::collection::vec(any_json(), 0..4),
        ) {
            let images = [before, vec![json!({"url": "https://image"})], after].concat();
            prop_assert_eq!(image(&json!({"images": images})).unwrap(), json!("https://image"));
        }

        #[test]
        fn an_odd_playback_is_shown_or_refused(
            state in odd(json!({
                "item": {"type": "track", "id": "a", "uri": "spotify:track:a", "name": "T", "artists": [{"name": "A"}]},
                "is_playing": true, "progress_ms": 5, "shuffle_state": false, "repeat_state": "off",
                "device": {"id": "d", "name": "D", "type": "Computer", "is_active": true, "volume_percent": 40},
                "context": {"uri": "spotify:album:a"}, "actions": {"disallows": {"seeking": true}}, "timestamp": 1})),
            any in any_json(),
        ) {
            let _ = playback(&any);
            match playback(&state) {
                Ok(state) => {
                    prop_assert!(state["playing"].is_boolean() && state["shuffle"].is_boolean());
                    shown(Ok(state["track"].clone()))?;
                    let device = &state["device"];
                    prop_assert!(device.is_null() || truthy(&device["id"]) && device["active"].is_boolean());
                }
                Err(e) => shown(Err(e))?,
            }
        }

        #[test]
        fn an_odd_local_playback_is_shown_or_refused(
            state in odd(json!({
                "status": "playing", "volume": 55, "position": {"position_ms": 5}, "device_name": "D",
                "options": {"shuffle": true, "repeat": "off"}, "available_actions": {"pause": true},
                "context": {"uri": "spotify:album:a"}, "received_at": 1, "revision": 2,
                "item": {"uri": "spotify:track:a", "entity_type": "track", "decorations": {
                    "identity": {"name": "T"}, "playback": {"duration_ms": 9, "content_ratings": ["explicit"]},
                    "visual_identity": {"cover": [{"url": "https://image"}]},
                    "creators": [{"entity": {"decorations": {"identity": {"name": "A"}}}}],
                    "parent": {"entity": {"decorations": {"identity": {"name": "P"}}}}}}})),
            any in any_json(),
        ) {
            let _ = local_playback(&any, &any);
            match local_playback(&state, &json!(LOCAL_DEVICE)) {
                Ok(state) => {
                    prop_assert!(state["playing"].is_boolean() && state["shuffle"].is_boolean());
                    prop_assert_eq!(&state["device"]["id"], LOCAL_DEVICE);
                    shown(Ok(state["track"].clone()))?;
                }
                Err(e) => shown(Err(e))?,
            }
        }

        #[test]
        fn only_whole_values_from_the_panel_are_taken(
            any in any_json(),
            n in -2i64..200_000,
            kind in "track|album|show|user|",
            id in "[a-zA-Z0-9]{21,23}|[a-zA-Z0-9:/?ż]{20,22}",
        ) {
            for value in [any, json!(n), json!(n.to_string()), json!(id)] {
                let page = int(&value).is_some_and(|n| (0..=100_000).contains(&n));
                prop_assert_eq!(offset_value(&value).is_ok(), page);
                if let Ok(Some(cursor)) = cursor_value(&value, false) {
                    prop_assert!(value == json!(cursor) && cursor.bytes().all(|b| b.is_ascii_digit()));
                }
                prop_assert!(uri_value(&value, KINDS).is_err());
            }
            let whole = id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric());
            prop_assert_eq!(item_id(&json!(id)).is_ok(), whole);
            let uri = json!(format!("spotify:{kind}:{id}"));
            prop_assert_eq!(uri_value(&uri, KINDS).is_ok(), whole && KINDS.contains(&kind.as_str()));
        }
    }
}
