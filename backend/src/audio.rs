// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! A temporary per-stream gain on the other apps' PipeWire streams; their normal volumes and the
//! device volume stay as they are. Before every change the intent is saved in the account file's `audio_restore`
//! ledger, so a crash or an unload never leaves the other apps quiet: the next start restores them.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;

use crate::media::{List, Maybe};
use crate::sp::{mono, sp};
use crate::store::Store;

const MAX_RECORDS: usize = 64;
const MAX_LEDGER_BYTES: usize = 24576;
/// Only without a graph monitor.
const POLL_SECONDS: f64 = 1.0;
/// Rewrite unchanged gains this often: a stream can leave soft mode without showing it.
const REASSERT_SECONDS: f64 = 30.0;
/// How long a write waits for the monitor to report it.
const SETTLE_SECONDS: f64 = 1.0;
/// A new stream arrives as a burst of updates.
const COALESCE_SECONDS: f64 = 0.05;
const MAX_PENDING: usize = 8 * 1024 * 1024;
/// The whole restore on the unload; each PipeWire call gets at most 1 s of it.
const ABANDON_SECONDS: f64 = 2.0;
const U32: u64 = u32::MAX as u64;

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

fn audio(message: &str) -> Error {
    sp(message, "audio")
}

/// A property of an object: pw-dump writes a text that looks like a number or a bool as one.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
enum Property {
    Bool(bool),
    Number(Number),
    Text(String),
}

impl Maybe<Property> {
    /// Its text as 2.x read it, which the saved fingerprints hold: "" also for false and 0.
    fn text(&self) -> String {
        match self.as_ref() {
            Some(Property::Text(text)) => text.clone(),
            Some(Property::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
            Some(Property::Bool(true)) => "True".into(),
            _ => String::new(),
        }
    }

    /// A whole number, or the text of one, from 0 to `maximum`.
    fn integer(&self, maximum: u64) -> Option<u64> {
        let n = match self.as_ref()? {
            Property::Number(n) => n.as_u64()?,
            // plain digits, without a sign or leading zeros
            Property::Text(text) => text.parse().ok().filter(|n: &u64| n.to_string() == *text)?,
            Property::Bool(_) => return None,
        };
        (n <= maximum).then_some(n)
    }
}

/// An object of PipeWire's graph, with what is read of it here.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Object {
    id: Maybe<Property>,
    #[serde(rename = "type")]
    kind: Maybe<String>,
    info: Maybe<Info>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Info {
    /// Of the core: another one after PipeWire restarted.
    cookie: Maybe<Property>,
    state: Maybe<String>,
    props: Maybe<Props>,
    params: Maybe<Params>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Props {
    #[serde(rename = "media.class")]
    media_class: Maybe<String>,
    #[serde(rename = "media.role")]
    media_role: Maybe<Property>,
    #[serde(rename = "node.name")]
    node_name: Maybe<Property>,
    #[serde(rename = "node.link-group")]
    link_group: Maybe<Property>,
    #[serde(rename = "alsa.loopback")]
    loopback: Maybe<Property>,
    #[serde(rename = "object.serial")]
    serial: Maybe<Property>,
    #[serde(rename = "client.id")]
    client_id: Maybe<Property>,
    #[serde(rename = "application.id")]
    app_id: Maybe<Property>,
    #[serde(rename = "application.name")]
    app_name: Maybe<Property>,
    #[serde(rename = "application.process.binary")]
    binary: Maybe<Property>,
    #[serde(rename = "application.process.id")]
    process_id: Maybe<Property>,
    #[serde(rename = "pipewire.sec.pid")]
    client_pid: Maybe<Property>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Params {
    #[serde(rename = "Props")]
    props: List<Gains>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Gains {
    channel_volumes: Maybe<Vec<f64>>,
    /// Null when missing: unlike a damaged list, that means something (see `soft`).
    soft_volumes: Value,
    channel_map: Maybe<Vec<String>>,
    mute: Maybe<bool>,
    soft_mute: Maybe<bool>,
}

impl Gains {
    /// The gain and mute the stream is heard with, None when the soft volumes are damaged. Until someone sets a volume,
    /// `softVolumes` is empty and `softMute` says nothing: the stream plays with its normal ones.
    fn soft(&self, volumes: &[f64]) -> Option<(Vec<f64>, bool)> {
        let unset = self
            .soft_volumes
            .as_array()
            .map_or(self.soft_volumes.is_null(), Vec::is_empty);
        if unset {
            return Some((volumes.to_vec(), self.mute.unwrap_or(false)));
        }
        let soft = Vec::<f64>::deserialize(&self.soft_volumes).ok()?;
        (valid(&soft) && soft.len() == volumes.len())
            .then(|| (soft, self.soft_mute.unwrap_or(false)))
    }
}

impl Object {
    fn id(&self) -> Option<u64> {
        self.id.integer(U32)
    }

    fn is(&self, interface: &str) -> bool {
        let kind = self.kind.as_deref();
        kind.and_then(|k| k.strip_prefix("PipeWire:Interface:")) == Some(interface)
    }

    fn props(&self) -> Option<&Props> {
        self.info.as_ref()?.props.as_ref()
    }

    /// The properties of an app's output stream.
    fn output(&self) -> Option<&Props> {
        let props = self.props().filter(|_| self.is("Node"))?;
        (props.media_class.as_deref() == Some("Stream/Output/Audio")).then_some(props)
    }
}

impl Props {
    /// The properties of the client a stream belongs to.
    fn client<'a>(&self, objects: &'a [Object]) -> Option<&'a Props> {
        let id = self.client_id.integer(U32)?;
        let clients = objects.iter().rev().filter(|o| o.is("Client"));
        clients
            .filter(|c| c.id() == Some(id))
            .find_map(Object::props)
    }

    /// The program's file name in lower case.
    fn program(&self) -> String {
        let binary = self.binary.text().replace('\\', "/");
        binary.rsplit('/').next().unwrap_or("").to_lowercase()
    }
}

/// The objects of one answer of pw-dump or one update of its monitor, None when it is no list.
pub fn objects(data: Value) -> Option<Vec<Object>> {
    let Value::Array(list) = data else {
        return None;
    };
    let list = list.into_iter().filter(Value::is_object);
    Some(list.filter_map(|object| Maybe::read(object).0).collect())
}

/// Whether Spotify's desktop app has a running output stream. Soloist calls its stream Spotify too: only the desktop
/// binary or app ID counts.
pub fn desktop_audio(objects: &[Object]) -> bool {
    let desktop = |props: &Props| {
        props.program() == "spotify"
            || props
                .app_id
                .text()
                .eq_ignore_ascii_case(crate::flatpak::APP)
    };
    objects.iter().any(|object| {
        let running =
            object.info.as_ref().and_then(|info| info.state.as_deref()) == Some("running");
        object
            .output()
            .filter(|_| running)
            .is_some_and(|props| desktop(props) || props.client(objects).is_some_and(desktop))
    })
}

/// Gains that make sense: 1 to 32 numbers from 0 to 10.
fn valid(gains: &[f64]) -> bool {
    (1..=32).contains(&gains.len()) && gains.iter().all(|g| (0.0..=10.0).contains(g))
}

pub fn same(left: &[f64], right: &[f64]) -> bool {
    let close =
        |(a, b): (&f64, &f64)| (a - b).abs() <= (0.0001 * a.abs().max(b.abs())).max(0.00001);
    left.len() == right.len() && left.iter().zip(right).all(close)
}

/// A stream of Spotify itself (any player), never balanced.
fn is_spotify(props: &Props, client: &Props, owned_pid: Option<u64>) -> bool {
    [props, client].into_iter().any(|source| {
        let pids = [&source.client_pid, &source.process_id];
        let owned = owned_pid.filter(|pid| *pid != 0);
        let app_id = source.app_id.text().to_lowercase();
        let names = [&source.app_name, &source.node_name];
        let mut names = names.map(|name| name.text().trim().to_lowercase()).into_iter();
        owned.is_some() && pids.iter().any(|pid| pid.integer(u64::MAX) == owned)
            || ["soloist", "spotify", "spotify.exe"].contains(&source.program().as_str())
            || ["com.spotify.client", "com.spotify"].contains(&app_id.as_str())
            // The previous player name stays excluded while an existing session moves to SpotiDeck.
            || names.any(|name| ["spotify", "spotideck", "spotify for decky"].contains(&name.as_str()))
    })
}

/// A stream the balance may change.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: u64,
    pub cookie: u64,
    pub serial: u64,
    pub fingerprint: String,
    /// The fingerprint it had without its channel map, which PipeWire can fill in with the first soft volume.
    unmapped: String,
    pub volumes: Vec<f64>,
    pub soft: Vec<f64>,
    pub mute: bool,
    pub soft_mute: bool,
}

impl Node {
    fn key(&self) -> (u64, u64) {
        (self.cookie, self.serial)
    }

    /// Whether this is the stream that had this fingerprint, also when its channel map was still empty then.
    fn was(&self, fingerprint: &str) -> bool {
        self.fingerprint == fingerprint || self.unmapped == fingerprint
    }
}

/// The nodes of a graph, in the graph's order.
pub type Nodes = Vec<((u64, u64), Node)>;

fn find(nodes: &Nodes, key: (u64, u64)) -> Option<&Node> {
    nodes.iter().find(|(k, _)| *k == key).map(|(_, n)| n)
}

/// The session and its app streams: only explicit output streams with a verifiable identity and volume.
pub fn parse_snapshot(objects: &[Object], owned_pid: Option<u64>) -> Result<(u64, Nodes), Error> {
    if objects.len() > 8192 {
        return Err(audio("PipeWire returned an invalid audio graph."));
    }
    let core = objects.iter().rev().find(|o| o.is("Core"));
    let cookie = core.and_then(|core| core.info.as_ref()?.cookie.integer(U32));
    let Some(cookie) = cookie else {
        return Err(audio("Cannot identify the desktop audio session."));
    };
    let unknown = Props::default();
    let mut nodes: Nodes = vec![];
    for object in objects {
        let Some(props) = object.output() else {
            continue;
        };
        // The mixed hardware output (and the playback side of a virtual sink such as DeckyEQ's filter, a loopback,
        // echo-cancel) carries Spotify too: infrastructure, not an app.
        let loopback = props.loopback.text();
        if ["True", "true"].contains(&loopback.as_str())
            || !props.link_group.text().is_empty()
            || props.node_name.text().starts_with("alsa_loopback_stream.")
        {
            continue;
        }
        let client = props.client(objects).unwrap_or(&unknown);
        if is_spotify(props, client, owned_pid) {
            continue;
        }
        let (Some(id), Some(serial)) = (object.id(), props.serial.integer(u64::MAX)) else {
            continue;
        };
        let params = object.info.as_ref().and_then(|info| info.params.as_ref());
        let gains = params.and_then(|params| {
            let mut gains = params.props.each();
            gains.find(|g| g.channel_volumes.as_deref().is_some_and(valid))
        });
        let Some(gains) = gains else {
            continue;
        };
        let volumes = gains.channel_volumes.clone().0.unwrap_or_default();
        let Some((soft, soft_mute)) = gains.soft(&volumes) else {
            continue;
        };
        let identity = |field: fn(&Props) -> &Maybe<Property>| -> String {
            let own = field(props).text();
            let text = if own.is_empty() {
                field(client).text()
            } else {
                own
            };
            text.chars().take(256).collect()
        };
        let fingerprint = |map: Vec<String>| {
            let identity = json!([
                identity(|p| &p.app_id),
                identity(|p| &p.app_name),
                identity(|p| &p.binary),
                identity(|p| &p.media_role),
                identity(|p| &p.node_name),
                volumes.len(),
                map,
            ]);
            dk::fs::sha256(crate::sp::dumps_ascii(&identity).as_bytes())
        };
        let node = Node {
            id,
            cookie,
            serial,
            fingerprint: fingerprint(gains.channel_map.clone().0.unwrap_or_default()),
            unmapped: fingerprint(vec![]),
            volumes,
            soft,
            mute: gains.mute.unwrap_or(false),
            soft_mute,
        };
        match nodes.iter_mut().find(|(k, _)| *k == node.key()) {
            Some(entry) => entry.1 = node,
            None => nodes.push((node.key(), node)),
        }
    }
    Ok((cookie, nodes))
}

/// The PipeWire graph kept from one `pw-dump --monitor` (a full dump is ~400 KB on SteamOS, too much to read several
/// times a second for as long as other audio is quieter).
pub struct GraphMonitor {
    /// By ID, in the order they appeared.
    objects: RefCell<Vec<(u64, Object)>>,
    /// The initial dump has arrived.
    pub ready: Cell<bool>,
    pub alive: Cell<bool>,
    /// Counts updates, so a waiter cannot miss one that arrived while it worked.
    pub generation: Cell<u64>,
    changed: Notify,
    pid: Cell<Option<u32>>,
    reader: RefCell<Option<JoinHandle<()>>>,
    text: RefCell<String>,
}

impl GraphMonitor {
    pub fn open() -> Result<Rc<Self>, Error> {
        let env = dk::process::session_env(&[("LC_ALL", "C.UTF-8")]);
        let program = dk::process::which("pw-dump").ok_or_else(|| Error::os(Some(2), "pw-dump"))?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(["--monitor", "--no-colors"])
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        dk::sys::die_with_plugin(&mut command);
        let mut child = command.spawn()?;
        let graph = Rc::new(Self {
            objects: RefCell::new(vec![]),
            ready: Cell::new(false),
            alive: Cell::new(true),
            generation: Cell::new(0),
            changed: Notify::new(),
            pid: Cell::new(child.id()),
            reader: RefCell::new(None),
            text: RefCell::new(String::new()),
        });
        let mut stdout = child.stdout.take().expect("piped");
        let this = graph.clone();
        *graph.reader.borrow_mut() = Some(tokio::task::spawn_local(async move {
            let mut chunk = vec![0u8; 65536];
            let mut pending: Vec<u8> = vec![];
            loop {
                let n = match stdout.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&chunk[..n]);
                // an incremental UTF-8 decoder: a character cut between chunks waits for the rest
                let valid = match std::str::from_utf8(&pending) {
                    Ok(text) => text.len(),
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    Err(_) => break,
                };
                let text = String::from_utf8(pending[..valid].to_vec()).expect("checked above");
                pending.drain(..valid);
                if this.feed(&text).is_err() {
                    break;
                }
            }
            this.close();
            drop(child); // kill_on_drop: the monitor never outlives this reader
        }));
        Ok(graph)
    }

