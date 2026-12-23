// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! A private, bounded WebSocket client for the official Soloist API: one client belongs to one
//! child process, never to a saved or stale endpoint.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Number, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;

use crate::calls::{Control, Repeat};
use crate::media::{
    Context, Entity, Item, List, LocalState, Maybe, PlayOptions, Position, Status, Upcoming,
    uri_value,
};
use crate::router::Engine;
use crate::sp::{mono, now_ms, sp, wall};

const MAX_MESSAGE: usize = 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const RETRIES: [f64; 6] = [0.2, 0.5, 1.0, 2.0, 4.0, 8.0];
const HEALTH_INTERVAL: f64 = 10.0;
const HEALTH_TIMEOUT: f64 = 5.0;
const COMMAND_TIMEOUT: f64 = 3.0;
/// How long after its first playback is heard (`playing`, not `buffering`) Soloist may bring back the volume of its
/// saved session.
const FIRST_PLAY_WINDOW: f64 = 3.0;

/// A flag that any number of tasks can wait for.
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

/// The socket broke, sent something unexpected or timed out.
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
            let name = name.trim().to_lowercase();
            if headers.iter().any(|(n, _)| *n == name) {
                return Err(Broken); // a duplicate upgrade header
            }
            headers.push((name, value.trim().to_owned()));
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
            .any(|p| p.trim().to_lowercase() == "upgrade");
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

    pub async fn send(&self, command: &Command) -> Result<(), Broken> {
        #[derive(Serialize)]
        struct Request<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(flatten)]
            command: &'a Command,
        }
        let kind = "command";
        let request = json!(Request { kind, command }).to_string();
        self.frame(1, request.as_bytes()).await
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
                let value = crate::sp::json_of(&fragments).map_err(|_| Broken)?;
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

    /// Closes the connection without waiting for it.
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

/// What Soloist tells. A field that is missing or of another shape is none; where null has a meaning of its own (the
/// value is cleared), only a missing one is `None`.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message {
    CommandResult {
        #[serde(default)]
        command: Maybe<String>,
    },
    Error,
    AuthState {
        #[serde(default)]
        logged_in: Maybe<bool>,
        #[serde(default)]
        is_active: Maybe<bool>,
        #[serde(default)]
        device_name: Maybe<String>,
    },
    PlaybackState(Box<LocalState>),
    DeviceChanged {
        #[serde(default)]
        is_active: Maybe<bool>,
        #[serde(default)]
        device_name: Maybe<String>,
    },
    QueueChanged {
        #[serde(default)]
        upcoming: List<Upcoming>,
    },
    PlaybackChanged {
        #[serde(default)]
        status: Maybe<Status>,
    },
    TrackChanged {
        #[serde(default, deserialize_with = "present")]
        item: Option<Maybe<Entity>>,
    },
    ContextChanged {
        #[serde(default, deserialize_with = "present")]
        context: Option<Maybe<Context>>,
    },
    VolumeChanged {
        #[serde(default, deserialize_with = "present")]
        volume: Option<Maybe<Number>>,
    },
    OptionsChanged {
        #[serde(default, deserialize_with = "present")]
        options: Option<Maybe<PlayOptions>>,
    },
    PositionSync {
        #[serde(default, deserialize_with = "present")]
        position: Option<Maybe<Position>>,
    },
    #[serde(other)]
    Other,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    field: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(field).map(Some)
}

/// One request for Soloist.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    Activate,
    GetAuthState,
    GetState,
    GetQueue {
        limit: u32,
    },
    Pause,
    SkipNext,
    SkipPrev,
    Play {
        #[serde(skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
    AddToQueue {
        uri: String,
    },
    Seek {
        position_ms: i64,
    },
    SetVolume {
        volume: i64,
    },
    SetShuffle {
        enabled: bool,
    },
    SetRepeatContext {
        enabled: bool,
    },
    SetRepeatTrack {
        enabled: bool,
    },
}

/// The first playback of a Soloist process: it brings back the volume of the saved session, whatever was set since the
/// start. That one change is undone, and not shown, when it is louder; a quieter volume stays.
#[derive(Clone, Copy)]
enum FirstPlay {
    /// Nothing has played yet; the volume Soloist told while this was the active device.
    Waiting(Option<i64>),
    /// It has just begun, at this volume; the window ends at `until`, not known while it has only been buffering.
    Begun {
        volume: i64,
        until: Option<f64>,
    },
    /// Soloist went from `volume` to `jumped`; `volume` is being set again.
    Restoring {
        volume: i64,
        jumped: i64,
    },
    Done,
}

type Reply = oneshot::Sender<Result<(), Error>>;

type OnVolume = Box<dyn Fn(i64)>;

