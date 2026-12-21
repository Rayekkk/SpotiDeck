// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! A private, bounded WebSocket client for the official Soloist API (2.x's `soloist.py`): one client belongs to one
//! child process, never to a saved or stale endpoint.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use crate::py::truthy;
use dk::Error;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;

use crate::sp::{get, mono, now_ms, sp, wall};

const MAX_MESSAGE: usize = 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const RETRIES: [f64; 6] = [0.2, 0.5, 1.0, 2.0, 4.0, 8.0];
const HEALTH_INTERVAL: f64 = 10.0;
const HEALTH_TIMEOUT: f64 = 5.0;
const COMMAND_TIMEOUT: f64 = 3.0;

/// An `asyncio.Event`.
#[derive(Default)]
pub struct Event {
    flag: Cell<bool>,
    notify: Notify,
}

impl Event {
    pub fn set(&self) {
        self.flag.set(true);
        self.notify.notify_waiters();
    }

    pub fn clear(&self) {
        self.flag.set(false);
    }

    pub async fn wait(&self) {
        let notified = self.notify.notified();
        if self.flag.get() {
            return;
        }
        notified.await;
    }
}

/// The socket broke, sent something unexpected or timed out (`SocketError`, `OSError`, `TimeoutError`...).
#[derive(Debug)]
pub struct Broken;

impl From<std::io::Error> for Broken {
    fn from(_: std::io::Error) -> Self {
        Broken
    }
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

/// The writing side of the connection, shared by commands and the health check.
pub struct LocalSocket {
    writer: Mutex<Option<OwnedWriteHalf>>,
    closed: Cell<bool>,
    closing: Notify,
}

impl LocalSocket {
    /// Connect and upgrade; the reading side is returned with it.
    pub async fn connect(port: u16) -> Result<(Rc<Self>, BufReader<OwnedReadHalf>), Broken> {
        if port == 0 {
            return Err(Broken);
        }
        let stream = tokio::time::timeout(
            secs(3.0),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        .map_err(|_| Broken)??;
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let key = crate::sp::b64std(&crate::sp::random_bytes(16));
        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        tokio::time::timeout(secs(3.0), write.write_all(request.as_bytes()))
            .await
            .map_err(|_| Broken)??;
        let response = tokio::time::timeout(secs(3.0), read_until_blank(&mut reader))
            .await
            .map_err(|_| Broken)??;
        let text = std::str::from_utf8(&response).map_err(|_| Broken)?;
        if !text.is_ascii() {
            return Err(Broken);
        }
        let lines: Vec<&str> = text.split("\r\n").collect();
        let mut headers: Vec<(String, String)> = vec![];
        for line in &lines[1..] {
            if line.is_empty() {
                continue;
            }
            let (name, value) = line.split_once(':').ok_or(Broken)?;
            let name = crate::py::strip(name).to_lowercase();
            if headers.iter().any(|(n, _)| *n == name) {
                return Err(Broken); // a duplicate upgrade header
            }
            headers.push((name, crate::py::strip(value).to_owned()));
        }
        let header = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        use sha1::Digest;
        let expected = crate::sp::b64std(&sha1::Sha1::digest(format!("{key}{WS_GUID}").as_bytes()));
        let status: Vec<&str> = lines[0].split_whitespace().take(2).collect();
        let connection_upgrade = header("connection")
            .unwrap_or("")
            .split(',')
            .any(|p| crate::py::strip(p).to_lowercase() == "upgrade");
        if status != ["HTTP/1.1", "101"]
            || header("upgrade").unwrap_or("").to_lowercase() != "websocket"
            || !connection_upgrade
            || header("sec-websocket-accept") != Some(expected.as_str())
            || header("sec-websocket-extensions").is_some()
        {
            return Err(Broken);
        }
        let socket = Rc::new(Self {
            writer: Mutex::new(Some(write)),
            closed: Cell::new(false),
            closing: Notify::new(),
        });
        Ok((socket, reader))
    }

    async fn frame(&self, opcode: u8, payload: &[u8]) -> Result<(), Broken> {
        if payload.len() > MAX_MESSAGE {
            return Err(Broken);
        }
        let mask = crate::sp::random_bytes(4);
        let size = payload.len();
        let mut data = vec![0x80 | opcode];
        if size < 126 {
            data.push(0x80 | size as u8);
        } else if size < 65536 {
            data.push(0xFE);
            data.extend_from_slice(&(size as u16).to_be_bytes());
        } else {
            data.push(0xFF);
            data.extend_from_slice(&(size as u64).to_be_bytes());
        }
        data.extend_from_slice(&mask);
        data.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        let mut writer = self.writer.lock().await;
        let Some(stream) = writer.as_mut().filter(|_| !self.closed.get()) else {
            return Err(Broken);
        };
        tokio::time::timeout(secs(3.0), stream.write_all(&data))
            .await
            .map_err(|_| Broken)??;
        Ok(())
    }

    /// `send(payload)`: compact JSON, non-ASCII escaped, as `json.dumps(separators=(",", ":"))`.
    pub async fn send(&self, payload: &Value) -> Result<(), Broken> {
        let text = compact_ascii(payload);
        self.frame(1, text.as_bytes()).await
    }

    /// The next JSON object from the server; pings are answered, pongs skipped.
    async fn receive(&self, reader: &mut BufReader<OwnedReadHalf>) -> Result<Value, Broken> {
        let mut fragments: Vec<u8> = vec![];
        let mut started = false;
        loop {
            let mut head = [0u8; 2];
            reader.read_exact(&mut head).await?;
            let (first, second) = (head[0], head[1]);
            let (opcode, last) = (first & 15, first & 128 != 0);
            if first & 0x70 != 0 || second & 128 != 0 {
                return Err(Broken);
            }
            let mut length = u64::from(second & 127);
            if length == 126 {
                let mut b = [0u8; 2];
                reader.read_exact(&mut b).await?;
                length = u64::from(u16::from_be_bytes(b));
            } else if length == 127 {
                let mut b = [0u8; 8];
                reader.read_exact(&mut b).await?;
                length = u64::from_be_bytes(b);
            }
            if length > MAX_MESSAGE as u64 || fragments.len() as u64 + length > MAX_MESSAGE as u64 {
                return Err(Broken);
            }
            if opcode >= 8 && (!last || length > 125) {
                return Err(Broken);
            }
            let mut payload = vec![0u8; length as usize];
            reader.read_exact(&mut payload).await?;
            match opcode {
                8 => return Err(Broken),
                9 => {
                    self.frame(10, &payload).await?;
                    continue;
                }
                10 => continue,
                1 if !started => started = true,
                0 if started => {}
                _ => return Err(Broken),
            }
            fragments.extend_from_slice(&payload);
            if last {
                let text = std::str::from_utf8(&fragments).map_err(|_| Broken)?;
                let constant = |_: &str| Err(Error::new("ValueError", "constant"));
                let options = crate::py::json::Options {
                    constant: Some(&constant),
                    pairs: None,
                    max_depth: crate::py::json::SHALLOW_DEPTH,
                };
                let value = crate::py::json::loads_with(text, &options).map_err(|_| Broken)?;
                if !value.is_object() {
                    return Err(Broken);
                }
                return Ok(value);
            }
        }
    }

    /// Close the connection: a read in progress ends, later writes fail.
    pub async fn close(&self) {
        self.close_now();
        if let Ok(mut writer) = tokio::time::timeout(secs(1.0), self.writer.lock()).await
            && let Some(mut stream) = writer.take()
        {
            let _ = tokio::time::timeout(secs(1.0), stream.shutdown()).await;
        }
    }

    /// `writer.close()` without awaiting.
    pub fn close_now(&self) {
        self.closed.set(true);
        self.closing.notify_waiters();
        if let Ok(mut writer) = self.writer.try_lock() {
            writer.take();
        }
    }

    async fn closed(&self) {
        let notified = self.closing.notified();
        if self.closed.get() {
            return;
        }
        notified.await;
    }
}

async fn read_until_blank(reader: &mut BufReader<OwnedReadHalf>) -> Result<Vec<u8>, Broken> {
    let mut data = vec![];
    loop {
        let byte = reader.read_u8().await?;
        data.push(byte);
        if data.ends_with(b"\r\n\r\n") {
            return Ok(data);
        }
        if data.len() > 16384 + 4 {
            return Err(Broken);
        }
    }
}

/// `json.dumps(value, separators=(",", ":"))`: non-ASCII as `\uXXXX`.
pub fn compact_ascii(value: &Value) -> String {
    let mut out = String::new();
    write_compact(&mut out, value);
    out
}

fn write_compact(out: &mut String, value: &Value) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&crate::spotify::dumps_ascii(&Value::String(k.clone())));
                out.push(':');
                write_compact(out, v);
            }
            out.push('}');
        }
        other => out.push_str(&crate::spotify::dumps_ascii(other)),
    }
}

