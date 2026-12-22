// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What the panel sees and does (2.x's `service.py`): Spotify reads cached and deduplicated, the local player as the
//! authority while it plays, device selection confirmed by reads, the audio balance, the commands.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use crate::py::truthy;
use dk::Error;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::audio::AudioMixer;
use crate::media::{ConnectDevice, Image, List, Maybe, Object, PlayerState, image, uri_value};
use crate::paste::PhonePaste;
use crate::router::{Engine, Player};
use crate::soloist::Event;
use crate::sp::{code, get, int, is_sp, mono, now_ms, or, real, retry_after, sp, spe, trunc};
use crate::spotify::Spotify;

const DEVICE_SELECTION_TIMEOUT: f64 = 20.0;
const DEVICE_SELECTION_POLL: f64 = 0.75;
const AUTO_SELECT_TIMEOUT: f64 = 120.0;
const AUTO_SELECT_POLL: f64 = 0.5;
const AUTO_SELECT_SETTLE: f64 = 1.0;
const AUTO_SELECT_RETRIES: [f64; 5] = [0.5, 1.0, 2.0, 4.0, 8.0];
/// The unload ends within this: the shim waits 4 s for it.
const UNLOAD_SECONDS: f64 = 3.5;
/// The most of it that waits for a refresh of the sign-in.
const REFRESH_SECONDS: f64 = 2.0;
const LOCAL_SOURCES: [&str; 2] = ["soloist", "flatpak"];
const BALANCE_HERE_ONLY: &str = "Balance works when Spotify plays on this handheld.";

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(if s.is_finite() { s.max(0.0) } else { 0.0 })
}

/// `(value or {}).get(key)` of a value of ours (always a dict or None).
fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    get(value, key)
}

fn source_is_local(state: &Value) -> bool {
    field(state, "source")
        .as_str()
        .is_some_and(|s| LOCAL_SOURCES.contains(&s))
}

/// `plays_here(state)`: Spotify plays on this handheld (Soloist or Flatpak), the only music the balance may change.
fn plays_here(state: &Value) -> bool {
    source_is_local(state)
}

/// Python's `a + b` of two JSON numbers.
fn add(a: &Value, b: f64) -> Value {
    match (int(a), b.fract() == 0.0) {
        (Some(i), true) => json!(i + b as i64),
        _ => crate::sp::num_f(real(a).unwrap_or(0.0) + b),
    }
}

/// Python's `min(a, b)` of two numbers (the first when equal).
fn min_value(a: &Value, b: &Value) -> Value {
    match (real(a), real(b)) {
        (Some(x), Some(y)) if y < x => b.clone(),
        _ => a.clone(),
    }
}

struct Flight {
    result: RefCell<Option<Result<Value, Error>>>,
    done: Event,
    handle: RefCell<Option<JoinHandle<()>>>,
}

impl Flight {
    async fn wait(&self) -> Result<Value, Error> {
        loop {
            if let Some(result) = self.result.borrow().clone() {
                return result;
            }
            self.done.wait().await;
        }
    }

    fn cancel(&self) {
        if let Some(handle) = self.handle.borrow_mut().take() {
            handle.abort();
        }
        if self.result.borrow().is_none() {
            *self.result.borrow_mut() = Some(Err(Error::new("CancelledError", "")));
        }
        self.done.set();
    }
}

#[derive(Clone)]
pub struct Accepted {
    pub state: Value,
    pub until: f64,
    pub generation: u64,
    pub epoch: u64,
    pub started_at: i64,
}

pub struct Selection {
    pub device: Value,
    pub pending: Cell<bool>,
    pub error: RefCell<Option<String>>,
    pub epoch: u64,
    pub until: Cell<f64>,
    pub waiting: Cell<bool>,
}

type Identity = (u64, u64, String);
/// A failed quick read: the (generation, epoch) it belongs to, its error and until when it is not retried.
type QuickError = ((u64, u64), Error, f64);
/// A playlist's acknowledged version: the account epoch, the current snapshot and the stale ones Spotify may still
/// report.
pub(crate) type PlaylistVersion = (u64, String, Vec<String>);

/// `GET /me`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Profile {
    id: Maybe<String>,
    display_name: Maybe<String>,
    images: List<Image>,
}

/// `GET /me/player/devices`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Devices {
    devices: List<ConnectDevice>,
}

/// `GET /me/player/queue`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Queue {
    queue: List<Object>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Quick {
    Profile,
    Playback,
}

impl Quick {
    fn key(self) -> &'static str {
        match self {
            Quick::Profile => "profile",
            Quick::Playback => "playback",
        }
    }
}

pub struct Service {
    pub spotify: Rc<Spotify>,
    pub player: Rc<Player>,
    pub mixer: Option<Rc<AudioMixer>>,
    home: String,
    pub paste: RefCell<Option<Rc<PhonePaste>>>,
    audio_lock: Mutex<()>,
    command_lock: Mutex<()>,
    pub(crate) catalog_lock: Mutex<()>,
    pub(crate) timer_lock: Mutex<()>,
    cache: RefCell<Vec<(String, (f64, Value))>>,
    inflight: RefCell<Vec<(Identity, Rc<Flight>)>>,
    pub(crate) generation: Cell<u64>,
    accepted_playback: RefCell<Option<Accepted>>,
    balance_target: RefCell<Option<(u64, bool)>>,
    balance_error: RefCell<Option<String>>,
    balance_retry_at: Cell<f64>,
    balance_transfer: RefCell<Option<(u64, Value, f64)>>,
    quick_epoch: Cell<u64>,
    quick_reads: RefCell<Vec<(Identity, u64)>>,
    quick_errors: RefCell<Vec<(String, QuickError)>>,
    quick_tasks: RefCell<Vec<(u64, tokio::task::AbortHandle)>>,
    quick_balance_task: RefCell<Option<JoinHandle<()>>>,
    quick_startup_until: Cell<Option<f64>>,
    next_task: Cell<u64>,
    pub(crate) closed: Cell<bool>,
    // the catalog's
    pub(crate) timer_task: RefCell<Option<(u64, JoinHandle<()>)>>,
    pub(crate) timer_deadline: Cell<Option<f64>>,
    pub(crate) timer_ends: Cell<Option<i64>>,
    pub(crate) timer_error: RefCell<Option<String>>,
    pub(crate) catalog_epoch: Cell<u64>,
    pub(crate) playlist_versions: RefCell<Vec<(String, PlaylistVersion)>>,
    // the local player's
    local_device_id: RefCell<Value>,
    local_blocked: Cell<bool>,
    local_transfer_target: RefCell<Option<(u64, u64, Value)>>,
    local_pause_revision: RefCell<Option<Value>>,
    device_selection: RefCell<Option<Rc<Selection>>>,
    device_selection_task: RefCell<Option<JoinHandle<()>>>,
    auto_select_task: RefCell<Option<JoinHandle<()>>>,
    auto_select_generation: Cell<u64>,
    auto_select_error: RefCell<Option<String>>,
    cloud_ready_at: Cell<Option<f64>>,
}

impl Service {
    pub fn new(
        spotify: Rc<Spotify>,
        player: Rc<Player>,
        mixer: Option<Rc<AudioMixer>>,
        home: String,
    ) -> Rc<Self> {
        player.bind_spotify(spotify.clone());
        let epoch = spotify.epoch();
        let service = Rc::new(Self {
            spotify,
            player,
            mixer,
            home,
            paste: RefCell::new(None),
            audio_lock: Mutex::new(()),
            command_lock: Mutex::new(()),
            catalog_lock: Mutex::new(()),
            timer_lock: Mutex::new(()),
            cache: RefCell::new(vec![]),
            inflight: RefCell::new(vec![]),
            generation: Cell::new(0),
            accepted_playback: RefCell::new(None),
            balance_target: RefCell::new(None),
            balance_error: RefCell::new(None),
            balance_retry_at: Cell::new(0.0),
            balance_transfer: RefCell::new(None),
            quick_epoch: Cell::new(epoch),
            quick_reads: RefCell::new(vec![]),
            quick_errors: RefCell::new(vec![]),
            quick_tasks: RefCell::new(vec![]),
            quick_balance_task: RefCell::new(None),
            quick_startup_until: Cell::new(None),
            next_task: Cell::new(0),
            closed: Cell::new(false),
            timer_task: RefCell::new(None),
            timer_deadline: Cell::new(None),
            timer_ends: Cell::new(None),
            timer_error: RefCell::new(None),
            catalog_epoch: Cell::new(epoch),
            playlist_versions: RefCell::new(vec![]),
            local_device_id: RefCell::new(Value::Null),
            local_blocked: Cell::new(false),
            local_transfer_target: RefCell::new(None),
            local_pause_revision: RefCell::new(None),
            device_selection: RefCell::new(None),
            device_selection_task: RefCell::new(None),
            auto_select_task: RefCell::new(None),
            auto_select_generation: Cell::new(0),
            auto_select_error: RefCell::new(None),
            cloud_ready_at: Cell::new(None),
        });
        let this = Rc::downgrade(&service);
        let save: crate::paste::Save = Rc::new(move |client_id, key| {
            let this = this.clone();
            Box::pin(async move {
                match this.upgrade() {
                    Some(service) => service.save_pasted(client_id, key).await,
                    None => Ok(()),
                }
            })
        });
        *service.paste.borrow_mut() = Some(PhonePaste::new(save));
        service
    }

    fn paste(&self) -> Rc<PhonePaste> {
        self.paste.borrow().clone().expect("set in new")
    }