    /// Each update is a JSON array of whole objects; a removed one is `{"id": n, "info": null}`.
    pub fn feed(&self, chunk: &str) -> Result<(), ()> {
        let mut text = self.text.borrow_mut();
        text.push_str(chunk);
        if text.chars().count() > MAX_PENDING {
            return Err(());
        }
        let mut updated = false;
        loop {
            let rest = text.trim_start().to_owned();
            if rest.is_empty() {
                text.clear();
                break;
            }
            let mut read = serde_json::Deserializer::from_str(&rest).into_iter::<Value>();
            let objects = match read.next() {
                Some(Ok(objects)) => objects,
                Some(Err(e)) if !e.is_eof() => return Err(()),
                _ => {
                    *text = rest; // incomplete: wait for the rest
                    break;
                }
            };
            *text = rest[read.byte_offset()..].to_owned();
            let mut known = self.objects.borrow_mut();
            for object in self::objects(objects).ok_or(())? {
                let Some(id) = object.id() else {
                    continue;
                };
                let place = known.iter().position(|(k, _)| *k == id);
                match place {
                    _ if object.info.is_none() && object.kind.is_none() => {
                        place.map(|at| known.remove(at));
                    }
                    Some(at) => known[at].1 = object,
                    None => known.push((id, object)),
                }
            }
            self.ready.set(true);
            updated = true;
        }
        if updated {
            self.generation.set(self.generation.get() + 1);
            self.changed.notify_waiters();
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Option<Vec<Object>> {
        let known = self.objects.borrow();
        let objects = known.iter().map(|(_, object)| object.clone());
        (self.ready.get() && self.alive.get()).then(|| objects.collect())
    }

    /// True when the graph changed after generation `since` (or now) or the monitor ended, within `timeout`.
    pub async fn wait(&self, timeout: f64, since: Option<u64>) -> bool {
        let notified = self.changed.notified();
        if !self.alive.get() || since.is_some_and(|s| s != self.generation.get()) {
            return true;
        }
        tokio::time::timeout(secs(timeout), notified).await.is_ok()
    }

    /// Synchronous, so the unload can call it at once.
    pub fn close(&self) {
        self.alive.set(false);
        self.changed.notify_waiters();
        if let Some(pid) = self.pid.take() {
            #[cfg(unix)]
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            #[cfg(not(unix))]
            let _ = pid;
        }
        if let Some(reader) = self.reader.borrow_mut().take() {
            reader.abort();
        }
    }
}

/// A saved restore entry. `last` and `last_mute` are the gain being set; until the stream is known to have it,
/// `previous` and `previous_mute` hold the gain it had, so a change that failed or was cut short is still ours.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: u64,
    cookie: u64,
    serial: u64,
    fingerprint: String,
    kind: Mode,
    channels: Vec<f64>,
    mute: bool,
    last: Vec<f64>,
    last_mute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_mute: Option<bool>,
}

/// How the gain is set; `softVolumes` is the only way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Soft,
}

impl Record {
    fn key(&self) -> (u64, u64) {
        (self.cookie, self.serial)
    }

    fn valid(&self) -> bool {
        let fits = |gains: &Vec<f64>| valid(gains) && gains.len() == self.channels.len();
        let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        fits(&self.channels)
            && fits(&self.last)
            && self.previous.as_ref().is_none_or(fits)
            && self.previous.is_some() == self.previous_mute.is_some()
            && crate::sp::full_match(&self.fingerprint, 64, 64, hex)
    }

    /// Whether the stream has a gain that was set here, or the one it had before a change that is not confirmed.
    fn set(&self, node: &Node) -> bool {
        let has = |gains: &[f64], mute| same(gains, &node.soft) && mute == node.soft_mute;
        let previous = self.previous.as_ref().zip(self.previous_mute);
        has(&self.last, self.last_mute) || previous.is_some_and(|(gains, mute)| has(gains, mute))
    }

    /// Whether there was one.
    fn forget_previous(&mut self) -> bool {
        self.previous_mute = None;
        self.previous.take().is_some()
    }
}

/// A record and what tells it from an equal one (its place in the list can change).
struct Entry {
    uid: u64,
    record: Record,
}

/// The mixer as the panel shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub supported: bool,
    pub other_volume: i64,
    pub other_streams: usize,
    pub error: Option<String>,
}

pub struct AudioMixer {
    store: Rc<Store>,
    owned_player_pid: Box<dyn Fn() -> Option<u64>>,
    pub volume: Cell<i64>,
    pub supported: bool,
    pub error: RefCell<Option<String>>,
    pub other_streams: Cell<usize>,
    records: RefCell<Vec<Entry>>,
    /// Records removed from the list while an apply still holds them.
    detached: RefCell<Vec<Entry>>,
    next_uid: Cell<u64>,
    overrides: RefCell<HashSet<(u64, u64)>>,
    lock: Mutex<()>,
    monitor: RefCell<Option<JoinHandle<()>>>,
    graph: RefCell<Option<Rc<GraphMonitor>>>,
    graph_opened: Cell<Option<f64>>,
    started: Cell<bool>,
    closed: Cell<bool>,
    /// Set while the unload restores with bounded calls.
    blocking_until: Cell<Option<f64>>,
}

impl AudioMixer {
    pub fn new(store: Rc<Store>, owned_player_pid: Box<dyn Fn() -> Option<u64>>) -> Rc<Self> {
        let saved = Maybe::<Property>::read(store.get("audio_other_volume")).integer(100);
        let supported = cfg!(target_os = "linux")
            && !dk::fs::is_root()
            && dk::process::which("pw-dump").is_some()
            && dk::process::which("pw-cli").is_some();
        let records: Vec<Entry> = Self::load_records(&store.get("audio_restore"))
            .into_iter()
            .enumerate()
            .map(|(uid, record)| Entry {
                uid: uid as u64,
                record,
            })
            .collect();
        let next_uid = records.len() as u64;
        Rc::new(Self {
            store,
            owned_player_pid,
            volume: Cell::new(saved.map_or(100, |v| v as i64)),
            supported,
            error: RefCell::new(None),
            other_streams: Cell::new(0),
            records: RefCell::new(records),
            detached: RefCell::new(vec![]),
            next_uid: Cell::new(next_uid),
            overrides: RefCell::new(HashSet::new()),
            lock: Mutex::new(()),
            monitor: RefCell::new(None),
            graph: RefCell::new(None),
            graph_opened: Cell::new(None),
            started: Cell::new(false),
            closed: Cell::new(false),
            blocking_until: Cell::new(None),
        })
    }

    fn load_records(value: &Value) -> Vec<Record> {
        let list = value.as_array().filter(|l| l.len() <= MAX_RECORDS);
        let objects = list.into_iter().flatten().filter(|entry| entry.is_object());
        let records = objects.filter_map(|entry| Record::deserialize(entry).ok());
        records.filter(Record::valid).collect()
    }

    pub fn status(&self) -> Status {
        Status {
            supported: self.supported,
            other_volume: self.volume.get(),
            other_streams: self.other_streams.get(),
            error: self.error.borrow().clone(),
        }
    }

    fn save(&self, settings: &[(&str, Value)]) -> Result<(), Error> {
        let records = self.records.borrow();
        let ledger = json!(records.iter().map(|e| &e.record).collect::<Vec<_>>());
        drop(records);
        if self.records.borrow().len() > MAX_RECORDS
            || crate::sp::dumps_ascii(&ledger).len() > MAX_LEDGER_BYTES
        {
            return Err(audio(
                "Too many audio streams to control safely. Close unused audio applications and retry.",
            ));
        }
        let mut values = vec![("audio_restore", ledger)];
        values.extend(settings.iter().cloned());
        self.store
            .update(&values)
            .map_err(|_| audio("Cannot save the audio restoration state. Check available storage."))
    }

    async fn run(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
        let unreachable =
            || audio("Cannot reach the desktop audio session. Check that PipeWire is running.");
        let timeout = match self.blocking_until.get() {
            Some(until) => {
                let remaining = until - mono();
                if remaining <= 0.0 {
                    return Err(unreachable());
                }
                remaining.min(1.0)
            }
            None => 4.0,
        };
        #[cfg(test)]
        if let Some(fake) = tests::FAKE.with_borrow(Clone::clone) {
            return fake.run(args);
        }
        let env = dk::process::session_env(&[("LC_ALL", "C.UTF-8")]);
        let done = dk::process::run(
            args,
            secs(timeout),
            dk::process::Options {
                env: Some(env),
                ..Default::default()
            },
        )
        .await
        .map_err(|_| unreachable())?;
        if done.stdout.len() > 8 * 1024 * 1024 || done.stderr.len() > 65536 {
            return Err(audio("The desktop audio response exceeded its size limit."));
        }
        // pw-cli 1.6 can report failed registry bindings of internal ALSA nodes when a command to an app's stream
        // succeeded: the addressed stream is read back by write(); every other error stays fatal.
        let errors: Vec<&[u8]> = done
            .stderr
            .split(|b| *b == b'\n')
            .flat_map(|l| l.split(|b| *b == b'\r'))
            .filter(|l| !registry_miss(l.trim_ascii()))
            .collect();
        let errors = errors.join(&b'\n').to_ascii_lowercase();
        if done.returncode != 0 || (args[0] == "pw-cli" && errors.windows(5).any(|w| w == b"error"))
        {
            return Err(audio(
                "PipeWire could not change an audio stream. Retry after the application starts playing.",
            ));
        }
        Ok(done.stdout)
    }

    async fn snapshot(&self, fresh: bool) -> Result<(u64, Nodes), Error> {
        let graph = self.graph.borrow().clone();
        let mut result = match (fresh, graph, self.blocking_until.get()) {
            (false, Some(graph), None) => graph.snapshot(),
            _ => None,
        };
        if result.is_none() {
            let output = self.run(&["pw-dump"]).await?;
            let graph = crate::sp::json_of(&output).ok().and_then(objects);
            result = Some(graph.ok_or_else(|| audio("PipeWire returned an invalid audio graph."))?);
        }
        let (cookie, nodes) =
            parse_snapshot(&result.expect("set above"), (self.owned_player_pid)())?;
        self.other_streams.set(nodes.len());
        Ok((cookie, nodes))
    }

    /// Change one stream: Some(true) done, Some(false) not the stream we saw, None gone meanwhile.
    async fn write(
        &self,
        node: &Node,
        expected: &[f64],
        target: &[f64],
        restore: bool,
    ) -> Result<Option<bool>, Error> {
        // pw-cli takes a transient id: check the stream again just before addressing it.
        let (cookie, nodes) = self.snapshot(false).await?;
        let Some(current) =
            find(&nodes, node.key()).filter(|c| cookie == node.cookie && c.was(&node.fingerprint))
        else {
            return Ok(Some(false));
        };
        if current.id != node.id
            || !same(&current.soft, expected)
            || current.soft_mute != node.soft_mute
            || current.mute != node.mute
            || !same(&current.volumes, &node.volumes)
        {
            return Ok(Some(false));
        }
        if self.closed.get() && !restore {
            return Ok(Some(false)); // unloading: the apply puts the record back and the restore owns the streams
        }
        let current = current.clone();
        // A channelVolumes write selects the normal volume and mute again; softVolumes in a restore would turn the
        // soft mode back on.
        let payload = match restore {
            true => json!({"channelVolumes": current.volumes}),
            false => json!({"softVolumes": target, "softMute": current.mute}),
        };
        let id = current.id.to_string();
        self.run(&["pw-cli", "set-param", &id, "Props", &payload.to_string()])
            .await?;
        let accepted = |actual: &Node| {
            actual.was(&node.fingerprint)
                && same(&actual.volumes, &current.volumes)
                && actual.mute == current.mute
                && (restore || (same(&actual.soft, target) && actual.soft_mute == current.mute))
        };
        let Some(actual) = self.settled(node.key(), &accepted).await? else {
            // WirePlumber keeps no softVolumes, so a stream that exited needs no repair.
            return Ok(None);
        };
        if !accepted(&actual) {
            return Err(audio(
                "The application did not accept its audio volume. Retry while it is playing.",
            ));
        }
        Ok(Some(true))
    }

    /// The node after a write: from the monitor once it reports the write, else from a fresh dump.
    async fn settled(
        &self,
        key: (u64, u64),
        accepted: &dyn Fn(&Node) -> bool,
    ) -> Result<Option<Node>, Error> {
        let graph = self.graph.borrow().clone();
        let deadline = mono() + SETTLE_SECONDS;
        while let Some(graph) = graph
            .as_ref()
            .filter(|g| g.alive.get() && self.blocking_until.get().is_none())
        {
            let (_, nodes) = self.snapshot(false).await?;
            if let Some(actual) = find(&nodes, key).filter(|a| accepted(a)) {
                return Ok(Some(actual.clone()));
            }
            if !graph.wait(deadline - mono(), None).await {
                break;
            }
        }
        // No monitor, or it has not shown the write: a fresh dump is the authoritative answer.
        let (_, nodes) = self.snapshot(true).await?;
        Ok(find(&nodes, key).cloned())
    }