/// `number(value, fallback)`: a finite int or float.
pub fn number(value: &Value, fallback: f64) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(fallback),
        _ => fallback,
    }
}

type Reply = oneshot::Sender<Result<Value, Error>>;

pub struct SoloistClient {
    endpoint: Box<dyn Fn() -> Option<u16>>,
    alive: Box<dyn Fn() -> bool>,
    socket: RefCell<Option<Rc<LocalSocket>>>,
    pub connected: Cell<bool>,
    pub logged_in: Cell<bool>,
    pub active: Cell<bool>,
    pub device_name: RefCell<String>,
    pub state: RefCell<Option<Map<String, Value>>>,
    pub queue: RefCell<Option<Value>>,
    revision: Cell<i64>,
    updated: Cell<i64>,
    last_event: Cell<f64>,
    pending: RefCell<Option<(String, Reply)>>,
    state_changed: Event,
    command_lock: Mutex<()>,
    task: RefCell<Option<JoinHandle<()>>>,
    health: RefCell<Option<JoinHandle<()>>>,
    pub closed: Cell<bool>,
    pub on_login: RefCell<Option<Box<dyn Fn()>>>,
}

impl SoloistClient {
    pub fn new(endpoint: Box<dyn Fn() -> Option<u16>>, alive: Box<dyn Fn() -> bool>) -> Rc<Self> {
        Rc::new(Self {
            endpoint,
            alive,
            socket: RefCell::new(None),
            connected: Cell::new(false),
            logged_in: Cell::new(false),
            active: Cell::new(false),
            device_name: RefCell::new("SpotiDeck".into()),
            state: RefCell::new(None),
            queue: RefCell::new(None),
            revision: Cell::new(0),
            updated: Cell::new(0),
            last_event: Cell::new(0.0),
            pending: RefCell::new(None),
            state_changed: Event::default(),
            command_lock: Mutex::new(()),
            task: RefCell::new(None),
            health: RefCell::new(None),
            closed: Cell::new(false),
            on_login: RefCell::new(None),
        })
    }

    pub fn start(self: &Rc<Self>) {
        let this = self.clone();
        *self.task.borrow_mut() = Some(tokio::task::spawn_local(async move { this.run().await }));
    }

    /// The connection task is running (`task and not task.done()`), or None without one.
    pub fn task_running(&self) -> Option<bool> {
        self.task.borrow().as_ref().map(|t| !t.is_finished())
    }

