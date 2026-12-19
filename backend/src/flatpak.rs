// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's desktop client from Flathub, controlled through its MPRIS interface (2.x's `flatpak_player.py`).
//! The app is the user's own: it keeps running when SpotiDeck stops.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::audio::GraphMonitor;
use crate::py::truthy;
use crate::sp::{get, mono, sp, wall};
use crate::spotify::Spotify;
use crate::store::Store;

pub const APP: &str = "com.spotify.Client";
const BUS: &str = "org.mpris.MediaPlayer2.spotify";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
pub const LOCAL: &str = "local:flatpak";
/// How long a verified bus owner is trusted; a failed call drops it at once.
const OWNER_SECONDS: f64 = 5.0;
/// A graph monitor that ended is reopened at most this often.
const GRAPH_RETRY_SECONDS: f64 = 30.0;

/// An INI file as Python's `configparser` reads it: {section: {key (lowercase): value}}; None when it cannot.
/// An INI file's sections in order, each with its (lowercase key, value) pairs.
type Ini = Vec<(String, Vec<(String, String)>)>;

fn ini(text: &str, strict: bool) -> Option<Ini> {
    let mut sections: Vec<(String, Vec<(String, String)>)> = vec![];
    for line in text.lines() {
        let trimmed = crate::py::strip(line);
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        if indented
            && let Some((_, values)) = sections.last_mut()
            && let Some(last) = values.last_mut()
        {
            last.1.push('\n');
            last.1.push_str(trimmed);
            continue;
        }
        if let Some(name) = trimmed.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
            if let Some(at) = sections.iter().position(|(n, _)| n == name) {
                if strict {
                    return None;
                }
                let existing = sections.remove(at);
                sections.push(existing);
            } else {
                sections.push((name.to_owned(), vec![]));
            }
            continue;
        }
        let (_, values) = sections.last_mut()?; // a line before any section header
        let at = trimmed.find(['=', ':'])?;
        let key = crate::py::strip(&trimmed[..at]).to_lowercase();
        let value = crate::py::strip(&trimmed[at + 1..]).to_owned();
        match values.iter_mut().find(|(k, _)| *k == key) {
            Some(_) if strict => return None,
            Some(entry) => entry.1 = value,
            None => values.push((key, value)),
        }
    }
    Some(sections)
}

fn ini_get<'a>(
    parsed: &'a [(String, Vec<(String, String)>)],
    section: &str,
    key: &str,
) -> Option<&'a str> {
    parsed
        .iter()
        .find(|(n, _)| n == section)?
        .1
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// The running Spotify Flatpak instance, read the way `flatpak ps` reads it (its folder under
/// `$XDG_RUNTIME_DIR/.flatpak` and the live bwrap process in it), without starting a process every second.
pub fn running_instance(runtime_dir: &Path, proc_root: &Path) -> Option<String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(runtime_dir.join(".flatpak"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for entry in entries {
        let name = entry.file_name()?.to_string_lossy().into_owned();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(info) = std::fs::read_to_string(entry.join("info")) else {
            continue;
        };
        let Some(parsed) = ini(&info, false) else {
            continue;
        };
        if ini_get(&parsed, "Application", "name") != Some(APP) {
            continue;
        }
        let Ok(pid) = std::fs::read(entry.join("pid")) else {
            continue;
        };
        let Ok(pid) = String::from_utf8(pid).map(|p| p.trim().to_owned()) else {
            continue;
        };
        if pid.is_ascii() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
            let comm = std::fs::read_to_string(proc_root.join(&pid).join("comm"));
            if comm.is_ok_and(|c| crate::py::strip(&c) == "bwrap") {
                return Some(name);
            }
        }
    }
    None
}

/// Steam's current display, after a switch between the desktop and Gaming Mode.
fn display_environment() -> Vec<(String, String)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = nix::unistd::geteuid().as_raw();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return vec![];
        };
        for proc in entries.flatten() {
            let name = proc.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let path = proc.path();
            let owned = std::fs::metadata(&path).is_ok_and(|m| m.uid() == uid);
            let steam = std::fs::read_to_string(path.join("comm"))
                .is_ok_and(|c| crate::py::strip(&c) == "steam");
            if !owned || !steam {
                continue;
            }
            let Ok(environ) = std::fs::read(path.join("environ")) else {
                continue;
            };
            let Ok(environ) = String::from_utf8(environ) else {
                continue;
            };
            let values: Vec<(&str, &str)> = environ
                .split('\0')
                .filter_map(|i| i.split_once('='))
                .collect();
            let value = |key: &str| {
                values
                    .iter()
                    .rev()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| *v)
                    .filter(|v| !v.is_empty())
            };
            if value("DISPLAY").is_some() || value("WAYLAND_DISPLAY").is_some() {
                return ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]
                    .iter()
                    .filter_map(|k| value(k).map(|v| ((*k).to_owned(), v.to_owned())))
                    .collect();
            }
        }
    }
    vec![]
}

/// busctl's JSON without its `{"type", "data"}` wrappers.
pub fn unpack(value: Value) -> Value {
    match value {
        Value::Object(map)
            if map.len() == 2 && map.contains_key("type") && map.contains_key("data") =>
        {
            unpack(
                map.into_iter()
                    .find(|(k, _)| k == "data")
                    .expect("checked above")
                    .1,
            )
        }
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, unpack(v))).collect()),
        Value::Array(items) => Value::Array(items.into_iter().map(unpack).collect()),
        other => other,
    }
}

/// `finite(value, default)`: the number itself (int or float), else the default.
fn finite(value: &Value) -> Option<f64> {
    crate::sp::real(value).filter(|f| f.is_finite())
}

/// `max(0, x / 1000)`: 0 (an int) unless the quotient is positive.
fn thousandths(value: &Value) -> Value {
    let x = finite(value).unwrap_or(0.0) / 1000.0;
    if x > 0.0 {
        crate::sp::num_f(x)
    } else {
        json!(0)
    }
}