    async fn apply(
        &self,
        volume: i64,
        explicit: bool,
        restore: bool,
        reassert: bool,
    ) -> Result<(), Error> {
        let (_, nodes) = self.snapshot(false).await?;
        self.detached.borrow_mut().clear();
        let mut restore_errors: Vec<Error> = vec![];
        // A settings failure during a restore must not stop the other streams' restore.
        let save = |errors: &mut Vec<Error>| -> Result<(), Error> {
            match self.save(&[]) {
                Err(e) if restore => {
                    errors.push(e);
                    Ok(())
                }
                other => other,
            }
        };
        if explicit {
            self.overrides.borrow_mut().clear();
        }
        self.overrides
            .borrow_mut()
            .retain(|k| find(&nodes, *k).is_some());
        let before_count = self.records.borrow().len();
        self.records.borrow_mut().retain_mut(|e| {
            let node = find(&nodes, e.record.key()).filter(|n| n.was(&e.record.fingerprint));
            // Its map may have come since; the next save writes this, and until then the saved one still matches.
            node.map(|n| e.record.fingerprint.clone_from(&n.fingerprint))
                .is_some()
        });
        if self.records.borrow().len() != before_count {
            save(&mut restore_errors)?;
        }
        // {key: record}: the last record of each key
        let mut matches: Vec<((u64, u64), u64)> = vec![];
        for e in self.records.borrow().iter() {
            let key = e.record.key();
            matches.retain(|(k, _)| *k != key);
            matches.push((key, e.uid));
        }
        let mut confirmed = false;
        for (key, node) in &nodes {
            let mut ours = false; // see Record::set
            let mut record = matches.iter().find(|(k, _)| k == key).map(|(_, uid)| *uid);
            if let Some(uid) = record {
                let saved = self.entry(uid);
                let standard_changed =
                    !same(&saved.channels, &node.volumes) || saved.mute != node.mute;
                ours = saved.set(node);
                if !ours && (restore || volume == 100 || !standard_changed) {
                    // Another soft mixer took the stream over: never restore over its gain.
                    self.remove_equal(uid);
                    if !explicit {
                        self.overrides.borrow_mut().insert(*key);
                    }
                    record = None;
                    save(&mut restore_errors)?;
                }
            }
            if self.overrides.borrow().contains(key) {
                continue;
            }
            let uid = match record {
                Some(uid) => uid,
                None => {
                    if restore || volume == 100 {
                        continue;
                    }
                    let uid = self.push(Record {
                        id: node.id,
                        cookie: node.cookie,
                        serial: node.serial,
                        fingerprint: node.fingerprint.clone(),
                        channels: node.volumes.clone(),
                        mute: node.mute,
                        last: node.soft.clone(),
                        last_mute: node.soft_mute,
                        ..Record::default()
                    });
                    if let Err(e) = save(&mut restore_errors) {
                        self.remove_equal(uid);
                        return Err(e);
                    }
                    uid
                }
            };
            let resetting = restore || volume == 100;
            let target: Vec<f64> = match resetting {
                true => node.volumes.clone(),
                false => node
                    .volumes
                    .iter()
                    .map(|v| v * volume as f64 / 100.0)
                    .collect(),
            };
            let before = self.entry(uid);
            if !resetting {
                // Its own volume may be given back too: a first change that fails is then tried again. A gain
                // another mixer set is not kept, or it would be restored over.
                let own = same(&node.soft, &node.volumes) && node.soft_mute == node.mute;
                let moved =
                    (ours || own) && !(same(&node.soft, &target) && node.soft_mute == node.mute);
                self.set_entry(
                    uid,
                    Record {
                        last: target.clone(),
                        last_mute: node.mute,
                        channels: node.volumes.clone(),
                        mute: node.mute,
                        previous: moved.then(|| node.soft.clone()),
                        previous_mute: moved.then_some(node.soft_mute),
                        ..before.clone()
                    },
                );
                if self.entry(uid) != before {
                    save(&mut restore_errors)?; // the durable intent comes before every change, mute too
                } else if !reassert && same(&node.soft, &target) && node.soft_mute == node.mute {
                    continue; // already as quiet as intended
                }
            }
            // A standard volume or mute write can turn the soft mode off without changing the soft array shown:
            // write again while the other apps are quieter.
            let changed = match self.write(node, &node.soft, &target, resetting).await {
                Ok(changed) => changed,
                Err(e) if restore => {
                    // One stream that goes away or fails must not leave the others quiet: its entry stays.
                    restore_errors.push(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if changed == Some(false) {
                self.set_entry(uid, before);
                save(&mut restore_errors)?;
                continue;
            }
            if restore || volume == 100 {
                self.remove_equal(uid);
                save(&mut restore_errors)?;
            } else {
                let mut record = self.entry(uid);
                if record.forget_previous() {
                    self.set_entry(uid, record);
                    confirmed = true;
                }
            }
        }
        if confirmed && !explicit {
            save(&mut restore_errors)?; // set_volume saves the list itself
        }
        match restore_errors.into_iter().next() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// A record's content (also after it left the list, while an apply still holds it).
    fn entry(&self, uid: u64) -> Record {
        let (records, detached) = (self.records.borrow(), self.detached.borrow());
        let entry = records.iter().chain(&*detached).find(|e| e.uid == uid);
        entry.map(|e| e.record.clone()).unwrap_or_default()
    }

    fn set_entry(&self, uid: u64, record: Record) {
        let mut records = self.records.borrow_mut();
        let mut detached = self.detached.borrow_mut();
        let mut entries = records.iter_mut().chain(detached.iter_mut());
        if let Some(entry) = entries.find(|e| e.uid == uid) {
            entry.record = record;
        }
    }

    fn push(&self, record: Record) -> u64 {
        let uid = self.next_uid.get();
        self.next_uid.set(uid + 1);
        self.records.borrow_mut().push(Entry { uid, record });
        uid
    }

    /// The first record equal to this one leaves the list.
    fn remove_equal(&self, uid: u64) {
        let record = self.entry(uid);
        let mut records = self.records.borrow_mut();
        if let Some(first) = records.iter().position(|e| e.record == record) {
            let entry = records.remove(first);
            if entry.uid == uid {
                self.detached.borrow_mut().push(entry);
            }
        }
    }

    /// Streams are lowered, or the panel shows an error: only another look at PipeWire tells that it has passed.
    fn to_watch(&self) -> bool {
        self.volume.get() < 100
            || !self.records.borrow().is_empty()
            || self.error.borrow().is_some()
    }

    fn ensure_monitor(self: &Rc<Self>) {
        if self.started.get()
            && !self.closed.get()
            && self.supported
            && self.to_watch()
            && self
                .monitor
                .borrow()
                .as_ref()
                .is_none_or(|m| m.is_finished())
        {
            let this = self.clone();
            *self.monitor.borrow_mut() =
                Some(tokio::task::spawn_local(async move { this.watch().await }));
        }
    }

    pub async fn start(self: &Rc<Self>) -> Result<(), Error> {
        if self.started.get() || self.closed.get() {
            return Ok(());
        }
        self.started.set(true);
        if !self.supported {
            return Ok(());
        }
        {
            let _lock = self.lock.lock().await;
            let result = async {
                if !self.records.borrow().is_empty() {
                    self.apply(100, false, true, true).await?;
                }
                self.apply(self.volume.get(), false, false, true).await
            }
            .await;
            match result {
                Ok(()) => *self.error.borrow_mut() = None,
                Err(e) if e.is_refusal() => *self.error.borrow_mut() = Some(e.message().into()),
                Err(e) => return Err(e),
            }
        }
        self.ensure_monitor();
        Ok(())
    }

    /// `volume` from 0 to 100.
    pub async fn set_volume(self: &Rc<Self>, volume: i64) -> Result<(), Error> {
        if !self.supported || self.closed.get() {
            return Err(audio(
                "Other audio volume requires the handheld desktop audio session.",
            ));
        }
        let lock = self.lock.lock().await;
        if self.closed.get() {
            return Err(audio(
                "Other audio volume requires the handheld desktop audio session.",
            ));
        }
        let previous = self.volume.get();
        let result = async {
            self.apply(volume, true, false, true).await?;
            self.save(&[("audio_other_volume", json!(volume))])
        }
        .await;
        let outcome = match result {
            Ok(()) => {
                self.volume.set(volume);
                *self.error.borrow_mut() = None;
                Ok(())
            }
            Err(e) => {
                if e.is_refusal() {
                    *self.error.borrow_mut() = Some(e.message().into());
                    // The ledger stays, so a later retry or the unload can restore.
                    let _ = self.apply(previous, false, false, true).await;
                }
                Err(e)
            }
        };
        drop(lock);
        self.ensure_monitor();
        outcome
    }

    /// The running monitor, a new one, or None to poll with pw-dump.
    fn open_graph(&self) -> Option<Rc<GraphMonitor>> {
        if let Some(graph) = self.graph.borrow().as_ref().filter(|g| g.alive.get()) {
            return Some(graph.clone());
        }
        if self
            .graph_opened
            .get()
            .is_some_and(|at| mono() - at < REASSERT_SECONDS)
        {
            return None; // the last one ended soon after it started: poll for a while instead
        }
        self.graph_opened.set(Some(mono()));
        GraphMonitor::open().ok()
    }

    /// React to graph changes (a new game stream is made quieter at once); poll only without a monitor.
    async fn watch(self: Rc<Self>) {
        // A panic (a bug) ends the watch; the graph is closed either way.
        let _ = dk::caught_async(async {
            self.watch_loop().await;
            Ok(())
        })
        .await;
        if let Some(graph) = self.graph.borrow_mut().take() {
            graph.close();
        }
    }

    async fn watch_loop(&self) {
        let mut reassert_at = mono() + REASSERT_SECONDS;
        let mut seen = None;
        while !self.closed.get() && self.to_watch() {
            let graph = self.open_graph();
            *self.graph.borrow_mut() = graph.clone();
            match &graph {
                None => tokio::time::sleep(secs(POLL_SECONDS)).await,
                Some(graph) => {
                    graph.wait(reassert_at - mono(), seen).await;
                    tokio::time::sleep(secs(COALESCE_SECONDS)).await;
                }
            }
            {
                let _lock = self.lock.lock().await;
                if self.closed.get() {
                    return;
                }
                let reassert =
                    graph.as_ref().is_none_or(|g| !g.ready.get()) || mono() >= reassert_at;
                if reassert {
                    reassert_at = mono() + REASSERT_SECONDS;
                }
                seen = graph.as_ref().map(|g| g.generation.get());
                match self.apply(self.volume.get(), false, false, reassert).await {
                    Ok(()) => *self.error.borrow_mut() = None,
                    Err(e) if e.is_refusal() => *self.error.borrow_mut() = Some(e.message().into()),
                    Err(_) => return,
                }
            }
            if self.error.borrow().is_some() {
                tokio::time::sleep(secs(4.0)).await; // a disconnected audio server must not cause a busy loop
            }
        }
    }

    pub async fn close(&self) {
        self.closed.set(true);
        let monitor = self.monitor.borrow_mut().take();
        if let Some(monitor) = monitor {
            monitor.abort();
            let _ = monitor.await;
        }
        if let Some(graph) = self.graph.borrow_mut().take() {
            graph.close();
        }
        let _lock = self.lock.lock().await;
        let restore = self.supported && !self.records.borrow().is_empty();
        if restore
            && let Err(e) = self.apply(100, false, true, true).await
            && e.is_refusal()
        {
            *self.error.borrow_mut() = Some(e.message().into());
        }
    }

    /// `close()` for the unload: every quieter stream is restored now, each PipeWire call bounded, the whole
    /// restore within ABANDON_SECONDS. What cannot be restored stays in the saved ledger for the next start.
    pub async fn abandon(&self) {
        self.closed.set(true); // an apply in progress writes nothing more (see write)
        let monitor = self.monitor.borrow_mut().take();
        if let Some(monitor) = monitor {
            monitor.abort();
            let _ = monitor.await; // its pw-cli is killed with it
        }
        if let Some(graph) = self.graph.borrow_mut().take() {
            graph.close();
        }
        // The restore runs alone. The apply in progress (set_volume or the start)
        // makes its remaining PipeWire calls within the same bound; only a call already running keeps its own 4 s
        // timeout, so the unload can take up to about 4 s + ABANDON_SECONDS when it lands in one. A loader that
        // kills earlier leaves the ledger saved for the next start.
        self.blocking_until.set(Some(mono() + ABANDON_SECONDS));
        let _lock = self.lock.lock().await;
        if !(self.supported && !self.records.borrow().is_empty()) {
            self.blocking_until.set(None);
            return;
        }
        self.blocking_until.set(Some(mono() + ABANDON_SECONDS));
        if let Err(e) = self.apply(100, false, true, true).await
            && e.is_refusal()
        {
            *self.error.borrow_mut() = Some(e.message().into());
        }
        self.blocking_until.set(None);
    }
}

/// `remote \d+: error id:\d+ seq:\d+ res:-2 (No such file or directory): (no global \d+|unknown resource \d+ op:\d+)`.
fn registry_miss(line: &[u8]) -> bool {
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    let digits = |s: &str| -> Option<usize> {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        (n > 0).then_some(n)
    };
    let mut rest = line;
    let mut take = |prefix: &str, number: bool| -> bool {
        let Some(after) = rest.strip_prefix(prefix) else {
            return false;
        };
        rest = after;
        if number {
            let Some(n) = digits(rest) else { return false };
            rest = &rest[n..];
        }
        true
    };
    if !(take("remote ", true)
        && take(": error id:", true)
        && take(" seq:", true)
        && take(" res:-2 (No such file or directory): ", false))
    {
        return false;
    }
    if let Some(after) = rest.strip_prefix("no global ") {
        return digits(after) == Some(after.len());
    }
    if let Some(after) = rest.strip_prefix("unknown resource ") {
        let Some(n) = digits(after) else { return false };
        let after = &after[n..];
        return after
            .strip_prefix(" op:")
            .is_some_and(|op| digits(op) == Some(op.len()));
    }
    false
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sp::tests::{any_json, generated, odd};
    use proptest::prelude::*;

    thread_local! {
        pub static FAKE: RefCell<Option<Rc<PipeWire>>> = const { RefCell::new(None) };
    }

    /// PipeWire for a test: its streams, changed by `pw-cli` as PipeWire changes them.
    pub struct PipeWire {
        pub objects: RefCell<Vec<Value>>,
        pub writes: Cell<usize>,
        /// The numbers of the writes that fail.
        pub fail: RefCell<Vec<usize>>,
        /// The writes that fail change the stream all the same.
        fail_late: Cell<bool>,
        /// The apps keep their volume whatever is written.
        ignores: Cell<bool>,
        /// How often the whole graph was read.
        dumps: Cell<usize>,
        /// Sees every `pw-cli` call before it changes anything.
        pub before: RefCell<Option<BeforeWrite>>,
        /// Told about every change at once.
        monitor: RefCell<Option<Rc<GraphMonitor>>>,
    }

    pub type BeforeWrite = Box<dyn Fn(&[&str])>;

    pub fn stream(id: u64, serial: u64, name: &str, volume: f64) -> Value {
        json!({"type": "PipeWire:Interface:Node", "id": id, "info": {
            "props": {"media.class": "Stream/Output/Audio", "object.serial": serial, "application.name": name},
            "params": {"Props": [{"channelVolumes": [volume, volume], "softVolumes": [volume, volume],
                                  "channelMap": ["FL", "FR"], "mute": false, "softMute": false}]}}})
    }

    impl PipeWire {
        pub fn run(&self, args: &[&str]) -> Result<Vec<u8>, Error> {
            if args[0] == "pw-dump" {
                self.dumps.set(self.dumps.get() + 1);
                return Ok(self.graph().into());
            }
            assert_eq!(args[..2], ["pw-cli", "set-param"]);
            if let Some(before) = self.before.borrow().as_ref() {
                before(args);
            }
            self.writes.set(self.writes.get() + 1);
            let fails = self.fail.borrow().contains(&self.writes.get());
            let failed = || Err(audio("PipeWire could not change an audio stream."));
            if fails && !self.fail_late.get() {
                return failed();
            }
            if self.ignores.get() {
                return Ok(vec![]);
            }
            let mut objects = self.objects.borrow_mut();
            let id: u64 = args[2].parse().unwrap();
            let node = objects.iter_mut().find(|o| o["id"] == json!(id));
            let props = &mut node.expect("a stream with this id")["info"]["params"]["Props"][0];
            let change: Value = serde_json::from_str(args[4]).unwrap();
            // the first soft volume of a stream gives it its channel map too
            let unset = props["softVolumes"].get(0).is_none();
            if unset && change.get("softVolumes").is_some() && props["channelMap"] == json!([]) {
                props["channelMap"] = json!(["FL", "FR"]);
            }
            for (key, value) in change.as_object().unwrap() {
                props[key] = value.clone();
                if key == "channelVolumes" {
                    props["softVolumes"] = value.clone(); // ends the soft mode
                    props["softMute"] = props["mute"].clone();
                    props.as_object_mut().unwrap().remove("softMode");
                } else {
                    props["softMode"] = json!(true);
                }
            }
            drop(objects);
            self.report();
            if fails { failed() } else { Ok(vec![]) }
        }

        fn graph(&self) -> String {
            json!(*self.objects.borrow()).to_string()
        }

        fn report(&self) {
            if let Some(monitor) = self.monitor.borrow().as_ref() {
                monitor.feed(&self.graph()).unwrap();
            }
        }

        /// Change a stream as another program does.
        fn props(&self, id: u64, change: &[(&str, Value)]) {
            let mut objects = self.objects.borrow_mut();
            let node = objects.iter_mut().find(|o| o["id"] == json!(id)).unwrap();
            for (key, value) in change {
                node["info"]["params"]["Props"][0][*key] = value.clone();
            }
        }

        /// How loud a stream is heard.
        pub fn gain(&self, id: u64) -> f64 {
            let objects = self.objects.borrow();
            let node = objects.iter().find(|o| o["id"] == json!(id)).unwrap();
            let props = &node["info"]["params"]["Props"][0];
            let gain = props["softVolumes"].get(0);
            let gain = gain.unwrap_or(&props["channelVolumes"][0]);
            (gain.as_f64().unwrap() * 100.0).round() / 100.0
        }
    }

    /// A mixer over a fake PipeWire with these streams.
    pub fn over(store: Rc<Store>, streams: Vec<Value>) -> (Rc<AudioMixer>, Rc<PipeWire>) {
        let core = json!({"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}});
        let pipewire = Rc::new(PipeWire {
            objects: RefCell::new([vec![core], streams].concat()),
            writes: Cell::new(0),
            fail: RefCell::new(vec![]),
            fail_late: Cell::new(false),
            ignores: Cell::new(false),
            dumps: Cell::new(0),
            before: RefCell::new(None),
            monitor: RefCell::new(None),
        });
        FAKE.set(Some(pipewire.clone()));
        (supported(store), pipewire)
    }

    fn supported(store: Rc<Store>) -> Rc<AudioMixer> {
        let mut mixer = AudioMixer::new(store, Box::new(|| None));
        Rc::get_mut(&mut mixer).unwrap().supported = true;
        mixer.graph_opened.set(Some(mono())); // a test never starts this computer's own pw-dump
        mixer
    }

    fn store(dir: &crate::testing::Scratch) -> Rc<Store> {
        Store::new(&dir.path().join("settings")).unwrap()
    }

    fn two_games() -> Vec<Value> {
        vec![stream(10, 100, "Game", 1.0), stream(11, 101, "Chat", 0.8)]
    }

    fn read(objects: &Value) -> Vec<Object> {
        super::objects(objects.clone()).unwrap()
    }

    fn snapshot_of(objects: &Value, owned_pid: Option<u64>) -> Result<(u64, Nodes), Error> {
        parse_snapshot(&read(objects), owned_pid)
    }

    fn integer_of(value: Value, maximum: u64) -> Option<u64> {
        Maybe::<Property>::read(value).integer(maximum)
    }

    #[test]
    fn integers_are_read_like_2x() {
        assert_eq!(integer_of(json!(5), 100), Some(5));
        assert_eq!(integer_of(json!("5"), 100), Some(5));
        assert_eq!(integer_of(json!("05"), 100), None);
        assert_eq!(integer_of(json!(5.0), 100), None);
        assert_eq!(integer_of(json!(true), 100), None);
        assert_eq!(integer_of(json!(101), 100), None);
        assert_eq!(integer_of(json!(-1), 100), None);
        assert_eq!(integer_of(json!("0"), 100), Some(0));
        assert_eq!(integer_of(json!("10"), 100), Some(10));
        assert_eq!(integer_of(json!("+5"), 100), None);
        assert_eq!(integer_of(json!(""), 100), None);
    }

    #[test]
    fn a_property_has_the_text_the_saved_fingerprints_hold() {
        for (value, text) in [
            (json!("Game"), "Game"),
            (json!(5), "5"),
            (json!(1.5), "1.5"),
            (json!(0), ""),
            (json!(0.0), ""),
            (json!(true), "True"),
            (json!(false), ""),
            (Value::Null, ""),
        ] {
            assert_eq!(
                Maybe::<Property>::read(value.clone()).text(),
                text,
                "{value}"
            );
        }
    }

    #[test]
    fn volumes_out_of_range_are_refused() {
        let gains = |list: Value| Maybe::<Vec<f64>>::read(list).0.filter(|gains| valid(gains));
        assert_eq!(gains(json!([0, 10])), Some(vec![0.0, 10.0]));
        assert_eq!(gains(json!([1.0, 10.1])), None);
        assert_eq!(gains(json!([-0.1])), None);
        assert_eq!(gains(json!([])), None);
        assert_eq!(gains(json!([true])), None);
        assert!(gains(json!(vec![1.0; 32])).is_some());
        assert_eq!(gains(json!(vec![1.0; 33])), None);
    }

    #[test]
    fn gains_are_the_same_within_what_pipewire_rounds() {
        assert!(same(&[1.0, 0.0], &[1.0001, 0.000009]));
        assert!(!same(&[1.0], &[1.0003]) && !same(&[0.0], &[0.0001]));
        assert!(!same(&[1.0], &[1.0, 1.0]));
    }

    #[test]
    fn registry_misses_are_recognised() {
        assert!(registry_miss(
            b"remote 0: error id:2 seq:7 res:-2 (No such file or directory): no global 55"
        ));
        assert!(registry_miss(b"remote 1: error id:3 seq:9 res:-2 (No such file or directory): unknown resource 12 op:3"));
        assert!(!registry_miss(
            b"remote 1: error id:3 seq:9 res:-1 (No such file or directory): no global 55"
        ));
        assert!(!registry_miss(
            b"remote 1: error id:3 seq:9 res:-2 (No such file or directory): no global "
        ));
    }

    #[test]
    fn the_graph_reads_streams_and_skips_spotify() {
        let graph = json!([
            {"type": "PipeWire:Interface:Core", "info": {"cookie": 42}},
            {"type": "PipeWire:Interface:Client", "id": 7, "info": {"props": {"application.process.binary": "spotify"}}},
            {"type": "PipeWire:Interface:Node", "id": 30, "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 300, "application.name": "Game"},
             "params": {"Props": [{"channelVolumes": [1, 1], "softVolumes": [1.0, 1.0], "channelMap": ["FL", "FR"]}]}}},
            {"type": "PipeWire:Interface:Node", "id": 31, "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 301, "client.id": 7},
             "params": {"Props": [{"channelVolumes": [1], "softVolumes": [1]}]}}},
            {"type": "PipeWire:Interface:Node", "id": 32, "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 302, "node.link-group": "eq"},
             "params": {"Props": [{"channelVolumes": [1], "softVolumes": [1]}]}}}
        ]);
        let (cookie, nodes) = snapshot_of(&graph, None).unwrap();
        assert_eq!(cookie, 42);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].1.id, 30);
        assert_eq!(nodes[0].1.fingerprint.len(), 64);
    }

    /// A monitor without its process.
    fn unfed() -> GraphMonitor {
        GraphMonitor {
            objects: RefCell::new(vec![]),
            ready: Cell::new(false),
            alive: Cell::new(true),
            generation: Cell::new(0),
            changed: Notify::new(),
            pid: Cell::new(None),
            reader: RefCell::new(None),
            text: RefCell::new(String::new()),
        }
    }

    fn mixer(dir: &crate::testing::Scratch) -> Rc<AudioMixer> {
        let store = Store::new(&dir.path().join("settings")).unwrap();
        AudioMixer::new(store, Box::new(|| None))
    }

    #[test]
    fn the_unload_restore_waits_for_an_apply_in_progress() {
        let dir = crate::testing::Scratch::new();
        let mixer = mixer(&dir);
        crate::testing::block_local(async {
            let held = mixer.lock.lock().await;
            let restore = tokio::task::spawn_local({
                let mixer = mixer.clone();
                async move { mixer.abandon().await }
            });
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(mixer.closed.get());
            assert!(!restore.is_finished());
            drop(held);
            restore.await.unwrap();
        });
    }

    #[test]
    fn a_volume_waiting_for_the_lock_is_refused_after_the_unload() {
        let dir = crate::testing::Scratch::new();
        let mut mixer = mixer(&dir);
        Rc::get_mut(&mut mixer).unwrap().supported = true;
        crate::testing::block_local(async {
            let held = mixer.lock.lock().await;
            let change = tokio::task::spawn_local({
                let mixer = mixer.clone();
                async move { mixer.set_volume(40).await }
            });
            tokio::task::yield_now().await;
            mixer.closed.set(true);
            drop(held);
            assert!(change.await.unwrap().is_err());
            assert!(mixer.error.borrow().is_none()); // refused before the graph was read
        });
    }

    #[test]
    fn an_apply_in_progress_writes_nothing_after_the_unload() {
        let dir = crate::testing::Scratch::new();
        let mixer = mixer(&dir);
        let objects = json!([
            {"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}},
            {"type": "PipeWire:Interface:Node", "id": 30, "info": {"props": {"media.class": "Stream/Output/Audio", "object.serial": 300, "application.name": "Game"},
             "params": {"Props": [{"channelVolumes": [1, 1], "softVolumes": [1.0, 1.0], "channelMap": ["FL", "FR"]}]}}}
        ]);
        let graph = Rc::new(unfed());
        graph.feed(&objects.to_string()).unwrap();
        *mixer.graph.borrow_mut() = Some(graph);
        let (_, nodes) = snapshot_of(&objects, None).unwrap();
        let node = &nodes[0].1;
        mixer.closed.set(true);
        // no pw-cli is reached (none exists here, so a call would fail)
        let written =
            crate::testing::block_local(mixer.write(node, &node.soft, &[0.5, 0.5], false));
        assert_eq!(written.unwrap(), Some(false));
    }

    #[test]
    fn the_monitor_keeps_whole_updates_in_order() {
        let graph = unfed();
        graph
            .feed("[{\"id\": 1, \"type\": \"a\"}, {\"id\": 2, \"type\": \"b\"}]\n[{\"id\": 1, \"in")
            .unwrap();
        assert_eq!(graph.generation.get(), 1);
        graph
            .feed("fo\": null}] [{\"id\": 3, \"type\": \"c\"}]")
            .unwrap();
        let known = json!([{"id": 2, "type": "b"}, {"id": 3, "type": "c"}]);
        assert_eq!(graph.snapshot(), Some(read(&known)));
        assert!(graph.feed("{}").is_err());
    }

    #[test]
    fn the_monitor_waits_for_the_rest_of_an_update_but_not_after_damage() {
        for (text, fine) in [("[{\"id\": 1", true), ("[1 2]", false), ("[] x", false)] {
            assert_eq!(unfed().feed(text).is_ok(), fine, "{text}");
        }
    }

    #[test]
    fn the_monitor_skips_objects_without_a_valid_id() {
        let graph = unfed();
        let mut objects: Vec<Value> = [
            json!("x"),
            json!("05"),
            json!(-1),
            json!(1.5),
            json!(U32 + 1),
            Value::Null,
        ]
        .into_iter()
        .map(|id| json!({"id": id, "type": "x", "info": {}}))
        .collect();
        let good = [stream(10, 100, "Game", 1.0), stream(11, 101, "Chat", 0.8)];
        objects.insert(0, good[0].clone());
        objects.push(good[1].clone());
        graph.feed(&json!(objects).to_string()).unwrap();
        assert_eq!(graph.snapshot(), Some(read(&json!(good))));
    }

    #[test]
    fn other_apps_are_lowered_and_get_their_own_volume_back() {
        let dir = crate::testing::Scratch::new();
        let mut streams = two_games();
        streams.push(stream(12, 102, "Spotify", 1.0));
        let (mixer, pipewire) = over(store(&dir), streams);
        let gains = || [10, 11, 12].map(|id| pipewire.gain(id));
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            assert_eq!(gains(), [0.5, 0.4, 1.0]);
            mixer.set_volume(100).await.unwrap();
            assert_eq!(gains(), [1.0, 0.8, 1.0]);
            assert_eq!(mixer.store.get("audio_restore"), json!([]));
            mixer.set_volume(0).await.unwrap();
            mixer.abandon().await;
            assert_eq!(gains(), [1.0, 0.8, 1.0]);
        });
    }