pub struct SoloistClient {
    endpoint: Box<dyn Fn() -> Option<u16>>,
    alive: Box<dyn Fn() -> bool>,
    socket: RefCell<Option<Rc<LocalSocket>>>,
    pub connected: Cell<bool>,
    pub logged_in: Cell<bool>,
    pub active: Cell<bool>,
    pub device_name: RefCell<String>,
    /// The last volume of this device while it was the active one; `on_volume` hears it with every event.
    pub volume: Cell<Option<i64>>,
    state: RefCell<Option<LocalState>>,
    pub queue: RefCell<Option<Vec<Item>>>,
    revision: Cell<i64>,
    updated: Cell<i64>,
    last_event: Cell<f64>,
    first_play: Cell<FirstPlay>,
    /// The command that waits for its result.
    pending: RefCell<Option<(Command, Reply)>>,
    state_changed: Event,
    command_lock: Mutex<()>,
    task: RefCell<Option<JoinHandle<()>>>,
    health: RefCell<Option<JoinHandle<()>>>,
    pub closed: Cell<bool>,
    pub on_login: RefCell<Option<Box<dyn Fn()>>>,
    pub on_volume: RefCell<Option<OnVolume>>,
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
            volume: Cell::new(None),
            state: RefCell::new(None),
            queue: RefCell::new(None),
            revision: Cell::new(0),
            updated: Cell::new(0),
            last_event: Cell::new(0.0),
            first_play: Cell::new(FirstPlay::Waiting(None)),
            pending: RefCell::new(None),
            state_changed: Event::default(),
            command_lock: Mutex::new(()),
            task: RefCell::new(None),
            health: RefCell::new(None),
            closed: Cell::new(false),
            on_login: RefCell::new(None),
            on_volume: RefCell::new(None),
        })
    }

    pub fn start(self: &Rc<Self>) {
        let this = self.clone();
        *self.task.borrow_mut() = Some(tokio::task::spawn_local(async move { this.run().await }));
    }

    /// The connection task is running, or None without one.
    pub fn task_running(&self) -> Option<bool> {
        self.task.borrow().as_ref().map(|t| !t.is_finished())
    }

    /// The player's state now, or None when it is not known (or is stale after a suspend).
    pub fn snapshot(&self) -> Option<LocalState> {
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
        let mut state = self.state.borrow().clone()?;
        let position = state.position.0.take().unwrap_or_default();
        let mut progress = position.position_ms.unwrap_or(0.0);
        let speed = match state.playing() {
            true => position.speed.unwrap_or(1.0),
            false => 0.0,
        };
        if state.playing() {
            progress += (now - position.timestamp_ms.unwrap_or(now)).max(0.0) * speed.max(0.0);
        }
        let duration = state.item.as_ref().and_then(|item| item.duration.as_f64());
        let duration = duration.unwrap_or(0.0);
        if duration != 0.0 {
            progress = progress.min(duration);
        }
        state.position = Maybe(Some(Position::now(progress.max(0.0).trunc(), speed)));
        state.is_active = Maybe(Some(self.active.get()));
        state.device_name = self.device_name.borrow().clone();
        state.source = Engine::Soloist;
        state.received_at = updated;
        state.revision = self.revision.get();
        Some(state)
    }

    fn set_active(&self, active: &Maybe<bool>) {
        self.active
            .set(self.logged_in.get() && active.unwrap_or(false));
    }

    /// The pending command got its answer.
    fn answer(&self, result: Result<(), Error>) {
        if let Some((_, reply)) = self.pending.borrow_mut().take() {
            let _ = reply.send(result);
        }
    }

    pub fn event(&self, event: &Value) {
        let message = Message::deserialize(event).unwrap_or(Message::Other);
        let tells_volume = matches!(
            message,
            Message::PlaybackState(_) | Message::VolumeChanged { .. }
        );
        self.last_event.set(mono());
        match message {
            Message::CommandResult { command } => {
                let pending = self.pending.borrow().as_ref().map(|(sent, _)| sent.clone());
                if let Some(sent) = pending
                    && json!(sent)["command"].as_str() == command.as_deref()
                {
                    if let Command::SetVolume { volume } = sent {
                        self.volume_was_set(volume);
                    }
                    self.answer(Ok(()));
                }
                return;
            }
            Message::Error => {
                self.answer(Err(sp(
                    "The local player rejected this command. Please try again in a moment.",
                    "player",
                )));
                return;
            }
            Message::AuthState {
                logged_in,
                is_active,
                device_name,
            } => {
                self.logged_in.set(logged_in.unwrap_or(false));
                self.set_active(&is_active);
                *self.device_name.borrow_mut() = device_name.text().unwrap_or("SpotiDeck").into();
                if !self.logged_in.get() {
                    *self.state.borrow_mut() = None;
                    *self.queue.borrow_mut() = None;
                } else if let Some(on_login) = self.on_login.borrow().as_ref() {
                    on_login();
                }
            }
            Message::PlaybackState(state) => {
                self.set_active(&state.is_active);
                *self.state.borrow_mut() = Some(*state);
            }
            Message::DeviceChanged {
                is_active,
                device_name,
            } => {
                self.set_active(&is_active);
                if let Some(name) = device_name.text() {
                    *self.device_name.borrow_mut() = name.into();
                }
            }
            Message::QueueChanged { upcoming } => {
                let entities = upcoming.each().filter_map(|entry| entry.item.as_ref());
                *self.queue.borrow_mut() = Some(entities.filter_map(Entity::item).collect());
            }
            Message::PlaybackChanged { status } => {
                let shown = self.snapshot();
                if let Some(state) = self.state.borrow_mut().as_mut() {
                    let position = shown.map_or(state.position.clone(), |s| s.position);
                    let mut position = position.0.unwrap_or(Position::now(0.0, 0.0));
                    state.status = status;
                    position.speed = Maybe(Some(f64::from(u8::from(state.playing()))));
                    state.position = Maybe(Some(position));
                }
            }
            Message::TrackChanged { item } => self.change(item, |state, item| {
                state.item = item.as_ref().and_then(Entity::item);
                let speed = f64::from(u8::from(state.playing()));
                state.position = Maybe(Some(Position::now(0.0, speed)));
            }),
            Message::ContextChanged { context } => self.change(context, |s, c| s.context = c),
            Message::VolumeChanged { volume } => self.change(volume, |s, v| s.volume = v),
            Message::OptionsChanged { options } => self.change(options, |s, o| s.options = o),
            Message::PositionSync { position } => self.change(position, |s, p| s.position = p),
            Message::Other => {}
        }
        self.follow_first_play(tells_volume);
        if self.active.get()
            && let Some(state) = self.state.borrow().as_ref()
            && let Some(volume) = state.volume.as_ref().and_then(|v| v.as_f64())
        {
            let volume = volume as i64;
            self.volume.set(Some(volume));
            if let Some(on_volume) = self.on_volume.borrow().as_ref() {
                on_volume(volume);
            }
        }
        self.revision.set(self.revision.get() + 1);
        self.updated.set(now_ms());
        self.state_changed.set();
    }

    /// Finds the volume jump of the first playback and keeps it out of the state.
    fn follow_first_play(&self, tells_volume: bool) {
        let mut state = self.state.borrow_mut();
        let Some(state) = state.as_mut().filter(|_| self.active.get()) else {
            if let FirstPlay::Waiting(_) | FirstPlay::Begun { until: None, .. } =
                self.first_play.get()
            {
                self.first_play.set(FirstPlay::Waiting(None)); // the volume of another device
            }
            return;
        };
        let now = state.volume.as_ref().and_then(|v| v.as_f64());
        let now = now.map(|v| v as i64);
        let playing = matches!(*state.status, Some(Status::Playing));
        let begun = playing || matches!(*state.status, Some(Status::Buffering));
        if let FirstPlay::Begun {
            volume,
            until: None,
        } = self.first_play.get()
            && !begun
        {
            self.first_play.set(FirstPlay::Waiting(Some(volume))); // stopped before it played
        }
        if let FirstPlay::Waiting(known) = self.first_play.get() {
            self.first_play.set(match known {
                _ if !begun => FirstPlay::Waiting(if tells_volume { now } else { known }),
                Some(volume) => FirstPlay::Begun {
                    volume,
                    until: None,
                },
                None => FirstPlay::Done, // it played before this connection, or on another device
            });
        }
        if let FirstPlay::Begun { volume, until } = self.first_play.get() {
            let until = until.or_else(|| playing.then(|| mono() + FIRST_PLAY_WINDOW));
            let setting = matches!(*self.pending.borrow(), Some((Command::SetVolume { .. }, _)));
            self.first_play.set(match now {
                _ if until.is_some_and(|until| mono() > until) => FirstPlay::Done,
                Some(jumped) if jumped > volume && !setting => {
                    FirstPlay::Restoring { volume, jumped }
                }
                // turned down: a later jump goes back to this one
                Some(lower) if lower < volume && tells_volume => FirstPlay::Begun {
                    volume: lower,
                    until,
                },
                _ => FirstPlay::Begun { volume, until },
            });
        }
        if let FirstPlay::Restoring { volume, jumped } = self.first_play.get() {
            if now == Some(jumped) {
                state.volume = Maybe(Some(volume.into()));
            } else {
                self.first_play.set(FirstPlay::Done); // restored, or changed by someone else
            }
        }
    }

    /// Soloist confirmed a volume of ours: the one to keep when the first playback changes it.
    fn volume_was_set(&self, volume: i64) {
        self.first_play.set(match self.first_play.get() {
            FirstPlay::Waiting(_) => FirstPlay::Waiting(Some(volume)),
            FirstPlay::Begun { until, .. } => FirstPlay::Begun { volume, until },
            FirstPlay::Restoring { .. } => {
                self.show_volume(volume);
                FirstPlay::Done
            }
            FirstPlay::Done => FirstPlay::Done,
        });
    }

    fn show_volume(&self, volume: i64) {
        self.change(Some(volume), |s, v| s.volume = Maybe(Some(v.into())));
        self.revision.set(self.revision.get() + 1);
    }

    /// The volume to set again after the jump of the first playback, while it is due.
    fn volume_to_restore(&self) -> Option<i64> {
        match self.first_play.get() {
            FirstPlay::Restoring { volume, .. } => Some(volume),
            _ => None,
        }
    }

    async fn restore_volume(self: Rc<Self>, volume: i64) {
        let due = || self.volume_to_restore().is_some();
        let _ = self
            .request(Command::SetVolume { volume }, Some(&due))
            .await;
        if let FirstPlay::Restoring { jumped, .. } = self.first_play.get() {
            // It failed: show the volume there is.
            self.first_play.set(FirstPlay::Done);
            self.show_volume(jumped);
        }
    }

    /// One value of a known state replaced by what an event told, if it told it.
    fn change<T>(&self, value: Option<T>, apply: impl FnOnce(&mut LocalState, T)) {
        if let (Some(state), Some(value)) = (self.state.borrow_mut().as_mut(), value) {
            apply(state, value);
        }
    }

    /// Show a seek Soloist has confirmed at once; its own position_sync event follows and replaces it.
    pub fn accept_seek(&self, position_ms: i64) {
        let mut state = self.state.borrow_mut();
        let Some(state) = state.as_mut() else {
            return;
        };
        let speed = state.position.as_ref().and_then(|p| *p.speed);
        state.position = Maybe(Some(Position::now(
            position_ms as f64,
            speed.unwrap_or(0.0),
        )));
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

    /// Send one command and wait until it is confirmed. Only `Activate` may address an inactive player.
    pub async fn request(
        self: &Rc<Self>,
        command: Command,
        allowed: Option<&dyn Fn() -> bool>,
    ) -> Result<(), Error> {
        let _lock = self.command_lock.lock().await;
        if self.state.borrow().is_some() {
            self.snapshot(); // a stale state after a suspend is refused at once
        }
        let socket = self.socket.borrow().clone();
        let Some(socket) = socket.filter(|_| {
            self.connected.get()
                && self.logged_in.get()
                && (self.active.get() || command == Command::Activate)
        }) else {
            return Err(Self::unavailable());
        };
        if allowed.is_some_and(|allowed| !allowed()) {
            return Err(Self::cancelled());
        }
        let (reply, answer) = oneshot::channel();
        *self.pending.borrow_mut() = Some((command.clone(), reply));
        // A caller that goes away (a cancelled task) closes the socket, so a late acknowledgement is never read as
        // the answer to another command.
        let guard = Uncertain {
            client: self.clone(),
            socket: socket.clone(),
            armed: Cell::new(true),
        };
        let sent = socket.send(&command).await;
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
    pub async fn activate(self: &Rc<Self>, allowed: &dyn Fn() -> bool) -> Result<(), Error> {
        if !allowed() {
            return Err(Self::cancelled());
        }
        let active = || self.snapshot().is_some_and(|s| *s.is_active == Some(true));
        if active() {
            return Ok(());
        }
        self.request(Command::Activate, Some(allowed)).await?;
        let socket = self.socket.borrow().clone();
        if let Some(socket) = socket.filter(|_| self.connected.get()) {
            let confirmed = async {
                // Query commands report state only; neither query starts music.
                socket.send(&Command::GetAuthState).await?;
                socket.send(&Command::GetState).await?;
                let deadline = mono() + COMMAND_TIMEOUT;
                while self.connected.get() && self.logged_in.get() && !self.closed.get() {
                    self.state_changed.clear();
                    if active() {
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
                return Ok(());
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
            socket.send(&Command::GetAuthState).await?;
            if self.logged_in.get() {
                socket.send(&Command::GetState).await?;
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
            let attempt = dk::caught_async(async { Ok(self.clone().connection().await) }).await;
            self.disconnected();
            match attempt {
                Ok(Ok(Stop::Return)) | Err(_) => return, // Err: a panic (a bug), after the cleanup
                Ok(Ok(Stop::Retry) | Err(Broken)) => {}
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
            let was_due = self.volume_to_restore().is_some();
            self.event(&event);
            if let Some(volume) = self.volume_to_restore().filter(|_| !was_due) {
                // on its own: its answer is read here
                tokio::task::spawn_local(self.clone().restore_volume(volume));
            }
            if self.logged_in.get() && !was_logged_in {
                socket.send(&Command::GetQueue { limit: 50 }).await?;
            }
        }
        Ok(Stop::Retry)
    }

    /// After a connection ended: nothing of it stays.
    fn disconnected(&self) {
        self.connected.set(false);
        self.logged_in.set(false);
        self.active.set(false);
        *self.state.borrow_mut() = None;
        *self.queue.borrow_mut() = None;
        self.first_play.set(match self.first_play.get() {
            FirstPlay::Waiting(_) => FirstPlay::Waiting(None),
            _ => FirstPlay::Done,
        });
        self.state_changed.set();
        self.answer(Err(uncertain_interrupted()));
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

/// The panel's command as Soloist's, checked before anything is sent.
pub fn commands(control: &Control) -> Result<Vec<Command>, Error> {
    let invalid = || sp("Invalid local playback command.", "invalid");
    let address = |uri: &str, kinds: &[&str]| uri_value(uri, kinds).map_err(|_| invalid());
    let one = match control {
        Control::Pause => Command::Pause,
        Control::Resume => Command::Play { uri: None },
        Control::Next => Command::SkipNext,
        Control::Previous => Command::SkipPrev,
        Control::Play(play) => {
            let uri = play.alone().ok_or_else(|| {
                sp(
                    "Context playback requires the Spotify Web API.",
                    "local_unavailable",
                )
            })?;
            let uri = address(uri, &["track", "episode", "album", "playlist"])?;
            Command::Play { uri: Some(uri) }
        }
        Control::Queue(uri) if uri_value(uri, &["episode"]).is_ok() => {
            return Err(sp(
                "Episode queue changes require the Spotify Web API.",
                "local_unavailable",
            ));
        }
        Control::Queue(uri) => Command::AddToQueue {
            uri: address(uri, &["track"])?,
        },
        Control::Seek(position) if (0.0..=f64::from(i32::MAX)).contains(position) => {
            Command::Seek {
                position_ms: *position as i64,
            }
        }
        Control::Volume(volume) if (0.0..=100.0).contains(volume) => Command::SetVolume {
            volume: *volume as i64,
        },
        Control::Shuffle(on) => Command::SetShuffle { enabled: *on },
        Control::Repeat(Repeat::Track) => {
            return Ok(vec![
                Command::SetRepeatContext { enabled: false },
                Command::SetRepeatTrack { enabled: true },
            ]);
        }
        Control::Repeat(mode) => {
            let enabled = *mode == Repeat::Context;
            return Ok(vec![
                Command::SetRepeatTrack { enabled: false },
                Command::SetRepeatContext { enabled },
            ]);
        }
        _ => return Err(invalid()),
    };
    Ok(vec![one])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::calls::tests::control;
    use crate::sp::tests::{any_json, few, generated, odd};
    use proptest::prelude::*;
    use proptest::sample::Index;
    use tokio::io::AsyncBufReadExt;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    /// Soloist's local API for a test: signed in, playing at volume 55.
    pub struct Server {
        pub port: u16,
        /// The commands it got (without the status queries).
        pub commands: RefCell<Vec<Value>>,
        queries: RefCell<Vec<String>>,
        /// Confirm commands, but tell nothing about the state any more.
        mute: Cell<bool>,
        /// Hang up on a command instead of confirming it.
        pub hang_up: Cell<bool>,
        /// The command it rejects.
        pub refuse: Cell<&'static str>,
        pub connections: Cell<u32>,
        /// Nothing plays when a client connects, and a new volume is told before its confirmation, as Soloist does.
        idle: Cell<bool>,
        /// Events it tells unasked.
        tell: Tell,
    }

    type Tell = (UnboundedSender<Value>, Mutex<UnboundedReceiver<Value>>);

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

    fn volume_changed(volume: impl Into<Value>) -> Value {
        json!({"type": "volume_changed", "volume": volume.into()})
    }

    fn playback_changed(status: &str) -> Value {
        json!({"type": "playback_changed", "status": status})
    }

    fn playback_state(status: &str, volume: i64) -> Value {
        let mut state = hello(true).remove(1);
        state["status"] = json!(status);
        state["volume"] = json!(volume);
        state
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

    /// Accept one connection and upgrade it, with one part of the answer replaced.
    async fn upgraded(
        listener: &tokio::net::TcpListener,
        (part, other): (&str, &str),
    ) -> BufReader<tokio::net::TcpStream> {
        use sha1::Digest;
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let request = read_request(&mut stream).await;
        let key = request.split("Sec-WebSocket-Key: ").nth(1).unwrap();
        let key = key.split("\r\n").next().unwrap();
        let hash = sha1::Sha1::digest(format!("{key}{WS_GUID}").as_bytes());
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Accept: {}\r\n\r\n",
            crate::sp::b64std(&hash)
        );
        let answer = answer.replacen(part, other, 1);
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream
    }

    impl Server {
        pub async fn start(active: bool) -> Rc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (tell, told) = unbounded_channel();
            let server = Rc::new(Self {
                port: listener.local_addr().unwrap().port(),
                commands: RefCell::new(vec![]),
                queries: RefCell::new(vec![]),
                mute: Cell::new(false),
                hang_up: Cell::new(false),
                refuse: Cell::new(""),
                connections: Cell::new(0),
                idle: Cell::new(false),
                tell: (tell, Mutex::new(told)),
            });
            let this = server.clone();
            tokio::task::spawn_local(async move {
                loop {
                    let stream = upgraded(&listener, ("", "")).await;
                    this.connections.set(this.connections.get() + 1);
                    let _ = this.talk(stream, active).await;
                }
            });
            server
        }

        async fn talk(
            &self,
            mut stream: BufReader<tokio::net::TcpStream>,
            mut active: bool,
        ) -> std::io::Result<()> {
            let hello = |active| {
                let mut events = hello(active);
                if self.idle.get() {
                    events[1]["status"] = json!("paused");
                }
                events
            };
            for event in hello(active) {
                stream.write_all(&text_frame(&event)).await?;
            }
            let mut told = self.tell.1.lock().await;
            loop {
                tokio::select! {
                    Some(event) = told.recv() => {
                        stream.write_all(&text_frame(&event)).await?;
                        continue;
                    }
                    _ = stream.fill_buf() => {}
                }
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
                if let Some(query) = command.as_str().unwrap().strip_prefix("get_") {
                    self.queries.borrow_mut().push(query.into());
                    let [auth, state] = hello(active).try_into().unwrap();
                    let answer = match query {
                        "auth_state" => auth,
                        "state" => state,
                        _ => continue,
                    };
                    if !self.mute.get() {
                        stream.write_all(&text_frame(&answer)).await?;
                    }
                    continue;
                }
                let volume = message["volume"].clone();
                self.commands.borrow_mut().push(message);
                if self.hang_up.get() {
                    return Ok(());
                }
                if command == self.refuse.get() {
                    stream
                        .write_all(&text_frame(&json!({"type": "error"})))
                        .await?;
                    continue;
                }
                if command == "set_volume" && self.idle.get() {
                    stream
                        .write_all(&text_frame(&volume_changed(volume)))
                        .await?;
                }
                let result = json!({"type": "command_result", "command": command});
                stream.write_all(&text_frame(&result)).await?;
                if command == "activate" && !self.mute.get() {
                    active = true;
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
        until("state from the local player", || {
            client.snapshot().is_some()
        })
        .await;
    }

    #[test]
    fn commands_are_checked_before_sending() {
        let sent = |command: &str, value: Value| {
            control(command, value)
                .and_then(|control| commands(&control))
                .map(|commands| json!(commands))
                .map_err(|e| crate::sp::code(&e).to_owned())
        };
        let invalid = || Err("invalid".to_owned());
        let cloud = || Err("local_unavailable".to_owned());
        assert_eq!(
            sent("pause", json!(null)),
            Ok(json!([{"command": "pause"}]))
        );
        assert_eq!(
            sent("volume", json!(55.9)),
            Ok(json!([{"command": "set_volume", "volume": 55}]))
        );
        let unread = || Err(String::new()); // no command at all
        assert_eq!(sent("volume", json!(true)), unread());
        assert_eq!(sent("volume", json!(101)), invalid());
        assert_eq!(
            sent("previous", json!(null)),
            Ok(json!([{"command": "skip_prev"}]))
        );
        assert_eq!(
            sent("shuffle", json!(true)),
            Ok(json!([{"command": "set_shuffle", "enabled": true}]))
        );
        assert_eq!(
            sent("seek", json!(i32::MAX)),
            Ok(json!([{"command": "seek", "position_ms": i32::MAX}]))
        );
        assert_eq!(sent("seek", json!(-1)), invalid());
        assert_eq!(sent("seek", json!(2147483648_i64)), invalid());
        assert_eq!(
            sent("repeat", json!("track")),
            Ok(json!([{"command": "set_repeat_context", "enabled": false},
                      {"command": "set_repeat_track", "enabled": true}]))
        );
        assert_eq!(
            sent("repeat", json!("context")),
            Ok(json!([{"command": "set_repeat_track", "enabled": false},
                      {"command": "set_repeat_context", "enabled": true}]))
        );
        assert_eq!(
            sent("resume", json!(null)),
            Ok(json!([{"command": "play"}]))
        );
        assert_eq!(
            sent("play", json!({"uri": TRACK})),
            Ok(json!([{"command": "play", "uri": TRACK}]))
        );
        assert_eq!(sent("play", json!({"uri": "x", "position": 1})), cloud());
        assert_eq!(sent("play", json!("x")), unread());
        assert_eq!(sent("play", json!({"uri": "x"})), invalid());
        assert_eq!(
            sent("queue", json!(TRACK)),
            Ok(json!([{"command": "add_to_queue", "uri": TRACK}]))
        );
        assert_eq!(
            sent("queue", json!("spotify:episode:0123456789abcdefABCDEF")),
            cloud()
        );
    }

    #[test]
    fn a_confirmed_command_does_not_invent_a_state() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let client = client(&server).await;
            client.request(Command::Pause, None).await.unwrap();
            assert!(client.snapshot().unwrap().playing());
            client.event(&json!({"type": "playback_changed", "status": "paused"}));
            let state = client.snapshot().unwrap();
            assert!(!state.playing());
            assert!(state.position.0.unwrap().position_ms.unwrap() >= 20000.0);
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
            let e = client.request(Command::SkipNext, None).await;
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
            let e = client.request(Command::Pause, None).await;
            assert_eq!(crate::sp::code(&e.unwrap_err()), "local_unavailable");
            assert!(server.commands.borrow().is_empty());
            client.close().await;
        });
    }

    fn shown(client: &SoloistClient) -> Option<i64> {
        client.snapshot()?.volume.as_ref()?.as_i64()
    }

    impl Server {
        fn tells(&self, events: &[Value]) {
            events
                .iter()
                .for_each(|event| self.tell.0.send(event.clone()).unwrap());
        }

        fn volumes(&self) -> Vec<i64> {
            let commands = self.commands.borrow();
            let volumes = commands.iter().map(|c| c["volume"].as_i64().unwrap());
            volumes.collect()
        }
    }

    /// Soloist's first playback of a process, as measured: the volume of its saved session (40) comes back.
    fn first_playback(volume: i64) -> [Value; 7] {
        [
            playback_changed("buffering"),
            playback_state("buffering", volume),
            playback_state("buffering", volume),
            playback_changed("playing"),
            playback_state("playing", volume),
            volume_changed(40),
            playback_state("playing", 40),
        ]
    }

    #[test]
    fn the_first_playback_keeps_the_volume_set_before_it() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            server.idle.set(true);
            let client = client(&server).await;
            let set = |volume| client.request(Command::SetVolume { volume }, None);
            set(10).await.unwrap();
            let heard = Rc::new(RefCell::new(vec![]));
            let (this, volumes) = (Rc::downgrade(&client), heard.clone());
            *client.on_volume.borrow_mut() = Some(Box::new(move |volume| {
                let state = this.upgrade().and_then(|client| shown(&client));
                volumes.borrow_mut().extend([Some(volume), state]);
            }));

            server.tells(&first_playback(10));
            until("volume set again", || server.volumes() == [10, 10]).await;
            // the next changes are somebody's: on a phone, then by the next playback
            server.tells(&[volume_changed(30)]);
            until("volume of the phone", || shown(&client) == Some(30)).await;
            assert!(
                heard
                    .borrow()
                    .iter()
                    .all(|v| [Some(10), Some(30)].contains(v))
            );
            server.tells(&[playback_changed("paused")]);
            server.tells(&first_playback(30));
            until("volume 40", || shown(&client) == Some(40)).await;
            tokio::time::sleep(secs(0.05)).await;
            assert_eq!(server.volumes(), [10, 10]);
            client.close().await;
        });
    }

    #[test]
    fn a_volume_set_during_the_first_playback_stays() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            server.idle.set(true);
            let client = client(&server).await;
            let set = |volume| client.request(Command::SetVolume { volume }, None);
            set(10).await.unwrap();
            server.tells(&first_playback(10)[..5]);
            until("playback", || client.snapshot().unwrap().playing()).await;
            set(20).await.unwrap();
            tokio::time::sleep(secs(0.05)).await;
            assert_eq!((server.volumes(), shown(&client)), (vec![10, 20], Some(20)));
            // also when Soloist changes it only now, and tells nothing after it
            server.tells(&first_playback(20)[5..6]);
            until("volume set again", || server.volumes() == [10, 20, 20]).await;
            client.close().await;
        });
    }

    #[test]
    fn a_jump_that_cannot_be_undone_is_shown() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            server.idle.set(true);
            let client = client(&server).await;
            server.refuse.set("set_volume");
            server.tells(&[playback_state("paused", 10)]);
            server.tells(&first_playback(10));
            until("real volume", || shown(&client) == Some(40)).await;
            tokio::time::sleep(secs(0.05)).await;
            assert_eq!((server.volumes(), shown(&client)), (vec![10], Some(40)));
            client.close().await;
        });
    }

    #[test]
    fn only_the_jump_of_the_first_playback_is_undone() {
        let playing = || first_playback(10).to_vec();
        let idle = || playback_state("paused", 10);
        let device = |active: bool| json!({"type": "device_changed", "is_active": active});
        let mut elsewhere = playback_state("paused", 20);
        elsewhere["is_active"] = json!(false);
        // what Soloist told before the playback -> the volume to set again
        for (before, expected) in [
            (vec![idle()], Some(10)),
            (
                vec![playback_state("paused", 55), volume_changed(10)],
                Some(10),
            ),
            (vec![playback_state("paused", 40)], None), // set again only when it changes
            (vec![], None),                             // it played before this connection
            (vec![elsewhere, device(true)], None),      // 20 is the volume of another device
            (vec![idle(), device(false), device(true)], None),
        ] {
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            client.connected.set(true);
            client.event(&hello(true)[0]);
            before.iter().for_each(|event| client.event(event));
            let told = before.last().map_or(10, |_| shown(&client).unwrap());
            first_playback(told)
                .iter()
                .for_each(|event| client.event(event));
            assert_eq!(client.volume_to_restore(), expected, "{before:?}");
            assert_eq!(shown(&client), expected.or(Some(40)), "{before:?}");
        }

        // later than the window, after a new connection, and while a volume of ours is on its way
        for (case, expected) in [("late", None), ("new connection", None), ("ours", Some(20))] {
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            let connect = || {
                client.connected.set(true);
                client.event(&hello(true)[0]);
                client.event(&idle());
            };
            connect();
            playing()[..4].iter().for_each(|event| client.event(event));
            let clock = crate::sp::tests::Clock;
            match case {
                "late" => clock.pass(FIRST_PLAY_WINDOW + 0.1, FIRST_PLAY_WINDOW + 0.1),
                "new connection" => {
                    client.disconnected();
                    connect();
                }
                _ => {
                    let ours = (Command::SetVolume { volume: 20 }, oneshot::channel().0);
                    *client.pending.borrow_mut() = Some(ours);
                    client.event(&volume_changed(40));
                    assert_eq!(client.volume_to_restore(), None);
                    client.event(&json!({"type": "command_result", "command": "set_volume"}));
                }
            }
            playing()[5..].iter().for_each(|event| client.event(event));
            assert_eq!(client.volume_to_restore(), expected, "{case}");
            assert_eq!(shown(&client), expected.or(Some(40)), "{case}");
        }
    }

    #[test]
    fn the_first_playback_never_gets_louder() {
        let device = |active: bool| json!({"type": "device_changed", "is_active": active});
        let (buffering, playing) = (playback_changed("buffering"), playback_changed("playing"));
        let paused = playback_changed("paused");
        // the volume before; then after so many seconds an event -> the volume to set again, the volume shown
        for (case, before, steps) in [
            (
                "a quieter session",
                50,
                vec![
                    (0.0, buffering.clone(), None, 50),
                    (0.0, playing.clone(), None, 50),
                    (0.0, volume_changed(20), None, 20),
                    (0.0, playback_state("playing", 20), None, 20),
                ],
            ),
            (
                "turned down on a phone, then the jump",
                50,
                vec![
                    (0.0, playing.clone(), None, 50),
                    (2.0, volume_changed(15), None, 15),
                    (0.5, volume_changed(40), Some(15), 15),
                ],
            ),
            (
                "a long buffering, then the jump",
                10,
                vec![
                    (0.0, buffering.clone(), None, 10),
                    (4.0, playing.clone(), None, 10),
                    (2.0, volume_changed(40), Some(10), 10),
                ],
            ),
            (
                "the jump in a long buffering",
                10,
                vec![
                    (0.0, buffering.clone(), None, 10),
                    (60.0, volume_changed(40), Some(10), 10),
                ],
            ),
            (
                "buffering again does not start the window again",
                10,
                vec![
                    (0.0, playing.clone(), None, 10),
                    (2.0, buffering.clone(), None, 10),
                    (2.0, playing.clone(), None, 10),
                    (0.0, volume_changed(40), None, 40),
                ],
            ),
            (
                "paused before it played, and turned up on a phone",
                10,
                vec![
                    (0.0, buffering.clone(), None, 10),
                    (0.0, paused, None, 10),
                    (60.0, volume_changed(30), None, 30),
                    (0.0, buffering.clone(), None, 30),
                    (0.0, playing, None, 30),
                    (0.0, volume_changed(40), Some(30), 30),
                ],
            ),
            (
                "moved to another device before it played",
                10,
                vec![
                    (0.0, buffering, None, 10),
                    (0.0, device(false), None, 10),
                    (60.0, device(true), None, 10),
                    (0.0, volume_changed(40), None, 40),
                ],
            ),
        ] {
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            client.connected.set(true);
            client.event(&hello(true)[0]);
            client.event(&playback_state("paused", before));
            let clock = crate::sp::tests::Clock;
            for (seconds, event, again, volume) in steps {
                clock.pass(seconds, seconds);
                client.event(&event);
                let now = (client.volume_to_restore(), client.volume.get());
                assert_eq!(now, (again, Some(volume)), "{case}: {event}");
            }
        }
    }

    #[test]
    fn a_connection_lost_before_the_first_playback_does_not_end_the_wait_for_it() {
        let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
        for _ in 0..2 {
            client.disconnected();
            client.connected.set(true);
            client.event(&hello(true)[0]);
            client.event(&playback_state("paused", 10));
        }
        first_playback(10).iter().for_each(|e| client.event(e));
        assert_eq!(client.volume_to_restore(), Some(10));
        // the volume shown after a refusal is news for the panel
        let seen = client.revision.get();
        client.show_volume(40);
        assert!(client.revision.get() > seen);
    }

    #[test]
    fn a_volume_confirmed_before_it_is_told_stays() {
        let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
        client.connected.set(true);
        client.event(&hello(true)[0]);
        client.event(&playback_state("paused", 10));
        client.event(&playback_changed("playing"));
        let ours = (Command::SetVolume { volume: 20 }, oneshot::channel().0);
        *client.pending.borrow_mut() = Some(ours);
        client.event(&json!({"type": "command_result", "command": "set_volume"}));
        client.event(&json!({"type": "position_sync", "position": 1}));
        client.event(&volume_changed(20));
        assert_eq!(
            (client.volume_to_restore(), shown(&client)),
            (None, Some(20))
        );
    }

    type Connected = Result<(Rc<LocalSocket>, BufReader<OwnedReadHalf>), Broken>;

    /// The server's end of a connection and the client's, after an upgrade with this change.
    async fn connected(change: (&str, &str)) -> (BufReader<tokio::net::TcpStream>, Connected) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::join!(upgraded(&listener, change), LocalSocket::connect(port))
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(secs(0.01)).await;
        }
        panic!("no {what}");
    }

    /// Moves the clock of the waits (not `mono` or `wall`), and lets what waited go on.
    async fn skip(seconds: f64) {
        tokio::time::pause();
        tokio::time::advance(secs(seconds)).await;
        tokio::time::resume();
        tokio::time::sleep(secs(0.02)).await;
    }

    #[test]
    fn the_position_moves_on_while_music_plays_and_stops_at_the_end() {
        let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
        client.connected.set(true);
        client.event(&hello(true)[0]);
        // status, speed, seconds since the position was told, length -> position
        for (status, speed, ago, length, expected) in [
            ("playing", 1, 5, 90000, 25000),
            ("playing", 2, 5, 90000, 30000),
            ("playing", 1, 100, 90000, 90000),
            ("playing", 1, 100, 0, 120000), // the length is not known
            ("paused", 1, 5, 90000, 20000),
        ] {
            let mut state = hello(true).remove(1);
            state["status"] = json!(status);
            state["item"]["decorations"]["playback"]["duration_ms"] = json!(length);
            state["position"] = json!({"position_ms": 20000, "timestamp_ms": now_ms() - ago * 1000, "speed": speed});
            client.event(&state);
            let position = client.snapshot().unwrap().position.0.unwrap();
            let late = position.position_ms.unwrap() - f64::from(expected);
            assert!((0.0..1000.0).contains(&late), "{state}: {late}");
        }
    }

    #[test]
    fn a_state_is_shown_only_while_it_is_known_to_be_true() {
        // connected, signed in, seconds since the last event
        for (connected, logged_in, ago, shown) in [
            (true, true, 0, true),
            (false, true, 0, false),
            (true, false, 0, false),
            (true, true, 28, true),
            (true, true, 31, false), // after a suspend
        ] {
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            hello(true).iter().for_each(|event| client.event(event));
            client.connected.set(connected);
            client.logged_in.set(logged_in);
            client.updated.set(now_ms() - ago * 1000);
            let case = (connected, logged_in, ago);
            assert_eq!(client.snapshot().is_some(), shown, "{case:?}");
            assert_eq!(client.connected.get(), connected && ago < 30, "{case:?}");
        }
    }

    #[test]
    fn a_confirmed_seek_is_shown_at_once_as_a_newer_state() {
        let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
        client.connected.set(true);
        client.accept_seek(1); // nothing to change yet
        let mut last = client.revision.get();
        for event in hello(true) {
            client.event(&event);
            assert!(client.revision.get() > last);
            last = client.revision.get();
        }
        client.accept_seek(70000);
        let state = client.snapshot().unwrap();
        assert!(state.revision > last);
        let position = state.position.0.unwrap();
        assert!((70000.0..71000.0).contains(&position.position_ms.unwrap()));
        assert_eq!(*position.speed, Some(1.0));
    }

    #[test]
    fn a_selection_that_is_never_confirmed_ends_after_three_seconds_or_a_sign_out() {
        for sign_out in [false, true] {
            crate::testing::block_local(async {
                let server = Server::start(false).await;
                let client = client(&server).await;
                server.mute.set(true);
                let this = client.clone();
                let selection =
                    tokio::task::spawn_local(async move { this.activate(&|| true).await });
                until("question about the state", || {
                    server.queries.borrow().iter().any(|q| q == "state")
                })
                .await;
                if sign_out {
                    client.event(&json!({"type": "auth_state", "logged_in": false}));
                } else {
                    skip(2.0).await;
                    assert!(!selection.is_finished());
                    skip(1.0).await;
                }
                let e = tokio::time::timeout(secs(2.0), selection).await;
                let e = e.expect("still waits").unwrap().unwrap_err();
                assert_eq!(crate::sp::code(&e), "local_uncertain");
                client.close().await;
            });
        }
    }

    #[test]
    fn a_connection_stays_only_while_the_player_answers() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let client = client(&server).await;
            for round in 1..=3 {
                let before = client.revision.get();
                skip(HEALTH_INTERVAL).await;
                until("answer", || client.revision.get() == before + 2).await;
                skip(HEALTH_TIMEOUT).await;
                assert!(client.connected.get(), "round {round}");
            }
            assert_eq!(server.connections.get(), 1);
            server.mute.set(true);
            let asked = server.queries.borrow().len();
            skip(HEALTH_INTERVAL).await;
            until("question", || server.queries.borrow().len() == asked + 2).await;
            assert!(client.connected.get());
            skip(HEALTH_TIMEOUT).await;
            until("new connection", || server.connections.get() == 2).await;
            client.close().await;
        });
    }

    /// `mono` stops during a suspend and `wall` does not; a stopped process loses both.
    #[test]
    fn a_connection_from_before_a_suspend_is_replaced() {
        // seconds that passed for `mono` and for `wall` during one wait
        for (mono, wall, stays) in [(25.0, 25.0, true), (35.0, 35.0, false), (5.0, 28.0, false)] {
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                let client = client(&server).await;
                let before = client.revision.get();
                let clock = crate::sp::tests::Clock;
                clock.pass(mono, wall);
                skip(HEALTH_INTERVAL).await;
                if stays {
                    until("answer", || client.revision.get() == before + 2).await;
                    assert_eq!(server.connections.get(), 1, "{mono} {wall}");
                } else {
                    until("new connection", || server.connections.get() == 2).await;
                }
                client.close().await;
            });
        }
    }

    #[test]
    fn a_connection_that_lasted_is_replaced_at_once_after_earlier_failures() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let (port, failures) = (server.port, Cell::new(0));
            let endpoint = move || {
                failures.set(failures.get() + 1);
                (failures.get() > 5).then_some(port)
            };
            let client = SoloistClient::new(Box::new(endpoint), Box::new(|| true));
            client.start();
            for pause in RETRIES.into_iter().take(5) {
                skip(0.0).await; // the pause begins
                skip(pause).await;
            }
            ready(&client).await;
            let clock = crate::sp::tests::Clock;
            clock.pass(31.0, 31.0);
            client.socket.borrow().as_ref().unwrap().close_now();
            // the next pause would be 8 s
            until("new connection", || server.connections.get() == 2).await;
            client.close().await;
        });
    }

    #[test]
    fn the_queue_is_asked_for_once_after_signing_in() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let client = client(&server).await;
            for _ in 0..2 {
                client.request(Command::Pause, None).await.unwrap();
            }
            assert_eq!(*server.queries.borrow(), ["queue"]);
            client.close().await;
        });
    }

    #[test]
    fn a_command_whose_caller_goes_away_closes_the_connection() {
        crate::testing::block_local(async {
            let (mut stream, connected) = connected(("", "")).await;
            let (socket, _reader) = connected.ok().unwrap();
            let client = SoloistClient::new(Box::new(|| None), Box::new(|| true));
            client.connected.set(true);
            hello(true).iter().for_each(|event| client.event(event));
            *client.socket.borrow_mut() = Some(socket);
            let request = client.request(Command::Pause, None);
            assert!(tokio::time::timeout(secs(0.05), request).await.is_err());
            assert!(client.snapshot().is_none());
            let mut rest = vec![];
            let end = tokio::time::timeout(secs(2.0), stream.read_to_end(&mut rest)).await;
            assert!(end.is_ok());
        });
    }

    #[test]
    fn a_connection_is_tried_six_times_and_only_while_the_player_lives() {
        // how many times the player is found alive before it ends -> tenths of a second of each try, and of the end
        for (lives, tries, end) in [
            (u32::MAX, vec![0, 2, 7, 17, 37, 77], 157),
            (1, vec![0], 0),
            (0, vec![], 0),
        ] {
            crate::testing::block_local(async {
                tokio::time::pause();
                let began = tokio::time::Instant::now();
                let now = move || began.elapsed().as_millis() / 100;
                let tried = Rc::new(RefCell::new(vec![]));
                let (this, left) = (tried.clone(), Cell::new(lives));
                let client = SoloistClient::new(
                    Box::new(move || {
                        this.borrow_mut().push(now());
                        None
                    }),
                    Box::new(move || {
                        let alive = left.get() > 0;
                        left.set(left.get().saturating_sub(1));
                        alive
                    }),
                );
                client.start();
                let task = client.task.borrow_mut().take().unwrap();
                let ended = tokio::time::timeout(secs(60.0), task).await;
                ended.expect("still tries").unwrap();
                assert_eq!((&*tried.borrow(), now()), (&tries, end));
            });
        }
    }

    #[test]
    fn the_connection_ends_with_the_player() {
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            let (port, alive) = (server.port, Rc::new(Cell::new(true)));
            let this = alive.clone();
            let client =
                SoloistClient::new(Box::new(move || Some(port)), Box::new(move || this.get()));
            client.start();
            ready(&client).await;
            alive.set(false);
            client.request(Command::Pause, None).await.unwrap();
            until("end", || client.task_running() == Some(false)).await;
            assert!(client.snapshot().is_none());
        });
    }

    /// What the client reads from these bytes, sent after a good upgrade.
    fn received(bytes: &[u8]) -> Option<Value> {
        received_until(bytes, false)
    }

    /// The same, with the connection closed after them when `ended`.
    fn received_until(bytes: &[u8], ended: bool) -> Option<Value> {
        crate::testing::block_local(async {
            let (mut stream, connected) = connected(("", "")).await;
            let (socket, mut reader) = connected.ok().unwrap();
            let serve = async {
                stream.write_all(bytes).await.unwrap();
                if ended {
                    stream.shutdown().await.unwrap();
                }
            };
            let read = tokio::time::timeout(secs(2.0), socket.receive(&mut reader));
            let ((), read) = tokio::join!(serve, read);
            read.expect("still waits for more").ok()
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
            b"\x81\x02[]",                // not an object
            b"\x81\x02\xff\xfe",          // not UTF-8
            b"\x88\x00",                  // closed
            b"\x01\x05{\"a\":\x81\x021}", // a new message inside another
            b"\x09\x00\x81\x02{}",        // a ping in parts
        ] {
            assert_eq!(received(bad), None, "{bad:x?}");
        }
        for (size, answer) in [(125, Some(json!({}))), (126, None)] {
            let ping = server_frame(0x89, &vec![0; size], false);
            let bytes = [ping, b"\x81\x02{}".to_vec()].concat();
            assert_eq!(received(&bytes), answer, "a ping of {size} bytes");
        }
        let largest = json!({"a": "x".repeat((1 << 20) - 8)}); // 1 MB with the 8 bytes around it
        let bytes = server_frame(0x81, largest.to_string().as_bytes(), true);
        assert!(received(&bytes) == Some(largest));
    }

    #[test]
    fn a_message_of_any_length_reaches_the_server_whole() {
        crate::testing::block_local(async {
            let (mut stream, connected) = connected(("", "")).await;
            let (socket, _reader) = connected.ok().unwrap();
            for size in [0, 125, 126, 65535, 65536, 1 << 20] {
                let payload: Vec<u8> = (0..size).map(|i| i as u8).collect();
                let read = async {
                    let (first, second) = (stream.read_u8().await?, stream.read_u8().await?);
                    let length = match second & 127 {
                        126 => u64::from(stream.read_u16().await?),
                        127 => stream.read_u64().await?,
                        short => u64::from(short),
                    };
                    assert_eq!((first, second & 128, length), (0x81, 128, size as u64));
                    let mut body = vec![0; 4 + size];
                    stream.read_exact(&mut body).await?;
                    let (mask, body) = body.split_at(4);
                    let body = body.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]);
                    std::io::Result::Ok(body.collect::<Vec<u8>>())
                };
                let read = tokio::time::timeout(secs(2.0), read);
                let (sent, read) = tokio::join!(socket.frame(1, &payload), read);
                assert!(sent.is_ok() && read.unwrap().unwrap() == payload, "{size}");
            }
            assert!(socket.frame(1, &vec![0; (1 << 20) + 1]).await.is_err());
        });
    }

    #[test]
    fn closing_ends_a_read_while_the_server_stays() {
        crate::testing::block_local(async {
            let (_stream, connected) = connected(("", "")).await;
            let (socket, _reader) = connected.ok().unwrap();
            socket.close().await;
            let closed = tokio::time::timeout(secs(2.0), socket.closed()).await;
            assert!(closed.is_ok());
            assert!(socket.send(&Command::Pause).await.is_err());
        });
    }

    #[test]
    fn an_upgrade_answer_with_one_fault_is_refused() {
        let accepts = |part: &str, other: &str| {
            crate::testing::block_local(async { connected((part, other)).await.1.is_ok() })
        };
        assert!(accepts(
            "Connection: Upgrade",
            "connection: keep-alive, upgrade"
        ));
        for (part, other) in [
            ("101", "200"),
            ("Upgrade: websocket", "Upgrade: h2c"),
            ("Connection: Upgrade", "Connection: close"),
            ("Accept: ", "Accept: x"), // it does not know the client's key
            ("Connection", "Sec-WebSocket-Extensions: x\r\nConnection"),
            ("Connection", "Upgrade: websocket\r\nConnection"), // twice
        ] {
            assert!(!accepts(part, other), "{other}");
        }
        // 129 bytes without the filling: the status, three headers and the blank line
        for (size, accepted) in [(16389, true), (16390, false)] {
            let filling = format!("X: {}\r\nConnection", "x".repeat(size - 129 - 5));
            assert_eq!(accepts("Connection", &filling), accepted, "{size}");
        }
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
                    let position = state.position.0.unwrap();
                    prop_assert!(position.position_ms.is_some_and(|p| p >= 0.0));
                    prop_assert!(position.speed.is_some_and(f64::is_finite));
                }
                client.accept_seek(seek);
                client.snapshot();
            }
            for event in hello(true) {
                client.event(&event);
            }
            let state = client.snapshot().unwrap();
            prop_assert_eq!(state.item.unwrap().uri, TRACK);
            prop_assert_eq!((state.volume.0, *state.is_active), (Some(55.into()), Some(true)));
        }

        #[test]
        fn commands_carry_only_values_in_range(value in any_json(), n in -10.0..120.0) {
            for command in ["pause", "play", "queue", "seek", "volume", "shuffle", "repeat", "x"] {
                for value in [&value, &json!(n)] {
                    let Ok(control) = control(command, value.clone()) else { continue };
                    let Ok(commands) = commands(&control) else { continue };
                    for sent in commands {
                        let fine = match sent {
                            Command::SetVolume { volume } => (0..=100).contains(&volume),
                            Command::Seek { position_ms } => position_ms >= 0,
                            Command::SetShuffle { .. } => command == "shuffle",
                            Command::Pause => command == "pause",
                            Command::Play { uri } => command == "play" && uri.is_none(),
                            _ => false,
                        };
                        prop_assert!(fine, "{}", command);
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