/// A Spotify track or episode from an MPRIS url.
pub fn track_uri(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let rest = text
        .strip_prefix("spotify:")
        .or_else(|| text.strip_prefix("https://open.spotify.com/"))?;
    for kind in ["track", "episode"] {
        if let Some(id) = rest.strip_prefix(kind)
            && let Some(id) = id.strip_prefix(':').or_else(|| id.strip_prefix('/'))
            && crate::sp::is_spotify_id(id)
        {
            return Some(format!("spotify:{kind}:{id}"));
        }
    }
    None
}

/// The MPRIS properties as Soloist's state.
pub fn convert_state(props: &Value, name: &Value, revision: i64, received: f64) -> Value {
    let meta = crate::sp::or_empty(get(props, "Metadata"))
        .cloned()
        .unwrap_or_default();
    let meta = Value::Object(meta);
    let uri = track_uri(get(&meta, "xesam:url"));
    let duration = thousandths(get(&meta, "mpris:length"));
    let artists = crate::media::iterate(crate::media::or(get(&meta, "xesam:artist"), &json!([])))
        .unwrap_or_default();
    let cover = match get(&meta, "mpris:artUrl").as_str() {
        Some(url) if url.starts_with("https://") => json!([{"url": url}]),
        _ => json!([]),
    };
    let item = uri.as_ref().map(|uri| {
        let creators: Vec<Value> = artists
            .iter()
            .filter(|a| a.is_string())
            .map(|a| json!({"entity": {"decorations": {"identity": {"name": a}}}}))
            .collect();
        let title = get(&meta, "xesam:title");
        json!({"uri": uri, "entity_type": uri.split(':').nth(1), "decorations": {
            "identity": {"name": if truthy(title) { title.clone() } else { json!("Spotify") }},
            "playback": {"duration_ms": duration}, "visual_identity": {"cover": cover}, "creators": creators}})
    });
    let playing = get(props, "PlaybackStatus") == "Playing";
    let mut progress = (finite(get(props, "Position")).unwrap_or(0.0) / 1000.0).max(0.0);
    if playing {
        progress += (mono() - received).max(0.0) * 1000.0;
    }
    if let Some(d) = duration.as_f64().filter(|d| *d != 0.0) {
        progress = d.min(progress);
    }
    let mut available = Map::new();
    for (prop, action) in [
        ("CanPause", "pause"),
        ("CanPlay", "play"),
        ("CanSeek", "seek"),
        ("CanGoNext", "skip_next"),
        ("CanGoPrevious", "skip_prev"),
    ] {
        if get(props, prop) == &json!(true) {
            available.insert(action.into(), json!(true));
        }
    }
    if props.get("Shuffle").is_some() {
        available.insert("shuffle".into(), json!(true));
    }
    if props.get("LoopStatus").is_some() {
        available.insert("set_repeat".into(), json!(true));
    }
    let volume = finite(get(props, "Volume")).unwrap_or(0.0).clamp(0.0, 1.0);
    let repeat = match get(props, "LoopStatus").as_str() {
        Some("Track") => "track",
        Some("Playlist") => "context",
        _ => "off",
    };
    json!({"item": item, "status": if playing { "playing" } else { "paused" }, "is_active": true,
           "device_name": name, "source": "flatpak", "revision": revision,
           "position": {"position_ms": progress as i64}, "received_at": (wall() * 1000.0) as i64,
           "volume": (volume * 100.0).round_ties_even() as i64,
           "options": {"shuffle": truthy(get(props, "Shuffle")), "repeat": repeat},
           "available_actions": available})
}

/// Whether Spotify's desktop app has an output stream (a running one with `running`).
pub fn desktop_audio(objects: &Value, running: bool) -> bool {
    let Some(objects) = objects.as_array() else {
        return false;
    };
    let props_of = |o: &Value| -> Map<String, Value> {
        crate::sp::or_empty(get(o, "info"))
            .and_then(|i| i.get("props").cloned())
            .and_then(|p| p.as_object().cloned())
            .unwrap_or_default()
    };
    let clients: Vec<(Value, Map<String, Value>)> = objects
        .iter()
        .filter(|o| get(o, "type") == "PipeWire:Interface:Client")
        .map(|o| (get(o, "id").clone(), props_of(o)))
        .collect();
    let empty = Map::new();
    for obj in objects {
        let info = crate::sp::or_empty(get(obj, "info"))
            .cloned()
            .unwrap_or_default();
        let props = props_of(obj);
        if get(obj, "type") != "PipeWire:Interface:Node"
            || props.get("media.class") != Some(&json!("Stream/Output/Audio"))
        {
            continue;
        }
        if running && info.get("state") != Some(&json!("running")) {
            continue;
        }
        let client_id = props.get("client.id").cloned().unwrap_or(Value::Null);
        let client = clients
            .iter()
            .rev()
            .find(|(k, _)| crate::py::eq(k, &client_id))
            .map_or(&empty, |(_, c)| c);
        // Soloist calls its stream Spotify too: the desktop binary or app ID only.
        let desktop = [&props, client].iter().any(|p| {
            let binary =
                crate::py::str_of(p.get("application.process.binary").unwrap_or(&json!("")));
            let app = crate::py::str_of(p.get("application.id").unwrap_or(&json!("")));
            binary.rsplit('/').next().unwrap_or("").to_lowercase() == "spotify"
                || app.to_lowercase() == APP.to_lowercase()
        });
        if desktop {
            return true;
        }
    }
    false
}