    #[test]
    fn a_stream_whose_volume_was_never_set_is_lowered_and_restored() {
        let cases = [json!([]), Value::Null].into_iter();
        let cases = cases.flat_map(|unset| [false, true].map(|fails| (unset.clone(), fails)));
        for (unset, fails, way) in cases.flat_map(|(u, f)| (0..4).map(move |w| (u.clone(), f, w))) {
            let case = format!("softVolumes {unset}, first change fails {fails}, way {way}");
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            let unmapped = ("channelMap", json!([]));
            pipewire.props(10, &[("softVolumes", unset.clone()), unmapped]);
            // muted: softMute does not show it until a soft volume is set
            pipewire.props(11, &[("softVolumes", unset), ("mute", json!(true))]);
            *pipewire.before.borrow_mut() = Some(Box::new(|args| {
                let change: Value = serde_json::from_str(args[4]).unwrap();
                let muted = change.get("softMute");
                assert!(muted.is_none_or(|muted| *muted == json!(args[2] == "11")));
            }));
            let gains = || [pipewire.gain(10), pipewire.gain(11)];
            crate::testing::block_local(async {
                if fails {
                    pipewire.fail.borrow_mut().push(1);
                    mixer.set_volume(60).await.unwrap_err();
                    assert_eq!(gains(), [1.0, 0.8], "{case}");
                }
                mixer.set_volume(60).await.unwrap();
                assert_eq!(gains(), [0.6, 0.48], "{case}");
                assert_eq!(saved(&dir).len(), 2, "{case}");
                tick(&mixer, 60).await;
                assert_eq!(gains(), [0.6, 0.48], "{case}");
                give_back(way, mixer, &dir).await;
            });
            assert_eq!(gains(), [1.0, 0.8], "{case}");
            assert_eq!(
                pipewire.objects.borrow()[2]["info"]["params"]["Props"][0]["softMute"],
                json!(true),
                "{case}"
            );
            assert!(saved(&dir).is_empty(), "{case}");
        }
    }