    /// The player's state as the panel reads it, or None when it is not known (or is stale after a suspend).
    pub fn snapshot(&self) -> Option<Value> {
        if !self.connected.get() || !self.logged_in.get() || self.state.borrow().is_none() {
            return None;
        }
        let now = wall() * 1000.0;
        let updated = self.updated.get();
        let stale = 2.0 * (HEALTH_INTERVAL + HEALTH_TIMEOUT);
        if updated != 0 && now - updated as f64 > stale.max(30.0) * 1000.0 {
            // Monotonic timers can pause during a suspend: never show the state from before it as live.
            self.connected.set(false);
            self.active.set(false);
            if let Some(socket) = self.socket.borrow().as_ref() {
                socket.close_now();
            }
            return None;
        }
        let mut result = self.state.borrow().clone().expect("checked above");
        let position = result.get("position").cloned().unwrap_or(Value::Null);
        let position = crate::sp::or_empty(&position).cloned().unwrap_or_default();
        let mut progress = number(position.get("position_ms").unwrap_or(&Value::Null), 0.0);
        let playing = result.get("status") == Some(&json!("playing"));
        if playing {
            let since = number(position.get("timestamp_ms").unwrap_or(&Value::Null), now);
            let speed = number(position.get("speed").unwrap_or(&Value::Null), 1.0);
            progress += (now - since).max(0.0) * speed.max(0.0);
        }
        let item = result.get("item").cloned().unwrap_or(Value::Null);
        let decorations = crate::sp::oget(&item, "decorations")
            .ok()
            .cloned()
            .unwrap_or(Value::Null);
        let playback = crate::sp::oget(&decorations, "playback")
            .ok()
            .cloned()
            .unwrap_or(Value::Null);
        let duration = number(
            crate::sp::oget(&playback, "duration_ms").unwrap_or(&Value::Null),
            0.0,
        );
        let shown = if duration != 0.0 {
            duration.min(progress)
        } else {
            progress
        };
        let speed = match playing {
            true => num(
                number(position.get("speed").unwrap_or(&Value::Null), 1.0),
                position.get("speed"),
            ),
            false => json!(0),
        };
        result.insert(
            "position".into(),
            json!({"position_ms": shown.max(0.0) as i64, "timestamp_ms": now as i64, "speed": speed}),
        );
        result.insert("is_active".into(), self.active.get().into());
        result.insert(
            "device_name".into(),
            self.device_name.borrow().clone().into(),
        );
        result.insert("received_at".into(), self.updated.get().into());
        result.insert("revision".into(), self.revision.get().into());
        Some(Value::Object(result))
    }