pub struct FlatpakPlayer {
    store: Rc<Store>,
    pub supported: bool,
    installed: Cell<bool>,
    pub error: RefCell<Option<String>>,
    owner: RefCell<Option<String>>,
    instance: RefCell<Option<String>>,
    props: RefCell<Value>,
    received: Cell<f64>,
    revision: Cell<i64>,
    audio_present: Cell<bool>,
    audio_running: Cell<bool>,
    active_hint: Cell<bool>,
    remote_observed: Cell<f64>,
    remote_other: Cell<bool>,
    monitor: RefCell<Option<JoinHandle<()>>>,
    owner_checked: Cell<f64>,
    graph: RefCell<Option<Rc<GraphMonitor>>>,
    graph_opened: Cell<Option<f64>>,
    lock: Mutex<()>,
    pub api: RefCell<Option<Rc<Spotify>>>,
    /// The desktop's Spotify Connect device ID once linked (any JSON value Spotify gave, as 2.x kept it).
    connect_id: RefCell<Value>,
    pub device_name: RefCell<Value>,
    closed: Cell<bool>,
}

fn valid_connect_id(value: &Value) -> Value {
    match value.as_str() {
        Some(id)
            if crate::sp::full_match(id, 1, 128, |b| {
                b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
            }) =>
        {
            value.clone()
        }
        _ => Value::Null,
    }
}

impl FlatpakPlayer {
    pub fn new(store: Rc<Store>) -> Rc<Self> {
        let connect_id = valid_connect_id(&store.get("flatpak_device_id"));
        let name = store.get("flatpak_device_name");
        let device_name = if truthy(&name) {
            name
        } else {
            json!("Spotify (Flatpak)")
        };
        Rc::new(Self {
            supported: cfg!(target_os = "linux")
                && dk::process::which("flatpak").is_some()
                && dk::process::which("busctl").is_some(),
            store,
            installed: Cell::new(false),
            error: RefCell::new(None),
            owner: RefCell::new(None),
            instance: RefCell::new(None),
            props: RefCell::new(json!({})),
            received: Cell::new(0.0),
            revision: Cell::new(0),
            audio_present: Cell::new(false),
            audio_running: Cell::new(false),
            active_hint: Cell::new(false),
            remote_observed: Cell::new(0.0),
            remote_other: Cell::new(false),
            monitor: RefCell::new(None),
            owner_checked: Cell::new(0.0),
            graph: RefCell::new(None),
            graph_opened: Cell::new(None),
            lock: Mutex::new(()),
            api: RefCell::new(None),
            connect_id: RefCell::new(connect_id),
            device_name: RefCell::new(device_name),
            closed: Cell::new(false),
        })
    }

    /// `_run(*args, timeout, check)`: (exit code, stdout).
    async fn run(&self, args: &[&str], timeout: f64, check: bool) -> Result<(i32, Vec<u8>), Error> {
        // The user's session bus, and the system's libraries.
        let env = dk::process::session_env(&[("LC_ALL", "C.UTF-8")]);
        let done = dk::process::run(
            args,
            Duration::from_secs_f64(timeout),
            dk::process::Options {
                env: Some(env),
                ..Default::default()
            },
        )
        .await;
        let done = match done {
            Ok(done) => done,
            Err(e) if e.name() == "TimeoutExpired" => {
                return Err(sp(
                    "Spotify desktop did not respond in time.",
                    "local_unavailable",
                ));
            }
            Err(e) => return Err(e), // the program could not start: an OSError, as 2.x raised it
        };
        if done.stdout.len() > 2 * 1024 * 1024 || done.stderr.len() > 65536 {
            return Err(sp(
                "Spotify returned an oversized desktop response.",
                "player",
            ));
        }
        if check && done.returncode != 0 {
            return Err(sp(
                "Spotify desktop is unavailable. Open the app and check that you are signed in.",
                "local_unavailable",
            ));
        }
        Ok((done.returncode, done.stdout))
    }

    async fn bus(
        &self,
        destination: &str,
        object: &str,
        interface: &str,
        method: &str,
        args: &[&str],
    ) -> Result<Value, Error> {
        let mut argv = vec![
            "busctl",
            "--user",
            "--timeout=3",
            "--json=short",
            "call",
            destination,
            object,
            interface,
            method,
        ];
        argv.extend_from_slice(args);
        let (_, output) = self.run(&argv, 5.0, true).await?;
        if crate::sp::strip_bytes(&output).is_empty()
            && [
                "Play",
                "Pause",
                "Next",
                "Previous",
                "Set",
                "SetPosition",
                "Raise",
            ]
            .contains(&method)
        {
            return Ok(json!([])); // a successful void method prints nothing
        }
        crate::sp::loads_bytes(&output)
            .map(unpack)
            .map_err(|_| sp("Spotify returned an invalid desktop response.", "player"))
    }

    async fn bus_owner(&self) -> Result<String, Error> {
        let data = self
            .bus(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                &["s", BUS],
            )
            .await?;
        let owner = data
            .as_array()
            .and_then(|l| l.first())
            .and_then(Value::as_str);
        let valid = owner.is_some_and(|o| {
            o.strip_prefix(':')
                .and_then(|r| r.split_once('.'))
                .is_some_and(|(a, b)| {
                    !a.is_empty()
                        && !b.is_empty()
                        && a.chars().chain(b.chars()).all(|c| c.is_ascii_digit())
                })
        });
        match owner.filter(|_| valid) {
            Some(owner) => Ok(owner.to_owned()),
            None => Err(sp("Cannot identify Spotify desktop.", "local_unavailable")),
        }
    }