    #[test]
    fn a_stream_that_gets_its_channel_map_with_the_first_change_stays_the_same_one() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        let unset = [("softVolumes", json!([])), ("channelMap", json!([]))];
        pipewire.props(10, &unset);
        let ledger = Rc::new(RefCell::new(None));
        *pipewire.before.borrow_mut() = Some(Box::new({
            let (ledger, settings) = (ledger.clone(), dir.path().join("settings"));
            move |_| {
                let saved = || Store::new(&settings).unwrap().get("audio_restore");
                ledger.borrow_mut().get_or_insert_with(saved);
            }
        }));
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.5);
            // killed before the first change was confirmed
            let next = store(&dir);
            let ledger = ledger.borrow_mut().take().unwrap();
            next.update(&[("audio_restore", ledger)]).unwrap();
            let next = supported(next);
            next.volume.set(100);
            next.start().await.unwrap();
            assert_eq!(pipewire.gain(10), 1.0);

            // once it has a map, another one is another stream
            pipewire.props(10, &unset);
            let mixer = supported(store(&dir));
            mixer.set_volume(50).await.unwrap();
            tick(&mixer, 50).await;
            pipewire.props(10, &[("channelMap", json!(["FR", "FL"]))]);
            mixer.close().await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.5, 0.8]);
        });
    }

    #[test]
    fn a_damaged_soft_volume_keeps_the_stream_out() {
        let core = json!({"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}});
        for damaged in [
            json!([1.0]),
            json!([1.0, "1"]),
            json!([1.0, 11.0]),
            json!("1"),
            json!({}),
        ] {
            let mut game = stream(10, 100, "Game", 1.0);
            game["info"]["params"]["Props"][0]["softVolumes"] = damaged.clone();
            let (_, nodes) = snapshot_of(&json!([core, game]), None).unwrap();
            assert!(nodes.is_empty(), "{damaged}");
        }
    }

    #[test]
    fn a_killed_plugin_restores_the_volumes_at_its_next_start() {
        let dir = crate::testing::Scratch::new();
        let (killed, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            killed.set_volume(0).await.unwrap();
            let next = store(&dir);
            // as the start in Balance mode does
            next.update(&[("audio_other_volume", json!(100))]).unwrap();
            let mixer = supported(next);
            mixer.start().await.unwrap();
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
            assert_eq!(mixer.store.get("audio_restore"), json!([]));
        });
    }

    #[test]
    fn a_failed_change_puts_the_first_streams_back() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        pipewire.fail.borrow_mut().push(2);
        crate::testing::block_local(async {
            mixer.set_volume(0).await.unwrap_err();
        });
        assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
        assert_eq!(mixer.volume.get(), 100);
        assert!(mixer.error.borrow().is_some());
    }

    #[test]
    fn one_stream_that_fails_does_not_keep_the_others_quiet() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(0).await.unwrap();
            pipewire.fail.borrow_mut().push(3);
            mixer.abandon().await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.0, 0.8]);
            // its record waits for the next start
            let saved = mixer.store.get("audio_restore");
            assert_eq!(saved.as_array().unwrap().len(), 1);
            assert_eq!(saved[0]["id"], json!(10));
        });
    }

    #[test]
    fn nothing_is_lowered_when_the_way_back_cannot_be_saved() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            let refused = mixer.set_volume(0).await;
            dk::fs::fault::clear();
            refused.unwrap_err();
        });
        assert_eq!(pipewire.writes.get(), 0);
    }

    #[test]
    fn another_programs_volume_is_never_restored_over() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            // another mixer takes one stream over, and a new program gets the id and the serial of the other
            pipewire.objects.borrow_mut()[1]["info"]["params"]["Props"][0]["softVolumes"] =
                json!([0.7, 0.7]);
            pipewire.objects.borrow_mut()[2] = stream(11, 101, "Another app", 0.3);
            let writes = pipewire.writes.get();
            mixer.abandon().await;
            assert_eq!(pipewire.writes.get(), writes);
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.7, 0.3]);
        });
    }

    /// Every way the other apps get their volume back.
    async fn give_back(way: usize, mixer: Rc<AudioMixer>, dir: &crate::testing::Scratch) {
        match way {
            0 => mixer.set_volume(100).await.unwrap(),
            1 => mixer.abandon().await,
            2 => mixer.close().await,
            _ => {
                let next = supported(store(dir)); // after a crash
                next.volume.set(100);
                next.start().await.unwrap();
            }
        }
    }

    #[test]
    fn a_failed_change_of_lowered_streams_still_gives_their_volume_back() {
        // which writes fail: 1-3 lower the streams, the next ones are the change and its way back
        let cases: [&[usize]; 7] = [&[4], &[5], &[6], &[4, 5], &[5, 6], &[4, 8], &[4, 5, 6, 7]];
        for (fail, late, way) in cases
            .iter()
            .flat_map(|f| [false, true].map(|late| (f, late)))
            .flat_map(|(f, late)| (0..4).map(move |way| (f, late, way)))
        {
            let dir = crate::testing::Scratch::new();
            let mut streams = two_games();
            streams.push(stream(12, 102, "Muted", 0.6));
            let (mixer, pipewire) = over(store(&dir), streams);
            pipewire.props(12, &[("mute", json!(true)), ("softMute", json!(true))]);
            let before = pipewire.objects.borrow().clone();
            crate::testing::block_local(async {
                mixer.set_volume(50).await.unwrap();
                pipewire.fail.borrow_mut().extend(*fail);
                pipewire.fail_late.set(late);
                mixer.set_volume(30).await.unwrap_err();
                let _ = mixer.set_volume(20).await; // fails too in some cases
                pipewire.fail.borrow_mut().clear();
                give_back(way, mixer, &dir).await;
            });
            let case = format!("writes {fail:?}, late {late}, way {way}");
            assert_eq!(*pipewire.objects.borrow(), before, "{case}");
            assert!(saved(&dir).is_empty(), "{case}");
        }
    }

    #[test]
    fn a_change_that_cannot_be_saved_still_gives_the_volume_back() {
        for way in 0..4 {
            // the disk is full before the change, or once every stream has changed
            for full_at in [2, 4] {
                let dir = crate::testing::Scratch::new();
                let (mixer, pipewire) = over(store(&dir), two_games());
                crate::testing::block_local(async {
                    mixer.set_volume(50).await.unwrap();
                    let full = || dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
                    if full_at == 2 {
                        full();
                        *pipewire.before.borrow_mut() = Some(Box::new(|args| {
                            assert!(!args[4].contains("0.3"), "changed without a saved way back")
                        }));
                    } else {
                        let writes = Cell::new(2);
                        *pipewire.before.borrow_mut() = Some(Box::new(move |_| {
                            writes.set(writes.get() + 1);
                            if writes.get() == full_at {
                                full();
                            }
                        }));
                    }
                    mixer.set_volume(30).await.unwrap_err();
                    dk::fs::fault::clear();
                    *pipewire.before.borrow_mut() = None;
                    give_back(way, mixer, &dir).await;
                });
                let gains = [pipewire.gain(10), pipewire.gain(11)];
                assert_eq!(gains, [1.0, 0.8], "full at {full_at}, way {way}");
            }
        }
    }

    #[test]
    fn a_plugin_killed_during_a_change_restores_the_volumes_at_its_next_start() {
        for killed_at in [3, 4] {
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            let left = Rc::new(RefCell::new(None));
            *pipewire.before.borrow_mut() = Some(Box::new({
                let (left, settings) = (left.clone(), dir.path().join("settings"));
                let (pipewire, writes) = (Rc::downgrade(&pipewire), Cell::new(0));
                move |_| {
                    writes.set(writes.get() + 1);
                    if writes.get() == killed_at {
                        let ledger = Store::new(&settings).unwrap().get("audio_restore");
                        let streams = pipewire.upgrade().unwrap().objects.borrow().clone();
                        *left.borrow_mut() = Some((ledger, streams));
                    }
                }
            }));
            crate::testing::block_local(async {
                mixer.set_volume(50).await.unwrap();
                mixer.set_volume(30).await.unwrap();
                *pipewire.before.borrow_mut() = None;
                let (ledger, streams) = left.borrow_mut().take().unwrap();
                *pipewire.objects.borrow_mut() = streams;
                assert_eq!(pipewire.gain(11), 0.4);
                let next = store(&dir);
                next.update(&[("audio_restore", ledger)]).unwrap();
                let next = supported(next);
                next.volume.set(100);
                next.start().await.unwrap();
                next.abandon().await;
            });
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
            assert!(saved(&dir).is_empty());
        }
    }

    #[test]
    fn a_failed_change_after_the_user_mutes_still_gives_the_volume_back() {
        for (way, late) in (0..4).flat_map(|way| [(way, false), (way, true)]) {
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            let mut before = pipewire.objects.borrow().clone();
            crate::testing::block_local(async {
                mixer.set_volume(50).await.unwrap();
                pipewire.props(10, &[("mute", json!(true))]);
                pipewire.fail.borrow_mut().push(3);
                pipewire.fail_late.set(late);
                let failed = mixer.apply(50, false, false, false).await;
                failed.unwrap_err();
                give_back(way, mixer, &dir).await;
            });
            let props = &mut before[1]["info"]["params"]["Props"][0];
            props["mute"] = json!(true);
            props["softMute"] = json!(true);
            assert_eq!(*pipewire.objects.borrow(), before, "way {way}, late {late}");
        }
    }

    #[test]
    fn another_programs_volume_stays_after_a_failed_change() {
        for way in 0..4 {
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            let taken = [("softVolumes", json!([0.7, 0.7]))];
            crate::testing::block_local(async {
                // before the first change
                pipewire.props(10, &taken);
                pipewire.fail.borrow_mut().push(1);
                mixer.set_volume(50).await.unwrap_err();
                assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.7, 0.8]);
                // after a failed one, whose way back fails too
                mixer.set_volume(50).await.unwrap();
                let next = pipewire.writes.get() + 1;
                pipewire.fail.borrow_mut().extend([next, next + 1]);
                mixer.set_volume(30).await.unwrap_err();
                pipewire.props(10, &taken);
                give_back(way, mixer, &dir).await;
            });
            let gains = [pipewire.gain(10), pipewire.gain(11)];
            assert_eq!(gains, [0.7, 0.8], "way {way}");
        }
    }

    #[test]
    fn the_saved_list_keeps_its_2x_form_after_a_change() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        let forms = || {
            let list = saved(&dir);
            let keys = |r: &Value| r.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
            list.iter().map(|r| keys(r).join(" ")).collect::<Vec<_>>()
        };
        let form = "id cookie serial fingerprint kind channels mute last lastMute";
        crate::testing::block_local(async {
            for volume in [50, 30] {
                mixer.set_volume(volume).await.unwrap();
                assert_eq!(forms(), [form; 2]);
            }
            pipewire.props(10, &[("mute", json!(true))]);
            tick(&mixer, 30).await;
            assert_eq!(saved(&dir)[0]["lastMute"], json!(true));
            assert_eq!(forms(), [form; 2]);
        });
    }

    #[test]
    fn a_stream_at_its_own_volume_is_lowered_after_a_failed_change() {
        let cases = [(false, false), (true, false), (false, true)];
        for (new, (late, restarted)) in [true, false].iter().flat_map(|n| cases.map(|c| (*n, c))) {
            let dir = crate::testing::Scratch::new();
            let (mut mixer, pipewire) = over(store(&dir), two_games());
            crate::testing::block_local(async {
                mixer.set_volume(50).await.unwrap();
                if new {
                    pipewire.objects.borrow_mut()[1] = stream(10, 102, "New", 0.6);
                } else {
                    let own = json!([0.6, 0.6]); // the user changes its volume
                    pipewire.props(10, &[("channelVolumes", own.clone()), ("softVolumes", own)]);
                }
                pipewire.fail.borrow_mut().push(3);
                pipewire.fail_late.set(late);
                let failed = mixer.apply(50, false, false, false).await;
                failed.unwrap_err();
                if restarted {
                    mixer = supported(store(&dir));
                    mixer.start().await.unwrap();
                } else {
                    tick(&mixer, 50).await;
                }
                let case = format!("new {new}, late {late}, restarted {restarted}");
                assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.3, 0.4], "{case}");
                mixer.abandon().await;
                assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.6, 0.8], "{case}");
                assert!(saved(&dir).is_empty(), "{case}");
            });
        }
    }

    /// As the watch does when the graph changed.
    async fn tick(mixer: &AudioMixer, volume: i64) {
        mixer.apply(volume, false, false, false).await.unwrap();
    }

    fn saved(dir: &crate::testing::Scratch) -> Vec<Value> {
        let saved = store(dir).get("audio_restore");
        saved.as_array().cloned().unwrap_or_default()
    }

    #[test]
    fn every_way_back_leaves_the_streams_as_they_were() {
        let dir = crate::testing::Scratch::new();
        let mut streams = two_games();
        streams.push(stream(12, 102, "Muted", 0.6));
        let (mixer, pipewire) = over(store(&dir), streams);
        pipewire.props(12, &[("mute", json!(true)), ("softMute", json!(true))]);
        let before = pipewire.objects.borrow().clone();
        let lowered = || [10, 11, 12].map(|id| pipewire.gain(id)) == [0.5, 0.4, 0.3];
        crate::testing::block_local(async {
            mixer.set_volume(100).await.unwrap();
            assert_eq!(pipewire.writes.get(), 0); // nothing was lowered

            mixer.set_volume(50).await.unwrap();
            assert!(lowered());
            mixer.set_volume(100).await.unwrap();
            assert_eq!(*pipewire.objects.borrow(), before);

            mixer.set_volume(50).await.unwrap();
            assert!(lowered());
            let next = supported(store(&dir)); // after a crash
            next.volume.set(100);
            next.start().await.unwrap();
            assert_eq!(*pipewire.objects.borrow(), before);

            for unload in [true, false] {
                let mixer = supported(store(&dir));
                let graph = Rc::new(unfed());
                *mixer.graph.borrow_mut() = Some(graph.clone());
                mixer.set_volume(50).await.unwrap();
                assert!(lowered());
                match unload {
                    true => mixer.abandon().await,
                    false => mixer.close().await,
                }
                assert_eq!(*pipewire.objects.borrow(), before);
                assert!(!graph.alive.get());
                assert!(saved(&dir).is_empty());
            }
        });
    }

    #[test]
    fn nothing_to_restore_needs_no_pipewire() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.close().await;
            mixer.abandon().await;
            mixer.start().await.unwrap(); // the plugin has stopped
            assert_eq!(pipewire.dumps.get(), 0);

            let mut unsupported = supported(store(&dir));
            Rc::get_mut(&mut unsupported).unwrap().supported = false;
            unsupported.set_volume(50).await.unwrap_err();
            assert_eq!((pipewire.dumps.get(), pipewire.writes.get()), (0, 0));
        });
    }

    #[test]
    fn the_way_back_is_saved_before_every_change() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        let settings = dir.path().join("settings");
        *pipewire.before.borrow_mut() = Some(Box::new(move |args| {
            let saved = Store::new(&settings).unwrap().get("audio_restore");
            let mut records = saved.as_array().unwrap().iter();
            let id: u64 = args[2].parse().unwrap();
            let record = records.find(|r| r["id"] == json!(id));
            let change: Value = serde_json::from_str(args[4]).unwrap();
            let record = record.expect("a saved record");
            if let Some(soft) = change.get("softVolumes") {
                assert_eq!(record["last"], *soft);
            }
        }));
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            mixer.set_volume(30).await.unwrap();
            let own = json!([0.6, 0.6]);
            pipewire.props(10, &[("channelVolumes", own.clone()), ("softVolumes", own)]);
            tick(&mixer, 30).await;
            mixer.abandon().await;
        });
        assert_eq!(pipewire.writes.get(), 7);
    }

    #[test]
    fn a_full_disk_does_not_keep_the_streams_quiet() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            mixer.abandon().await;
            dk::fs::fault::clear();
        });
        assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
        assert!(mixer.error.borrow().is_some());
    }

    #[test]
    fn a_volume_the_user_changes_is_lowered_from_there() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            let own = json!([0.6, 0.6]);
            pipewire.props(10, &[("channelVolumes", own.clone()), ("softVolumes", own)]);
            tick(&mixer, 50).await;
            assert_eq!(pipewire.gain(10), 0.3);
            mixer.set_volume(100).await.unwrap();
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.6, 0.8]);
        });
    }

    #[test]
    fn a_stream_another_mixer_takes_is_left_to_it_until_the_next_choice() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            pipewire.props(10, &[("softVolumes", json!([0.7, 0.7]))]);
            for _ in 0..2 {
                tick(&mixer, 50).await;
                assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.7, 0.4]);
            }
            mixer.set_volume(40).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.4);

            // also when the stream's own volume changed with it
            let own = json!([0.6, 0.6]);
            let taken = json!([0.7, 0.7]);
            pipewire.props(10, &[("channelVolumes", own), ("softVolumes", taken)]);
            mixer.set_volume(100).await.unwrap();
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.7, 0.8]);
        });
    }

    #[test]
    fn a_stream_changed_just_before_it_is_lowered_is_known_at_the_next_look() {
        for (stays, gain) in [(true, 0.7), (false, 0.5)] {
            let dir = crate::testing::Scratch::new();
            let (mut mixer, pipewire) = over(store(&dir), vec![stream(10, 100, "Game", 1.0)]);
            pipewire.props(10, &[("mute", json!(true)), ("softMute", json!(true))]);
            let first = Cell::new(true);
            Rc::get_mut(&mut mixer).unwrap().owned_player_pid = Box::new({
                let pipewire = pipewire.clone();
                move || {
                    if first.replace(false) {
                        pipewire.props(10, &[("softVolumes", json!([0.7, 0.7]))]);
                    }
                    None
                }
            });
            crate::testing::block_local(async {
                tick(&mixer, 50).await;
                assert_eq!((pipewire.gain(10), pipewire.writes.get()), (0.7, 0));
                if !stays {
                    pipewire.props(10, &[("softVolumes", json!([1.0, 1.0]))]);
                }
                tick(&mixer, 50).await;
                assert_eq!(pipewire.gain(10), gain); // another mixer's gain is left alone
            });
        }
    }

    #[test]
    fn a_stream_another_mixer_takes_after_the_user_changed_it_is_left_to_it() {
        for (user, lowered) in [
            (
                vec![
                    ("channelVolumes", json!([0.6, 0.6])),
                    ("softVolumes", json!([0.6, 0.6])),
                ],
                0.3,
            ),
            (
                vec![
                    ("mute", json!(true)),
                    ("softMute", json!(true)),
                    ("softVolumes", json!([1.0, 1.0])),
                ],
                0.5,
            ),
        ] {
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), vec![stream(10, 100, "Game", 1.0)]);
            crate::testing::block_local(async {
                mixer.set_volume(50).await.unwrap();
                pipewire.props(10, &user);
                tick(&mixer, 50).await;
                assert_eq!(pipewire.gain(10), lowered);
                pipewire.props(10, &[("softVolumes", json!([0.7, 0.7]))]);
                tick(&mixer, 50).await;
                assert_eq!(pipewire.gain(10), 0.7);
            });
        }
    }

    #[test]
    fn a_new_app_in_place_of_a_lowered_one_is_not_changed() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            // it has the id, the serial and the volumes of the old one
            pipewire.objects.borrow_mut()[1]["info"]["props"]["application.name"] = json!("New");
            mixer.close().await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.5, 0.8]);

            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            mixer.set_volume(50).await.unwrap();
            pipewire.objects.borrow_mut()[0]["info"]["cookie"] = json!(43); // PipeWire restarted
            let writes = pipewire.writes.get();
            mixer.abandon().await;
            assert_eq!(pipewire.writes.get(), writes);
        });
    }

    #[test]
    fn a_closed_stream_leaves_the_saved_list() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            pipewire.objects.borrow_mut().remove(1);
            tick(&mixer, 50).await;
            assert_eq!(saved(&dir).len(), 1);
            assert_eq!(saved(&dir)[0]["id"], json!(11));
            // without another change nothing is written to the disk or to PipeWire
            let writes = pipewire.writes.get();
            dk::fs::fault::record();
            tick(&mixer, 50).await;
            assert!(dk::fs::fault::steps().is_empty());
            assert_eq!(pipewire.writes.get(), writes);
        });
    }

    type Change = Box<dyn Fn(&mut Vec<Value>)>;

    #[test]
    fn a_stream_that_changed_since_it_was_read_is_not_written() {
        let props = |key: &'static str, value: Value| -> Change {
            Box::new(move |o| o[1]["info"]["params"]["Props"][0][key] = value.clone())
        };
        let changes: Vec<Change> = vec![
            Box::new(|o| o[0]["info"]["cookie"] = json!(43)),
            Box::new(|o| o[1]["info"]["props"]["object.serial"] = json!(999)),
            Box::new(|o| o[1]["info"]["props"]["application.name"] = json!("Another app")),
            Box::new(|o| o[1]["id"] = json!(99)),
            props("softVolumes", json!([0.7, 0.7])),
            props("softMute", json!(true)),
            props("mute", json!(true)),
            props("channelVolumes", json!([0.9, 0.9])),
            props("channelMap", json!(["FR", "FL"])),
            props("channelMap", json!([])),
        ];
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        let seen = pipewire.objects.borrow().clone();
        let (_, nodes) = snapshot_of(&json!(seen), None).unwrap();
        let node = &nodes[0].1;
        crate::testing::block_local(async {
            for (i, change) in changes.iter().enumerate() {
                let mut objects = seen.clone();
                change(&mut objects);
                *pipewire.objects.borrow_mut() = objects;
                for restore in [true, false] {
                    let written = mixer.write(node, &node.soft, &[0.5, 0.5], restore).await;
                    assert_eq!(written.unwrap(), Some(false), "change {i}");
                }
            }
        });
        assert_eq!(pipewire.writes.get(), 0);
    }

    #[test]
    fn an_app_that_keeps_its_volume_is_an_error() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        pipewire.ignores.set(true);
        let ended = Rc::new(unfed());
        ended.close();
        for graph in [None, Some(ended)] {
            *mixer.graph.borrow_mut() = graph;
            crate::testing::block_local(mixer.set_volume(50)).unwrap_err();
            assert_eq!(mixer.volume.get(), 100);
            assert!(mixer.error.borrow().is_some());
            assert!(saved(&dir).is_empty());
        }
    }

    #[test]
    fn a_failed_change_stops_before_the_next_stream() {
        let dir = crate::testing::Scratch::new();
        let mut streams = two_games();
        streams.push(stream(12, 102, "Late", 1.0));
        let (mixer, pipewire) = over(store(&dir), streams);
        pipewire.fail.borrow_mut().push(2);
        *pipewire.before.borrow_mut() = Some(Box::new(|args| assert_ne!(args[2], "12")));
        crate::testing::block_local(mixer.set_volume(0)).unwrap_err();
        assert_eq!(pipewire.gain(10), 1.0);
    }

    #[test]
    fn sixty_four_streams_are_lowered_and_no_more() {
        let dir = crate::testing::Scratch::new();
        let streams = (0..64).map(|i| stream(10 + i, 100 + i, "Game", 1.0));
        let (mixer, pipewire) = over(store(&dir), streams.collect());
        let gains = |wanted: f64| (10..74).all(|id| pipewire.gain(id) == wanted);
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            assert!(gains(0.5));
            let one_more = stream(74, 164, "Game", 1.0);
            pipewire.objects.borrow_mut().push(one_more);
            mixer.set_volume(40).await.unwrap_err();
            assert!(gains(0.5));
            assert_eq!(pipewire.gain(74), 1.0);
            mixer.set_volume(100).await.unwrap();
            assert!(gains(1.0));
        });
    }

    #[test]
    fn the_saved_list_is_at_most_24_kib() {
        let dir = crate::testing::Scratch::new();
        let mixer = mixer(&dir);
        let save = |text: usize| {
            let fingerprint = "a".repeat(text);
            let record = Record {
                fingerprint,
                ..Record::default()
            };
            *mixer.records.borrow_mut() = vec![Entry { uid: 0, record }];
            mixer.save(&[]).is_ok()
        };
        let around = crate::sp::dumps_ascii(&json!([Record::default()])).len();
        assert!(save(24 * 1024 - around));
        assert!(!save(24 * 1024 - around + 1));
    }

    #[test]
    fn saved_restores_with_one_wrong_value_are_refused() {
        let good = json!({"cookie": 1, "serial": 2, "id": 3, "kind": "soft", "fingerprint": "a".repeat(64),
                          "channels": [1.0], "last": [0.5], "mute": false, "lastMute": false});
        assert_eq!(loaded(std::slice::from_ref(&good)).len(), 1);
        for (key, value) in [
            ("kind", json!("hard")),
            ("last", json!([0.5, 0.5])),
            ("fingerprint", json!("a".repeat(63))),
            ("fingerprint", json!("G".repeat(64))),
            ("mute", json!(1)),
            ("lastMute", json!(1)),
            ("serial", json!(-2)),
            ("previous", json!([0.7, 0.7])),
            ("previous", json!(["0.7"])),
            ("previous", json!(null)),
            ("previousMute", json!(1)),
            ("previousMute", json!(null)),
        ] {
            let mut wrong = good.clone();
            if key.starts_with("previous") {
                wrong["previous"] = json!([0.7]);
                wrong["previousMute"] = json!(false);
                assert_eq!(loaded(std::slice::from_ref(&wrong)), [wrong.clone()]);
                let mut half = wrong.clone();
                half.as_object_mut().unwrap().shift_remove(key);
                assert!(loaded(&[half]).is_empty(), "only one of the two");
            }
            wrong[key] = value;
            assert!(loaded(&[wrong]).is_empty(), "{key}");
        }
    }

    #[test]
    fn streams_are_told_apart_by_their_client_and_process() {
        let read = |objects: &[Value], pid| {
            let core = json!({"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}});
            let graph = json!([&[core], objects].concat());
            let (_, nodes) = snapshot_of(&graph, pid).unwrap();
            nodes.into_iter().map(|(_, n)| n.id).collect::<Vec<_>>()
        };
        let with = |id: u64, key: &str, value: Value| {
            let mut node = stream(id, id, "Game", 1.0);
            node["info"]["props"][key] = value;
            node
        };
        let client = |id: u64, binary: &str| {
            json!({"type": "PipeWire:Interface:Client", "id": id,
                   "info": {"props": {"application.process.binary": binary}}})
        };
        let objects = [
            client(7, "spotify"),
            client(8, "game"),
            with(30, "client.id", json!(7)),
            with(31, "client.id", json!(8)),
        ];
        assert_eq!(read(&objects, None), [31]);

        let nodes = [
            with(30, "application.process.id", json!(1234)),
            with(31, "application.process.id", json!(0)),
            with(32, "node.name", json!("alsa_loopback_stream.0")),
            with(33, "node.name", json!("game")),
        ];
        assert_eq!(read(&nodes, Some(1234)), [31, 33]);
        assert_eq!(read(&nodes, Some(0)), [30, 31, 33]);

        let mut other_props_first = stream(30, 30, "Game", 1.0);
        let props = &mut other_props_first["info"]["params"]["Props"];
        props.as_array_mut().unwrap().insert(0, json!({"rate": 1}));
        assert_eq!(read(&[other_props_first], None), [30]);
    }

    #[test]
    fn the_unload_has_two_seconds_for_everything() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            mixer.set_volume(50).await.unwrap();
            let two_seconds = |mixer: &AudioMixer, from: f64| {
                let until = mixer.blocking_until.get().unwrap();
                assert!((from + 2.0..=mono() + 2.0).contains(&until));
            };
            let from = mono();
            *pipewire.before.borrow_mut() = Some(Box::new({
                let mixer = mixer.clone();
                move |_| two_seconds(&mixer, from)
            }));
            // an apply in progress gets them too
            let held = mixer.lock.lock().await;
            let unload = tokio::task::spawn_local({
                let mixer = mixer.clone();
                async move { mixer.abandon().await }
            });
            while mixer.blocking_until.get().is_none() {
                tokio::task::yield_now().await;
            }
            two_seconds(&mixer, from);
            drop(held);
            unload.await.unwrap();
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);

            // nothing is started once they are over
            let dumps = pipewire.dumps.get();
            mixer.blocking_until.set(Some(mono() - 1.0));
            mixer.run(&["pw-dump"]).await.unwrap_err();
            assert_eq!(pipewire.dumps.get(), dumps);
        });
    }

    #[test]
    fn a_wait_ends_with_a_change_or_the_monitor() {
        crate::testing::block_local(async {
            let graph = Rc::new(unfed());
            assert!(!graph.wait(0.01, Some(0)).await);
            assert!(!graph.wait(0.01, None).await);
            graph.feed("[]").unwrap();
            assert!(graph.wait(60.0, Some(0)).await); // it came before the wait
            for end in [false, true] {
                let later = graph.clone();
                tokio::task::spawn_local(async move {
                    match end {
                        true => later.close(),
                        false => later.feed("[]").unwrap(),
                    }
                });
                assert!(graph.wait(60.0, None).await);
            }
            assert!(graph.wait(60.0, Some(graph.generation.get())).await);
            assert_eq!(graph.snapshot(), None); // what it knew is old now
        });
    }

    /// The mixer reads a monitor that knows PipeWire's streams but hears of no change by itself.
    fn monitored(mixer: &AudioMixer, pipewire: &PipeWire) -> Rc<GraphMonitor> {
        let graph = Rc::new(unfed());
        graph.feed(&pipewire.graph()).unwrap();
        *mixer.graph.borrow_mut() = Some(graph.clone());
        graph
    }

    #[test]
    fn a_change_is_confirmed_by_the_monitor_without_a_full_read() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), vec![stream(10, 100, "Game", 1.0)]);
        let graph = monitored(&mixer, &pipewire);
        crate::testing::block_local(async {
            tokio::time::pause();
            tokio::task::spawn_local({
                let pipewire = pipewire.clone();
                async move {
                    pass(0.1).await;
                    graph.feed(&pipewire.graph()).unwrap();
                }
            });
            mixer.set_volume(50).await.unwrap();
        });
        assert_eq!((pipewire.gain(10), pipewire.dumps.get()), (0.5, 0));
    }

    #[test]
    fn a_monitor_that_misses_a_change_is_not_waited_for() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire) = over(store(&dir), vec![stream(10, 100, "Game", 1.0)]);
        let graph = monitored(&mixer, &pipewire);
        crate::testing::block_local(async {
            tokio::task::spawn_local(async move {
                loop {
                    graph.feed("[]").unwrap(); // busy with something else
                    pass(0.01).await;
                }
            });
            let change = tokio::time::timeout(secs(30.0), mixer.set_volume(50)).await;
            change.expect("it never stopped waiting").unwrap();
        });
        assert_eq!((pipewire.gain(10), pipewire.dumps.get()), (0.5, 1));
    }

    #[test]
    fn the_streams_are_watched_only_while_something_is_lowered() {
        let dir = crate::testing::Scratch::new();
        let watched = |started, closed, supported, volume, lowered| {
            let mut mixer = mixer(&dir);
            Rc::get_mut(&mut mixer).unwrap().supported = supported;
            mixer.started.set(started);
            mixer.closed.set(closed);
            mixer.volume.set(volume);
            if lowered {
                mixer.push(Record::default());
            }
            crate::testing::block_local(async {
                let task = || mixer.monitor.borrow().as_ref().map(JoinHandle::id);
                mixer.ensure_monitor();
                let first = task();
                mixer.ensure_monitor();
                assert_eq!(task(), first); // one at a time
                first.is_some()
            })
        };
        assert!(watched(true, false, true, 50, false));
        assert!(watched(true, false, true, 100, true));
        assert!(!watched(true, false, true, 100, false));
        assert!(!watched(false, false, true, 50, true));
        assert!(!watched(true, true, true, 50, true));
        assert!(!watched(true, false, false, 50, true));
    }

    /// A mixer at 50% over one game, and how often it looked at the streams.
    fn halved(dir: &crate::testing::Scratch) -> (Rc<AudioMixer>, Rc<PipeWire>, Rc<Cell<usize>>) {
        let store = store(dir);
        store.update(&[("audio_other_volume", json!(50))]).unwrap();
        let (mut mixer, pipewire) = over(store, vec![stream(10, 100, "Game", 1.0)]);
        let looks = Rc::new(Cell::new(0));
        Rc::get_mut(&mut mixer).unwrap().owned_player_pid = Box::new({
            let looks = looks.clone();
            move || {
                looks.set(looks.get() + 1);
                None
            }
        });
        (mixer, pipewire, looks)
    }

    async fn pass(seconds: f64) {
        tokio::time::sleep(secs(seconds)).await;
    }

    /// 100 s without a change: a look about every 30 s, and no writes or full reads.
    async fn rests(pipewire: &PipeWire, looks: &Cell<usize>) {
        pass(5.0).await;
        let before = (pipewire.writes.get(), pipewire.dumps.get());
        let seen = looks.get();
        pass(100.0).await;
        assert_eq!((pipewire.writes.get(), pipewire.dumps.get()), before);
        let looks = looks.get() - seen;
        assert!((1..=10).contains(&looks), "{looks} looks");
    }

    fn watching(mixer: &AudioMixer) -> bool {
        let monitor = mixer.monitor.borrow();
        monitor.as_ref().is_some_and(|m| !m.is_finished())
    }

    #[test]
    fn the_watch_rests_until_the_graph_changes() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire, looks) = halved(&dir);
        crate::testing::block_local(async {
            tokio::time::pause();
            let graph = monitored(&mixer, &pipewire);
            *pipewire.monitor.borrow_mut() = Some(graph.clone());
            mixer.start().await.unwrap();
            assert_eq!((pipewire.gain(10), pipewire.writes.get()), (0.5, 1));
            rests(&pipewire, &looks).await;
            assert_eq!(pipewire.writes.get(), 1);

            let game = stream(11, 101, "New game", 0.8);
            pipewire.objects.borrow_mut().push(game);
            pipewire.report();
            pass(1.0).await;
            assert_eq!(pipewire.gain(11), 0.4);
            rests(&pipewire, &looks).await;

            mixer.set_volume(100).await.unwrap();
            pass(60.0).await;
            assert!(!watching(&mixer));
            assert!(!graph.alive.get());
        });
    }

    #[test]
    fn the_volumes_are_written_again_while_no_monitor_reports() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire, looks) = halved(&dir);
        crate::testing::block_local(async {
            tokio::time::pause();
            let graph = Rc::new(unfed());
            *mixer.graph.borrow_mut() = Some(graph.clone());
            mixer.start().await.unwrap();
            let writes = pipewire.writes.get();
            pass(40.0).await;
            assert_eq!(pipewire.writes.get(), writes + 1);

            *pipewire.monitor.borrow_mut() = Some(graph.clone());
            pipewire.report();
            rests(&pipewire, &looks).await;

            // the monitor ends: the streams are still read and written
            *pipewire.monitor.borrow_mut() = None;
            graph.close();
            let game = stream(11, 101, "New game", 0.8);
            pipewire.objects.borrow_mut().push(game);
            let writes = pipewire.writes.get();
            pass(10.0).await;
            assert_eq!(pipewire.gain(11), 0.4);
            assert!(pipewire.writes.get() > writes + 5);
            mixer.close().await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
        });
    }

    #[test]
    fn a_first_stream_that_comes_later_is_lowered() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire, _) = halved(&dir);
        pipewire.objects.borrow_mut().truncate(1); // no game yet
        crate::testing::block_local(async {
            tokio::time::pause();
            mixer.start().await.unwrap();
            pass(5.0).await;
            assert!(saved(&dir).is_empty());
            let game = stream(11, 101, "New game", 0.8);
            pipewire.objects.borrow_mut().push(game);
            pass(5.0).await;
            assert_eq!(pipewire.gain(11), 0.4);
            mixer.close().await;
        });
    }

    #[test]
    fn the_watch_outlives_a_lost_pipewire() {
        let dir = crate::testing::Scratch::new();
        let (mixer, pipewire, _) = halved(&dir);
        crate::testing::block_local(async {
            tokio::time::pause();
            mixer.start().await.unwrap();
            let mut objects = pipewire.objects.take();
            pass(5.0).await;
            assert!(mixer.error.borrow().is_some());

            objects.push(stream(11, 101, "New game", 0.8));
            pipewire.objects.replace(objects);
            pass(10.0).await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.5, 0.4]);
            assert_eq!(*mixer.error.borrow(), None);
            mixer.close().await;
        });
    }

    #[test]
    fn at_full_volume_an_error_goes_away_once_pipewire_answers() {
        for lowered in [false, true] {
            let dir = crate::testing::Scratch::new();
            let (mixer, pipewire) = over(store(&dir), two_games());
            crate::testing::block_local(async {
                tokio::time::pause();
                let mut objects = pipewire.objects.take();
                mixer.start().await.unwrap();
                if lowered {
                    mixer.set_volume(50).await.unwrap_err();
                }
                pass(20.0).await;
                assert!(mixer.error.borrow().is_some());

                pipewire.objects.borrow_mut().append(&mut objects);
                pass(20.0).await;
                assert_eq!(*mixer.error.borrow(), None);
                assert!(!watching(&mixer));
                assert_eq!(pipewire.writes.get(), 0);
            });
        }
    }

    #[test]
    fn a_restore_that_fails_at_the_start_is_tried_again() {
        let dir = crate::testing::Scratch::new();
        let (killed, pipewire) = over(store(&dir), two_games());
        crate::testing::block_local(async {
            tokio::time::pause();
            killed.set_volume(0).await.unwrap();
            let mixer = supported(store(&dir));
            mixer.volume.set(100);
            pipewire.fail.borrow_mut().push(3);
            mixer.start().await.unwrap();
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [0.0, 0.8]);
            assert!(mixer.error.borrow().is_some());
            pass(60.0).await;
            assert_eq!([pipewire.gain(10), pipewire.gain(11)], [1.0, 0.8]);
            assert!(mixer.error.borrow().is_none());
            assert!(saved(&dir).is_empty());
            assert!(!watching(&mixer));
        });
    }

    #[cfg(target_os = "linux")]
    const PROGRAMS: &str = "SPOTIDECK_TEST_PIPEWIRE";

    /// Whether this process has these programs first in its PATH; if not, the test runs again in one that has.
    #[cfg(target_os = "linux")]
    fn has_programs(name: &str, programs: &[(&str, &str)]) -> bool {
        if std::env::var_os(PROGRAMS).is_some() {
            return true;
        }
        let dir = crate::testing::Scratch::new();
        for (program, script) in programs {
            let path = dir.path().join(program);
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&path, mode).unwrap();
        }
        let mut again = std::process::Command::new(std::env::current_exe().unwrap());
        again
            .env(PROGRAMS, dir.path())
            .env("HOME", "/nowhere")
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()));
        crate::testing::run_alone(again, &format!("audio::tests::{name}"));
        false
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pipewire_programs_are_bounded_and_their_errors_seen() {
        const DUMP: &str = r#"[ "$HOME" != /nowhere ] || exit 1 # not the user's session
[ "$1" != hang ] || exec sleep 60
head -c "$1" /dev/zero; head -c "$2" /dev/zero >&2; printf "$3" >&2"#;
        const CLI: &str = r#"printf "$1" >&2; exit "$2""#;
        let name = "pipewire_programs_are_bounded_and_their_errors_seen";
        if !has_programs(name, &[("pw-dump", DUMP), ("pw-cli", CLI)]) {
            return;
        }
        const MISS: &str =
            "remote 0: error id:2 seq:7 res:-2 (No such file or directory): no global 55";
        let dir = crate::testing::Scratch::new();
        let mixer = mixer(&dir);
        crate::testing::block_local(async {
            let dump = async |out: &str, err: &str, text: &str| {
                let done = mixer.run(&["pw-dump", out, err, text]).await;
                done.ok().map(|output| output.len())
            };
            assert_eq!(dump("100", "0", "").await, Some(100));
            assert_eq!(dump("8388608", "65536", "").await, Some(8388608));
            assert_eq!(dump("8388609", "0", "").await, None);
            assert_eq!(dump("0", "65537", "").await, None);
            assert_eq!(dump("5", "0", "some error").await, Some(5)); // only pw-cli fails this way

            let cli = async |text: &str, code: &str| mixer.run(&["pw-cli", text, code]).await;
            for fine in ["", "a warning\\n", &format!("{MISS}\\r{MISS}\\n")] {
                assert!(cli(fine, "0").await.is_ok(), "{fine}");
            }
            assert!(cli("", "1").await.is_err());
            assert!(cli("Error: no such node\\n", "0").await.is_err());
            assert!(cli(&format!("{MISS}\\nerror: x"), "0").await.is_err());

            mixer.blocking_until.set(Some(mono() + 0.2));
            let from = mono();
            mixer.run(&["pw-dump", "hang"]).await.unwrap_err();
            assert!(mono() - from < 30.0);
        });
    }

    #[cfg(target_os = "linux")]
    async fn until(what: &str, done: impl Fn() -> bool) {
        let limit = mono() + 30.0;
        while !done() {
            assert!(mono() < limit, "{what}");
            pass(0.005).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_monitor_follows_its_program_and_ends_with_it() {
        use std::io::Write;
        let monitor = format!(r#"exec cat "${PROGRAMS}/feed""#);
        let name = "the_monitor_follows_its_program_and_ends_with_it";
        if !has_programs(name, &[("pw-dump", &monitor)]) {
            return;
        }
        let feed = std::path::PathBuf::from(std::env::var_os(PROGRAMS).unwrap()).join("feed");
        nix::unistd::mkfifo(&feed, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true); // does not wait for the program to open it
        let mut pipe = options.open(&feed).unwrap();
        let dir = crate::testing::Scratch::new();
        let mixer = mixer(&dir);
        let gone = |pid: u32| move || !std::path::Path::new(&format!("/proc/{pid}")).exists();
        crate::testing::block_local(async {
            let open = || {
                let graph = mixer.open_graph();
                mixer.graph.borrow_mut().clone_from(&graph);
                graph
            };
            let graph = open().unwrap();
            let pid = graph.pid.get().unwrap();
            // a character cut between two reads
            pipe.write_all(b"[{\"id\": 1, \"type\": \"\xc3").unwrap();
            until("the first part", || !graph.text.borrow().is_empty()).await;
            assert_eq!(graph.snapshot(), None);
            pipe.write_all(b"\xa9\"}]\n").unwrap();
            until("the second part", || graph.ready.get()).await;
            let known = json!([{"id": 1, "type": "\u{e9}"}]);
            assert_eq!(graph.snapshot(), Some(read(&known)));
            assert!(Rc::ptr_eq(&graph, &open().unwrap())); // one at a time
            // what is no text ends it
            pipe.write_all(b"\xff").unwrap();
            until("the end", || !graph.alive.get()).await;
            until("the program's end", gone(pid)).await;

            // one that ended is not started again at once
            assert!(mixer.open_graph().is_none());
            mixer.graph_opened.set(Some(mono() - 31.0));
            let graph = open().unwrap();
            let pid = graph.pid.get().unwrap();
            graph.close();
            until("the closed program's end", gone(pid)).await;

            // the program ends by itself
            mixer.graph_opened.set(None);
            let graph = open().unwrap();
            pipe.write_all(b"[]").unwrap();
            until("the third program", || graph.ready.get()).await;
            drop(pipe);
            until("the end of its output", || !graph.alive.get()).await;
        });
    }

    fn playing(binary: &str) -> Value {
        json!({"type": "PipeWire:Interface:Node", "id": 5, "info": {"state": "running", "props": {
            "media.class": "Stream/Output/Audio", "application.process.binary": binary, "client.id": 3}}})
    }

    fn record() -> impl Strategy<Value = Value> {
        let gains = prop::collection::vec((0.0..=10.0, 0.0..=10.0, 0.0..=10.0), 1..5);
        let ids = any::<(u64, u64, u64)>();
        (ids, "[0-9a-f]{64}", gains, any::<(bool, bool, Option<bool>)>()).prop_map(
            |((cookie, serial, id), fingerprint, gains, (mute, last_mute, previous_mute))| {
                let (channels, last, previous): (Vec<f64>, Vec<f64>, Vec<f64>) = gains.into_iter().collect();
                let mut record = json!({"cookie": cookie, "serial": serial, "id": id, "kind": "soft", "fingerprint": fingerprint,
                       "channels": channels, "last": last, "mute": mute, "lastMute": last_mute});
                if let Some(mute) = previous_mute {
                    record["previous"] = json!(previous);
                    record["previousMute"] = json!(mute);
                }
                record
            },
        )
    }

    fn loaded(ledger: &[Value]) -> Vec<Value> {
        let records = AudioMixer::load_records(&json!(ledger));
        records.iter().map(|record| json!(record)).collect()
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn streams_next_to_damaged_objects_are_read(
            objects in prop::collection::vec(
                prop_oneof![
                    (0.0..=10.0, "\\PC{0,8}").prop_map(|(v, name)| (Some(v), stream(0, 0, &format!("Game {name}"), v))),
                    odd(stream(5000, 5000, "Odd", 1.0)).prop_map(|o| (None, o)),
                    any_json().prop_map(|o| (None, o)),
                ],
                0..8,
            ),
            pid in any::<Option<u64>>(),
        ) {
            let mut graph = vec![];
            let mut expected = vec![];
            for (i, (good, mut object)) in objects.into_iter().enumerate() {
                if let Some(volume) = good {
                    let (id, serial) = (1000 + i as u64, 2000 + i as u64);
                    object["id"] = json!(id);
                    object["info"]["props"]["object.serial"] = json!(serial.to_string());
                    expected.push((id, (42, serial), vec![volume; 2]));
                }
                graph.push(object);
            }
            prop_assert!(snapshot_of(&json!(graph), pid).is_err()); // no session to tell the streams apart by
            graph.push(json!({"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}}));
            let (cookie, nodes) = snapshot_of(&json!(graph), pid).unwrap();
            let read: Vec<_> = nodes
                .into_iter()
                .filter(|(_, n)| expected.iter().any(|e| e.1 == n.key()))
                .map(|(key, n)| (n.id, key, n.volumes))
                .collect();
            prop_assert_eq!((cookie, read), (42, expected));
        }

        #[test]
        fn the_desktop_stream_is_found_next_to_damaged_objects(
            mut objects in prop::collection::vec(prop_oneof![any_json(), odd(playing("/usr/bin/game"))], 0..6),
            at in any::<prop::sample::Index>(),
        ) {
            prop_assert!(!desktop_audio(&read(&json!(objects))));
            objects.insert(at.index(objects.len() + 1), playing("/app/bin/spotify"));
            prop_assert!(desktop_audio(&read(&json!(objects))));
        }

        #[test]
        fn the_monitor_reads_updates_cut_anywhere(
            updates in prop::collection::vec(
                prop::collection::vec(
                    (0u64..5, prop::option::of(any_json()), prop::option::of(any_json())),
                    0..4,
                ),
                0..5,
            ),
            cuts in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
        ) {
            let mut expected: Vec<(u64, Value)> = vec![];
            let mut text = String::new();
            for update in &updates {
                let mut items = vec![];
                for (id, info, junk) in update {
                    items.extend(junk.clone()); // without an id: skipped
                    let object = match info {
                        Some(info) => json!({"id": id, "type": "x", "info": info}),
                        None => json!({"id": id, "info": null}),
                    };
                    match (info, expected.iter_mut().find(|(k, _)| k == id)) {
                        (Some(_), Some(known)) => known.1 = object.clone(),
                        (Some(_), None) => expected.push((*id, object.clone())),
                        (None, _) => expected.retain(|(k, _)| k != id),
                    }
                    items.push(object);
                }
                text.push_str(&format!("{}\n", json!(items)));
            }
            let mut at: Vec<usize> = cuts.iter().map(|c| text.floor_char_boundary(c.index(text.len() + 1))).collect();
            at.extend([0, text.len()]);
            at.sort();
            let graph = unfed();
            for part in at.windows(2) {
                prop_assert_eq!(graph.feed(&text[part[0]..part[1]]), Ok(()));
            }
            let objects: Vec<Value> = expected.into_iter().map(|(_, o)| o).collect();
            prop_assert_eq!(graph.snapshot(), (!updates.is_empty()).then(|| read(&json!(objects))));
        }

        #[test]
        fn the_monitor_refuses_what_is_no_update(text in any::<String>(), value in any_json()) {
            let _ = unfed().feed(&text);
            prop_assert_eq!(unfed().feed(&value.to_string()).is_ok(), value.is_array());
        }

        #[test]
        fn saved_restores_read_back_next_to_damaged_ones(
            entries in prop::collection::vec(
                prop_oneof![
                    record().prop_map(|r| (true, r)),
                    record().prop_flat_map(odd).prop_map(|r| (false, r)),
                    any_json().prop_map(|r| (false, r)),
                ],
                0..8,
            ),
        ) {
            let good: Vec<Value> = entries.iter().filter(|(good, _)| *good).map(|(_, r)| r.clone()).collect();
            prop_assert_eq!(&loaded(&good), &good);
            let all: Vec<Value> = entries.into_iter().map(|(_, r)| r).collect();
            let read = loaded(&all);
            let mut rest = read.iter();
            prop_assert!(good.iter().all(|g| rest.any(|r| r == g)), "{:?}", read);
            prop_assert_eq!(&loaded(&read), &read);
        }

        #[test]
        fn only_plain_numbers_in_range_are_integers(any in any_json(), text in "[-+0-9 .]{0,21}", max in any::<u64>()) {
            for value in [any, json!(text)] {
                let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                if let Some(n) = integer_of(value, max) {
                    prop_assert!(n <= max && text == n.to_string());
                }
            }
            prop_assert_eq!(integer_of(json!(max), max), Some(max));
            prop_assert_eq!(integer_of(json!(max.to_string()), max), Some(max));
        }
    }

    #[test]
    fn graphs_and_ledgers_over_their_limits_are_refused() {
        let core = json!({"type": "PipeWire:Interface:Core", "id": 0, "info": {"cookie": 42}});
        assert!(snapshot_of(&json!(vec![core.clone(); 8192]), None).is_ok());
        assert!(snapshot_of(&json!(vec![core; 8193]), None).is_err());
        let eight_mib = " ".repeat(8 * 1024 * 1024);
        assert!(unfed().feed(&eight_mib).is_ok());
        assert!(unfed().feed(&format!("{eight_mib} ")).is_err());
        let record = json!({"cookie": 1, "serial": 2, "id": 3, "kind": "soft", "fingerprint": "a".repeat(64),
                            "channels": [1.0], "last": [0.5], "mute": false, "lastMute": false});
        assert_eq!(
            loaded(&vec![record.clone(); MAX_RECORDS]).len(),
            MAX_RECORDS
        );
        assert!(loaded(&vec![record; MAX_RECORDS + 1]).is_empty());
    }
}