    pub fn local_device(&self) -> &'static str {
        self.player.local_device()
    }

    fn task_id(&self) -> u64 {
        let id = self.next_task.get();
        self.next_task.set(id + 1);
        id
    }

    // ---- the cache -------------------------------------------------------------------------------------------

    pub(crate) fn cache_get(&self, key: &str) -> Option<(f64, Value)> {
        self.cache
            .borrow()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    pub(crate) fn cache_set(&self, key: &str, value: (f64, Value)) {
        let mut cache = self.cache.borrow_mut();
        match cache.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value,
            None => cache.push((key.to_owned(), value)),
        }
    }

    pub(crate) fn cache_pop(&self, key: &str) {
        self.cache.borrow_mut().retain(|(k, _)| k != key);
    }

    fn quick_error_pop(&self, key: &str) {
        self.quick_errors.borrow_mut().retain(|(k, _)| k != key);
    }

    fn identity(&self) -> (u64, u64) {
        (self.generation.get(), self.spotify.epoch())
    }

    /// `cached(key, loader, ttl)`: a fresh cached value, else one shared load (it goes on when its caller goes away).
    pub(crate) async fn cached<F, Fut>(
        self: &Rc<Self>,
        key: &str,
        loader: F,
        ttl: f64,
    ) -> Result<Value, Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, Error>> + 'static,
    {
        if let Some((expires, value)) = self.cache_get(key)
            && expires > mono()
        {
            return Ok(value);
        }
        let (generation, epoch) = self.identity();
        let identity: Identity = (generation, epoch, key.to_owned());
        let existing = self
            .inflight
            .borrow()
            .iter()
            .find(|(i, _)| *i == identity)
            .map(|(_, f)| f.clone());
        if let Some(flight) = existing {
            return flight.wait().await;
        }
        let flight = Rc::new(Flight {
            result: RefCell::new(None),
            done: Event::default(),
            handle: RefCell::new(None),
        });
        let load = loader();
        let (this, owned, retired) = (Rc::downgrade(self), flight.clone(), identity.clone());
        let handle = tokio::task::spawn_local(async move {
            let result = dk::caught_async(load).await;
            *owned.result.borrow_mut() = Some(result);
            owned.handle.borrow_mut().take();
            owned.done.set();
            if let Some(service) = this.upgrade() {
                service
                    .inflight
                    .borrow_mut()
                    .retain(|(i, f)| !(*i == retired && Rc::ptr_eq(f, &owned)));
            }
        });
        if flight.result.borrow().is_none() {
            *flight.handle.borrow_mut() = Some(handle);
            self.inflight.borrow_mut().push((identity, flight.clone()));
        }
        let result = flight.wait().await?;
        if (generation, epoch) == self.identity() {
            let mut expires = mono() + ttl;
            if key == "playback"
                && let Some(accepted) = self.accepted_playback.borrow().as_ref()
                && result == accepted.state
            {
                expires = expires.min(accepted.until);
            }
            self.cache_set(key, (expires, result.clone()));
            let mut cache = self.cache.borrow_mut();
            while cache.len() > 64 {
                cache.remove(0);
            }
        }
        Ok(result)
    }

    // ---- auto-selection --------------------------------------------------------------------------------------

    /// Select the local receiver after the user explicitly starts its player.
    pub fn start_auto_select(self: &Rc<Self>) {
        if self.player.kind() == Engine::Flatpak && self.player.owned_device_id().is_none() {
            return; // the first link needs real desktop playback, not a guessed device name
        }
        if self.closed.get() {
            return;
        }
        if self
            .auto_select_task
            .borrow()
            .as_ref()
            .is_some_and(|t| !t.is_finished())
        {
            return;
        }
        self.auto_select_generation
            .set(self.auto_select_generation.get() + 1);
        *self.auto_select_error.borrow_mut() = None;
        let (this, generation) = (self.clone(), self.auto_select_generation.get());
        *self.auto_select_task.borrow_mut() = Some(tokio::task::spawn_local(async move {
            this.auto_select_local(generation).await
        }));
    }

    pub async fn cancel_auto_select(&self) {
        self.auto_select_generation
            .set(self.auto_select_generation.get() + 1);
        let task = self.auto_select_task.borrow_mut().take();
        *self.auto_select_error.borrow_mut() = None;
        if let Some(task) = task
            && Some(task.id()) != tokio::task::try_id()
        {
            task.abort();
            let _ = task.await;
        }
    }

    fn auto_select_running(&self) -> bool {
        self.auto_select_task
            .borrow()
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    async fn auto_select_local(self: Rc<Self>, generation: u64) {
        let result = dk::caught_async(self.auto_select_steps(generation)).await;
        if result.is_err() {
            *self.auto_select_error.borrow_mut() = Some(
                "The local playback device could not be selected. Start it again in Settings."
                    .into(),
            );
        }
        let current =
            self.auto_select_task.borrow().as_ref().map(JoinHandle::id) == tokio::task::try_id();
        if current {
            self.auto_select_task.borrow_mut().take();
        }
        let succeeded = !self.closed.get()
            && generation == self.auto_select_generation.get()
            && self.auto_select_error.borrow().is_none();
        if succeeded
            && let Ok(state) = self.owned_playback(&Value::Null, false)
            && !state.is_null()
        {
            self.schedule_quick_balance(&state, self.identity());
        }
    }

    async fn auto_select_steps(self: &Rc<Self>, generation: u64) -> Result<(), Error> {
        let deadline = mono() + AUTO_SELECT_TIMEOUT;
        let mut failures = 0;
        let (mut ready_since, mut active_since, mut activations): (Option<f64>, Option<f64>, u32) =
            (None, None, 0);
        let fail = |text: &str| *self.auto_select_error.borrow_mut() = Some(text.into());
        while !self.closed.get() && generation == self.auto_select_generation.get() {
            if mono() >= deadline {
                fail("The local player is still connecting. Start it again in Settings to retry.");
                return Ok(());
            }
            let status = self.player.status();
            let now = mono();
            let active = status.active || self.player.local_active();
            let local = self.player.local_snapshot();
            let ready = status.ready;
            if active && local.as_ref().is_some_and(|l| l.playing()) && activations == 0 {
                return Ok(()); // never interrupt music the user already started
            }
            if ready {
                ready_since = ready_since.or(Some(now));
            } else {
                (ready_since, active_since) = (None, None);
            }
            if active && ready {
                let since = *active_since.get_or_insert(now);
                if local.is_some() && now - since >= AUTO_SELECT_SETTLE {
                    return Ok(());
                }
                tokio::time::sleep(secs(AUTO_SELECT_POLL)).await;
                continue;
            }
            if active_since.is_some() {
                // Soloist can briefly restore active=true while loading its saved session, then reset to inactive:
                // wait for that restore to settle before the first (or one corrective) activation.
                (active_since, ready_since) = (None, Some(now));
            }
            let epoch = self.spotify.epoch();
            let weak = Rc::downgrade(self);
            let allowed: Rc<dyn Fn() -> bool> = Rc::new(move || {
                weak.upgrade().is_some_and(|s| {
                    !s.closed.get()
                        && generation == s.auto_select_generation.get()
                        && epoch == s.spotify.epoch()
                        && s.spotify.connected()
                        && !s.spotify.pending()
                })
            });
            if !allowed() {
                tokio::time::sleep(secs(AUTO_SELECT_POLL)).await;
                continue;
            }
            if !ready {
                if self.player.can_recover_login() && status.ws_connected {
                    // A paired engine can start before the network does and stay logged out: prove connectivity
                    // independently before the runtime's bounded login recovery.
                    self.schedule_quick_read(Quick::Profile, 3600.0);
                    if self
                        .cloud_ready_at
                        .get()
                        .is_some_and(|at| mono() - at < 30.0)
                    {
                        let _command = self.command_lock.lock().await;
                        if allowed() {
                            self.player.recover_login(allowed.clone()).await?;
                        }
                    }
                }
                tokio::time::sleep(secs(AUTO_SELECT_POLL)).await;
                continue;
            }
            if now - ready_since.unwrap_or(now) < AUTO_SELECT_SETTLE {
                tokio::time::sleep(secs(AUTO_SELECT_POLL)).await;
                continue;
            }
            if activations >= 2 {
                fail("The local device did not stay active. Choose it again in Playback device.");
                return Ok(());
            }
            let attempt: Result<bool, Error> = async {
                let _command = self.command_lock.lock().await;
                if !allowed() {
                    return Ok(true);
                }
                self.player.activate_local(&*allowed).await?;
                activations += 1;
                if !allowed() {
                    return Ok(false);
                }
                // Activation selects the receiver and never plays: a session Connect moved here playing is paused at
                // once, so the start stays silent.
                let local = self.player.local_snapshot();
                if local.is_some_and(|l| *l.is_active == Some(true) && l.playing()) {
                    self.player.local_command("pause", &Value::Null).await?;
                }
                self.local_blocked.set(false);
                *self.local_transfer_target.borrow_mut() = None;
                self.cache_pop("playback");
                self.quick_error_pop("playback");
                (active_since, ready_since) = (None, Some(mono()));
                Ok(true)
            }
            .await;
            match attempt {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) if is_sp(&e) => {
                    // Only a refusal before the command left is safe to retry: an uncertain activation must not take
                    // a receiver again and again.
                    if code(&e) != "local_unavailable" || failures >= AUTO_SELECT_RETRIES.len() {
                        fail(e.message());
                        return Ok(());
                    }
                    let delay = AUTO_SELECT_RETRIES[failures];
                    failures += 1;
                    tokio::time::sleep(secs(delay.min((deadline - mono()).max(0.0)))).await;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // ---- audio -----------------------------------------------------------------------------------------------

    pub fn audio_status(&self) -> Value {
        let store = &self.spotify.store;
        let balance = match int(&store.get_or("audio_balance", json!(50))) {
            Some(b) if (0..=100).contains(&b) => b,
            _ => 50,
        };
        let mut result = json!({"mode": if store.get("audio_mode") == "balance" { "balance" } else { "separate" },
                                "balance": balance});
        let mixer = match &self.mixer {
            Some(mixer) => mixer.status(),
            None => json!({"supported": false, "otherVolume": 100, "otherStreams": 0,
                           "error": "Local audio control is unavailable."}),
        };
        for (k, v) in mixer.as_object().expect("an object") {
            result[k] = v.clone();
        }
        if result["mode"] == "balance"
            && let Some(error) = self.balance_error.borrow().clone()
            && !truthy(&result["error"])
        {
            result["error"] = json!(error);
        }
        result
    }

    /// A transaction and its rollback always address the same, local player: never a remote Connect device.
    async fn balance_volume(&self, state: &Value, value: i64, remember: bool) -> Result<(), Error> {
        let active = field(state, "device").clone();
        self.player.local_command("volume", &json!(value)).await?;
        let latest = self.cache_get("playback");
        if !remember
            || latest.is_some_and(|(_, l)| {
                !crate::py::eq(field(field(&l, "device"), "id"), field(&active, "id"))
            })
        {
            return Ok(());
        }
        self.invalidate_after_command("volume", &json!(value));
        if self.accepted_playback.borrow().is_none() {
            let mut state = state.clone();
            let mut device = active.clone();
            device["volume"] = json!(value);
            state["device"] = device;
            self.cache_set("playback", (mono() + 10.0, state));
        }
        Ok(())
    }

    async fn apply_balance(
        &self,
        state: &Value,
        balance: i64,
        settings: &Value,
        persist: bool,
        remember: bool,
    ) -> Result<(), Error> {
        let active = field(state, "device");
        if !plays_here(state) {
            return Err(sp(BALANCE_HERE_ONLY, "audio"));
        }
        if !truthy(active) || truthy(field(active, "restricted")) {
            return Err(sp(
                "Choose an available playback device first.",
                "no_device",
            ));
        }
        let previous = int(field(active, "volume")).filter(|v| (0..=100).contains(v));
        let Some(previous) = previous.filter(|_| truthy(field(active, "supportsVolume"))) else {
            return Err(sp(
                "This player does not support volume control; balance cannot be applied.",
                "audio",
            ));
        };
        // The centre keeps both sources at full volume; each half of the slider lowers only the other side.
        let music_volume = (2 * balance).min(100);
        let other_volume = (2 * (100 - balance)).min(100);
        let mixer = self.mixer.clone().expect("checked by the callers");
        self.balance_volume(state, music_volume, remember).await?;
        let result: Result<(), Error> = async {
            mixer.set_volume(&json!(other_volume)).await?;
            if persist {
                self.spotify.store.update(&[
                    ("audio_mode", json!("balance")),
                    ("audio_balance", json!(balance)),
                ])?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let mut rollback_failed = mixer.set_volume(&settings["otherVolume"]).await.is_err();
            rollback_failed |= self
                .balance_volume(state, previous, remember)
                .await
                .is_err();
            if rollback_failed {
                return Err(sp(
                    "The balance change failed and some levels could not be restored. Check both volume controls.",
                    "audio",
                ));
            }
            if is_sp(&error) {
                return Err(error);
            }
            return Err(sp(
                "Cannot save the balance setting. The previous volumes were restored.",
                "audio",
            ));
        }
        *self.balance_target.borrow_mut() = Some(self.balance_key(state));
        *self.balance_error.borrow_mut() = None;
        self.balance_retry_at.set(0.0);
        Ok(())
    }

    /// Nothing to balance while Spotify plays elsewhere or not at all: the other apps play at full volume.
    async fn release_balance(&self, settings: &Value) -> Result<(), Error> {
        if let Some(mixer) = &self.mixer
            && truthy(&settings["supported"])
            && settings["otherVolume"] != json!(100)
        {
            mixer.set_volume(&json!(100)).await?;
        }
        *self.balance_target.borrow_mut() = Some((self.spotify.epoch(), false));
        *self.balance_error.borrow_mut() = None;
        self.balance_retry_at.set(0.0);
        Ok(())
    }

    /// The handheld stopped playing: the other apps get full volume now, not after the next Spotify read.
    async fn release_here(&self) {
        let _audio = self.audio_lock.lock().await;
        let settings = self.audio_status();
        if settings["mode"] != "balance" {
            return;
        }
        if let Err(e) = self.release_balance(&settings).await {
            *self.balance_error.borrow_mut() = Some(match is_sp(&e) {
                true => e.message().to_owned(),
                false => "Cannot restore the volume of other apps.".into(),
            });
            self.balance_retry_at.set(mono() + 10.0);
        }
    }

    /// The balance is applied once per local session (not per Connect ID) and released once elsewhere.
    fn balance_key(&self, state: &Value) -> (u64, bool) {
        (self.spotify.epoch(), plays_here(state))
    }

    async fn sync_balance(
        self: &Rc<Self>,
        state: &Value,
        identity: (u64, u64),
    ) -> Result<Value, Error> {
        if field(state, "source") == "selection" || identity != self.identity() {
            return Ok(state.clone());
        }
        let active = field(state, "device").clone();
        let transfer = self.balance_transfer.borrow().clone();
        if let Some((epoch, id, _)) = transfer
            && epoch == self.spotify.epoch()
            && crate::py::eq(&id, field(&active, "id"))
        {
            *self.balance_transfer.borrow_mut() = None;
        }
        let target = self.balance_key(state);
        if self.audio_status()["mode"] != "balance"
            || Some(target) == *self.balance_target.borrow()
            || mono() < self.balance_retry_at.get()
        {
            return Ok(state.clone());
        }
        let _audio = self.audio_lock.lock().await;
        let _command = self.command_lock.lock().await;
        if identity != self.identity() {
            return Ok(state.clone());
        }
        let settings = self.audio_status();
        if settings["mode"] != "balance" || Some(target) == *self.balance_target.borrow() {
            return Ok(state.clone());
        }
        let pending = self.balance_transfer.borrow().clone();
        if let Some((epoch, id, until)) = pending
            && epoch == self.spotify.epoch()
            && mono() < until
        {
            if !truthy(&active) || !crate::py::eq(field(&active, "id"), &id) {
                return Ok(state.clone()); // Spotify can briefly report the device we just left
            }
            *self.balance_transfer.borrow_mut() = None;
        }
        let result: Result<(), Error> = async {
            if !plays_here(state) {
                return self.release_balance(&settings).await;
            }
            if self.mixer.is_none() || !truthy(&settings["supported"]) {
                return Err(sp("Local audio control is unavailable.", "audio"));
            }
            let balance = int(&settings["balance"]).unwrap_or(50);
            self.apply_balance(state, balance, &settings, false, true)
                .await
        }
        .await;
        match result {
            Ok(()) if !plays_here(state) => return Ok(state.clone()),
            Ok(()) => {}
            Err(e) => {
                *self.balance_error.borrow_mut() = Some(match is_sp(&e) {
                    true => e.message().to_owned(),
                    false => "Cannot apply the saved audio balance.".into(),
                });
                self.balance_retry_at.set(mono() + 10.0);
            }
        }
        Ok(self
            .cache_get("playback")
            .map_or_else(|| state.clone(), |(_, v)| v))
    }

    pub async fn audio(self: &Rc<Self>, action: &Value, value: &Value) -> Result<(), Error> {
        if action == "mode" {
            if !crate::sp::one_of(value, &["separate", "balance"]) {
                return Err(sp("Invalid volume slider mode.", "audio"));
            }
        } else if !crate::sp::one_of(action, &["other", "balance"])
            || !int(value).is_some_and(|v| (0..=100).contains(&v))
        {
            return Err(sp("Choose a volume from 0 to 100.", "audio"));
        }
        let _audio = self.audio_lock.lock().await;
        let settings = self.audio_status();
        if action == "other" {
            if settings["mode"] != "separate" {
                return Err(sp("Use the balance slider in Balance mode.", "audio"));
            }
            let Some(mixer) = self
                .mixer
                .clone()
                .filter(|_| truthy(&settings["supported"]))
            else {
                return Err(sp("Local audio control is unavailable.", "audio"));
            };
            mixer.set_volume(value).await?;
            return Ok(());
        }
        let _command = self.command_lock.lock().await;
        if action == "mode" && value == "separate" {
            self.spotify
                .store
                .update(&[("audio_mode", json!("separate"))])?;
            *self.balance_target.borrow_mut() = None;
            *self.balance_error.borrow_mut() = None;
            return Ok(());
        }
        if action == "balance" && settings["mode"] != "balance" {
            return Err(sp("Select Balance mode first.", "audio"));
        }
        if !truthy(&settings["supported"]) || self.mixer.is_none() {
            return Err(sp("Local audio control is unavailable.", "audio"));
        }
        let balance = match action == "mode" {
            true => int(&settings["balance"]).unwrap_or(50),
            false => int(value).expect("checked above"),
        };
        let state = self.owned_playback(&Value::Null, false)?;
        if !plays_here(&state) {
            if action == "balance" {
                return Err(sp(BALANCE_HERE_ONLY, "audio"));
            }
            self.release_balance(&settings).await?;
            self.spotify.store.update(&[
                ("audio_mode", json!("balance")),
                ("audio_balance", json!(balance)),
            ])?;
            return Ok(());
        }
        self.apply_balance(&state, balance, &settings, true, true)
            .await
    }

    // ---- accepted commands -----------------------------------------------------------------------------------

    pub fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
        self.cache.borrow_mut().clear();
        *self.accepted_playback.borrow_mut() = None;
    }

    /// Keep an acknowledged action usable while Spotify's read API catches up.
    fn accept_transport(&self, state: &Value, playing: bool, started_at: i64) {
        let now = now_ms();
        let mut progress = state.get("progress").cloned().unwrap_or(json!(0));
        if truthy(field(state, "playing")) {
            let updated = state.get("updatedAt").cloned().unwrap_or(json!(now));
            progress = add(
                &progress,
                (now as f64 - real(&updated).unwrap_or(now as f64)).max(0.0),
            );
        }
        let duration = field(state, "track")
            .get("duration")
            .cloned()
            .unwrap_or(json!(0));
        let mut disallows = field(state, "disallows")
            .as_object()
            .cloned()
            .unwrap_or_default();
        disallows.shift_remove(if playing { "pausing" } else { "resuming" });
        let mut accepted = state.clone();
        accepted["playing"] = json!(playing);
        accepted["progress"] = match truthy(&duration) {
            true => min_value(&progress, &duration),
            false => progress,
        };
        accepted["updatedAt"] = json!(now);
        accepted["disallows"] = Value::Object(disallows);
        self.generation.set(self.generation.get() + 1);
        // Pausing does not change the profile, library, queue or available devices.
        self.cache_set("playback", (mono() + 10.0, accepted.clone()));
        *self.accepted_playback.borrow_mut() = Some(Accepted {
            state: accepted,
            until: mono() + 30.0,
            generation: self.generation.get(),
            epoch: self.spotify.epoch(),
            started_at,
        });
    }

    pub(crate) fn invalidate_after_command(&self, command: &str, value: &Value) {
        let pending = self.accepted_playback.borrow().clone();
        let profile = self.cache_get("profile");
        self.invalidate();
        if let Some(profile) = profile {
            // A command never changes the account (a new account has a new epoch): no new GET /me after it.
            self.cache_set("profile", profile);
        }
        let Some(pending) = pending else { return };
        if ![
            "volume", "shuffle", "repeat", "seek", "save", "unsave", "queue", "library",
        ]
        .contains(&command)
        {
            return;
        }
        if pending.until <= mono() || pending.epoch != self.spotify.epoch() {
            return;
        }
        let mut state = pending.state.clone();
        match command {
            "volume" => state["device"]["volume"] = json!(trunc(value)),
            "seek" => {
                state["progress"] = json!(trunc(value));
                state["updatedAt"] = json!(now_ms());
            }
            "shuffle" | "repeat" => state[command] = value.clone(),
            _ => {}
        }
        // Unrelated successful commands cannot resurrect an older playing state.
        *self.accepted_playback.borrow_mut() = Some(Accepted {
            state: state.clone(),
            generation: self.generation.get(),
            ..pending.clone()
        });
        self.cache_set("playback", ((mono() + 10.0).min(pending.until), state));
    }

    fn reconcile_playback(&self, state: &Value, generation: u64) -> Value {
        let Some(pending) = self.accepted_playback.borrow().clone() else {
            return state.clone();
        };
        if pending.epoch != self.spotify.epoch() || mono() >= pending.until {
            *self.accepted_playback.borrow_mut() = None;
            return state.clone();
        }
        let accepted = &pending.state;
        if truthy(state) && generation == pending.generation {
            let same_device = crate::py::eq(
                field(field(state, "device"), "id"),
                field(field(accepted, "device"), "id"),
            );
            let same_track = crate::py::eq(
                field(field(state, "track"), "uri"),
                field(field(accepted, "track"), "uri"),
            );
            // An old request cannot confirm or cancel a newer accepted command.
            if !same_device || !same_track || truthy(field(field(state, "device"), "restricted")) {
                *self.accepted_playback.borrow_mut() = None;
                return state.clone();
            }
            // The same playing flag may belong to an earlier pause/resume cycle: a missing or skewed provider time
            // uses the bounded grace instead.
            let timestamp = field(state, "sourceTimestamp");
            let fresh = timestamp.is_number()
                && real(timestamp).is_some_and(|t| t >= pending.started_at as f64);
            if crate::py::eq(field(state, "playing"), field(accepted, "playing")) && fresh {
                *self.accepted_playback.borrow_mut() = None;
                return state.clone();
            }
        }
        accepted.clone()
    }

    // ---- snapshots -------------------------------------------------------------------------------------------

    fn local_snapshot(&self) -> Value {
        let mut player = json!(self.player.status());
        player["selecting"] = json!(self.auto_select_running());
        player["selectionError"] = json!(*self.auto_select_error.borrow());
        let store = &self.spotify.store;
        let client = store
            .text("setup_client_id")
            .or_else(|| store.text("client_id"));
        let mut result = json!({"connected": self.spotify.connected(), "connecting": self.spotify.pending(),
            "authError": *self.spotify.auth_error.borrow(), "clientId": client.unwrap_or_default(),
            "pasting": self.paste().status(),
            "profile": null, "playback": null, "playbackError": null, "player": player,
            "audio": self.audio_status(), "deviceSelection": self.device_selection_status(), "home": self.home});
        for (k, v) in self.feature_snapshot().as_object().expect("an object") {
            result[k] = v.clone();
        }
        result
    }

    pub fn device_selection_status(&self) -> Value {
        let selection = self.device_selection.borrow().clone();
        let Some(selection) = selection else {
            return Value::Null;
        };
        if selection.epoch != self.spotify.epoch()
            || (!selection.pending.get()
                && !selection.waiting.get()
                && mono() > selection.until.get())
        {
            *self.device_selection.borrow_mut() = None;
            return Value::Null;
        }
        json!({"device": selection.device, "pending": selection.pending.get(),
               "error": *selection.error.borrow(), "waitingForTrack": selection.waiting.get()})
    }

    fn selection_pending(&self) -> bool {
        truthy(field(&self.device_selection_status(), "pending"))
    }

    fn selected_empty_playback(&self) -> Value {
        let selection = self.device_selection_status();
        if !truthy(field(&selection, "waitingForTrack")) {
            return Value::Null;
        }
        // An empty Connect session cannot always be transferred: keep the acknowledged destination for the next
        // explicit play, without claiming it is the active receiver yet or starting music.
        let mut device = selection["device"].clone();
        device["active"] = json!(false);
        json!({"device": device, "track": null, "playing": false, "progress": 0, "shuffle": false,
               "repeat": "off", "disallows": {}, "source": "selection", "updatedAt": now_ms()})
    }

    pub async fn cancel_device_selection(&self) {
        *self.device_selection.borrow_mut() = None;
        let task = self.device_selection_task.borrow_mut().take();
        if let Some(task) = task
            && Some(task.id()) != tokio::task::try_id()
        {
            task.abort();
            let _ = task.await;
        }
    }

    fn selection_current(&self, selection: &Rc<Selection>) -> bool {
        !self.closed.get()
            && self
                .device_selection
                .borrow()
                .as_ref()
                .is_some_and(|s| Rc::ptr_eq(s, selection))
            && selection.epoch == self.spotify.epoch()
    }

    fn confirm_device_selection(self: &Rc<Self>, selection: &Rc<Selection>, state: &Value) -> bool {
        let active = field(state, "device");
        if !self.selection_current(selection)
            || !truthy(field(active, "active"))
            || !crate::py::eq(field(active, "id"), &selection.device["id"])
        {
            return false;
        }
        selection.pending.set(false);
        selection.waiting.set(false);
        *selection.error.borrow_mut() = None;
        selection.until.set(mono() + 15.0);
        self.cache_set("playback", (mono() + 10.0, state.clone()));
        self.quick_error_pop("playback");
        self.schedule_quick_balance(state, self.identity());
        true
    }

    /// Confirm an acknowledged transfer with reads; never send the transfer again.
    async fn wait_device_selection(self: Rc<Self>, selection: Rc<Selection>) {
        let _ = dk::caught_async(async {
            let deadline = mono() + DEVICE_SELECTION_TIMEOUT;
            while self.selection_current(&selection) && selection.pending.get() {
                let remaining = deadline - mono();
                if remaining <= 0.0 {
                    break;
                }
                let cooldown = (self.spotify.backoff_until() - mono()).max(0.0);
                if cooldown > 0.0 {
                    tokio::time::sleep(secs(cooldown.min(remaining))).await;
                    continue;
                }
                match tokio::time::timeout(secs(remaining), self.remote_playback()).await {
                    Err(_) => break, // asyncio's TimeoutError ends the wait as 2.x's did
                    Ok(Ok(state)) => {
                        if self.selection_current(&selection)
                            && self.confirm_device_selection(&selection, &state)
                        {
                            let _ = self.owned_playback(&state, true);
                            return Ok(());
                        }
                    }
                    Ok(Err(e)) if is_sp(&e) => {
                        if ["auth", "restricted", "tls"].contains(&code(&e)) {
                            *selection.error.borrow_mut() = Some(e.message().to_owned());
                            break;
                        }
                    }
                    Ok(Err(_)) => break,
                }
                tokio::time::sleep(secs(
                    DEVICE_SELECTION_POLL.min((deadline - mono()).max(0.0)),
                ))
                .await;
            }
            Ok(())
        })
        .await;
        if self.selection_current(&selection) && selection.pending.get() {
            selection.pending.set(false);
            selection.until.set(mono() + 30.0);
            let error = selection.error.borrow().clone().unwrap_or_else(|| {
                "Spotify has not confirmed this device yet. Refresh the device list before retrying.".into()
            });
            *selection.error.borrow_mut() = Some(error);
            self.cache_pop("playback");
            self.cache_pop("devices");
        }
    }

    async fn select_device(self: &Rc<Self>, value: &Value) -> Result<(), Error> {
        let valid = value.as_str().is_some_and(|v| {
            v == self.local_device()
                || crate::sp::full_match(v, 1, 128, |b| {
                    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
                })
        });
        if !valid {
            return Err(spe("Invalid playback device."));
        }
        let devices = self.devices().await?;
        let selected = devices
            .iter()
            .find(|d| crate::py::eq(&d["id"], value))
            .cloned();
        let Some(selected) = selected.filter(|s| !truthy(&s["restricted"])) else {
            return Err(spe("That device is unavailable. Refresh the device list."));
        };
        let mut current = self.selected_empty_playback();
        if !truthy(&current) {
            current = self.owned_playback(&Value::Null, false)?;
        }
        if current.is_null() {
            current = match self.cache_get("playback") {
                Some((expires, v)) if expires > mono() => v,
                _ => Value::Null,
            };
        }
        let empty = !current.is_null()
            && !truthy(field(&current, "track"))
            && !truthy(field(&current, "playing"));
        self.cancel_device_selection().await;
        let epoch = self.spotify.epoch();
        let owned = json!(self.player.owned_device_id());
        let local = crate::py::eq(value, &owned) || value == self.local_device();
        if local {
            let weak = Rc::downgrade(self);
            let allowed = move || {
                weak.upgrade()
                    .is_some_and(|s| !s.closed.get() && epoch == s.spotify.epoch())
            };
            self.player.activate_local(&allowed).await?;
        } else {
            let body = json!({"device_ids": [value], "play": false});
            self.spotify
                .request("PUT", "/me/player", &[], Some(&body))
                .await?;
        }
        self.check_epoch(epoch)?;
        self.invalidate_after_command("transfer", value);
        self.local_blocked.set(!local);
        *self.local_transfer_target.borrow_mut() =
            (!local).then(|| (epoch, self.generation.get(), value.clone()));
        if local {
            *self.local_device_id.borrow_mut() = or(&owned, &json!(self.local_device())).clone();
        }
        let selection = Rc::new(Selection {
            device: selected,
            pending: Cell::new(true),
            error: RefCell::new(None),
            epoch,
            until: Cell::new(mono() + 20.0),
            waiting: Cell::new(false),
        });
        *self.device_selection.borrow_mut() = Some(selection.clone());
        if self.audio_status()["mode"] == "balance" {
            *self.balance_transfer.borrow_mut() = Some((epoch, value.clone(), mono() + 30.0));
        }
        if local {
            let state = self.owned_playback(&Value::Null, false)?;
            if self.confirm_device_selection(&selection, &state) {
                return Ok(());
            }
        } else if empty {
            selection.pending.set(false);
            selection.waiting.set(true);
            self.cache_set("playback", (mono() + 3.0, self.selected_empty_playback()));
            return Ok(());
        }
        let this = self.clone();
        *self.device_selection_task.borrow_mut() = Some(tokio::task::spawn_local(
            this.wait_device_selection(selection),
        ));
        Ok(())
    }

    fn clear_local(&self) {
        *self.local_device_id.borrow_mut() = Value::Null;
        self.local_blocked.set(false);
        *self.local_transfer_target.borrow_mut() = None;
        *self.local_pause_revision.borrow_mut() = None;
    }

    /// The owned local player's state while it is the active receiver (null otherwise).
    fn owned_playback(&self, remote: &Value, fresh: bool) -> Result<Value, Error> {
        if fresh {
            self.player.observe_remote(remote)?;
        }
        if truthy(&self.selected_empty_playback()) {
            return Ok(Value::Null);
        }
        let local = self.player.local_snapshot();
        let Some(local) = local.filter(|l| *l.is_active == Some(true)) else {
            self.clear_local();
            if self
                .cache_get("playback")
                .is_some_and(|(_, v)| source_is_local(&v))
            {
                self.cache_pop("playback");
            }
            return Ok(Value::Null);
        };
        let remote = match remote.is_null() {
            true => self.cache_get("playback").map_or(Value::Null, |(_, v)| v),
            false => remote.clone(),
        };
        // The owned active local player is the authority: its Connect ID is associated only when the API's track and
        // device both match, never by name alone.
        let active = field(&remote, "device");
        let local_uri = local.item.as_ref().map_or("", |item| &item.uri);
        let id = field(active, "id");
        let matches = !id.is_null()
            && id != self.local_device()
            && field(active, "active") == &json!(true)
            && field(active, "name") == local.device_name.as_str()
            && !local_uri.is_empty()
            && field(field(&remote, "track"), "uri") == local_uri;
        if self.local_blocked.get() {
            // The first explicit transfer after startup has no local Connect ID yet: only an API read begun after
            // that transfer may establish it; a cached state or a late earlier read must not release this guard.
            let target = self.local_transfer_target.borrow().clone();
            let released = fresh
                && matches
                && target.is_some_and(|(epoch, generation, device)| {
                    epoch == self.spotify.epoch()
                        && generation <= self.generation.get()
                        && crate::py::eq(&device, id)
                });
            if !released {
                return Ok(Value::Null);
            }
            self.local_blocked.set(false);
            *self.local_transfer_target.borrow_mut() = None;
        }
        if matches {
            *self.local_device_id.borrow_mut() = id.clone();
        }
        let device_id = self.local_device_id.borrow().clone();
        let device_id = device_id.as_str().filter(|id| !id.is_empty());
        let state = json!(local.playback(device_id.unwrap_or(self.local_device())));
        let pending = self.accepted_playback.borrow().clone();
        if let Some(pending) = &pending
            && pending.epoch == self.spotify.epoch()
            && pending.until > mono()
            && self.local_pause_revision.borrow().as_ref() == Some(&json!(local.revision))
            && source_is_local(&pending.state)
        {
            return Ok(pending.state.clone());
        }
        if pending.is_some_and(|p| source_is_local(&p.state)) {
            *self.accepted_playback.borrow_mut() = None;
        }
        Ok(state)
    }

    pub(crate) async fn profile_load(self: Rc<Self>) -> Result<Value, Error> {
        let epoch = self.spotify.epoch();
        let profile: Profile = self.spotify.get("/me", &[]).await?.unwrap_or_default();
        self.check_epoch(epoch)?;
        self.cloud_ready_at.set(Some(mono()));
        let saved = self.spotify.store.get("catalog_account_id");
        if let Some(id) = profile.id.text()
            && saved != id
        {
            if truthy(&saved) {
                self.clear_personal_data().await?;
            }
            self.spotify
                .store
                .update(&[("catalog_account_id", json!(id))])?;
        }
        let name = profile.display_name.text().unwrap_or("Spotify listener");
        Ok(json!({"id": *profile.id, "name": name, "image": image(&profile.images)}))
    }

    /// What Spotify says plays, null while nothing does.
    async fn remote_playback(&self) -> Result<Value, Error> {
        let types = [("additional_types", "track,episode".into())];
        let state = self
            .spotify
            .get::<PlayerState>("/me/player", &types)
            .await?;
        Ok(json!(state.map(|state| state.playback())))
    }

    async fn playback_load(self: Rc<Self>) -> Result<Value, Error> {
        let (generation, epoch) = self.identity();
        let state = self.remote_playback().await?;
        let selection = self.device_selection.borrow().clone();
        if let Some(selection) = &selection
            && selection.waiting.get()
            && self.selection_current(selection)
        {
            if (generation, epoch) != self.identity() {
                return Ok(Value::Null);
            }
            if !self.confirm_device_selection(selection, &state) {
                if !truthy(&state) || !truthy(field(&state, "track")) {
                    return Ok(self.selected_empty_playback());
                }
                // A new real session on another receiver supersedes an idle choice.
                *self.device_selection.borrow_mut() = None;
                self.local_blocked.set(false);
                *self.local_transfer_target.borrow_mut() = None;
            }
        }
        if let Some(selection) = &selection
            && selection.pending.get()
            && self.selection_current(selection)
        {
            if (generation, epoch) != self.identity() {
                return Ok(Value::Null);
            }
            if !self.confirm_device_selection(selection, &state) {
                return Ok(Value::Null);
            }
        }
        if epoch == self.spotify.epoch() {
            self.cloud_ready_at.set(Some(mono()));
        }
        let owned = self.owned_playback(&state, (generation, epoch) == self.identity())?;
        Ok(match truthy(&owned) {
            true => owned,
            false => self.reconcile_playback(&state, generation),
        })
    }

    // ---- quick reads -----------------------------------------------------------------------------------------

    fn quick_current(&self, identity: (u64, u64)) -> bool {
        !self.closed.get() && identity == self.identity()
    }

    fn quick_startup_active(&self) -> bool {
        self.quick_startup_until
            .get()
            .is_some_and(|until| mono() < until)
            && self.player.status().running
    }

    fn shorten_startup_empty_cache(&self) {
        if let Some((expires, state)) = self.cache_get("playback")
            && state.is_null()
            && self.quick_startup_active()
        {
            let until = self.quick_startup_until.get().expect("checked above");
            self.cache_set(
                "playback",
                (expires.min(mono() + 2.0).min(until), Value::Null),
            );
        }
    }

    async fn quick_read(self: Rc<Self>, which: Quick, identity: Identity, ttl: f64, id: u64) {
        let key = which.key();
        let this = self.clone();
        let result = match which {
            Quick::Profile => self.cached(key, move || this.profile_load(), ttl).await,
            Quick::Playback => self.cached(key, move || this.playback_load(), ttl).await,
        };
        let short = (identity.0, identity.1);
        match result {
            Ok(result) => {
                if self.quick_current(short) {
                    self.quick_error_pop(key);
                    if which == Quick::Playback {
                        self.shorten_startup_empty_cache();
                        self.schedule_quick_balance(&result, short);
                    }
                }
            }
            Err(error) => {
                if self.quick_current(short) {
                    // Failed reads must not multiply while the network starts; Spotify's own rate-limit deadline
                    // may ask for a longer pause.
                    let code = code(&error).to_owned();
                    let wait = retry_after(&error) as f64;
                    let delay = match code.as_str() {
                        "rate_limit" => wait.max(1.0),
                        "auth" | "restricted" | "tls" | "setup" | "not_found" => wait.max(15.0),
                        _ => wait.max(3.0),
                    };
                    self.quick_error_pop(key);
                    self.quick_errors
                        .borrow_mut()
                        .push((key.to_owned(), (short, error, mono() + delay)));
                }
            }
        }
        self.quick_reads
            .borrow_mut()
            .retain(|(i, n)| !(*i == identity && *n == id));
    }

    fn schedule_quick_read(self: &Rc<Self>, which: Quick, ttl: f64) {
        let key = which.key();
        let (generation, epoch) = self.identity();
        let identity: Identity = (generation, epoch, key.to_owned());
        let now = mono();
        let fresh = self
            .cache_get(key)
            .is_some_and(|(expires, _)| expires > now);
        let waiting = self
            .quick_errors
            .borrow()
            .iter()
            .any(|(k, (i, _, until))| k == key && *i == (generation, epoch) && *until > now);
        if self.closed.get()
            || fresh
            || self
                .quick_reads
                .borrow()
                .iter()
                .any(|(i, _)| *i == identity)
            || waiting
            || self.spotify.backoff_until() > now
        {
            return;
        }
        let id = self.task_id();
        self.quick_reads.borrow_mut().push((identity.clone(), id));
        let this = self.clone();
        self.spawn_quick(async move { this.quick_read(which, identity, ttl, id).await });
    }

    /// A background read or balance task, cancelled by the unload.
    fn spawn_quick(self: &Rc<Self>, future: impl Future<Output = ()> + 'static) -> u64 {
        let id = self.task_id();
        let this = Rc::downgrade(self);
        let handle = tokio::task::spawn_local(async move {
            future.await;
            if let Some(service) = this.upgrade() {
                service.quick_tasks.borrow_mut().retain(|(n, _)| *n != id);
            }
        });
        if !handle.is_finished() {
            self.quick_tasks
                .borrow_mut()
                .push((id, handle.abort_handle()));
        }
        id
    }

    fn schedule_quick_balance(self: &Rc<Self>, state: &Value, identity: (u64, u64)) {
        if self.auto_select_running() && !plays_here(state) {
            return; // the start is still moving away from the previous receiver
        }
        if field(state, "source") == "selection"
            || !self.quick_current(identity)
            || self.audio_status()["mode"] != "balance"
            || *self.balance_target.borrow() == Some(self.balance_key(state))
            || mono() < self.balance_retry_at.get()
            || self
                .quick_balance_task
                .borrow()
                .as_ref()
                .is_some_and(|t| !t.is_finished())
        {
            return;
        }
        // sync_balance keeps the command and audio locks and the account and device guards; its writes must not hold
        // up the panel's first answer.
        let (this, state) = (self.clone(), state.clone());
        let id = self.task_id();
        let weak = Rc::downgrade(self);
        let handle = tokio::task::spawn_local(async move {
            let _ = dk::caught_async(this.sync_balance(&state, identity)).await;
            if let Some(service) = weak.upgrade() {
                service.quick_tasks.borrow_mut().retain(|(n, _)| *n != id);
            }
        });
        self.quick_tasks
            .borrow_mut()
            .push((id, handle.abort_handle()));
        *self.quick_balance_task.borrow_mut() = Some(handle);
    }

    /// The panel's poll: schedules the independent Spotify reads that are due, then returns `state()`.
    pub fn quick_snapshot(self: &Rc<Self>) -> Result<Value, Error> {
        if self.quick_epoch.get() != self.spotify.epoch() {
            self.invalidate();
            self.quick_errors.borrow_mut().clear();
            self.quick_epoch.set(self.spotify.epoch());
            self.quick_startup_until.set(None);
        }
        if !self.spotify.connected() || self.closed.get() || self.selection_pending() {
            return self.state();
        }
        if self.quick_startup_until.get().is_none() && self.player.status().running {
            // Soloist may register with Connect shortly after its process starts: a brief negative-cache window
            // finds it without choosing a device.
            self.quick_startup_until.set(Some(mono() + 20.0));
        }
        self.shorten_startup_empty_cache();
        self.schedule_quick_read(Quick::Profile, 3600.0);
        self.schedule_quick_read(Quick::Playback, 10.0);
        let identity = self.identity();
        let state = self.cache_get("playback");
        if let Some((_, value)) = &state {
            self.schedule_quick_balance(value, identity);
        }
        let cached = state.as_ref().map_or(Value::Null, |(_, v)| v.clone());
        let local = self.owned_playback(&cached, false)?;
        if truthy(&local) {
            // Cloud discovery stays due until its Connect ID is bound: unsupported local commands must never target
            // an arbitrary device.
            let bound = truthy(&self.local_device_id.borrow());
            let mut expiry = mono() + if bound { 10.0 } else { 2.0 };
            if !bound && let Some((expires, _)) = &state {
                expiry = expiry.min(*expires);
            }
            self.cache_set("playback", (expiry, local.clone()));
            self.schedule_quick_balance(&local, identity);
        } else if source_is_local(&cached) {
            self.schedule_quick_read(Quick::Playback, 10.0);
        }
        self.state()
    }

    /// What the panel shows, read from memory only: never starts a Spotify read (`quick_snapshot` does).
    pub fn state(&self) -> Result<Value, Error> {
        let mut result = self.local_snapshot();
        result["refreshing"] = json!(false);
        result["playbackPending"] = json!(false);
        result["retryAfter"] = json!(0);
        if !truthy(&result["connected"]) || self.closed.get() {
            return Ok(result);
        }
        if truthy(field(&result["deviceSelection"], "pending")) {
            let profile = self.cache_get("profile").map_or(Value::Null, |(_, v)| v);
            result["playbackPending"] = json!(true);
            result["refreshing"] = json!(true);
            result["profile"] = profile;
            return Ok(result);
        }
        let (profile, state) = (self.cache_get("profile"), self.cache_get("playback"));
        if let Some((_, profile)) = profile {
            result["profile"] = profile;
        }
        if let Some((_, value)) = &state {
            result["playback"] = value.clone();
        }
        let local = self.owned_playback(&result["playback"].clone(), false)?;
        if truthy(&local) {
            result["playback"] = local.clone();
        }
        let (generation, epoch) = self.identity();
        let identity: Identity = (generation, epoch, "playback".into());
        let pending = self
            .quick_reads
            .borrow()
            .iter()
            .any(|(i, _)| *i == identity);
        result["playbackPending"] = json!(pending || state.is_none());
        // A missing or slow profile never forces fast polling once playback (even an explicit "no active device")
        // has settled.
        result["refreshing"] = json!(
            pending
                || self
                    .quick_balance_task
                    .borrow()
                    .as_ref()
                    .is_some_and(|t| !t.is_finished())
        );
        let mut retry_at = self.spotify.backoff_until();
        if let Some((expires, value)) = &state
            && value.is_null()
            && self.quick_startup_active()
        {
            retry_at = retry_at.max(*expires);
        }
        let failure = self
            .quick_errors
            .borrow()
            .iter()
            .find(|(k, _)| k == "playback")
            .map(|(_, v)| v.clone());
        if let Some((at, error, until)) = failure
            && at == (generation, epoch)
        {
            result["playbackError"] = json!(match is_sp(&error) {
                true => error.message().to_owned(),
                false => "Cannot read playback right now.".into(),
            });
            retry_at = retry_at.max(until);
        }
        result["retryAfter"] = json!((retry_at - mono()).ceil().max(0.0) as i64);
        if truthy(&local) {
            result["playbackPending"] = json!(false);
            result["refreshing"] = json!(false);
            result["playbackError"] = Value::Null;
            result["retryAfter"] = json!(0);
        } else if source_is_local(&result["playback"]) {
            result["playback"] = Value::Null;
            result["playbackPending"] = json!(true);
            result["refreshing"] = json!(true);
        }
        Ok(result)
    }

    // ---- account and player ----------------------------------------------------------------------------------

    /// Begin a Spotify sign-in; the answer holds the address the handheld's browser opens.
    pub async fn connect(&self, client_id: &Value) -> Result<Value, Error> {
        self.cancel_device_selection().await;
        self.spotify.begin_auth(client_id).await
    }

    pub async fn cancel_connect(&self) {
        self.spotify.cancel_auth().await;
    }

    /// Open the phone page for the Client ID and the Soloist key; the answer holds the QR's address.
    pub async fn paste_start(&self) -> Result<Value, Error> {
        self.paste().start().await
    }

    pub fn paste_cancel(&self) {
        self.paste().cancel();
    }

    /// Store what the phone sent, only if every sent value is valid; messages are read on the phone.
    async fn save_pasted(
        &self,
        client_id: Option<String>,
        key: Option<String>,
    ) -> Result<(), Error> {
        if let Some(id) = &client_id
            && !crate::sp::full_match(id, 32, 32, |b| b.is_ascii_hexdigit())
        {
            return Err(sp(
                "A Client ID has 32 letters and digits. Copy it again from your app in the Spotify dashboard.",
                "setup",
            ));
        }
        if let Some(key) = &key {
            if self.player.status().running {
                return Err(sp(
                    "Stop the player on your handheld before replacing its key.",
                    "player",
                ));
            }
            self.player.save_key(&json!(key)).await?;
        }
        if let Some(id) = client_id {
            // Kept apart from client_id, which the signed-in account refreshes with, until Connect succeeds with it.
            self.spotify
                .store
                .update(&[("setup_client_id", json!(id))])?;
        }
        Ok(())
    }

    /// Sign out: the account, its cached data and both players' sessions are forgotten.
    pub async fn disconnect(&self) -> Result<(), Error> {
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        self.clear_personal_data().await?;
        self.spotify.disconnect().await?;
        self.invalidate();
        self.player.forget_session().await?;
        self.release_here().await;
        Ok(())
    }

    /// Switch the local player; everything bound to the previous receiver is dropped.
    async fn set_engine(self: &Rc<Self>, engine: &Value) -> Result<(), Error> {
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        {
            let _command = self.command_lock.lock().await;
            self.player.set_engine(engine).await?;
            self.invalidate();
            *self.local_device_id.borrow_mut() = Value::Null;
            self.local_blocked.set(false);
            *self.local_transfer_target.borrow_mut() = None;
            *self.balance_target.borrow_mut() = None;
            *self.balance_transfer.borrow_mut() = None;
        }
        if self.player.status().running {
            self.start_auto_select();
        }
        Ok(())
    }

    pub async fn player_action(self: &Rc<Self>, action: &Value, key: &Value) -> Result<(), Error> {
        match action.as_str() {
            Some("install") => self.player.install().await,
            Some("start") => {
                self.player.start(true).await?;
                self.start_auto_select();
                Ok(())
            }
            Some("stop") => {
                self.cancel_device_selection().await;
                self.cancel_auto_select().await;
                self.player.stop(true).await?;
                self.release_here().await;
                Ok(())
            }
            Some("update") => {
                // The install refuses a running player: stop it for the update and start it again only if it ran.
                if self.player.kind() == Engine::Flatpak {
                    return Err(sp(
                        "Update Spotify (Flatpak) from Discover in Desktop mode.",
                        "player",
                    ));
                }
                let running = self.player.status().running;
                if running {
                    Box::pin(self.player_action(&json!("stop"), &Value::Null)).await?;
                }
                let installed = self.player.install().await;
                if running {
                    let restarted =
                        Box::pin(self.player_action(&json!("start"), &Value::Null)).await;
                    restarted?; // as 2.x's try/finally: a failed restart replaces the install's error
                }
                installed
            }
            Some("key") => self.player.save_key(key).await,
            Some("engine") => self.set_engine(key).await,
            Some("open") => self.player.open_app().await,
            _ => Err(spe("Unknown player action.")),
        }
    }

    pub async fn devices(self: &Rc<Self>) -> Result<Vec<Value>, Error> {
        let own = json!(self.player.owned_device_id());
        let local_ready = self.player.status().ready;
        let this = self.clone();
        let loaded = self
            .cached(
                "devices",
                move || async move {
                    let found = this
                        .spotify
                        .get::<Devices>("/me/player/devices", &[])
                        .await?;
                    let found = found.unwrap_or_default().devices;
                    let devices: Vec<_> = found.each().filter_map(ConnectDevice::device).collect();
                    Ok(json!(devices))
                },
                3.0,
            )
            .await;
        let mut values: Vec<Value> = match loaded {
            Ok(list) => list.as_array().cloned().unwrap_or_default(),
            Err(e) if is_sp(&e) && local_ready => vec![],
            Err(e) => return Err(e),
        };
        if local_ready {
            let local_id = or(&own, &json!(self.local_device())).clone();
            let active = self.player.local_active() && !self.local_blocked.get();
            match values
                .iter_mut()
                .find(|i| crate::py::eq(&i["id"], &local_id))
            {
                Some(found) => found["active"] = json!(active),
                None => {
                    let name = self.player.device_name();
                    values.insert(
                        0,
                        json!({"id": local_id, "name": name, "type": "Computer", "active": active,
                               "restricted": false, "volume": null, "supportsVolume": true}),
                    );
                }
            }
        }
        let selection = self.device_selection_status();
        if truthy(&selection) && !truthy(&selection["pending"]) && !truthy(&selection["error"]) {
            for item in values.iter_mut() {
                item["active"] = json!(crate::py::eq(&item["id"], &selection["device"]["id"]));
            }
        }
        Ok(values)
    }

    pub async fn queue(self: &Rc<Self>) -> Result<Value, Error> {
        if truthy(&self.owned_playback(&Value::Null, false)?)
            && let Some(queue) = self.player.local_queue()
        {
            return Ok(json!(queue));
        }
        let this = self.clone();
        self.cached(
            "queue",
            move || async move {
                let queue = this.spotify.get::<Queue>("/me/player/queue", &[]).await?;
                let queue = queue.unwrap_or_default().queue;
                Ok(json!(
                    queue.each().filter_map(Object::item).collect::<Vec<_>>()
                ))
            },
            8.0,
        )
        .await
    }

    pub async fn command(self: &Rc<Self>, command: &Value, value: &Value) -> Result<(), Error> {
        let epoch = self.spotify.epoch();
        if command == "transfer" {
            self.cancel_auto_select().await;
            let _audio = self.audio_lock.lock().await;
            let _command = self.command_lock.lock().await;
            self.check_epoch(epoch)?;
            return self.select_device(value).await;
        }
        let _command = self.command_lock.lock().await;
        self.check_epoch(epoch)?;
        if !crate::sp::one_of(command, &["save", "unsave"]) && self.selection_pending() {
            return Err(sp(
                "The playback device is connecting. Please wait for confirmation.",
                "pending",
            ));
        }
        if command == "volume" && self.audio_status()["mode"] == "balance" {
            return Err(sp("Use the balance slider in Balance mode.", "audio"));
        }
        self.run_command(command, value).await
    }

    pub(crate) async fn run_command(
        self: &Rc<Self>,
        command: &Value,
        value: &Value,
    ) -> Result<(), Error> {
        let epoch = self.spotify.epoch();
        let name = command.as_str().unwrap_or("");
        let (mut method, mut path) = ("PUT", "/me/player/".to_owned());
        let mut params: Vec<(&str, String)> = vec![];
        let mut body: Option<Value> = None;
        let mut state = Value::Null;
        let mut active = Value::Null;
        if crate::sp::one_of(command, &["save", "unsave"]) {
            path = "/me/library".into();
            params.push(("uris", uri_value(value, crate::media::KINDS)?));
            method = if name == "save" { "PUT" } else { "DELETE" };
        } else {
            // Each action goes to the device the last confirmed snapshot showed.
            state = self.selected_empty_playback();
            if !truthy(&state) {
                state = self.owned_playback(&Value::Null, false)?;
            }
            if !truthy(&state) {
                state = match self.cache_get("playback") {
                    Some((_, v)) => v,
                    None => self.remote_playback().await?,
                };
            }
            active = field(&state, "device").clone();
            if !truthy(&active) || truthy(&active["restricted"]) {
                return Err(sp(
                    "Choose an available playback device first.",
                    "no_device",
                ));
            }
            if let Some(id) = active["id"]
                .as_str()
                .filter(|id| *id != self.local_device())
            {
                params.push(("device_id", id.to_owned()));
            }
            match name {
                "pause" | "resume" | "next" | "previous" => {
                    path += match name {
                        "pause" => "pause",
                        "resume" => "play",
                        "next" => "next",
                        _ => "previous",
                    };
                    method = if ["next", "previous"].contains(&name) {
                        "POST"
                    } else {
                        "PUT"
                    };
                }
                "play" => {
                    path += "play";
                    body = Some(self.play_body(value).await?);
                }
                "queue" => {
                    method = "POST";
                    path += "queue";
                    params.push(("uri", uri_value(value, &["track", "episode"])?));
                }
                "volume" | "seek" => {
                    let max = match name == "volume" {
                        true => 100.0,
                        false => real(
                            &field(&state, "track")
                                .get("duration")
                                .cloned()
                                .unwrap_or(json!(0)),
                        )
                        .unwrap_or(0.0),
                    };
                    let number = match value {
                        Value::Number(_) => real(value),
                        Value::String(_) => real(value),
                        _ => None,
                    };
                    if !number.is_some_and(|v| (0.0..=max).contains(&v)) {
                        return Err(spe("Invalid playback value."));
                    }
                    if name == "volume" && !truthy(&active["supportsVolume"]) {
                        return Err(spe("This device does not support remote volume control."));
                    }
                    path += name;
                    let key = if name == "volume" {
                        "volume_percent"
                    } else {
                        "position_ms"
                    };
                    params.push((key, trunc(value).to_string()));
                }
                "shuffle" if value.is_boolean() => {
                    path += "shuffle";
                    params.push(("state", value.to_string()));
                }
                "repeat" if crate::sp::one_of(value, &["off", "context", "track"]) => {
                    path += "repeat";
                    params.push(("state", value.as_str().expect("checked above").to_owned()));
                }
                _ => return Err(spe("Unsupported playback command.")),
            }
        }
        let started_at = now_ms();
        self.check_epoch(epoch)?;
        let mut used_local = false;
        if !["transfer", "save", "unsave"].contains(&name) && source_is_local(&state) {
            let (local_command, local_value) = match name == "resume" {
                true => ("play", Value::Null),
                false => (name, value.clone()),
            };
            match self.player.local_command(local_command, &local_value).await {
                Ok(_) => used_local = true,
                Err(e) if is_sp(&e) && code(&e) == "local_unavailable" => {
                    if active["id"] == self.local_device() {
                        if !self.player.local_active() {
                            return Err(e);
                        }
                        let remote = self.remote_playback().await?;
                        let mapped = self.owned_playback(&remote, false)?;
                        let mapped_id = field(field(&mapped, "device"), "id").as_str();
                        let Some(id) = mapped_id.filter(|id| *id != self.local_device()) else {
                            return Err(sp(
                                "Spotify has not identified the local playback device yet. Refresh playback and retry.",
                                "no_device",
                            ));
                        };
                        // the local player's own name was left out of the parameters above
                        params.insert(0, ("device_id", id.to_owned()));
                    }
                }
                Err(e) => return Err(e), // never replay an unconfirmed local write through the cloud
            }
        }
        if !used_local {
            self.check_epoch(epoch)?;
            self.spotify
                .request(method, &path, &params, body.as_ref())
                .await?;
        }
        if ["pause", "resume"].contains(&name) {
            self.accept_transport(&state, name == "resume", started_at);
            *self.local_pause_revision.borrow_mut() =
                used_local.then(|| field(&state, "revision").clone());
        } else {
            self.invalidate_after_command(name, value);
            if ["volume", "seek"].contains(&name) && self.accepted_playback.borrow().is_none() {
                let mut accepted = state.clone();
                if name == "volume" {
                    let mut device = active.clone();
                    device["volume"] = json!(trunc(value));
                    accepted["device"] = device;
                } else {
                    accepted["progress"] = json!(trunc(value));
                    accepted["updatedAt"] = json!(now_ms());
                }
                self.cache_set("playback", (mono() + 10.0, accepted));
            }
        }
        let selection = self.device_selection.borrow().clone();
        if ["play", "resume"].contains(&name)
            && let Some(selection) = selection
            && selection.waiting.get()
            && self.selection_current(&selection)
        {
            selection.waiting.set(false);
            selection.pending.set(true);
            let this = self.clone();
            *self.device_selection_task.borrow_mut() = Some(tokio::task::spawn_local(
                this.wait_device_selection(selection),
            ));
        }
        Ok(())
    }

    /// End everything for the unload: background work is cancelled, the sign-in and phone servers close, Soloist
    /// ends and the other apps' volume is restored while it exits; what time is left goes to a refresh of the sign-in
    /// that waits for its answer. Settings and the account stay.
    pub async fn abandon(&self) {
        let end = mono() + UNLOAD_SECONDS;
        self.closed.set(true);
        *self.device_selection.borrow_mut() = None;
        self.auto_select_generation
            .set(self.auto_select_generation.get() + 1);
        for task in [
            self.device_selection_task.borrow_mut().take(),
            self.auto_select_task.borrow_mut().take(),
            self.timer_task.borrow_mut().take().map(|(_, t)| t),
            self.quick_balance_task.borrow_mut().take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        let flights: Vec<Rc<Flight>> = self
            .inflight
            .borrow()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for flight in flights {
            flight.cancel();
        }
        for (_, task) in self.quick_tasks.borrow_mut().drain(..) {
            task.abort();
        }
        self.paste().abandon();
        self.spotify.abandon();
        let meanwhile: Option<std::pin::Pin<Box<dyn Future<Output = ()>>>> =
            self.mixer.clone().map(|mixer| {
                Box::pin(async move { mixer.abandon().await })
                    as std::pin::Pin<Box<dyn Future<Output = ()>>>
            });
        self.player.abandon(meanwhile).await;
        let left = (end - mono()).min(REFRESH_SECONDS);
        self.spotify.finish_refresh(left).await;
    }

    pub async fn close(&self) {
        self.closed.set(true);
        self.paste().abandon();
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        self.catalog_close().await;
        let flights: Vec<Rc<Flight>> = self
            .inflight
            .borrow()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for flight in flights {
            flight.cancel();
        }
        let tasks: Vec<tokio::task::AbortHandle> = self
            .quick_tasks
            .borrow_mut()
            .drain(..)
            .map(|(_, t)| t)
            .collect();
        for task in tasks {
            task.abort();
        }
        let balance = self.quick_balance_task.borrow_mut().take();
        if let Some(task) = balance {
            task.abort();
            let _ = task.await;
        }
        self.quick_reads.borrow_mut().clear();
        if let Some(mixer) = &self.mixer {
            mixer.close().await;
        }
        self.invalidate();
        let flights: Vec<Rc<Flight>> = self
            .inflight
            .borrow_mut()
            .drain(..)
            .map(|(_, f)| f)
            .collect();
        for flight in flights {
            flight.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::tests::{PipeWire, over, stream};
    use crate::soloist::tests::{Server, TRACK};
    use crate::spotify::tests::{Fake, on_disk, online, rotated, signed_in};

    fn service(dir: &crate::testing::Scratch, answers: &[(u16, Value)]) -> (Rc<Service>, Rc<Fake>) {
        let (spotify, fake) = online(dir.path(), answers);
        let player = Player::new(spotify.store.clone(), &dir.path().join("player"));
        (Service::new(spotify, player, None, String::new()), fake)
    }

    /// In Balance mode, with a mixer over one game at full volume; Spotify is not asked anything.
    fn balancing(dir: &crate::testing::Scratch) -> (Rc<Service>, Rc<Fake>, Rc<PipeWire>) {
        let (spotify, fake) = online(dir.path(), &[]);
        let store = spotify.store.clone();
        store.update(&[("audio_mode", json!("balance"))]).unwrap();
        let player = Player::new(store.clone(), &dir.path().join("player"));
        let (mixer, pipewire) = over(store, vec![stream(10, 100, "Game", 1.0)]);
        let service = Service::new(spotify, player, Some(mixer), String::new());
        (service, fake, pipewire)
    }

    /// `GET /me/player` with music on a phone.
    fn on_phone() -> Value {
        json!({"is_playing": true, "progress_ms": 1000, "timestamp": 1,
               "item": {"type": "track", "uri": TRACK, "duration_ms": 90000},
               "device": {"id": "phone", "name": "Phone", "is_active": true, "volume_percent": 80}})
    }

    fn remote(data: &Value) -> Value {
        json!(
            Maybe::<PlayerState>::read(data.clone())
                .0
                .unwrap()
                .playback()
        )
    }

    fn show(service: &Service, data: &Value) {
        service.cache_set("playback", (mono() + 10.0, remote(data)));
    }

    async fn play_here(service: &Service, server: &Server) {
        let local = crate::soloist::tests::client(server).await;
        crate::player::tests::runs(&service.player.soloist, local);
    }

    async fn pause(service: &Rc<Service>) -> Result<(), Error> {
        service.command(&json!("pause"), &Value::Null).await
    }

    fn shown_playing(service: &Service) -> Value {
        service.state().unwrap()["playback"]["playing"].clone()
    }

    #[test]
    fn the_panel_never_gets_a_secret() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        let store = &service.spotify.store;
        for key in ["access_token", "refresh_token", "soloist_key"] {
            store.update(&[(key, json!("SECRET"))]).unwrap();
        }
        let state = service.state().unwrap();
        assert_eq!(state["connected"], json!(true));
        assert_eq!(state["player"]["hasKey"], json!(true));
        assert!(!state.to_string().contains("SECRET"));
    }

    #[test]
    fn a_pause_goes_to_the_device_shown_and_survives_a_late_answer() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(204, Value::Null), (200, on_phone())]);
        crate::testing::block_local(async {
            show(&service, &on_phone());
            pause(&service).await.unwrap();
            assert_eq!(fake.writes(), ["PUT /me/player/pause?device_id=phone"]);
            assert_eq!(shown_playing(&service), json!(false));
            // Spotify still reports the moment before the pause
            let read = service.clone().playback_load().await.unwrap();
            assert_eq!(read["playing"], json!(false));
            // after the grace Spotify is believed again
            let accepted = || service.accepted_playback.borrow_mut();
            accepted().as_mut().unwrap().until = 0.0;
            let state = remote(&on_phone());
            let read = service.reconcile_playback(&state, service.generation.get());
            assert_eq!(read["playing"], json!(true));
        });
    }

    #[test]
    fn a_command_that_cannot_work_sends_nothing() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(404, json!({}))]);
        crate::testing::block_local(async {
            let mut locked = on_phone();
            locked["device"]["is_restricted"] = json!(true);
            show(&service, &locked);
            assert_eq!(code(&pause(&service).await.unwrap_err()), "no_device");

            let mut fixed = on_phone();
            fixed["device"]["volume_percent"] = Value::Null;
            show(&service, &fixed);
            for (command, value) in [
                ("volume", json!(50)),
                ("seek", json!(90001)),
                ("seek", json!(-1)),
                ("shuffle", json!("yes")),
                ("repeat", json!("all")),
                ("queue", json!("spotify:album:0123456789abcdefABCDEF")),
                ("eject", Value::Null),
            ] {
                let refused = service.command(&json!(command), &value).await;
                assert!(refused.is_err(), "{command} {value}");
            }
            assert!(fake.sent.borrow().is_empty());

            // refused by Spotify: the panel keeps showing what plays
            pause(&service).await.unwrap_err();
            assert_eq!(shown_playing(&service), json!(true));
        });
    }

    #[test]
    fn a_waiting_command_does_not_reach_another_account() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        crate::testing::block_local(async {
            show(&service, &on_phone());
            let held = service.command_lock.lock().await;
            let this = service.clone();
            let command = tokio::task::spawn_local(async move { pause(&this).await });
            tokio::task::yield_now().await;
            service.spotify.close().await; // the account changes
            drop(held);
            assert_eq!(code(&command.await.unwrap().unwrap_err()), "auth");
        });
        assert!(fake.sent.borrow().is_empty());
    }

    #[test]
    fn an_open_panel_does_not_hammer_a_spotify_that_fails() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(500, json!({})), (500, json!({}))]);
        crate::testing::block_local(async {
            for _ in 0..50 {
                service.quick_snapshot().unwrap();
                tokio::task::yield_now().await;
            }
            let state = service.quick_snapshot().unwrap();
            assert!(state["playbackError"].is_string());
            assert!(state["retryAfter"].as_i64().unwrap() > 0);
        });
        assert_eq!(fake.sent.borrow().len(), 2); // the profile and the playback, once each
    }

    #[test]
    fn a_wrong_pasted_client_id_saves_nothing() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        let store = service.spotify.store.clone();
        let id = "fedcba9876543210fedcba9876543210".to_owned();
        crate::testing::block_local(async {
            let key = Some("a-soloist-key".to_owned());
            let wrong = service.save_pasted(Some("short".into()), key).await;
            assert_eq!(code(&wrong.unwrap_err()), "setup");
            assert_eq!(store.get("soloist_key"), Value::Null);
            // the signed-in account goes on refreshing with its own
            let own = store.get("client_id");
            service.save_pasted(Some(id.clone()), None).await.unwrap();
            assert_eq!(store.get("client_id"), own);
            assert_eq!(service.state().unwrap()["clientId"], json!(id));
        });
    }

    #[test]
    fn signing_out_forgets_the_account_and_keeps_the_settings() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        let store = service.spotify.store.clone();
        store
            .update(&[
                ("audio_balance", json!(80)),
                ("soloist_key", json!("key")),
                ("search_history", json!(["jazz"])),
            ])
            .unwrap();
        crate::testing::block_local(async {
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(&json!(40)).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.4);
            service.disconnect().await.unwrap();
        });
        for key in ["access_token", "refresh_token", "soloist_key"] {
            assert_eq!(store.get(key), Value::Null, "{key}");
        }
        assert_eq!(store.get("search_history"), json!([]));
        assert_eq!(store.get("audio_balance"), json!(80));
        assert_eq!(pipewire.gain(10), 1.0); // nothing plays here any more
    }

    #[test]
    fn an_unconfirmed_local_command_is_not_repeated_through_spotify() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            pause(&service).await.unwrap();
            assert_eq!(shown_playing(&service), json!(false));
            server.hang_up.set(true);
            let next = service.command(&json!("next"), &Value::Null).await;
            assert_eq!(code(&next.unwrap_err()), "local_uncertain");
            assert_eq!(server.commands.borrow().len(), 2);
        });
        assert!(fake.sent.borrow().is_empty());
    }

    #[test]
    fn the_balance_lowers_one_side_and_undoes_a_half_made_change() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        let store = service.spotify.store.clone();
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            let music = || -> Vec<Value> {
                let commands = server.commands.borrow();
                commands.iter().map(|c| c["volume"].clone()).collect()
            };
            let balance = async |value: i64| service.audio(&json!("balance"), &json!(value)).await;
            balance(80).await.unwrap();
            assert_eq!((music(), pipewire.gain(10)), (vec![json!(100)], 0.4));
            assert_eq!(store.get("audio_balance"), json!(80));

            // the game's volume cannot be changed: Spotify's goes back, and nothing is saved
            pipewire.fail.borrow_mut().push(pipewire.writes.get() + 1);
            balance(20).await.unwrap_err();
            assert_eq!(music(), [json!(100), json!(40), json!(55)]);
            assert_eq!(pipewire.gain(10), 0.4);
            assert_eq!(store.get("audio_balance"), json!(80));

            balance(20).await.unwrap();
            assert_eq!(music().last(), Some(&json!(40)));
            assert_eq!(pipewire.gain(10), 1.0);
        });
        assert!(fake.sent.borrow().is_empty());
    }

    #[test]
    fn music_on_another_device_gives_the_game_its_volume_back() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(&json!(40)).await.unwrap();
            let refused = service.audio(&json!("balance"), &json!(80)).await;
            assert_eq!(refused.unwrap_err().message(), BALANCE_HERE_ONLY);
            let phone = remote(&on_phone());
            let identity = service.identity();
            service.sync_balance(&phone, identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 1.0);
            // once per change: what the user sets afterwards is left alone
            mixer.set_volume(&json!(70)).await.unwrap();
            service.sync_balance(&phone, identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.7);
        });
        assert!(fake.sent.borrow().is_empty()); // never the other device's volume
    }

    #[test]
    fn a_chosen_device_is_asked_for_once_and_confirmed_by_spotify() {
        let dir = crate::testing::Scratch::new();
        let mut on_tv = on_phone();
        on_tv["device"]["id"] = json!("tv");
        let devices = json!({"devices": [{"id": "phone", "name": "Phone"}, {"id": "tv", "name": "TV"},
                                         {"id": "car", "name": "Car", "is_restricted": true}]});
        // Spotify names the old device once more after it accepted the change
        let answers = [
            (200, devices),
            (204, Value::Null),
            (200, on_phone()),
            (200, on_tv),
        ];
        let (service, fake) = service(&dir, &answers);
        crate::testing::block_local(async {
            show(&service, &on_phone());
            let transfer = json!("transfer");
            let car = service.command(&transfer, &json!("car")).await;
            assert!(car.is_err() && fake.writes().is_empty());

            service.command(&transfer, &json!("tv")).await.unwrap();
            assert_eq!(code(&pause(&service).await.unwrap_err()), "pending");
            let task = service.device_selection_task.borrow_mut().take().unwrap();
            let ended = tokio::time::timeout(secs(10.0), task).await;
            ended.expect("the device was not confirmed").unwrap();
            let state = service.state().unwrap();
            assert_eq!(state["playback"]["device"]["id"], json!("tv"));
            assert_eq!(state["deviceSelection"]["pending"], json!(false));
            assert_eq!(state["deviceSelection"]["error"], Value::Null);
        });
        let sent = r#"PUT /me/player {"device_ids":["tv"],"play":false}"#;
        assert_eq!(fake.writes(), [sent]);
    }

    /// A service in Balance mode with one quieter game, a player that does not exit by itself, and a refresh of the
    /// sign-in that Spotify was asked for.
    async fn refreshing(
        dir: &crate::testing::Scratch,
    ) -> (Rc<Service>, Rc<Fake>, Rc<PipeWire>, JoinHandle<()>) {
        let (spotify, fake) = signed_in(dir.path(), 0, &[rotated()]);
        let store = spotify.store.clone();
        let player = Player::new(store.clone(), &dir.path().join("player"));
        let (mixer, pipewire) = over(store, vec![stream(10, 100, "Game", 1.0)]);
        mixer.set_volume(&json!(40)).await.unwrap();
        *player.soloist.process.borrow_mut() = Some(crate::player::tests::process());
        let service = Service::new(spotify.clone(), player, Some(mixer), String::new());
        let read = tokio::task::spawn_local(async move {
            spotify.get::<Value>("/me", &[]).await.unwrap_err();
        });
        fake.asked.notified().await;
        (service, fake, pipewire, read)
    }

    #[test]
    fn a_refresh_answered_during_the_unload_is_saved() {
        let dir = crate::testing::Scratch::new();
        crate::testing::block_local(async {
            let (service, fake, pipewire, read) = refreshing(&dir).await;
            let answer = async {
                tokio::time::sleep(secs(1.5)).await; // after the player's end
                assert_eq!(pipewire.gain(10), 1.0);
                fake.gate.add_permits(1);
            };
            tokio::join!(service.abandon(), answer);
            assert_eq!(on_disk(dir.path()), json!("new"));
            read.await.unwrap();
        });
    }

    #[test]
    fn the_unload_ends_in_time_without_an_answer() {
        let dir = crate::testing::Scratch::new();
        crate::testing::block_local(async {
            let (service, _, pipewire, _) = refreshing(&dir).await;
            // the restore takes nearly all of its two seconds
            let slow = |_: &[&str]| std::thread::sleep(secs(1.9));
            *pipewire.before.borrow_mut() = Some(Box::new(slow));
            let start = mono();
            service.abandon().await;
            let took = mono() - start;
            assert!((3.0..4.0).contains(&took), "{took}");
            assert_eq!(pipewire.gain(10), 1.0);
        });
    }

    /// Start and Stop of both players, with programs of the test's own in place of Soloist and Flatpak.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_player_starts_and_stops_on_a_full_disk() {
        const CHILD: &str = "SPOTIDECK_TEST_PROGRAMS";
        if nix::unistd::geteuid().is_root() {
            return; // Soloist never starts as root
        }
        let dir = crate::testing::Scratch::new();
        let program = |path: std::path::PathBuf, script: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&path, mode).unwrap();
        };
        if std::env::var_os(CHILD).is_none() {
            // PATH belongs to the whole process: the test runs again in one that has only this test.
            program(dir.path().join("flatpak"), "exit 0");
            program(dir.path().join("busctl"), "exit 1");
            program(dir.path().join("systemctl"), "echo DISPLAY=:0");
            let name = "service::tests::the_player_starts_and_stops_on_a_full_disk";
            let done = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .output()
                .unwrap();
            let text = [done.stdout, done.stderr].concat();
            let text = String::from_utf8_lossy(&text);
            assert!(done.status.success(), "{text}");
            assert!(text.contains("1 passed"), "{text}");
            return;
        }
        for engine in ["soloist", "flatpak"] {
            let home = crate::testing::Scratch::new();
            let settings = home.path().join("settings");
            let first = crate::store::Store::new(&settings).unwrap();
            first
                .update(&[
                    ("player_engine", json!(engine)),
                    ("soloist_key", json!("key")),
                    ("flatpak_device_id", json!("desk")),
                ])
                .unwrap();
            program(
                home.path().join("player/player/soloist"),
                "[ \"$1\" = setup-api-key ] || exec sleep 60",
            );
            let (service, _, pipewire) = balancing(&home);
            let store = service.spotify.store.clone();
            let saved = || {
                let again = crate::store::Store::new(&settings).unwrap();
                again.get("player_enabled")
            };
            crate::testing::block_local(async {
                let act = async |action: &str| {
                    dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
                    let done = service.player_action(&json!(action), &Value::Null).await;
                    dk::fs::fault::clear();
                    done.unwrap_or_else(|e| panic!("{engine} {action}: {e:?}"));
                };
                act("start").await;
                assert!(service.auto_select_task.borrow().is_some(), "{engine}");
                assert_eq!(store.get("player_enabled"), json!(true), "{engine}");
                assert_eq!(saved(), Value::Null, "{engine}");
                store.save_kept(true);
                assert_eq!(saved(), json!(true), "{engine}");

                let mixer = service.mixer.clone().unwrap();
                mixer.set_volume(&json!(40)).await.unwrap();
                *service.player.soloist.error.borrow_mut() = Some("old".into());
                act("stop").await;
                assert_eq!(pipewire.gain(10), 1.0, "{engine}");
                assert!(!service.player.soloist.running(), "{engine}");
                if engine == "soloist" {
                    assert_eq!(*service.player.soloist.error.borrow(), None);
                }
                assert_eq!(store.get("player_enabled"), json!(false), "{engine}");
                assert_eq!(saved(), json!(true), "{engine}");
                store.save_kept(true);
                assert_eq!(saved(), json!(false), "{engine}");
            });
        }
    }
}