    async fn verify_owner(&self, owner: &str) -> Result<(), Error> {
        let data = self
            .bus(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                &["s", owner],
            )
            .await?;
        let pid = match &data {
            Value::Array(list) if !list.is_empty() => list[0].clone(),
            Value::Array(_) => return Err(Error::new("IndexError", "list index out of range")),
            Value::String(s) if !s.is_empty() => {
                Value::String(s.chars().next().expect("not empty").into())
            }
            Value::String(_) => return Err(Error::new("IndexError", "string index out of range")),
            Value::Object(_) => return Err(Error::new("KeyError", "0")),
            other => {
                return Err(crate::sp::type_error(format!(
                    "'{}' object is not subscriptable",
                    crate::sp::type_name(other)
                )));
            }
        };
        let Some(pid) = crate::sp::int(&pid).filter(|p| *p > 1) else {
            return Err(sp("Cannot identify Spotify desktop.", "player"));
        };
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let belongs = (|| -> Option<bool> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if std::fs::metadata(&proc).ok()?.uid() != nix::unistd::geteuid().as_raw() {
                    return Some(false);
                }
            }
            let info = std::fs::read_to_string(proc.join("root/.flatpak-info")).ok()?;
            let parsed = ini(&info, true)?;
            Some(ini_get(&parsed, "Application", "name") == Some(APP))
        })();
        if belongs != Some(true) {
            return Err(sp(
                "The Spotify media interface does not belong to the Flatpak app.",
                "player",
            ));
        }
        Ok(())
    }

    pub async fn initialize(&self) {
        if !self.supported {
            return;
        }
        match self.run(&["flatpak", "info", APP], 5.0, false).await {
            Ok((code, _)) => self.installed.set(code == 0),
            Err(e) if crate::sp::is_sp(&e) || e.is_os() => {
                *self.error.borrow_mut() =
                    Some("Could not check the Spotify Flatpak installation.".into());
            }
            Err(_) => {}
        }
    }

    fn controllable(&self) -> bool {
        self.owner.borrow().is_some()
            && truthy(get(&self.props.borrow(), "CanControl"))
            && mono() - self.received.get() < 5.0
    }

    pub fn status(&self) -> Value {
        let ready = self.controllable();
        let linked = truthy(&self.connect_id.borrow());
        json!({"engine": "flatpak", "installed": self.installed.get(), "running": self.instance.borrow().is_some(),
               "hasKey": true, "paired": linked, "linked": linked,
               "supported": self.supported, "ready": ready, "wsConnected": ready,
               "active": self.local_active(), "recovering": false, "error": *self.error.borrow()})
    }

    pub fn local_active(&self) -> bool {
        self.controllable()
            && !(self.remote_other.get() && mono() - self.remote_observed.get() < 5.0)
            && (self.audio_running.get() || self.active_hint.get())
    }

    pub fn local_snapshot(&self) -> Option<Value> {
        self.local_active().then(|| {
            convert_state(
                &self.props.borrow(),
                &self.device_name.borrow(),
                self.revision.get(),
                self.received.get(),
            )
        })
    }

    pub fn owned_device_id(&self) -> Value {
        self.connect_id.borrow().clone()
    }

    pub fn observe_remote(&self, state: &Value) -> Result<(), Error> {
        let active = crate::media::or(
            crate::sp::oget(crate::media::or(state, &json!({})), "device")?,
            &json!({}),
        )
        .clone();
        if !truthy(crate::sp::oget(&active, "active")?) {
            return Ok(());
        }
        let props = self.props.borrow().clone();
        let meta = crate::media::or(get(&props, "Metadata"), &json!({})).clone();
        let uri = track_uri(crate::sp::oget(&meta, "xesam:url")?);
        let active_id = get(&active, "id").clone();
        let connect = self.connect_id.borrow().clone();
        // Bind the desktop's Connect ID only when its real output and its current Connect track agree; never by a
        // display name, nor by Soloist's audio.
        let matches = || -> Result<bool, Error> {
            let track = crate::media::or(crate::sp::oget(state, "track")?, &json!({})).clone();
            let position = finite(get(&props, "Position")).unwrap_or(0.0) / 1000.0;
            Ok(truthy(get(state, "playing"))
                && uri.is_some()
                && crate::sp::oget(&track, "uri")?.as_str() == uri.as_deref()
                && (position - finite(get(state, "progress")).unwrap_or(0.0)).abs() < 5000.0
                && get(&active, "type") == "Computer"
                && !active_id.is_null()
                && active_id != json!(LOCAL))
        };
        if !truthy(&connect)
            && self.audio_running.get()
            && get(&props, "PlaybackStatus") == "Playing"
            && matches()?
        {
            let Some(name) = active.get("name").cloned() else {
                return Err(Error::new("KeyError", "'name'"));
            };
            if !crate::py::eq(&connect, &active_id) {
                self.store.update(&[
                    ("flatpak_device_id", active_id.clone()),
                    ("flatpak_device_name", name.clone()),
                ])?;
            }
            *self.connect_id.borrow_mut() = active_id.clone();
            *self.device_name.borrow_mut() = name;
        }
        let connect = self.connect_id.borrow().clone();
        let is_ours = crate::py::eq(&active_id, &connect);
        self.active_hint.set(truthy(&connect) && is_ours);
        self.remote_observed.set(mono());
        self.remote_other.set(truthy(&connect) && !is_ours);
        if truthy(&connect) && !is_ours {
            self.audio_present.set(false);
        }
        Ok(())
    }

    async fn refresh(&self) -> Result<(), Error> {
        let env = dk::process::session_env(&[]);
        let runtime = env
            .get(std::ffi::OsStr::new("XDG_RUNTIME_DIR"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", uid())));
        let instance = running_instance(&runtime, Path::new("/proc"));
        if instance != *self.instance.borrow() {
            *self.owner.borrow_mut() = None; // a new instance owns a new bus name
        }
        *self.instance.borrow_mut() = instance.clone();
        if instance.is_none() {
            *self.owner.borrow_mut() = None;
            *self.props.borrow_mut() = json!({});
            self.audio_present.set(false);
            self.active_hint.set(false);
            self.audio_running.set(false);
            self.close_graph();
            return Ok(());
        }
        let mut owner = self.owner.borrow().clone();
        if owner.is_none() || mono() - self.owner_checked.get() >= OWNER_SECONDS {
            let found = self.bus_owner().await?;
            if Some(&found) != self.owner.borrow().as_ref() {
                self.verify_owner(&found).await?;
                self.active_hint.set(false);
                self.remote_other.set(false);
            }
            self.owner_checked.set(mono());
            owner = Some(found);
        }
        let owner = owner.expect("set above");
        let values = self
            .bus(
                &owner,
                OBJECT,
                "org.freedesktop.DBus.Properties",
                "GetAll",
                &["s", INTERFACE],
            )
            .await?;
        let props = match values.as_array().and_then(|l| l.first()) {
            Some(first) if first.is_object() => first.clone(),
            _ => {
                return Err(sp(
                    "Spotify returned invalid playback properties.",
                    "player",
                ));
            }
        };
        let graph = self.audio_graph().await?;
        self.audio_present.set(desktop_audio(&graph, false));
        self.audio_running.set(desktop_audio(&graph, true));
        *self.owner.borrow_mut() = Some(owner);
        *self.props.borrow_mut() = props;
        self.received.set(mono());
        self.revision.set(self.revision.get() + 1);
        *self.error.borrow_mut() = None;
        Ok(())
    }

    /// The PipeWire graph from a monitor kept while the app runs; a ~400 KB pw-dump every second otherwise.
    async fn audio_graph(&self) -> Result<Value, Error> {
        let mut graph = self.graph.borrow().clone();
        if graph.as_ref().is_none_or(|g| !g.alive.get())
            && self
                .graph_opened
                .get()
                .is_none_or(|at| mono() - at >= GRAPH_RETRY_SECONDS)
        {
            self.graph_opened.set(Some(mono()));
            graph = GraphMonitor::open().ok();
            *self.graph.borrow_mut() = graph.clone();
        }
        if let Some(objects) = graph.and_then(|g| g.snapshot()) {
            return Ok(objects);
        }
        let (_, audio) = self.run(&["pw-dump"], 5.0, true).await?;
        crate::sp::loads_bytes(&audio).map_err(|e| Error::new("JSONDecodeError", e))
    }

    fn close_graph(&self) {
        if let Some(graph) = self.graph.borrow_mut().take() {
            graph.close();
        }
    }

    async fn watch(self: Rc<Self>) {
        while !self.closed.get() {
            let this = self.clone();
            let result = crate::service::caught(async move {
                let _lock = this.lock.lock().await;
                this.refresh().await
            })
            .await
            .and_then(|r| r);
            if let Err(e) = result {
                // odd bus output must not end the loop until the next Start
                *self.owner.borrow_mut() = None;
                self.audio_present.set(false);
                *self.error.borrow_mut() =
                    match crate::sp::is_sp(&e) && self.instance.borrow().is_some() {
                        true => Some(e.message().to_owned()),
                        false => None,
                    };
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.close_graph();
    }

    pub async fn start(self: &Rc<Self>, persist: bool, show: bool) -> Result<(), Error> {
        if !self.supported {
            return Err(sp(
                "Spotify Flatpak requires Flatpak and busctl on a Linux handheld.",
                "player",
            ));
        }
        self.initialize().await;
        if !self.installed.get() {
            return Err(sp(
                "Install Spotify from Discover first, then start it here.",
                "player",
            ));
        }
        self.closed.set(false);
        {
            let _lock = self.lock.lock().await;
            match self.refresh().await {
                Err(e) if !crate::sp::is_sp(&e) => return Err(e),
                _ => {}
            }
            if self.instance.borrow().is_none() {
                let mut env = dk::process::session_env(&[]);
                let mut display = display_environment();
                if display.is_empty() {
                    let (_, data) = self
                        .run(&["systemctl", "--user", "show-environment"], 5.0, false)
                        .await?;
                    let data = String::from_utf8(data).map_err(|_| {
                        Error::new("UnicodeDecodeError", "'utf-8' codec can't decode")
                    })?;
                    let mut found: Vec<(String, String)> = vec![];
                    for line in crate::py::splitlines(&data) {
                        let (key, value) = line.split_once('=').unwrap_or((line, ""));
                        if ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"].contains(&key)
                            && !value.is_empty()
                        {
                            found.retain(|(k, _)| k != key);
                            found.push((key.to_owned(), value.to_owned()));
                        }
                    }
                    display = found;
                }
                let has = |k: &str| display.iter().any(|(key, v)| key == k && !v.is_empty());
                if !has("DISPLAY") && !has("WAYLAND_DISPLAY") {
                    return Err(sp(
                        "No desktop display is available. Start Steam before opening Spotify.",
                        "player",
                    ));
                }
                for key in ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
                    env.remove(std::ffi::OsStr::new(key));
                }
                for (k, v) in &display {
                    env.insert(k.into(), v.into());
                }
                if self.closed.get() {
                    return Ok(());
                }
                // Flathub's wrapper (flags, preload) stays, but its forked client is waited for: otherwise the shell
                // may exit before Gamescope has set up the app's session.
                let mut command = tokio::process::Command::new("flatpak");
                command
                    .args([
                        "run",
                        "--command=bash",
                        APP,
                        "-c",
                        "source /app/bin/spotify \"$@\"\nwait",
                        "spotify",
                    ])
                    .args(if show { &[][..] } else { &["--minimized"][..] })
                    .env_clear()
                    .envs(env)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                #[cfg(unix)]
                command.process_group(0);
                let mut child = command.spawn()?;
                // The wrapper forks: its end is not the app's.
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            } else if show {
                if self.closed.get() {
                    return Ok(());
                }
                let owner = self.owner.borrow().clone();
                if let Some(owner) = owner {
                    self.bus(&owner, OBJECT, "org.mpris.MediaPlayer2", "Raise", &[])
                        .await?;
                }
            }
        }
        if self.closed.get() {
            return Ok(());
        }
        if self
            .monitor
            .borrow()
            .as_ref()
            .is_none_or(|m| m.is_finished())
        {
            let this = self.clone();
            *self.monitor.borrow_mut() = Some(tokio::task::spawn_local(this.watch()));
        }
        if persist {
            self.store.update(&[("player_enabled", json!(true))])?;
        }
        Ok(())
    }

    pub async fn stop(&self, persist: bool, close_app: bool) -> Result<(), Error> {
        self.closed.set(true);
        let task = self.monitor.borrow_mut().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
            self.close_graph(); // the watch's own end
        }
        if persist || close_app {
            // An explicit Stop or an engine switch closes only the instance seen.
            let _lock = self.lock.lock().await;
            match self.refresh().await {
                Err(e) if !crate::sp::is_sp(&e) => return Err(e),
                _ => {} // the login window may not show MPRIS yet
            }
            let instance = self.instance.borrow().clone();
            if let Some(instance) = instance {
                self.run(&["flatpak", "kill", &instance], 5.0, true).await?;
            }
        }
        if persist {
            self.store.update(&[("player_enabled", json!(false))])?;
        }
        *self.owner.borrow_mut() = None;
        *self.props.borrow_mut() = json!({});
        *self.instance.borrow_mut() = None;
        self.active_hint.set(false);
        self.audio_present.set(false);
        self.audio_running.set(false);
        self.close_graph();
        Ok(())
    }

    /// Stop watching for the unload; Spotify itself is the user's app and keeps running.
    pub fn abandon(&self) {
        self.closed.set(true);
        if let Some(task) = self.monitor.borrow_mut().take() {
            task.abort();
        }
        self.close_graph();
    }

    pub async fn forget_session(&self) -> Result<(), Error> {
        self.stop(false, false).await?;
        self.store.update(&[
            ("flatpak_device_id", Value::Null),
            ("flatpak_device_name", Value::Null),
        ])?;
        *self.connect_id.borrow_mut() = Value::Null;
        Ok(())
    }

    pub async fn activate_local(
        self: &Rc<Self>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<Value, Error> {
        let cancelled = || sp("Device selection was cancelled.", "local_cancelled");
        if !allowed() {
            return Err(cancelled());
        }
        if !self.controllable() {
            self.start(false, false).await?;
            let deadline = mono() + 8.0;
            while !self.controllable() && mono() < deadline {
                if !allowed() {
                    return Err(cancelled());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        if !self.controllable() {
            return Err(sp(
                "Open Spotify and sign in before selecting this handheld.",
                "local_unavailable",
            ));
        }
        if self.local_active() {
            return Ok(json!({"accepted": true, "active": true}));
        }
        let connect = self.connect_id.borrow().clone();
        let api = self.api.borrow().clone();
        let (true, Some(api)) = (truthy(&connect), api) else {
            return Err(sp(
                "Play a song on this computer in Spotify once to link its playback device.",
                "player",
            ));
        };
        if !allowed() {
            return Err(cancelled());
        }
        let body = json!({"device_ids": [connect], "play": false});
        match api.request("PUT", "/me/player", &[], Some(&body)).await {
            Ok(_) => Ok(json!({"accepted": true})),
            // MPRIS starts before the desktop receiver appears in Connect: a 404 is a clear refusal, safe to retry.
            Err(e) if crate::sp::code(&e) == "not_found" => Err(sp(
                "Spotify is still registering this playback device.",
                "local_unavailable",
            )),
            Err(e) => Err(e),
        }
    }

    pub async fn local_command(&self, command: &str, value: &Value) -> Result<Value, Error> {
        let _lock = self.lock.lock().await;
        let owner = self.owner.borrow().clone();
        let unavailable = || {
            sp(
                "Spotify desktop is no longer the selected player.",
                "local_unavailable",
            )
        };
        let Some(owner) = owner.filter(|_| self.local_active()) else {
            return Err(unavailable());
        };
        if self.bus_owner().await? != owner {
            return Err(unavailable());
        }
        let real = || {
            value
                .as_f64()
                .filter(|f| value.is_number() && f.is_finite())
        };
        match command {
            "pause" | "next" | "previous" => {
                let method = match command {
                    "pause" => "Pause",
                    "next" => "Next",
                    _ => "Previous",
                };
                self.write_bus(&owner, OBJECT, INTERFACE, method, &[])
                    .await?;
            }
            "play" if value.is_null() => {
                self.write_bus(&owner, OBJECT, INTERFACE, "Play", &[])
                    .await?;
            }
            "volume" | "shuffle" | "repeat" => {
                let (prop, signature, data) = match (command, value) {
                    ("volume", _) if real().is_some_and(|v| (0.0..=100.0).contains(&v)) => {
                        let level = match value.as_i64().filter(|_| !value.is_f64()) {
                            Some(i) => i as f64 / 100.0,
                            None => real().expect("checked above") / 100.0,
                        };
                        ("Volume", "d", dk::json::float_repr(level))
                    }
                    ("shuffle", Value::Bool(b)) => ("Shuffle", "b", b.to_string()),
                    ("repeat", Value::String(s))
                        if ["off", "track", "context"].contains(&s.as_str()) =>
                    {
                        let mode = match s.as_str() {
                            "off" => "None",
                            "track" => "Track",
                            _ => "Playlist",
                        };
                        ("LoopStatus", "s", mode.to_owned())
                    }
                    _ => return Err(sp("Invalid desktop playback value.", "invalid")),
                };
                self.write_bus(
                    &owner,
                    OBJECT,
                    "org.freedesktop.DBus.Properties",
                    "Set",
                    &["ssv", INTERFACE, prop, signature, &data],
                )
                .await?;
            }
            "seek" if real().is_some_and(|v| (0.0..=f64::from(i32::MAX)).contains(&v)) => {
                let props = self.props.borrow().clone();
                let track = crate::sp::or_empty(get(&props, "Metadata"))
                    .and_then(|m| m.get("mpris:trackid").cloned())
                    .unwrap_or(Value::Null);
                let valid = track.as_str().is_some_and(|t| {
                    t.starts_with('/')
                        && t.len() > 1
                        && t.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
                });
                if !valid {
                    return Err(sp("Spotify cannot seek this item.", "local_unavailable"));
                }
                let position = (real().expect("checked above") * 1000.0) as i64;
                self.write_bus(
                    &owner,
                    OBJECT,
                    INTERFACE,
                    "SetPosition",
                    &[
                        "ox",
                        track.as_str().expect("checked above"),
                        &position.to_string(),
                    ],
                )
                .await?;
            }
            _ => {
                return Err(sp(
                    "This operation requires the Spotify Web API.",
                    "local_unavailable",
                ));
            }
        }
        match self.refresh().await {
            Err(e) if crate::sp::is_sp(&e) || e.is_os() || crate::sp::is_value_error(&e) => {
                *self.owner.borrow_mut() = None; // a confirmed write is never sent again because its read-back failed
            }
            other => other?,
        }
        Ok(json!({"accepted": true}))
    }

    async fn write_bus(
        &self,
        destination: &str,
        object: &str,
        interface: &str,
        method: &str,
        args: &[&str],
    ) -> Result<Value, Error> {
        match self.bus(destination, object, interface, method, args).await {
            Ok(v) => Ok(v),
            Err(e) if crate::sp::is_sp(&e) || e.is_os() => Err(sp(
                "The desktop command could not be confirmed. Check playback before retrying.",
                "local_uncertain",
            )),
            Err(e) => Err(e),
        }
    }
}

fn uid() -> u32 {
    #[cfg(unix)]
    return nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sp::tests::{any_json, cut, few, generated, odd};
    use proptest::prelude::*;

    #[test]
    fn mpris_reads_like_2x() {
        assert_eq!(
            track_uri(&json!(
                "https://open.spotify.com/track/0123456789abcdefABCDEF"
            ))
            .as_deref(),
            Some("spotify:track:0123456789abcdefABCDEF")
        );
        assert_eq!(
            track_uri(&json!("spotify:episode:0123456789abcdefABCDEF")).as_deref(),
            Some("spotify:episode:0123456789abcdefABCDEF")
        );
        assert_eq!(
            track_uri(&json!("spotify:album:0123456789abcdefABCDEF")),
            None
        );
        assert_eq!(
            unpack(json!({"type": "a", "data": [{"type": "s", "data": ":1.2"}]})),
            json!([":1.2"])
        );
        let state = convert_state(
            &json!({"PlaybackStatus": "Paused", "Volume": 0.625, "Position": 5000,
                                          "Metadata": {"mpris:length": 0}, "Shuffle": false}),
            &json!("Spotify (Flatpak)"),
            3,
            0.0,
        );
        assert_eq!(state["volume"], json!(62));
        assert_eq!(state["position"], json!({"position_ms": 5}));
        assert_eq!(state["available_actions"], json!({"shuffle": true}));
        assert_eq!(thousandths(&json!(200000)), json!(200.0));
        assert_eq!(thousandths(&json!(-5)), json!(0));
    }

    #[test]
    fn ini_files_are_read_like_configparser() {
        let parsed = ini(
            "[Application]\nname = com.spotify.Client\n; c\n[Instance]\nx: 1\n  more\n",
            true,
        )
        .unwrap();
        assert_eq!(ini_get(&parsed, "Application", "name"), Some(APP));
        assert_eq!(ini_get(&parsed, "Instance", "x"), Some("1\nmore"));
        assert!(ini("name = x\n", false).is_none());
        assert!(ini("[A]\nk=1\nk=2\n", true).is_none());
        assert_eq!(
            ini_get(&ini("[A]\nk=1\nk=2\n", false).unwrap(), "A", "k"),
            Some("2")
        );
    }

    #[test]
    fn only_a_live_spotify_instance_counts_as_running() {
        let dir = crate::py::Scratch::new();
        let (run, proc) = (dir.path().join("run"), dir.path().join("proc"));
        let instance = |name: &str, app: &str, pid: &str, comm: &str| {
            let folder = run.join(".flatpak").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("info"), format!("[Application]\nname={app}\n")).unwrap();
            std::fs::write(folder.join("pid"), pid).unwrap();
            std::fs::create_dir_all(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("comm"), format!("{comm}\n")).unwrap();
        };
        assert_eq!(running_instance(&run, &proc), None);
        instance("1", "org.mozilla.firefox", "10", "bwrap");
        instance("2", APP, "20", "bash"); // its pid belongs to another program now
        std::fs::create_dir_all(run.join(".flatpak/3")).unwrap(); // just starting
        assert_eq!(running_instance(&run, &proc), None);
        instance("4", APP, "40", "bwrap");
        assert_eq!(running_instance(&run, &proc).as_deref(), Some("4"));
    }

    #[test]
    fn the_desktop_app_is_linked_only_to_the_device_that_plays_its_track() {
        let dir = crate::py::Scratch::new();
        let store = Rc::new(Store::new(&dir.path().join("settings")).unwrap());
        let player = FlatpakPlayer::new(store.clone());
        player.audio_running.set(true);
        *player.props.borrow_mut() = json!({"PlaybackStatus": "Playing", "Position": 30_000_000,
            "Metadata": {"xesam:url": "https://open.spotify.com/track/0123456789abcdefABCDEF"}});
        let remote = |track: &str, progress: i64, kind: &str| {
            json!({"playing": true, "progress": progress, "track": {"uri": format!("spotify:track:{track}")},
                   "device": {"id": "desk", "name": "Desk", "type": kind, "active": true}})
        };
        let ours = "0123456789abcdefABCDEF";
        for other in [
            remote("ABCDEF0123456789abcdef", 30_000, "Computer"),
            remote(ours, 90_000, "Computer"),
            remote(ours, 30_000, "Smartphone"),
        ] {
            player.observe_remote(&other).unwrap();
            assert_eq!(player.owned_device_id(), Value::Null, "{other}");
        }
        player
            .observe_remote(&remote(ours, 31_000, "Computer"))
            .unwrap();
        assert_eq!(player.owned_device_id(), json!("desk"));
        assert_eq!(store.get("flatpak_device_id"), json!("desk"));
    }

    /// A value as busctl writes it.
    fn wrapped(value: &Value) -> Value {
        let data = match value {
            Value::Array(list) => list.iter().map(wrapped).collect(),
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), wrapped(v))).collect())
            }
            other => other.clone(),
        };
        json!({"type": "v", "data": data})
    }

    fn output(binary: &str) -> Value {
        json!({"type": "PipeWire:Interface:Node", "id": 5, "info": {"state": "running", "props": {
            "media.class": "Stream/Output/Audio", "application.process.binary": binary, "client.id": 3}}})
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn an_ini_file_is_read_whole(
            sections in prop::collection::btree_map(
                "[A-Z][a-zż ]{0,5}[a-z]",
                prop::collection::btree_map("[a-z][a-z-]{0,5}", "([!-~ż]([ -~ż]{0,8}[!-~ż])?)?", 0..4),
                0..4,
            ),
            noise in "\n|# c\n|; [x]\n|  \n",
        ) {
            let mut text = noise.clone();
            for (name, values) in &sections {
                text += &format!("[{name}]\n{noise}");
                for (key, value) in values {
                    text += &format!("{} = {value}\n{noise}", key.to_uppercase());
                }
            }
            let expected: Ini = sections.into_iter().map(|(n, v)| (n, v.into_iter().collect())).collect();
            prop_assert_eq!(ini(&text, true), Some(expected.clone()));
            prop_assert_eq!(ini(&text, false), Some(expected));
        }

        #[test]
        fn any_text_is_read_as_ini_or_refused(text in any::<String>(), near in "([\\[\\]=:;# \t\r\nab]|\u{3000}){0,24}") {
            for text in [text, near] {
                let loose = ini(&text, false);
                if let Some(strict) = ini(&text, true) {
                    prop_assert_eq!(Some(strict), loose); // strict only refuses more
                }
            }
        }

        #[test]
        fn bus_answers_are_unwrapped_at_every_depth(value in any_json()) {
            prop_assert_eq!(unpack(wrapped(&value)), value);
        }

        #[test]
        fn odd_player_properties_give_a_state_in_range(
            props in odd(json!({
                "PlaybackStatus": "Playing", "Volume": 0.5, "Position": 5_000_000, "Shuffle": true,
                "LoopStatus": "Track", "CanPause": true, "CanSeek": true,
                "Metadata": {"xesam:url": "https://open.spotify.com/track/0123456789abcdefABCDEF",
                             "mpris:length": 90_000_000, "xesam:artist": ["A", "B"], "xesam:title": "T",
                             "mpris:artUrl": "https://image"}})),
            any in any_json(),
        ) {
            for props in [props, any] {
                let state = convert_state(&props, &json!("D"), 1, mono());
                prop_assert!((0..=100).contains(&state["volume"].as_i64().unwrap()));
                let position = state["position"]["position_ms"].as_i64().unwrap();
                prop_assert!(position >= 0);
                let item = &state["item"];
                if !item.is_null() {
                    prop_assert_eq!(track_uri(&item["uri"]), item["uri"].as_str().map(str::to_owned));
                    let duration = item["decorations"]["playback"]["duration_ms"].as_f64().unwrap();
                    prop_assert!(duration == 0.0 || position as f64 <= duration);
                }
                let shown = crate::media::local_playback(&state, &json!(LOCAL)).unwrap();
                prop_assert_eq!(shown["track"].is_null(), item.is_null());
            }
        }

        #[test]
        fn only_whole_track_addresses_are_taken(
            any in any_json(),
            before in "spotify:|https://open\\.spotify\\.com/|http://open\\.spotify\\.com/",
            kind in "track|episode|album|",
            id in "[a-zA-Z0-9]{21,23}",
        ) {
            prop_assert_eq!(track_uri(&any), None);
            let good = !before.starts_with("http:") && ["track", "episode"].contains(&kind.as_str()) && id.len() == 22;
            let expected = good.then(|| format!("spotify:{kind}:{id}"));
            prop_assert_eq!(track_uri(&json!(format!("{before}{kind}/{id}"))), expected);
            prop_assert_eq!(track_uri(&json!(format!("{before}{kind}/{id}?si=x"))), None);
        }

        #[test]
        fn the_desktop_stream_is_found_next_to_damaged_objects(
            mut objects in prop::collection::vec(prop_oneof![any_json(), odd(output("/usr/bin/game"))], 0..6),
            at in any::<prop::sample::Index>(),
        ) {
            prop_assert!(!desktop_audio(&json!(objects), false));
            objects.insert(at.index(objects.len() + 1), output("/app/bin/spotify"));
            prop_assert!(desktop_audio(&json!(objects), true));
        }
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn the_instance_after_damaged_ones_is_found(
            bytes in any::<Vec<u8>>(),
            pid in any::<Vec<u8>>(),
            at in any::<prop::sample::Index>(),
            name in "[a-zż0-9]{1,6}",
        ) {
            let dir = crate::py::Scratch::new();
            let (run, proc) = (dir.path().join("run"), dir.path().join("proc"));
            let info = format!("[Application]\nname={APP}\n");
            let start = cut(info.trim_end(), &at).as_bytes().to_vec();
            let good = info.into_bytes();
            let live = b"4000001".to_vec();
            for (folder, info, pid) in [
                ("1", bytes, live.clone()),
                ("2", start, live.clone()),
                ("3", good.clone(), pid),
                (&format!("3{name}x"), good.clone(), live.clone()), // not an instance's name
                ("4", good, live),
            ] {
                let folder = run.join(".flatpak").join(folder);
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join("info"), info).unwrap();
                std::fs::write(folder.join("pid"), pid).unwrap();
            }
            std::fs::create_dir_all(proc.join("4000001")).unwrap();
            std::fs::write(proc.join("4000001/comm"), "bwrap\n").unwrap();
            prop_assert_eq!(running_instance(&run, &proc), Some("4".into()));
        }
    }
}
