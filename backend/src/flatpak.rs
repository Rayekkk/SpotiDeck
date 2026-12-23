// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Spotify's desktop client from Flathub, controlled through its MPRIS interface.
//! The app is the user's own: it keeps running when SpotiDeck stops.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::audio::{GraphMonitor, Object, desktop_audio};
use crate::calls::{Control, Repeat};
use crate::media::{Item, List, LocalState, Maybe, PlayOptions, Playback, Position, Status};
use crate::router::{Engine, Status as PlayerStatus};
use crate::sp::{mono, now_ms, sp};
use crate::spotify::Spotify;
use crate::store::{Store, not_saved};

pub const APP: &str = "com.spotify.Client";
const BUS: &str = "org.mpris.MediaPlayer2.spotify";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
pub const LOCAL: &str = "local:flatpak";
/// How long a verified bus owner is trusted; a failed call drops it at once.
const OWNER_SECONDS: f64 = 5.0;
/// A graph monitor that ended is reopened at most this often.
const GRAPH_RETRY_SECONDS: f64 = 30.0;

/// An INI file's sections in order, each with its (lowercase key, value) pairs.
type Ini = Vec<(String, Vec<(String, String)>)>;

/// An INI file; None for a damaged one, and with `strict` for one that names a section or a key twice.
fn ini(text: &str, strict: bool) -> Option<Ini> {
    let mut sections: Vec<(String, Vec<(String, String)>)> = vec![];
    for line in text.lines() {
        let trimmed = line.trim();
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
        let key = trimmed[..at].trim().to_lowercase();
        let value = trimmed[at + 1..].trim().to_owned();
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
            if comm.is_ok_and(|c| c.trim() == "bwrap") {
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
            let steam =
                std::fs::read_to_string(path.join("comm")).is_ok_and(|c| c.trim() == "steam");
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

/// The MPRIS properties that are read here.
#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Mpris {
    playback_status: Maybe<String>,
    loop_status: Maybe<String>,
    shuffle: Maybe<bool>,
    volume: Maybe<f64>,
    /// In microseconds.
    position: Maybe<f64>,
    can_control: Maybe<bool>,
    can_pause: Maybe<bool>,
    can_play: Maybe<bool>,
    can_seek: Maybe<bool>,
    can_go_next: Maybe<bool>,
    can_go_previous: Maybe<bool>,
    metadata: Maybe<Metadata>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Metadata {
    #[serde(rename = "xesam:url")]
    url: Maybe<String>,
    #[serde(rename = "xesam:title")]
    title: Maybe<String>,
    #[serde(rename = "xesam:artist")]
    artist: List<String>,
    #[serde(rename = "mpris:artUrl")]
    cover: Maybe<String>,
    /// In microseconds.
    #[serde(rename = "mpris:length")]
    length: Maybe<f64>,
    #[serde(rename = "mpris:trackid")]
    track_id: Maybe<String>,
}

impl Mpris {
    fn playing(&self) -> bool {
        self.playback_status.as_deref() == Some("Playing")
    }

    /// The Spotify address of what plays.
    fn uri(&self) -> Option<String> {
        track_uri(self.metadata.as_ref()?.url.as_deref()?)
    }

    fn position_ms(&self) -> f64 {
        self.position.unwrap_or(0.0) / 1000.0
    }
}

/// A Spotify track or episode from an MPRIS url.
pub fn track_uri(text: &str) -> Option<String> {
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

/// The MPRIS properties as the local player's state.
pub fn convert_state(props: &Mpris, name: &str, revision: i64, received: f64) -> LocalState {
    let meta = props.metadata.clone().0.unwrap_or_default();
    let duration = (meta.length.unwrap_or(0.0) / 1000.0).max(0.0);
    let uri = props.uri();
    let item = uri.and_then(|uri| {
        Item::playing(
            &uri,
            &meta.title,
            &meta.artist,
            meta.cover.clone(),
            duration,
        )
    });
    let playing = props.playing();
    let mut progress = props.position_ms().max(0.0);
    if playing {
        progress += (mono() - received).max(0.0) * 1000.0;
    }
    if duration != 0.0 {
        progress = duration.min(progress);
    }
    let available = [
        (props.can_pause.unwrap_or(false), "pause"),
        (props.can_play.unwrap_or(false), "play"),
        (props.can_seek.unwrap_or(false), "seek"),
        (props.can_go_next.unwrap_or(false), "skip_next"),
        (props.can_go_previous.unwrap_or(false), "skip_prev"),
        (props.shuffle.is_some(), "shuffle"),
        (props.loop_status.is_some(), "set_repeat"),
    ];
    let available = available.into_iter().filter(|(can, _)| *can);
    let available = available.map(|(_, action)| (action.to_owned(), IgnoredAny));
    let repeat = match props.loop_status.as_deref() {
        Some("Track") => "track",
        Some("Playlist") => "context",
        _ => "off",
    };
    let volume = props.volume.unwrap_or(0.0).clamp(0.0, 1.0);
    let volume = (volume * 100.0).round_ties_even() as i64;
    LocalState {
        is_active: Maybe(Some(true)),
        item,
        status: Maybe(Some(if playing {
            Status::Playing
        } else {
            Status::Stopped
        })),
        volume: Maybe(Some(volume.into())),
        position: Maybe(Some(Position::now(progress, 0.0))),
        options: Maybe(Some(PlayOptions {
            shuffle: Maybe(Some(props.shuffle.unwrap_or(false))),
            repeat: Maybe(Some(repeat.to_owned())),
        })),
        available_actions: Maybe(Some(available.collect())),
        device_name: name.to_owned(),
        source: Engine::Flatpak,
        received_at: now_ms(),
        revision,
        ..LocalState::default()
    }
}

pub struct FlatpakPlayer {
    store: Rc<Store>,
    pub supported: bool,
    installed: Cell<bool>,
    pub error: RefCell<Option<String>>,
    owner: RefCell<Option<String>>,
    instance: RefCell<Option<String>>,
    props: RefCell<Mpris>,
    received: Cell<f64>,
    revision: Cell<i64>,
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
    /// The desktop's Spotify Connect device ID once linked.
    connect_id: RefCell<Option<String>>,
    pub device_name: RefCell<String>,
    closed: Cell<bool>,
}

pub fn valid_connect_id(id: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    crate::sp::full_match(id, 1, 128, allowed)
}

impl FlatpakPlayer {
    pub fn new(store: Rc<Store>) -> Rc<Self> {
        let connect_id = Maybe::<String>::read(store.get("flatpak_device_id")).0;
        let name = Maybe::<String>::read(store.get("flatpak_device_name"));
        let device_name = name.text().unwrap_or("Spotify (Flatpak)").to_owned();
        Rc::new(Self {
            supported: cfg!(target_os = "linux")
                && dk::process::which("flatpak").is_some()
                && dk::process::which("busctl").is_some(),
            store,
            installed: Cell::new(false),
            error: RefCell::new(None),
            owner: RefCell::new(None),
            instance: RefCell::new(None),
            props: RefCell::new(Mpris::default()),
            received: Cell::new(0.0),
            revision: Cell::new(0),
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
            connect_id: RefCell::new(connect_id.filter(|id| valid_connect_id(id))),
            device_name: RefCell::new(device_name),
            closed: Cell::new(false),
        })
    }

    /// The exit code and the output; `check` refuses a failed program.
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
            Err(e) if e.name() == dk::process::TIMED_OUT => {
                return Err(sp(
                    "Spotify desktop did not respond in time.",
                    "local_unavailable",
                ));
            }
            Err(e) => return Err(e), // the program could not start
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

    /// Call a method and give what busctl prints.
    async fn bus(
        &self,
        destination: &str,
        object: &str,
        interface: &str,
        method: &str,
        args: &[&str],
    ) -> Result<Vec<u8>, Error> {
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
        Ok(self.run(&argv, 5.0, true).await?.1)
    }

    /// The first value a method answers, null without one.
    async fn ask(
        &self,
        destination: &str,
        object: &str,
        interface: &str,
        method: &str,
        args: &[&str],
    ) -> Result<Value, Error> {
        let output = self
            .bus(destination, object, interface, method, args)
            .await?;
        let answer = crate::sp::json_of(&output)
            .map_err(|_| sp("Spotify returned an invalid desktop response.", "player"))?;
        Ok(match unpack(answer) {
            Value::Array(values) => values.into_iter().next().unwrap_or(Value::Null),
            _ => Value::Null,
        })
    }

    async fn bus_owner(&self) -> Result<String, Error> {
        let owner = self
            .ask(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                &["s", BUS],
            )
            .await?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let valid = |owner: &&str| {
            let parts = owner.strip_prefix(':').and_then(|o| o.split_once('.'));
            parts.is_some_and(|(a, b)| digits(a) && digits(b))
        };
        match owner.as_str().filter(valid) {
            Some(owner) => Ok(owner.to_owned()),
            None => Err(sp("Cannot identify Spotify desktop.", "local_unavailable")),
        }
    }

    async fn verify_owner(&self, owner: &str) -> Result<(), Error> {
        let pid = self
            .ask(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                &["s", owner],
            )
            .await?;
        let Some(pid) = pid.as_i64().filter(|p| *p > 1) else {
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
            Err(_) => {
                *self.error.borrow_mut() =
                    Some("Could not check the Spotify Flatpak installation.".into());
            }
        }
    }

    fn controllable(&self) -> bool {
        self.owner.borrow().is_some()
            && self.props.borrow().can_control.unwrap_or(false)
            && mono() - self.received.get() < 5.0
    }

    pub fn status(&self) -> PlayerStatus {
        let ready = self.controllable();
        let linked = self.connect_id.borrow().is_some();
        PlayerStatus {
            engine: Engine::Flatpak,
            supported: self.supported,
            installed: self.installed.get(),
            has_key: true,
            paired: linked,
            linked: Some(linked),
            running: self.instance.borrow().is_some(),
            ws_connected: ready,
            ready,
            active: self.local_active(),
            error: self.error.borrow().clone(),
            ..PlayerStatus::default()
        }
    }

    pub fn local_active(&self) -> bool {
        self.controllable()
            && !(self.remote_other.get() && mono() - self.remote_observed.get() < 5.0)
            && (self.audio_running.get() || self.active_hint.get())
    }

    pub fn local_snapshot(&self) -> Option<LocalState> {
        self.local_active().then(|| {
            convert_state(
                &self.props.borrow(),
                &self.device_name.borrow(),
                self.revision.get(),
                self.received.get(),
            )
        })
    }

    pub fn owned_device_id(&self) -> Option<String> {
        self.connect_id.borrow().clone()
    }

    /// Learns from `remote`, what the account itself plays, which Connect device this app is.
    pub fn observe_remote(&self, remote: Option<&Playback>) {
        let Some((remote, device)) = remote
            .and_then(|remote| Some((remote, remote.device.as_ref()?)))
            .filter(|(_, device)| device.active)
        else {
            return;
        };
        let props = self.props.borrow().clone();
        let linked = self.connect_id.borrow().is_some();
        if !linked && self.audio_running.get() && props.playing() && device.id != LOCAL {
            // Bind the desktop's Connect ID only when its real output and its current Connect track agree; never by a
            // display name, nor by Soloist's audio.
            let item = convert_state(&props, "", 0, 0.0).item;
            let same_track =
                (item.as_ref().zip(remote.track.as_ref())).is_some_and(|(a, b)| a.same_music(b));
            let apart = props.position_ms() - remote.progress.as_f64().unwrap_or(0.0);
            if remote.playing && same_track && apart.abs() < 5000.0 && device.kind == "Computer" {
                let id = &device.id;
                let name = match device.name.as_str() {
                    "" => "Spotify (Flatpak)",
                    name => name,
                };
                // A full disk must not cost what Spotify says plays: the link is saved later.
                self.store.keep(&[
                    ("flatpak_device_id", json!(id)),
                    ("flatpak_device_name", json!(name)),
                ]);
                *self.connect_id.borrow_mut() = Some(id.clone());
                *self.device_name.borrow_mut() = name.to_owned();
            }
        }
        let connect = self.connect_id.borrow();
        let ours = connect.as_deref() == Some(&*device.id);
        self.active_hint.set(ours);
        self.remote_observed.set(mono());
        self.remote_other.set(connect.is_some() && !ours);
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
            *self.props.borrow_mut() = Mpris::default();
            self.active_hint.set(false);
            self.audio_running.set(false);
            *self.error.borrow_mut() = None; // it was about the app that is gone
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
        let props = self
            .ask(
                &owner,
                OBJECT,
                "org.freedesktop.DBus.Properties",
                "GetAll",
                &["s", INTERFACE],
            )
            .await?;
        if !props.is_object() {
            return Err(sp(
                "Spotify returned invalid playback properties.",
                "player",
            ));
        }
        let graph = self.audio_graph().await?;
        self.audio_running.set(desktop_audio(&graph));
        *self.owner.borrow_mut() = Some(owner);
        *self.props.borrow_mut() = Maybe::read(props).0.unwrap_or_default();
        self.received.set(mono());
        self.revision.set(self.revision.get() + 1);
        *self.error.borrow_mut() = None;
        Ok(())
    }

    /// The PipeWire graph from a monitor kept while the app runs; a ~400 KB pw-dump every second otherwise.
    async fn audio_graph(&self) -> Result<Vec<Object>, Error> {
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
        let graph = crate::sp::json_of(&audio)
            .ok()
            .and_then(crate::audio::objects);
        graph.ok_or_else(|| Error::other("pw-dump gave no list of objects"))
    }

    fn close_graph(&self) {
        if let Some(graph) = self.graph.borrow_mut().take() {
            graph.close();
        }
    }

    async fn watch(self: Rc<Self>) {
        while !self.closed.get() {
            let result = dk::caught_async(async {
                let _lock = self.lock.lock().await;
                self.refresh().await
            })
            .await;
            if let Err(e) = result {
                // odd bus output must not end the loop until the next Start
                *self.owner.borrow_mut() = None;
                *self.error.borrow_mut() = match e.is_refusal() && self.instance.borrow().is_some()
                {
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
                Err(e) if !e.is_refusal() => return Err(e),
                _ => {}
            }
            if self.instance.borrow().is_none() {
                let mut env = dk::process::session_env(&[]);
                let mut display = display_environment();
                if display.is_empty() {
                    let (_, data) = self
                        .run(&["systemctl", "--user", "show-environment"], 5.0, false)
                        .await?;
                    let data = String::from_utf8(data)
                        .map_err(|_| Error::other("systemctl gave no UTF-8 text"))?;
                    let mut found: Vec<(String, String)> = vec![];
                    for line in data.lines() {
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
            self.store.keep(&[("player_enabled", json!(true))]);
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
                Err(e) if !e.is_refusal() => return Err(e),
                _ => {} // the login window may not show MPRIS yet
            }
            let instance = self.instance.borrow().clone();
            if let Some(instance) = instance {
                self.run(&["flatpak", "kill", &instance], 5.0, true).await?;
            }
        }
        if persist {
            self.store.keep(&[("player_enabled", json!(false))]);
        }
        *self.owner.borrow_mut() = None;
        *self.props.borrow_mut() = Mpris::default();
        *self.instance.borrow_mut() = None;
        *self.error.borrow_mut() = None;
        self.active_hint.set(false);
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
        let forgotten = [
            ("flatpak_device_id", Value::Null),
            ("flatpak_device_name", Value::Null),
        ];
        self.store.update(&forgotten).map_err(not_saved)?;
        *self.connect_id.borrow_mut() = None;
        Ok(())
    }

    pub async fn activate_local(self: &Rc<Self>, allowed: &dyn Fn() -> bool) -> Result<(), Error> {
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
            return Ok(());
        }
        let connect = self.connect_id.borrow().clone();
        let api = self.api.borrow().clone();
        let (Some(connect), Some(api)) = (connect, api) else {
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
            Ok(_) => Ok(()),
            // MPRIS starts before the desktop receiver appears in Connect: a 404 is a clear refusal, safe to retry.
            Err(e) if crate::sp::code(&e) == "not_found" => Err(sp(
                "Spotify is still registering this playback device.",
                "local_unavailable",
            )),
            Err(e) => Err(e),
        }
    }

    pub async fn local_command(&self, control: &Control) -> Result<(), Error> {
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
        let player = |method| self.write_bus(&owner, OBJECT, INTERFACE, method, &[]);
        let set = async |property: &str, signature: &str, value: &str| {
            let args = ["ssv", INTERFACE, property, signature, value];
            let properties = "org.freedesktop.DBus.Properties";
            self.write_bus(&owner, OBJECT, properties, "Set", &args)
                .await
        };
        match control {
            Control::Pause => player("Pause").await?,
            Control::Resume => player("Play").await?,
            Control::Next => player("Next").await?,
            Control::Previous => player("Previous").await?,
            Control::Volume(volume) if (0.0..=100.0).contains(volume) => {
                set("Volume", "d", &format!("{:?}", volume / 100.0)).await?
            }
            Control::Shuffle(on) => set("Shuffle", "b", &on.to_string()).await?,
            Control::Repeat(mode) => {
                let mode = match mode {
                    Repeat::Off => "None",
                    Repeat::Track => "Track",
                    Repeat::Context => "Playlist",
                };
                set("LoopStatus", "s", mode).await?
            }
            Control::Seek(position) if (0.0..=f64::from(i32::MAX)).contains(position) => {
                let props = self.props.borrow().clone();
                let track = props.metadata.0.and_then(|meta| meta.track_id.0);
                let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'/';
                let track = track
                    .filter(|t| t.starts_with('/') && t.len() > 1 && t.bytes().all(allowed))
                    .ok_or_else(|| sp("Spotify cannot seek this item.", "local_unavailable"))?;
                let position = ((position * 1000.0) as i64).to_string();
                let args = ["ox", &track, &position];
                self.write_bus(&owner, OBJECT, INTERFACE, "SetPosition", &args)
                    .await?;
            }
            _ => {
                return Err(sp(
                    "This operation requires the Spotify Web API.",
                    "local_unavailable",
                ));
            }
        }
        if self.refresh().await.is_err() {
            *self.owner.borrow_mut() = None; // a confirmed write is never sent again because its read-back failed
        }
        Ok(())
    }

    async fn write_bus(
        &self,
        destination: &str,
        object: &str,
        interface: &str,
        method: &str,
        args: &[&str],
    ) -> Result<(), Error> {
        let done = self.bus(destination, object, interface, method, args).await;
        done.map(drop).map_err(|_| {
            sp(
                "The desktop command could not be confirmed. Check playback before retrying.",
                "local_uncertain",
            )
        })
    }
}

fn uid() -> u32 {
    #[cfg(unix)]
    return nix::unistd::geteuid().as_raw();
    #[cfg(not(unix))]
    0
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::media::PlayerState;
    use crate::sp::tests::{any_json, cut, few, generated, odd};
    use proptest::prelude::*;

    pub fn mpris(props: Value) -> Mpris {
        Maybe::read(props).0.unwrap_or_default()
    }

    /// `player` as it is while the desktop app plays here.
    pub fn plays(player: &FlatpakPlayer) {
        let track = json!({"xesam:url": "spotify:track:0123456789abcdefABCDEF", "mpris:length": 90_000_000});
        let props = json!({"PlaybackStatus": "Playing", "Volume": 0.5, "CanControl": true, "Metadata": track});
        *player.instance.borrow_mut() = Some("1".into());
        *player.owner.borrow_mut() = Some(":1.2".into());
        *player.props.borrow_mut() = mpris(props);
        player.received.set(mono());
        player.audio_running.set(true);
    }

    /// `player` while the app shows its sign-in window.
    pub fn opened(player: &FlatpakPlayer) {
        *player.instance.borrow_mut() = Some("1".into());
    }

    /// `player` after the app was closed.
    pub fn closed(player: &FlatpakPlayer) {
        *player.instance.borrow_mut() = None;
        *player.owner.borrow_mut() = None;
        player.audio_running.set(false);
    }

    #[test]
    fn mpris_reads_like_2x() {
        assert_eq!(
            track_uri("https://open.spotify.com/track/0123456789abcdefABCDEF").as_deref(),
            Some("spotify:track:0123456789abcdefABCDEF")
        );
        assert_eq!(
            track_uri("spotify:episode:0123456789abcdefABCDEF").as_deref(),
            Some("spotify:episode:0123456789abcdefABCDEF")
        );
        assert_eq!(track_uri("spotify:album:0123456789abcdefABCDEF"), None);
        assert_eq!(
            unpack(json!({"type": "a", "data": [{"type": "s", "data": ":1.2"}]})),
            json!([":1.2"])
        );
        let state = convert_state(
            &mpris(
                json!({"PlaybackStatus": "Paused", "Volume": 0.625, "Position": 5000,
                                          "Metadata": {"mpris:length": 0}, "Shuffle": false}),
            ),
            "Spotify (Flatpak)",
            3,
            0.0,
        );
        assert_eq!(state.volume.0, Some(62.into()));
        let shown = json!(state.playback(LOCAL));
        assert_eq!(
            (&shown["progress"], &shown["track"]),
            (&json!(5), &Value::Null)
        );
        assert!(shown["disallows"].get("toggling_shuffle").is_none());
        assert_eq!(shown["disallows"]["pausing"], true);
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
        let dir = crate::testing::Scratch::new();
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
        instance("31", APP, "self", "bwrap"); // no PID
        assert_eq!(running_instance(&run, &proc), None);
        instance("4", APP, "40", "bwrap");
        assert_eq!(running_instance(&run, &proc).as_deref(), Some("4"));
    }

    #[test]
    fn the_desktop_app_is_linked_only_to_the_device_that_plays_its_track() {
        let dir = crate::testing::Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        let player = FlatpakPlayer::new(store.clone());
        player.audio_running.set(true);
        *player.props.borrow_mut() =
            mpris(json!({"PlaybackStatus": "Playing", "Position": 30_000_000,
            "Metadata": {"xesam:url": "https://open.spotify.com/track/0123456789abcdefABCDEF"}}));
        let remote = |track: &str, progress: i64, kind: &str| {
            let state = json!({"is_playing": true, "progress_ms": progress,
                "item": {"type": "track", "uri": format!("spotify:track:{track}")},
                "device": {"id": "desk", "name": "Desk", "type": kind, "is_active": true}});
            Maybe::<PlayerState>::read(state).0.unwrap().playback()
        };
        let ours = "0123456789abcdefABCDEF";
        for (what, other) in [
            (
                "a track",
                remote("ABCDEF0123456789abcdef", 30_000, "Computer"),
            ),
            ("a place", remote(ours, 90_000, "Computer")),
            ("a device", remote(ours, 30_000, "Smartphone")),
        ] {
            player.observe_remote(Some(&other));
            assert_eq!(player.owned_device_id(), None, "another {what}");
        }
        // a full disk does not stop it: the link is saved later
        let same = remote(ours, 31_000, "Computer");
        dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
        crate::testing::block_local(async { player.observe_remote(Some(&same)) });
        dk::fs::fault::clear();
        assert_eq!(player.owned_device_id().as_deref(), Some("desk"));
        store.save_kept();
        let saved = Store::new(&dir.path().join("settings")).unwrap();
        assert_eq!(saved.get("flatpak_device_id"), json!("desk"));
    }

    /// Spotify may name another release of the recording that the app plays, with an address of its own.
    #[test]
    fn the_desktop_app_is_linked_also_by_another_address_of_its_track() {
        for (title, linked) in [("Song", true), ("Other", false)] {
            let dir = crate::testing::Scratch::new();
            let player = new_player(&dir);
            player.audio_running.set(true);
            *player.props.borrow_mut() = mpris(json!({"PlaybackStatus": "Playing",
                "Position": 30_000_000,
                "Metadata": {"xesam:url": "spotify:track:ABCDEF0123456789abcdef",
                             "xesam:title": "Song", "xesam:artist": ["One", "Two"]}}));
            let state = json!({"is_playing": true, "progress_ms": 30_000,
                "item": {"type": "track", "uri": "spotify:track:0123456789abcdefABCDEF",
                         "name": title, "artists": [{"name": "One"}, {"name": "Two"}]},
                "device": {"id": "desk", "name": "Desk", "type": "Computer", "is_active": true}});
            let remote = Maybe::<PlayerState>::read(state).0.unwrap().playback();
            crate::testing::block_local(async { player.observe_remote(Some(&remote)) });
            assert_eq!(player.owned_device_id().is_some(), linked, "{title}");
        }
    }

    fn new_player(dir: &crate::testing::Scratch) -> Rc<FlatpakPlayer> {
        FlatpakPlayer::new(Store::new(&dir.path().join("settings")).unwrap())
    }

    #[test]
    fn everything_the_app_tells_is_shown() {
        let props = |status: &str, repeat: &str| {
            mpris(
                json!({"PlaybackStatus": status, "Volume": 0.5, "Position": 5_000_000, "Shuffle": true,
                "LoopStatus": repeat, "CanPlay": true, "CanSeek": true,
                "Metadata": {"xesam:url": "spotify:track:0123456789abcdefABCDEF", "xesam:title": "T",
                             "mpris:length": 90_000_000}}),
            )
        };
        for (repeat, shown) in [("Track", "track"), ("Playlist", "context"), ("None", "off")] {
            let before = now_ms();
            let state = convert_state(&props("Paused", repeat), "Desk", 3, mono() - 2.0);
            assert!((before..=now_ms()).contains(&state.received_at));
            let shown = json!({"playing": false, "progress": 5000, "shuffle": true, "repeat": shown,
                "source": "flatpak", "revision": 3});
            let state = json!(state.playback(LOCAL));
            for (key, value) in shown.as_object().unwrap() {
                assert_eq!(&state[key], value, "{repeat} {key}");
            }
            assert_eq!(state["device"]["name"], "Desk");
            assert_eq!(state["track"]["title"], "T");
            assert_eq!(state["track"]["duration"].as_f64(), Some(90_000.0));
        }
        // read two seconds ago, and it plays on
        let state = convert_state(&props("Playing", "None"), "Desk", 3, mono() - 2.0);
        let state = state.playback(LOCAL);
        assert!(state.playing);
        let progress = state.progress.as_i64().unwrap();
        assert!((7000..12_000).contains(&progress), "{progress}");
    }

    #[test]
    fn only_whole_bus_wrappers_are_taken_off() {
        for value in [
            json!({"data": 1}),
            json!({"type": "s", "other": 1}),
            json!({"type": "s", "data": 1, "other": 2}),
        ] {
            assert_eq!(unpack(value.clone()), value);
        }
    }

    #[test]
    fn a_connect_device_id_has_only_safe_characters() {
        for (id, valid) in [
            ("aZ09_-", true),
            (&*"a".repeat(128), true),
            (&*"a".repeat(129), false),
            ("", false),
            ("a b", false),
            ("a/b", false),
        ] {
            assert_eq!(valid_connect_id(id), valid, "{id:?}");
        }
    }

    #[test]
    fn the_status_tells_what_is_known_of_the_app() {
        let dir = crate::testing::Scratch::new();
        let mut player = new_player(&dir);
        Rc::get_mut(&mut player).unwrap().supported = true;
        plays(&player);
        player.installed.set(true);
        *player.connect_id.borrow_mut() = Some("desk".into());
        *player.error.borrow_mut() = Some("odd".into());
        assert_eq!(
            json!(player.status()),
            json!({"engine": "flatpak", "supported": true, "installed": true, "hasKey": true, "paired": true,
                "linked": true, "running": true, "wsConnected": true, "ready": true, "active": true,
                "recovering": false, "error": "odd"})
        );
    }

    #[test]
    fn the_app_plays_here_only_while_it_answers_and_sounds() {
        let dir = crate::testing::Scratch::new();
        let player = new_player(&dir);
        let (now, old) = (0.0, 6.0); // seconds ago
        for (what, owner, control, read, audio, other, expected) in [
            ("plays", true, true, now, true, None, (true, true)),
            ("no owner", false, true, now, true, None, (false, false)),
            ("no control", true, false, now, true, None, (false, false)),
            ("an old answer", true, true, old, true, None, (false, false)),
            ("silent", true, true, now, false, None, (true, false)),
            (
                "another device plays",
                true,
                true,
                now,
                true,
                Some(now),
                (true, false),
            ),
            (
                "another device played",
                true,
                true,
                now,
                true,
                Some(old),
                (true, true),
            ),
        ] {
            plays(&player);
            *player.owner.borrow_mut() = owner.then(|| ":1.2".into());
            *player.props.borrow_mut() = mpris(json!({"CanControl": control}));
            player.received.set(mono() - read);
            player.audio_running.set(audio);
            player.remote_other.set(other.is_some());
            player.remote_observed.set(mono() - other.unwrap_or(now));
            assert_eq!(
                (player.controllable(), player.local_active()),
                expected,
                "{what}"
            );
        }
    }

    /// What the account plays on the device `id`: the track of `plays`, 30 seconds in.
    fn remote(id: &str) -> Playback {
        let state = json!({"is_playing": true, "progress_ms": 30_000,
            "item": {"type": "track", "uri": "spotify:track:0123456789abcdefABCDEF"},
            "device": {"id": id, "name": "Desk", "type": "Computer", "is_active": true}});
        Maybe::<PlayerState>::read(state).0.unwrap().playback()
    }

    #[test]
    fn a_silent_paused_or_distant_app_is_not_linked() {
        let dir = crate::testing::Scratch::new();
        let player = new_player(&dir);
        for (what, audio, status, position, id, linked) in [
            ("silent", false, "Playing", 30_000, "desk", false),
            ("paused", true, "Paused", 30_000, "desk", false),
            ("five seconds away", true, "Playing", 35_000, "desk", false),
            ("this player itself", true, "Playing", 30_000, LOCAL, false),
            ("the same", true, "Playing", 34_999, "desk", true),
        ] {
            player.audio_running.set(audio);
            *player.props.borrow_mut() = mpris(
                json!({"PlaybackStatus": status, "Position": position * 1000,
                "Metadata": {"xesam:url": "spotify:track:0123456789abcdefABCDEF"}}),
            );
            crate::testing::block_local(async { player.observe_remote(Some(&remote(id))) });
            assert_eq!(player.owned_device_id().is_some(), linked, "{what}");
        }
    }

    #[test]
    fn the_account_tells_whether_the_linked_app_plays() {
        let dir = crate::testing::Scratch::new();
        let player = new_player(&dir);
        for (what, linked, audio, id, active) in [
            ("the app, not heard yet", Some("desk"), false, "desk", true),
            ("the app", Some("desk"), true, "desk", true),
            ("a phone", Some("desk"), true, "phone", false),
            ("a phone, no app linked", None, true, "phone", true),
            (
                "a phone, no app linked or heard",
                None,
                false,
                "phone",
                false,
            ),
        ] {
            plays(&player);
            player.audio_running.set(audio);
            // paused, so that nothing is linked now
            *player.props.borrow_mut() = mpris(json!({"CanControl": true}));
            *player.connect_id.borrow_mut() = linked.map(str::to_owned);
            player.observe_remote(Some(&remote(id)));
            assert_eq!(player.local_active(), active, "{what}");
        }
    }

    #[test]
    fn a_forgotten_session_leaves_no_link() {
        let dir = crate::testing::Scratch::new();
        let settings = dir.path().join("settings");
        let link = [
            ("flatpak_device_id", json!("desk")),
            ("flatpak_device_name", json!("Desk")),
        ];
        Store::new(&settings).unwrap().update(&link).unwrap();
        let player = new_player(&dir);
        assert_eq!(player.owned_device_id().as_deref(), Some("desk"));
        plays(&player);
        crate::testing::block_local(player.forget_session()).unwrap();
        assert_eq!(player.owned_device_id(), None);
        assert!(!player.local_active());
        let saved = Store::new(&settings).unwrap();
        for (key, _) in link {
            assert_eq!(saved.get(key), Value::Null, "{key}");
        }
    }

    #[test]
    fn a_silent_app_is_selected_through_the_account() {
        let dir = crate::testing::Scratch::new();
        let answers = [(204, Value::Null), (404, json!({})), (500, json!({}))];
        let (api, fake) = crate::spotify::tests::online(dir.path(), &answers);
        let player = FlatpakPlayer::new(api.store.clone());
        *player.api.borrow_mut() = Some(api);
        let put = r#"PUT /me/player {"device_ids":["desk"],"play":false}"#;
        for (what, linked, audio, allowed, code, sent) in [
            ("cancelled at once", true, true, 0, "local_cancelled", false),
            ("cancelled later", true, false, 1, "local_cancelled", false),
            ("plays already", true, true, 1, "", false),
            ("not linked", false, false, 9, "player", false),
            ("selected", true, false, 9, "", true),
            (
                "not registered yet",
                true,
                false,
                9,
                "local_unavailable",
                true,
            ),
            ("another error", true, false, 9, "spotify_error", true),
        ] {
            plays(&player);
            player.audio_running.set(audio);
            *player.connect_id.borrow_mut() = linked.then(|| "desk".into());
            let left = Cell::new(allowed);
            let allowed = || left.replace(left.get() - 1) > 0;
            let done = crate::testing::block_local(player.activate_local(&allowed));
            let done = done.as_ref().map_err(crate::sp::code);
            assert_eq!(done.err().unwrap_or(""), code, "{what}");
            let sent = if sent { vec![put] } else { vec![] };
            assert_eq!(fake.sent.take(), sent, "{what}");
        }
    }

    /// A value as busctl writes it.
    pub fn wrapped(value: &Value) -> Value {
        let data = match value {
            Value::Array(list) => list.iter().map(wrapped).collect(),
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), wrapped(v))).collect())
            }
            other => other.clone(),
        };
        json!({"type": "v", "data": data})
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
                let state = convert_state(&mpris(props), "D", 1, mono());
                prop_assert!((0..=100).contains(&state.volume.as_ref().unwrap().as_i64().unwrap()));
                let shown = state.playback(LOCAL);
                let position = shown.progress.as_i64().unwrap();
                prop_assert!(position >= 0);
                if let Some(item) = shown.track {
                    prop_assert_eq!(track_uri(&item.uri), Some(item.uri));
                    let duration = item.duration.as_f64().unwrap();
                    prop_assert!(duration == 0.0 || position as f64 <= duration);
                }
            }
        }

        #[test]
        fn only_whole_track_addresses_are_taken(
            any in any::<String>(),
            before in "spotify:|https://open\\.spotify\\.com/|http://open\\.spotify\\.com/",
            kind in "track|episode|album|",
            id in "[a-zA-Z0-9]{21,23}",
        ) {
            prop_assert_eq!(track_uri(&any), None);
            let good = !before.starts_with("http:") && ["track", "episode"].contains(&kind.as_str()) && id.len() == 22;
            let expected = good.then(|| format!("spotify:{kind}:{id}"));
            prop_assert_eq!(track_uri(&format!("{before}{kind}/{id}")), expected);
            prop_assert_eq!(track_uri(&format!("{before}{kind}/{id}?si=x")), None);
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
            let dir = crate::testing::Scratch::new();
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

/// The player with programs of the test's own in place of busctl, flatpak, pw-dump and systemctl.
#[cfg(all(test, target_os = "linux"))]
mod program_tests {
    use super::tests::{mpris, plays, wrapped};
    use super::*;
    use crate::player::tests::{soon, until};
    use crate::sp::code;
    use crate::testing::{Scratch, block_local};

    const WORLD: &str = "SPOTIDECK_TEST_WORLD";
    const PROGRAM: &str = "#!/bin/sh
cd \"${0%/*}/..\" || exit 1
name=${0##*/}
printf '%s\\n' \"$name $*\" >> calls
. \"./$name\"
";
    const PROPERTIES: &str = ":1.2 /org/mpris/MediaPlayer2 org.freedesktop.DBus.Properties";
    const NAME: &str = "org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus \
                        GetNameOwner s org.mpris.MediaPlayer2.spotify";

    /// Each program runs the script of its name in this folder; busctl prints the file with the called method's name and
    /// fails without one. This process stands in for the app (`opens_app`) and for Steam (`is_called`).
    struct World {
        dir: PathBuf,
        /// Where Flatpak keeps its instances, and the lock that keeps other tests out of it.
        session: RefCell<Option<(PathBuf, std::fs::File)>>,
        player: Rc<FlatpakPlayer>,
    }

    /// Runs `test`, whose full name is `name`, in a process of its own: PATH and HOME belong to the whole process.
    fn alone(name: &str, test: impl AsyncFnOnce(&World)) {
        let Some(dir) = std::env::var_os(WORLD).map(PathBuf::from) else {
            let dir = Scratch::new();
            let path = format!("{}:/usr/bin:/bin", dir.path().join("bin").display());
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            again.arg("--include-ignored").env(WORLD, dir.path());
            again.env("PATH", path).env("HOME", "/nowhere");
            again.env("XDG_RUNTIME_DIR", dir.path()); // used where the user has no session
            again.env("DISPLAY", ":9").env("WAYLAND_DISPLAY", "");
            again.env("XAUTHORITY", "/steams");
            crate::testing::run_alone(again, &format!("flatpak::program_tests::{name}"));
            return;
        };
        std::fs::create_dir(dir.join("bin")).unwrap();
        for program in ["busctl", "flatpak", "pw-dump", "systemctl"] {
            let path = dir.join("bin").join(program);
            std::fs::write(&path, PROGRAM).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
            std::fs::set_permissions(&path, mode).unwrap();
        }
        let stream = json!({"id": 1, "type": "PipeWire:Interface:Node", "info": {"state": "running", "props":
            {"media.class": "Stream/Output/Audio", "application.process.binary": "spotify"}}});
        let player = FlatpakPlayer::new(Store::new(&dir.join("settings")).unwrap());
        let world = World {
            dir,
            session: RefCell::new(None),
            player,
        };
        for (name, text) in [
            ("calls", ""),
            ("busctl", "cat \"$8\""),
            ("flatpak", "[ \"$1\" != run ] || env > ran"),
            ("pw-dump", "[ -z \"$1\" ] || exec sh ./monitor; cat graph"),
            ("monitor", "cat graph; exec sleep 60"),
            ("graph", &json!([stream]).to_string()),
            ("systemctl", "cat display"),
            ("display", "DISPLAY=:1"),
        ] {
            world.write(name, text);
        }
        world.answers("GetNameOwner", json!(":1.2"));
        world.answers("GetConnectionUnixProcessID", json!(std::process::id()));
        world.tells("Playing");
        block_local(async { soon(test(&world)).await });
    }

    impl World {
        /// Whole at once: a program may be reading the file.
        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.dir.join("new"), text).unwrap();
            std::fs::rename(self.dir.join("new"), self.dir.join(name)).unwrap();
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.dir.join(name)).unwrap();
        }

        fn answers(&self, method: &str, value: Value) {
            let answer = json!({"type": "v", "data": [wrapped(&value)]});
            self.write(method, &answer.to_string());
        }

        /// The app's properties from now on.
        fn tells(&self, status: &str) {
            self.answers(
                "GetAll",
                json!({"PlaybackStatus": status, "CanControl": true}),
            );
        }

        /// What ran since the last look; for busctl only what it called.
        fn calls(&self) -> Vec<String> {
            let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap();
            self.write("calls", "");
            let bus = "busctl --user --timeout=3 --json=short call ";
            let calls = calls.lines();
            calls
                .map(|c| c.strip_prefix(bus).unwrap_or(c).trim_end().to_owned())
                .collect()
        }

        /// Keeps the other tests' apps and Steam out, also those of another run of the tests on this computer.
        fn owns_session(&self) {
            let lock = std::fs::File::open(std::env::temp_dir()).unwrap();
            lock.lock().unwrap();
            let env = dk::process::session_env(&[]);
            let runtime = PathBuf::from(&env[std::ffi::OsStr::new("XDG_RUNTIME_DIR")]);
            *self.session.borrow_mut() = Some((runtime.join(".flatpak"), lock));
        }

        fn is_called(&self, name: &str) {
            std::fs::write("/proc/self/comm", name).unwrap();
        }

        /// The app runs, as the first of all instances.
        fn opens_app(&self) {
            self.is_called("bwrap");
            let folder = self.session.borrow().as_ref().unwrap().0.join("0");
            std::fs::create_dir_all(&folder).unwrap();
            let info = format!("[Application]\nname={APP}\n");
            std::fs::write(folder.join("info"), info).unwrap();
            std::fs::write(folder.join("pid"), std::process::id().to_string()).unwrap();
        }

        fn closes_app(&self) {
            if let Some((folder, _)) = self.session.borrow().as_ref() {
                let _ = std::fs::remove_dir_all(folder.join("0"));
                let _ = std::fs::remove_dir(folder); // only an empty one
            }
        }

        /// The player saw the app `seconds` ago and trusts its bus name.
        fn known(&self, seconds: f64) -> &Rc<FlatpakPlayer> {
            plays(&self.player);
            *self.player.instance.borrow_mut() = Some("0".into());
            self.player.owner_checked.set(mono() - seconds);
            &self.player
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            self.player.abandon();
            self.closes_app();
        }
    }

    fn message<T>(done: Result<T, Error>) -> String {
        done.err().map_or(String::new(), |e| e.message().to_owned())
    }

    const FOREIGN: &str = "The Spotify media interface does not belong to the Flatpak app.";
    const UNKNOWN: &str = "Cannot identify Spotify desktop.";
    const UNAVAILABLE: &str =
        "Spotify desktop is unavailable. Open the app and check that you are signed in.";

    #[test]
    fn a_program_that_fails_hangs_or_floods_is_refused() {
        let name = "a_program_that_fails_hangs_or_floods_is_refused";
        alone(name, async |world| {
            const MOST: usize = 2 * 1024 * 1024;
            let flood = "Spotify returned an oversized desktop response.";
            let late = "Spotify desktop did not respond in time.";
            for (script, limit, check, expected) in [
                ("exit 0", 30.0, true, Ok((0, 0))),
                ("exit 3", 30.0, false, Ok((3, 0))),
                ("exit 3", 30.0, true, Err(UNAVAILABLE)),
                ("exec sleep 30", 0.2, false, Err(late)),
                ("head -c 2097152 /dev/zero", 30.0, true, Ok((0, MOST))),
                ("head -c 2097153 /dev/zero", 30.0, true, Err(flood)),
                ("head -c 65536 /dev/zero >&2", 30.0, true, Ok((0, 0))),
                ("head -c 65537 /dev/zero >&2", 30.0, true, Err(flood)),
            ] {
                let done = world.player.run(&["sh", "-c", script], limit, check).await;
                let done = done.map(|(code, output)| (code, output.len()));
                let done = done.map_err(|e| e.message().to_owned());
                assert_eq!(done, expected.map_err(str::to_owned), "{script}");
            }
            let missing = world.player.run(&["no-such-program"], 30.0, true).await;
            assert!(!missing.unwrap_err().is_refusal());
            let home = ["sh", "-c", "echo \"$HOME\""];
            let (_, home) = world.player.run(&home, 30.0, true).await.unwrap();
            assert_ne!(home, b"/nowhere\n"); // the user's own, not the one of this process
        });
    }

    #[test]
    fn only_a_unique_bus_name_is_an_owner() {
        alone("only_a_unique_bus_name_is_an_owner", async |world| {
            assert_eq!(world.player.bus_owner().await.unwrap(), ":1.2");
            assert_eq!(world.calls(), [NAME]);
            for odd in [
                "", "1.2", ":12", ":.2", ":1.", ":1.x", ":x.2", ":1.2.3", ":1.2 ",
            ] {
                world.answers("GetNameOwner", json!(odd));
                assert_eq!(message(world.player.bus_owner().await), UNKNOWN, "{odd:?}");
            }
            for (answer, expected) in [
                (r#"{"type": "s", "data": []}"#, UNKNOWN),
                (r#"{"type": "s", "data": ":1.2"}"#, UNKNOWN),
                ("no", "Spotify returned an invalid desktop response."),
            ] {
                world.write("GetNameOwner", answer);
                assert_eq!(message(world.player.bus_owner().await), expected);
            }
            world.remove("GetNameOwner");
            assert_eq!(message(world.player.bus_owner().await), UNAVAILABLE);
        });
    }

    #[test]
    fn a_program_outside_the_app_is_not_trusted() {
        alone("a_program_outside_the_app_is_not_trusted", async |world| {
            for (pid, expected) in [
                (json!(std::process::id()), FOREIGN),
                (json!(1), UNKNOWN),
                (json!(0), UNKNOWN),
                (json!("2"), UNKNOWN),
            ] {
                world.answers("GetConnectionUnixProcessID", pid.clone());
                let done = world.player.verify_owner(":1.2").await;
                assert_eq!(message(done), expected, "{pid}");
            }
        });
    }

    #[test]
    #[ignore = "needs root"]
    fn owners_as_root_only_the_users_own_flatpak_app_is_trusted() {
        let name = "owners_as_root_only_the_users_own_flatpak_app_is_trusted";
        alone(name, async |world| {
            let user = std::env::var("UNPRIVILEGED_UID").unwrap();
            // a root folder of its own, as an app has it
            let script = "cd \"$1\" && mkdir usr && ln -s usr/bin usr/lib usr/lib64 . && mount --bind /usr usr && \
                          exec /usr/sbin/chroot --userspec=\"$2:$2\" . /usr/bin/sleep 60";
            let spotify = format!("[Application]\nname={APP}\n");
            for (what, info, user, expected) in [
                ("spotify", &*spotify, "0", ""),
                ("other", "[Application]\nname=org.other\n", "0", FOREIGN),
                ("theirs", &*spotify, &*user, FOREIGN),
            ] {
                let root = world.dir.join(what);
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join(".flatpak-info"), info).unwrap();
                let mut app = tokio::process::Command::new("unshare");
                app.args(["-m", "sh", "-c", script, "sh"]);
                let app = app.arg(&root).arg(user).kill_on_drop(true).spawn().unwrap();
                let pid = app.id().unwrap();
                let comm = format!("/proc/{pid}/comm");
                until("the app", || {
                    std::fs::read_to_string(&comm).is_ok_and(|c| c == "sleep\n")
                })
                .await;
                world.answers("GetConnectionUnixProcessID", json!(pid));
                let done = world.player.verify_owner(":1.2").await;
                assert_eq!(message(done), expected, "{what}");
            }
        });
    }

    #[test]
    fn the_app_is_read_from_its_own_bus_name_only() {
        alone(
            "the_app_is_read_from_its_own_bus_name_only",
            async |world| {
                world.owns_session();
                world.opens_app();
                let get_all = format!("{PROPERTIES} GetAll s {INTERFACE}");
                // (seconds since the name was checked, whether it is asked for again)
                for (read, (seconds, asked)) in [(0.0, false), (6.0, true)].into_iter().enumerate()
                {
                    let player = world.known(seconds);
                    *player.props.borrow_mut() = Mpris::default();
                    player.received.set(0.0);
                    player.audio_running.set(false);
                    *player.error.borrow_mut() = Some("old".into());
                    soon(player.refresh()).await.unwrap();
                    let calls = world.calls();
                    let bus: Vec<&String> = calls.iter().filter(|c| c.contains("/org/")).collect();
                    let expected = [NAME, &get_all];
                    assert_eq!(bus, expected[usize::from(!asked)..], "{seconds}");
                    assert!(player.local_active());
                    assert!(player.props.borrow().playing());
                    assert_eq!(player.revision.get(), read as i64 + 1);
                    assert_eq!(*player.error.borrow(), None);
                }

                world.answers("GetNameOwner", json!(":1.3"));
                let another_name = message(world.known(6.0).refresh().await);
                assert_eq!(another_name, FOREIGN);
                world.answers("GetNameOwner", json!(":1.2"));
                *world.known(0.0).instance.borrow_mut() = Some("7".into());
                let another_instance = message(world.player.refresh().await);
                assert_eq!(another_instance, FOREIGN);
                world.answers("GetAll", json!(5));
                let odd = message(world.known(0.0).refresh().await);
                assert_eq!(odd, "Spotify returned invalid playback properties.");

                let graph = world.player.graph.borrow().clone().unwrap();
                assert!(graph.alive.get());
                world.closes_app();
                world.known(0.0).refresh().await.unwrap();
                assert!(!world.player.status().running && !world.player.local_active());
                assert!(!graph.alive.get());
            },
        );
    }

    #[test]
    fn a_graph_monitor_that_ended_is_opened_again_after_a_while() {
        let name = "a_graph_monitor_that_ended_is_opened_again_after_a_while";
        alone(name, async |world| {
            let player = &world.player;
            let monitor = "pw-dump --monitor --no-colors";
            for (what, open, seconds, expected) in [
                ("the first", None, None, &[monitor, "pw-dump"][..]),
                ("one that runs", Some(true), Some(31.0), &[]),
                ("one that just ended", Some(false), Some(1.0), &["pw-dump"]),
                (
                    "one that ended",
                    Some(false),
                    Some(31.0),
                    &[monitor, "pw-dump"],
                ),
                ("one that never opened", None, Some(1.0), &["pw-dump"]),
            ] {
                player.close_graph();
                if let Some(runs) = open {
                    let graph = GraphMonitor::open().unwrap();
                    until("the graph", || graph.ready.get()).await;
                    if !runs {
                        graph.close();
                    }
                    *player.graph.borrow_mut() = Some(graph);
                }
                player.graph_opened.set(seconds.map(|s| mono() - s));
                world.calls();
                let graph = player.audio_graph().await.unwrap();
                assert!(desktop_audio(&graph), "{what}");
                let opened = |calls: &[&str]| calls.contains(&monitor);
                if opened(expected) {
                    // it starts beside the first whole dump
                    let graph = player.graph.borrow().clone().unwrap();
                    until("the new graph", || graph.ready.get()).await;
                }
                let mut calls = world.calls();
                calls.sort_by_key(|call| call == "pw-dump");
                assert_eq!(calls, expected, "{what}");
            }
            world.write("graph", "{}");
            player.close_graph();
            assert!(!player.audio_graph().await.unwrap_err().is_refusal());
        });
    }

    #[test]
    fn the_app_starts_on_the_display_in_use() {
        alone("the_app_starts_on_the_display_in_use", async |world| {
            world.owns_session();
            let player = &world.player;
            let installed = std::fs::read_to_string(world.dir.join("flatpak")).unwrap();
            world.write("flatpak", "exit 1");
            let done = message(player.start(false, false).await);
            assert_eq!(
                done,
                "Install Spotify from Discover first, then start it here."
            );
            world.write("flatpak", &installed);

            let steams = &["DISPLAY=:9", "XAUTHORITY=/steams"][..];
            for (comm, session, expected) in [
                ("sh", "", &[][..]),
                ("sh", "XAUTHORITY=/x", &[]),
                ("sh", "DISPLAY=\nOTHER=x", &[]),
                ("sh", "DISPLAY=:1", &["DISPLAY=:1"]),
                ("sh", "DISPLAY=:1\nDISPLAY=:2", &["DISPLAY=:2"]),
                ("sh", "WAYLAND_DISPLAY=w", &["WAYLAND_DISPLAY=w"]),
                (
                    "sh",
                    "DISPLAY=:1\nOTHER=x\nWAYLAND_DISPLAY=w\nXAUTHORITY=/x",
                    &["DISPLAY=:1", "WAYLAND_DISPLAY=w", "XAUTHORITY=/x"],
                ),
                ("steam", "DISPLAY=:1", steams),
            ] {
                world.is_called(comm);
                world.write("display", session);
                world.write("ran", "");
                let done = soon(player.start(false, false)).await;
                player.stop(false, false).await.unwrap();
                let ran = std::fs::read_to_string(world.dir.join("ran")).unwrap();
                let names = ["DISPLAY=", "WAYLAND_DISPLAY=", "XAUTHORITY=", "OTHER="];
                let mut display: Vec<&str> = ran
                    .lines()
                    .filter(|line| names.iter().any(|name| line.starts_with(name)))
                    .collect();
                display.sort();
                assert_eq!(display, expected, "{comm} {session:?}");
                let refusal =
                    "No desktop display is available. Start Steam before opening Spotify.";
                let refusal = if expected.is_empty() { refusal } else { "" };
                assert_eq!(message(done), refusal, "{comm} {session:?}");
            }
        });
    }

    #[test]
    fn a_running_app_is_watched_until_the_unload() {
        alone("a_running_app_is_watched_until_the_unload", async |world| {
            world.owns_session();
            world.opens_app();
            let player = world.known(0.0);
            soon(player.start(false, false)).await.unwrap();
            assert!(player.local_active());
            world.tells("Paused");
            until("a pause", || !player.props.borrow().playing()).await;
            let graph = player.graph.borrow().clone().unwrap();
            assert!(graph.alive.get());
            player.abandon();
            assert!(player.monitor.borrow().is_none() && !graph.alive.get());
            let calls = world.calls().join("\n");
            assert!(!calls.contains("flatpak run") && !calls.contains("flatpak kill"));
        });
    }

    #[test]
    fn a_watch_shows_refusals_and_hides_faults() {
        alone("a_watch_shows_refusals_and_hides_faults", async |world| {
            world.owns_session();
            world.opens_app();
            world.write("monitor", "exit 1");
            let graph = std::fs::read_to_string(world.dir.join("graph")).unwrap();
            for (what, graph, name, expected) in [
                ("no list of streams", "{}", ":1.2", None),
                ("another program", &*graph, ":1.3", Some(FOREIGN)),
            ] {
                world.write("graph", graph);
                world.answers("GetNameOwner", json!(name));
                let player = world.known(6.0);
                *player.error.borrow_mut() = Some("old".into());
                let watch = tokio::task::spawn_local(player.clone().watch());
                until(what, || player.owner.borrow().is_none()).await;
                assert_eq!(player.error.borrow().as_deref(), expected, "{what}");
                watch.abort();
            }
        });
    }

    #[test]
    fn an_error_of_the_app_goes_away_with_it() {
        alone("an_error_of_the_app_goes_away_with_it", async |world| {
            world.owns_session();
            world.opens_app();
            world.write("monitor", "exit 1");
            world.remove("GetAll"); // the sign-in window
            let player = world.known(0.0).clone();
            soon(player.start(false, false)).await.unwrap();
            until("the error", || player.error.borrow().is_some()).await;
            soon(player.stop(true, false)).await.unwrap();
            assert_eq!(*player.error.borrow(), None, "stopped");

            soon(world.known(0.0).start(false, false)).await.unwrap();
            until("the error", || player.error.borrow().is_some()).await;
            world.closes_app();
            until("the end", || player.instance.borrow().is_none()).await;
            assert_eq!(*player.error.borrow(), None, "closed by the user");
        });
    }

    #[test]
    fn a_start_or_stop_goes_on_without_mpris_but_not_after_a_fault() {
        let name = "a_start_or_stop_goes_on_without_mpris_but_not_after_a_fault";
        alone(name, async |world| {
            world.owns_session();
            world.opens_app();
            world.write("monitor", "exit 1");
            let kills = || world.calls().iter().any(|c| c == "flatpak kill 0");
            for (persist, close, killed) in [
                (false, false, false),
                (true, false, true),
                (false, true, true),
            ] {
                soon(world.known(0.0).stop(persist, close)).await.unwrap();
                assert_eq!(kills(), killed, "{persist} {close}");
            }

            let graph = std::fs::read_to_string(world.dir.join("graph")).unwrap();
            world.write("graph", "{}");
            assert!(soon(world.known(0.0).start(false, false)).await.is_err());
            assert!(world.player.monitor.borrow().is_none());
            assert!(soon(world.known(0.0).stop(false, true)).await.is_err());
            assert!(!kills());

            world.write("graph", &graph);
            world.remove("GetAll"); // the sign-in window
            soon(world.known(0.0).start(false, false)).await.unwrap();
            assert!(world.player.monitor.borrow().is_some());
            soon(world.known(0.0).stop(false, true)).await.unwrap();
            assert!(kills());
        });
    }

    #[test]
    fn an_app_that_does_not_sign_in_is_given_up_after_eight_seconds() {
        let name = "an_app_that_does_not_sign_in_is_given_up_after_eight_seconds";
        alone(name, async |world| {
            world.remove("GetNameOwner");
            let (clock, began) = (crate::sp::tests::Clock, mono());
            let second = || (clock.pass(1.0, 1.0), true).1; // each time it is asked
            let done = soon(world.player.activate_local(&second)).await;
            assert_eq!(code(&done.unwrap_err()), "local_unavailable");
            assert!((8.0..12.0).contains(&(mono() - began)));
        });
    }

    #[test]
    fn each_command_calls_its_own_method_once() {
        alone("each_command_calls_its_own_method_once", async |world| {
            for method in ["Pause", "Play", "Next", "Previous", "Set", "SetPosition"] {
                world.write(method, "");
            }
            let set = |what: &str| format!("{PROPERTIES} Set ssv {INTERFACE} {what}");
            let call = |what: &str| format!(":1.2 {OBJECT} {INTERFACE} {what}");
            let good = "/com/spotify/track/a_B9";
            let seek = Control::Seek(1500.5);
            let run = async |control: &Control, track: &str| {
                let player = world.known(0.0);
                let props = json!({"CanControl": true, "Metadata": {"mpris:trackid": track}});
                *player.props.borrow_mut() = mpris(props);
                world.calls();
                let done = soon(player.local_command(control)).await;
                let writes = world
                    .calls()
                    .into_iter()
                    .filter(|c| c.starts_with(":1.2 ") && !c.contains(" GetAll "));
                let done = done.as_ref().map_err(code).err().unwrap_or("").to_owned();
                (done, writes.collect::<Vec<_>>())
            };
            for (control, expected) in [
                (Control::Pause, call("Pause")),
                (Control::Resume, call("Play")),
                (Control::Next, call("Next")),
                (Control::Previous, call("Previous")),
                (Control::Volume(0.0), set("Volume d 0.0")),
                (Control::Volume(50.0), set("Volume d 0.5")),
                (Control::Volume(100.0), set("Volume d 1.0")),
                (Control::Shuffle(true), set("Shuffle b true")),
                (Control::Repeat(Repeat::Off), set("LoopStatus s None")),
                (Control::Repeat(Repeat::Track), set("LoopStatus s Track")),
                (
                    Control::Repeat(Repeat::Context),
                    set("LoopStatus s Playlist"),
                ),
                (
                    seek.clone(),
                    call(&format!("SetPosition ox {good} 1500500")),
                ),
            ] {
                assert_eq!(run(&control, good).await, (String::new(), vec![expected]));
            }

            let refused = ("local_unavailable".to_owned(), vec![]);
            for control in [
                Control::Volume(-1.0),
                Control::Volume(100.5),
                Control::Volume(f64::NAN),
                Control::Seek(-1.0),
                Control::Seek(f64::from(i32::MAX) + 1.0),
                Control::Save("spotify:track:0123456789abcdefABCDEF".into()),
            ] {
                assert_eq!(run(&control, good).await, refused);
            }
            for track in ["", "/", "com/a", "/a-b", "/a b"] {
                assert_eq!(run(&seek, track).await, refused, "{track:?}");
            }

            world.remove("Pause");
            let uncertain = ("local_uncertain".to_owned(), vec![call("Pause")]);
            assert_eq!(run(&Control::Pause, good).await, uncertain);
            world.answers("GetNameOwner", json!(":1.3"));
            assert_eq!(run(&Control::Next, good).await, refused);
        });
    }
}