    pub fn event(&self, event: &Value) {
        let kind = get(event, "type").as_str().unwrap_or("").to_owned();
        self.last_event.set(mono());
        if kind == "command_result" || kind == "error" {
            let matches = self.pending.borrow().as_ref().is_some_and(|(command, _)| {
                kind == "error" || get(event, "command") == command.as_str()
            });
            if matches && let Some((_, reply)) = self.pending.borrow_mut().take() {
                let _ = reply.send(match kind.as_str() {
                    "error" => Err(sp(
                        "The local player rejected this command. Refresh playback and retry.",
                        "player",
                    )),
                    _ => Ok(json!({"accepted": true})),
                });
            }
            return;
        }
        match kind.as_str() {
            "auth_state" => {
                self.logged_in.set(get(event, "logged_in") == &json!(true));
                self.active
                    .set(self.logged_in.get() && get(event, "is_active") == &json!(true));
                let name = get(event, "device_name");
                *self.device_name.borrow_mut() = match truthy(name) {
                    true => crate::py::str_of_marked(name),
                    false => "SpotiDeck".into(),
                };
                if !self.logged_in.get() {
                    *self.state.borrow_mut() = None;
                    *self.queue.borrow_mut() = None;
                } else if let Some(on_login) = self.on_login.borrow().as_ref() {
                    on_login();
                }
            }
            "playback_state" => {
                let mut state = Map::new();
                for key in [
                    "status",
                    "item",
                    "context",
                    "position",
                    "volume",
                    "options",
                    "available_actions",
                ] {
                    if let Some(value) = event.get(key) {
                        state.insert(key.into(), value.clone());
                    }
                }
                *self.state.borrow_mut() = Some(state);
                self.active
                    .set(self.logged_in.get() && get(event, "is_active") == &json!(true));
            }
            "device_changed" => {
                self.active
                    .set(self.logged_in.get() && get(event, "is_active") == &json!(true));
                let name = get(event, "device_name");
                if truthy(name) {
                    *self.device_name.borrow_mut() = crate::py::str_of_marked(name);
                }
            }
            "queue_changed" => {
                *self.queue.borrow_mut() = Some(json!({
                    "upcoming": event.get("upcoming").cloned().unwrap_or(json!([]))}));
            }
            _ if self.state.borrow().is_some() => {
                if kind == "playback_changed" {
                    let snapshot = self.snapshot();
                    let position = match &snapshot {
                        Some(s) => s.get("position").cloned(),
                        None => self
                            .state
                            .borrow()
                            .as_ref()
                            .and_then(|s| s.get("position").cloned()),
                    }
                    .filter(truthy)
                    .unwrap_or_else(|| json!({"position_ms": 0, "timestamp_ms": now_ms()}));
                    let status = event.get("status").cloned().unwrap_or(json!("idle"));
                    let speed = if get(event, "status") == "playing" {
                        1
                    } else {
                        0
                    };
                    if let Some(state) = self.state.borrow_mut().as_mut() {
                        let mut position = position;
                        if let Some(p) = position.as_object_mut() {
                            p.insert("speed".into(), speed.into());
                        }
                        state.insert("position".into(), position);
                        state.insert("status".into(), status);
                    }
                } else {
                    let key = match kind.as_str() {
                        "track_changed" => Some("item"),
                        "context_changed" => Some("context"),
                        "volume_changed" => Some("volume"),
                        "options_changed" => Some("options"),
                        "position_sync" => Some("position"),
                        _ => None,
                    };
                    if let Some(key) = key
                        && let Some(value) = event.get(key)
                        && let Some(state) = self.state.borrow_mut().as_mut()
                    {
                        state.insert(key.into(), value.clone());
                        if kind == "track_changed" {
                            let playing = state.get("status") == Some(&json!("playing"));
                            state.insert(
                                "position".into(),
                                json!({"position_ms": 0, "timestamp_ms": now_ms(), "speed": if playing { 1 } else { 0 }}),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        self.revision.set(self.revision.get() + 1);
        self.updated.set(now_ms());
        self.state_changed.set();
    }

    /// Show a seek Soloist has confirmed at once; its own position_sync event follows and replaces it.
    pub fn accept_seek(&self, position_ms: i64) {
        let mut state = self.state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        let position = state.get("position").cloned().unwrap_or(Value::Null);
        let speed = crate::sp::oget(&position, "speed")
            .ok()
            .cloned()
            .unwrap_or(Value::Null);
        let speed = num(number(&speed, 0.0), Some(&speed));
        state.insert(
            "position".into(),
            json!({"position_ms": position_ms, "timestamp_ms": now_ms(), "speed": speed}),
        );
        self.revision.set(self.revision.get() + 1);
    }

    fn unavailable() -> Error {
        sp(
            "The local player is not the active playback device.",
            "local_unavailable",
        )
    }

    fn cancelled() -> Error {
        sp("Local device selection was cancelled.", "local_cancelled")
    }

    /// Send one command and wait for its result.
    pub async fn request(
        self: &Rc<Self>,
        command: &str,
        fields: Map<String, Value>,
        allow_inactive: bool,
        allowed: Option<&dyn Fn() -> bool>,
    ) -> Result<Value, Error> {
        let _lock = self.command_lock.lock().await;
        if allow_inactive && command != "activate" {
            return Err(sp(
                "Only device activation may target an inactive local player.",
                "invalid",
            ));
        }
        if self.state.borrow().is_some() {
            self.snapshot(); // a stale state after a suspend is refused at once
        }
        let socket = self.socket.borrow().clone();
        let Some(socket) = socket.filter(|_| {
            self.connected.get() && self.logged_in.get() && (self.active.get() || allow_inactive)
        }) else {
            return Err(Self::unavailable());
        };
        if allowed.is_some_and(|allowed| !allowed()) {
            return Err(Self::cancelled());
        }
        let (reply, answer) = oneshot::channel();
        *self.pending.borrow_mut() = Some((command.to_owned(), reply));
        // A caller that goes away (a cancelled task) closes the socket, so a late acknowledgement is never read as
        // the answer to another command.
        let guard = Uncertain {
            client: self.clone(),
            socket: socket.clone(),
            armed: Cell::new(true),
        };
        let mut message = Map::new();
        message.insert("type".into(), "command".into());
        message.insert("command".into(), command.into());
        message.extend(fields);
        let sent = socket.send(&Value::Object(message)).await;
        let result = match sent {
            Ok(()) => match tokio::time::timeout(secs(COMMAND_TIMEOUT), answer).await {
                Ok(Ok(result)) => Some(result),
                Ok(Err(_)) => Some(Err(uncertain_interrupted())),
                Err(_) => None,
            },
            Err(Broken) => None,
        };
        guard.armed.set(false);
        *self.pending.borrow_mut() = None;
        match result {
            Some(result) => result,
            None => {
                socket.close().await;
                self.connected.set(false);
                self.active.set(false);
                Err(sp(
                    "The local command could not be confirmed. Playback will reconnect; please check its state.",
                    "local_uncertain",
                ))
            }
        }
    }

    /// Select the owned receiver without requesting playback; confirm real state.
    pub async fn activate(self: &Rc<Self>, allowed: &dyn Fn() -> bool) -> Result<Value, Error> {
        if !allowed() {
            return Err(Self::cancelled());
        }
        if self
            .snapshot()
            .is_some_and(|s| s["is_active"] == json!(true))
        {
            return Ok(json!({"accepted": true, "active": true}));
        }
        self.request("activate", Map::new(), true, Some(allowed))
            .await?;
        let socket = self.socket.borrow().clone();
        if let Some(socket) = socket.filter(|_| self.connected.get()) {
            let confirmed = async {
                // Query commands report state only; neither query starts music.
                socket
                    .send(&json!({"type": "command", "command": "get_auth_state"}))
                    .await?;
                socket
                    .send(&json!({"type": "command", "command": "get_state"}))
                    .await?;
                let deadline = mono() + COMMAND_TIMEOUT;
                while self.connected.get() && self.logged_in.get() && !self.closed.get() {
                    self.state_changed.clear();
                    if self
                        .snapshot()
                        .is_some_and(|s| s["is_active"] == json!(true))
                    {
                        return Ok(true);
                    }
                    let remaining = deadline - mono();
                    if remaining <= 0.0 {
                        break;
                    }
                    if tokio::time::timeout(secs(remaining), self.state_changed.wait())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok::<bool, Broken>(false)
            };
            if let Ok(true) = confirmed.await {
                return Ok(json!({"accepted": true, "active": true}));
            }
        }
        Err(sp(
            "Spotify accepted device selection but has not confirmed it yet. Check the playback device before retrying.",
            "local_uncertain",
        ))
    }

    async fn health(self: Rc<Self>, socket: Rc<LocalSocket>) {
        let _ = self.health_loop(&socket).await;
        socket.close().await;
    }

    async fn health_loop(&self, socket: &Rc<LocalSocket>) -> Result<(), Broken> {
        let (mut previous_wall, mut previous_mono) = (wall(), mono());
        let current = |c: &Self| {
            c.socket
                .borrow()
                .as_ref()
                .is_some_and(|s| Rc::ptr_eq(s, socket))
        };
        while current(self) && !self.closed.get() {
            tokio::time::sleep(secs(HEALTH_INTERVAL)).await;
            let (now_wall, now_mono) = (wall(), mono());
            if now_wall - previous_wall > HEALTH_INTERVAL + 20.0
                || ((now_wall - previous_wall) - (now_mono - previous_mono)).abs() > 20.0
            {
                socket.close().await;
                return Ok(());
            }
            (previous_wall, previous_mono) = (now_wall, now_mono);
            // A round trip catches a stale socket even when nothing plays.
            if self.pending.borrow().is_some() {
                continue;
            }
            let sent = mono();
            socket
                .send(&json!({"type": "command", "command": "get_auth_state"}))
                .await?;
            if self.logged_in.get() {
                socket
                    .send(&json!({"type": "command", "command": "get_state"}))
                    .await?;
            }
            tokio::time::sleep(secs(HEALTH_TIMEOUT)).await;
            if self.last_event.get() < sent {
                socket.close().await;
                return Ok(());
            }
            (previous_wall, previous_mono) = (wall(), mono());
        }
        Ok(())
    }

    async fn run(self: Rc<Self>) {
        let mut failures = 0;
        while !self.closed.get() && (self.alive)() && failures < RETRIES.len() {
            let began = mono();
            let this = self.clone();
            // In its own task: a panic (a bug) ends the connection like Python's unexpected error, after the cleanup.
            let attempt = crate::service::caught(async move { this.connection().await }).await;
            self.disconnected();
            match attempt {
                Ok(Ok(Stop::Return)) | Err(_) => return,
                Ok(Ok(Stop::Retry)) => {}
                Ok(Err(Broken)) => {}
            }
            if self.closed.get() || !(self.alive)() {
                return;
            }
            if mono() - began > 30.0 {
                failures = 0;
            }
            tokio::time::sleep(secs(RETRIES[failures])).await;
            failures += 1;
        }
    }

    async fn connection(self: Rc<Self>) -> Result<Stop, Broken> {
        let port = (self.endpoint)().ok_or(Broken)?; // waiting for the local API
        let (socket, mut reader) = LocalSocket::connect(port).await?;
        *self.socket.borrow_mut() = Some(socket.clone());
        if self.closed.get() || !(self.alive)() {
            return Ok(Stop::Return);
        }
        self.connected.set(true);
        let health = tokio::task::spawn_local(self.clone().health(socket.clone()));
        *self.health.borrow_mut() = Some(health);
        while !self.closed.get() && (self.alive)() {
            let event = tokio::select! {
                event = socket.receive(&mut reader) => event?,
                () = socket.closed() => return Err(Broken),
            };
            let was_logged_in = self.logged_in.get();
            self.event(&event);
            if get(&event, "type") == "auth_state" && self.logged_in.get() && !was_logged_in {
                socket
                    .send(&json!({"type": "command", "command": "get_queue", "limit": 50}))
                    .await?;
            }
        }
        Ok(Stop::Retry)
    }

    /// The `finally` of a connection: nothing of it stays.
    fn disconnected(&self) {
        self.connected.set(false);
        self.logged_in.set(false);
        self.active.set(false);
        *self.state.borrow_mut() = None;
        *self.queue.borrow_mut() = None;
        self.state_changed.set();
        if let Some((_, reply)) = self.pending.borrow_mut().take() {
            let _ = reply.send(Err(uncertain_interrupted()));
        }
        if let Some(health) = self.health.borrow_mut().take() {
            health.abort();
        }
        if let Some(socket) = self.socket.borrow_mut().take() {
            socket.close_now();
        }
    }

    pub async fn close(&self) {
        self.closed.set(true);
        self.connected.set(false);
        self.active.set(false);
        self.state_changed.set();
        let socket = self.socket.borrow().clone();
        if let Some(socket) = socket {
            socket.close().await;
        }
        let task = self.task.borrow_mut().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.disconnected();
    }

    /// `close()` without awaiting, for the unload.
    pub fn abandon(&self) {
        self.closed.set(true);
        self.connected.set(false);
        self.active.set(false);
        if let Some(socket) = self.socket.borrow().as_ref() {
            socket.close_now();
        }
        if let Some(task) = self.task.borrow_mut().take() {
            task.abort();
        }
        if let Some(health) = self.health.borrow_mut().take() {
            health.abort();
        }
    }
}

enum Stop {
    Return,
    Retry,
}

fn uncertain_interrupted() -> Error {
    sp(
        "The local connection was interrupted. Check playback before retrying.",
        "local_uncertain",
    )
}

/// Closes the socket when a command's caller goes away before its answer.
struct Uncertain {
    client: Rc<SoloistClient>,
    socket: Rc<LocalSocket>,
    armed: Cell<bool>,
}

impl Drop for Uncertain {
    fn drop(&mut self) {
        if self.armed.get() {
            self.socket.close_now();
            self.client.connected.set(false);
            self.client.active.set(false);
            self.client.pending.borrow_mut().take();
        }
    }
}

/// A number as Python keeps it: an int stays an int (`number()` returns the value itself).
fn num(f: f64, original: Option<&Value>) -> Value {
    match original {
        Some(Value::Number(n)) if n.as_f64() == Some(f) => Value::Number(n.clone()),
        _ if f.fract() == 0.0 && f.abs() < 1e15 && original.is_none_or(|v| !v.is_f64()) => {
            json!(f as i64)
        }
        _ => crate::sp::num_f(f),
    }
}

/// One request for Soloist: its operation and fields.
pub type Message = (&'static str, Map<String, Value>);

/// Validate controls before anything is sent to the player: the messages for a panel command.
pub fn command_messages(command: &str, value: &Value) -> Result<Vec<Message>, Error> {
    let one = |name: &'static str, fields: Value| {
        Ok(vec![(
            name,
            fields.as_object().cloned().unwrap_or_default(),
        )])
    };
    match command {
        "pause" => return one("pause", json!({})),
        "next" => return one("skip_next", json!({})),
        "previous" => return one("skip_prev", json!({})),
        "play" => {
            let uri = match value {
                Value::Object(map) => map.get("uri").cloned().unwrap_or(Value::Null),
                other => other.clone(),
            };
            if uri.is_null() {
                return one("play", json!({}));
            }
            if let Value::Object(map) = value
                && map.keys().any(|k| k != "uri")
            {
                return Err(sp(
                    "Context playback requires the Spotify Web API.",
                    "local_unavailable",
                ));
            }
            if let Some(s) = uri.as_str()
                && crate::media::uri_value(&uri, &["track", "episode", "album", "playlist"]).is_ok()
            {
                return one("play", json!({"uri": s}));
            }
        }
        "queue" => {
            if crate::media::uri_value(value, &["track"]).is_ok() {
                return one("add_to_queue", json!({"uri": value}));
            }
            if crate::media::uri_value(value, &["episode"]).is_ok() {
                return Err(sp(
                    "Episode queue changes require the Spotify Web API.",
                    "local_unavailable",
                ));
            }
        }
        "seek" | "volume" => {
            let top = if command == "volume" {
                100.0
            } else {
                f64::from(i32::MAX)
            };
            if let Some(n) = value.as_f64().filter(|_| value.is_number())
                && n.is_finite()
                && (0.0..=top).contains(&n)
            {
                let v = crate::sp::trunc(value);
                return match command {
                    "volume" => one("set_volume", json!({"volume": v})),
                    _ => one("seek", json!({"position_ms": v})),
                };
            }
        }
        "shuffle" => {
            if let Value::Bool(b) = value {
                return one("set_shuffle", json!({"enabled": b}));
            }
        }
        "repeat" => match value.as_str() {
            Some("track") => {
                return Ok(vec![
                    (
                        "set_repeat_context",
                        json!({"enabled": false})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    ),
                    (
                        "set_repeat_track",
                        json!({"enabled": true})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    ),
                ]);
            }
            Some(v @ ("off" | "context")) => {
                return Ok(vec![
                    (
                        "set_repeat_track",
                        json!({"enabled": false})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    ),
                    (
                        "set_repeat_context",
                        json!({"enabled": v == "context"})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    ),
                ]);
            }
            _ => {}
        },
        _ => {}
    }
    Err(sp("Invalid local playback command.", "invalid"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sp::tests::{any_json, few, generated, odd};
    use proptest::prelude::*;
    use proptest::sample::Index;

    /// Soloist's local API for a test: signed in, playing at volume 55.
    pub struct Server {
        pub port: u16,
        /// The commands it got (without the status queries).
        pub commands: RefCell<Vec<Value>>,
        /// Hang up on a command instead of confirming it.
        pub hang_up: Cell<bool>,
        pub connections: Cell<u32>,
    }

    pub const TRACK: &str = "spotify:track:0123456789abcdefABCDEF";

    fn hello(active: bool) -> Vec<Value> {
        vec![
            json!({"type": "auth_state", "logged_in": true, "is_active": active, "device_name": "SpotiDeck"}),
            json!({"type": "playback_state", "is_active": active, "status": "playing", "volume": 55,
                   "item": {"uri": TRACK, "entity_type": "track",
                            "decorations": {"playback": {"duration_ms": 90000}}},
                   "position": {"position_ms": 20000, "timestamp_ms": now_ms(), "speed": 1}}),
        ]
    }

    fn text_frame(value: &Value) -> Vec<u8> {
        let text = value.to_string();
        let size = (text.len() as u16).to_be_bytes();
        [&[0x81, 126, size[0], size[1]], text.as_bytes()].concat()
    }

    async fn read_request(stream: &mut BufReader<tokio::net::TcpStream>) -> String {
        let mut request = vec![];
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        String::from_utf8(request).unwrap()
    }

    /// Accept one connection and upgrade it; a `salt` spoils the proof that the server knows the client's key.
    async fn upgraded(
        listener: &tokio::net::TcpListener,
        salt: &str,
    ) -> BufReader<tokio::net::TcpStream> {
        use sha1::Digest;
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let request = read_request(&mut stream).await;
        let key = request.split("Sec-WebSocket-Key: ").nth(1).unwrap();
        let key = key.split("\r\n").next().unwrap();
        let hash = sha1::Sha1::digest(format!("{key}{WS_GUID}{salt}").as_bytes());
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Accept: {}\r\n\r\n",
            crate::sp::b64std(&hash)
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream
    }

    impl Server {
        pub async fn start(active: bool) -> Rc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let server = Rc::new(Self {
                port: listener.local_addr().unwrap().port(),
                commands: RefCell::new(vec![]),
                hang_up: Cell::new(false),
                connections: Cell::new(0),
            });
            let this = server.clone();
            tokio::task::spawn_local(async move {
                loop {
                    let stream = upgraded(&listener, "").await;
                    this.connections.set(this.connections.get() + 1);
                    let _ = this.talk(stream, active).await;
                }
            });
            server
        }

        async fn talk(
            &self,
            mut stream: BufReader<tokio::net::TcpStream>,
            active: bool,
        ) -> std::io::Result<()> {
            for event in hello(active) {
                stream.write_all(&text_frame(&event)).await?;
            }
            loop {
                let mut head = [0u8; 6]; // the client's messages are short here, and always masked
                stream.read_exact(&mut head).await?;
                assert!(head[0] == 0x81 && (129..254).contains(&head[1]));
                let mut body = vec![0u8; usize::from(head[1] & 127)];
                stream.read_exact(&mut body).await?;
                for (i, byte) in body.iter_mut().enumerate() {
                    *byte ^= head[2 + i % 4];
                }
                let message: Value = serde_json::from_slice(&body).unwrap();
                let command = message["command"].clone();
                if command.as_str().unwrap().starts_with("get_") {
                    continue;
                }
                self.commands.borrow_mut().push(message);
                if self.hang_up.get() {
                    return Ok(());
                }
                let result = json!({"type": "command_result", "command": command});
                stream.write_all(&text_frame(&result)).await?;
                if command == "activate" {
                    for event in hello(true) {
                        stream.write_all(&text_frame(&event)).await?;
                    }
                }
            }
        }
    }

    /// Connected to `server`, with its first state read.
    pub async fn client(server: &Server) -> Rc<SoloistClient> {
        let port = server.port;
        let client = SoloistClient::new(Box::new(move || Some(port)), Box::new(|| true));
        client.start();
        ready(&client).await;
        client
    }

    async fn ready(client: &SoloistClient) {
        for _ in 0..500 {
            if client.snapshot().is_some() {
                return;
            }
            tokio::time::sleep(secs(0.01)).await;
        }
        panic!("no state from the local player");
    }

    #[test]
    fn commands_are_checked_before_sending() {
        let names = |c: &str, v: Value| {
            command_messages(c, &v)
                .map(|m| {
                    m.iter()
                        .map(|(n, f)| format!("{n}{}", Value::Object(f.clone())))
                        .collect::<Vec<_>>()
                })
                .map_err(|e| crate::sp::code(&e).to_owned())
        };
        assert_eq!(names("pause", json!(null)), Ok(vec!["pause{}".into()]));
        assert_eq!(
            names("volume", json!(55.9)),
            Ok(vec![r#"set_volume{"volume":55}"#.into()])
        );
        assert_eq!(names("volume", json!(true)), Err("invalid".into()));
        assert_eq!(names("volume", json!(101)), Err("invalid".into()));
        assert_eq!(
            names("repeat", json!("track")),
            Ok(vec![
                r#"set_repeat_context{"enabled":false}"#.into(),
                r#"set_repeat_track{"enabled":true}"#.into()
            ])
        );
        assert_eq!(
            names("play", json!({"uri": "x", "position": 1})),
            Err("local_unavailable".into())
        );
        assert_eq!(names("play", json!("x")), Err("invalid".into()));
        assert_eq!(
            names("queue", json!("spotify:episode:0123456789abcdefABCDEF")),
            Err("local_unavailable".into())
        );
        assert_eq!(
            compact_ascii(&json!({"a": [1, "ć"]})),
            r#"{"a":[1,"\u0107"]}"#
        );
    }

    #[test]
    fn a_confirmed_command_does_not_invent_a_state() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let client = client(&server).await;
            let paused = client.request("pause", Map::new(), false, None).await;
            paused.unwrap();
            assert_eq!(client.snapshot().unwrap()["status"], json!("playing"));
            client.event(&json!({"type": "playback_changed", "status": "paused"}));
            let state = client.snapshot().unwrap();
            assert_eq!(state["status"], json!("paused"));
            assert!(state["position"]["position_ms"].as_i64().unwrap() >= 20000);
            client.event(&json!({"type": "auth_state", "logged_in": false}));
            assert!(client.snapshot().is_none());
            client.close().await;
        });
    }

    #[test]
    fn an_unconfirmed_command_is_reported_and_never_sent_again() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let client = client(&server).await;
            server.hang_up.set(true);
            let e = client.request("skip_next", Map::new(), false, None).await;
            assert_eq!(crate::sp::code(&e.unwrap_err()), "local_uncertain");
            server.hang_up.set(false);
            while server.connections.get() < 2 {
                tokio::time::sleep(secs(0.01)).await;
            }
            ready(&client).await;
            assert_eq!(server.commands.borrow().len(), 1);
            client.close().await;
        });
    }

    #[test]
    fn a_player_that_is_not_the_active_device_gets_no_command() {
        crate::testing::block_local(async {
            let server = Server::start(false).await;
            let client = client(&server).await;
            let e = client.request("pause", Map::new(), false, None).await;
            assert_eq!(crate::sp::code(&e.unwrap_err()), "local_unavailable");
            assert!(server.commands.borrow().is_empty());
            client.close().await;
        });
    }

    /// What the client reads from these bytes, sent after a good upgrade.
    fn received(bytes: &[u8]) -> Option<Value> {
        received_until(bytes, false)
    }

    /// The same, with the connection closed after them when `ended`.
    fn received_until(bytes: &[u8], ended: bool) -> Option<Value> {
        crate::testing::block_local(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let serve = async {
                let mut stream = upgraded(&listener, "").await;
                stream.write_all(bytes).await.unwrap();
                if ended {
                    stream.shutdown().await.unwrap();
                }
                stream
            };
            let (_stream, connected) = tokio::join!(serve, LocalSocket::connect(port));
            let (socket, mut reader) = connected.ok().unwrap();
            let read = tokio::time::timeout(secs(2.0), socket.receive(&mut reader));
            read.await.expect("still waits for more").ok()
        })
    }

    #[test]
    fn frames_are_read_whole_or_refused() {
        let in_two = [b"\x01\x05{\"a\":".as_slice(), b"\x89\x01p", b"\x80\x021}"].concat();
        assert_eq!(received(&in_two), Some(json!({"a": 1}))); // with a ping in between
        for bad in [
            b"\x81\x80\0\0\0\0".as_slice(), // masked by the server
            b"\xc1\x02{}",                  // a reserved bit
            b"\x82\x02{}",                  // binary
            b"\x80\x02{}",                  // the end of a message that never began
            b"\x81\x7f\0\0\0\0\x7f\0\0\0",  // 2 GB: refused before its body
            b"\x81\x7f\xff\xff\xff\xff\xff\xff\xff\xff",
            b"\x81\x02[]",       // not an object
            b"\x81\x02\xff\xfe", // not UTF-8
            b"\x88\x00",         // closed
        ] {
            assert_eq!(received(bad), None, "{bad:x?}");
        }
    }

    #[test]
    fn a_server_that_does_not_know_the_key_is_refused() {
        crate::testing::block_local(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (_stream, connected) =
                tokio::join!(upgraded(&listener, "x"), LocalSocket::connect(port));
            assert!(connected.is_err());
        });
    }

    /// One frame of the server; `wide` writes its length in more bytes than it needs.
    fn server_frame(first: u8, payload: &[u8], wide: bool) -> Vec<u8> {
        let size = payload.len();
        let mut frame = vec![first];
        if wide {
            frame.push(127);
            frame.extend((size as u64).to_be_bytes());
        } else if size < 126 {
            frame.push(size as u8);
        } else {
            frame.push(126);
            frame.extend((size as u16).to_be_bytes());
        }
        [frame, payload.to_vec()].concat()
    }

    fn events() -> impl Strategy<Value = Value> {
        let state = hello(true).remove(1);
        let item = state["item"].clone();
        prop_oneof![
            odd(hello(true).remove(0)),
            odd(state),
            odd(json!({"type": "device_changed", "is_active": true, "device_name": "D"})),
            odd(json!({"type": "queue_changed", "previous": [], "upcoming": [item]})),
            odd(json!({"type": "playback_changed", "status": "playing"})),
            odd(json!({"type": "track_changed", "item": item})),
            odd(json!({"type": "volume_changed", "volume": 5})),
            odd(json!({"type": "options_changed", "options": {"shuffle": true, "repeat": "off"}})),
            odd(
                json!({"type": "position_sync", "position": {"position_ms": 5, "timestamp_ms": 1, "speed": 1}})
            ),
            odd(json!({"type": "command_result", "command": "pause"})),
            any_json(),
        ]
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn the_state_is_read_after_any_damaged_event(
            events in prop::collection::vec(events(), 1..8),
            seek in any::<i64>(),
        ) {
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            client.connected.set(true);
            for event in &events {
                client.event(event);
                if let Some(state) = client.snapshot() {
                    prop_assert!(state["position"]["position_ms"].as_i64().is_some_and(|p| p >= 0));
                    prop_assert!(state["is_active"].is_boolean() && state["device_name"].is_string());
                }
                client.accept_seek(seek);
                client.snapshot();
            }
            for event in hello(true) {
                client.event(&event);
            }
            let state = client.snapshot().unwrap();
            prop_assert_eq!(&state["item"]["uri"], TRACK);
            prop_assert_eq!((&state["volume"], &state["is_active"]), (&json!(55), &json!(true)));
        }

        #[test]
        fn commands_carry_only_values_in_range(value in any_json(), n in -10.0..120.0) {
            for command in ["pause", "play", "queue", "seek", "volume", "shuffle", "repeat", "x"] {
                for value in [&value, &json!(n)] {
                    let Ok(messages) = command_messages(command, value) else { continue };
                    for (name, fields) in messages {
                        let sent = match name {
                            "set_volume" => fields["volume"].as_i64().is_some_and(|v| (0..=100).contains(&v)),
                            "seek" => fields["position_ms"].as_i64().is_some_and(|v| v >= 0),
                            "set_shuffle" => fields["enabled"].is_boolean(),
                            "pause" | "play" => command == name && fields.is_empty(),
                            _ => false,
                        };
                        prop_assert!(sent, "{} {:?}", name, fields);
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn a_message_in_any_frames_is_read_whole(
            value in any_json(),
            cuts in prop::collection::vec(any::<Index>(), 0..4),
            control in prop::collection::vec(any::<u8>(), 0..126),
            wide in any::<bool>(),
            end in any::<Index>(),
        ) {
            let value = json!({"value": value});
            let text = value.to_string().into_bytes();
            let mut at: Vec<usize> = cuts.iter().map(|c| c.index(text.len())).collect();
            at.extend([0, text.len()]);
            at.sort();
            let mut bytes = vec![];
            for (i, part) in at.windows(2).enumerate() {
                let last = if i + 2 == at.len() { 0x80 } else { 0 };
                bytes.extend(server_frame(if i % 2 == 0 { 0x89 } else { 0x8a }, &control, false)); // a ping or a pong
                bytes.extend(server_frame(last | u8::from(i == 0), &text[part[0]..part[1]], wide));
            }
            prop_assert_eq!(received(&bytes), Some(value));
            prop_assert_eq!(received_until(&bytes[..end.index(bytes.len())], true), None);
        }

        #[test]
        fn any_bytes_are_refused(bytes in any::<Vec<u8>>(), payload in any::<Vec<u8>>()) {
            prop_assert_eq!(received_until(&bytes, true), None);
            prop_assert_eq!(received_until(&server_frame(0x81, &payload, false), true), None);
        }

        #[test]
        fn a_length_over_the_limit_is_refused_before_its_body(size in MAX_MESSAGE as u64 + 1.., first in any::<u8>()) {
            let head = [[first, 127].as_slice(), &size.to_be_bytes()].concat();
            prop_assert_eq!(received(&head), None);
            let full = (MAX_MESSAGE as u64).to_be_bytes();
            let later = [b"\x01\x01{\x80\x7f".as_slice(), &full].concat(); // only together too long
            prop_assert_eq!(received(&later), None);
        }

        #[test]
        fn any_other_upgrade_answer_is_refused(
            bytes in any::<Vec<u8>>(),
            near in "HTTP/1.1 101 x\r\n((Upgrade|Connection|Sec-WebSocket-Accept|ż)[: ](upgrade|websocket|x)?\r\n){0,5}",
            blank in any::<bool>(),
        ) {
            for mut answer in [bytes, near.into_bytes()] {
                if blank {
                    answer.extend(b"\r\n\r\n");
                }
                let refused = crate::testing::block_local(async {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let serve = async {
                        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                        read_request(&mut stream).await;
                        stream.write_all(&answer).await.unwrap();
                        stream.shutdown().await.unwrap();
                        stream
                    };
                    let (_stream, connected) = tokio::join!(serve, LocalSocket::connect(port));
                    connected.is_err()
                });
                prop_assert!(refused);
            }
        }
    }
}
