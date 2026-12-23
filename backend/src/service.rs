// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What the panel sees and does: Spotify's answers kept for a while, the local player as the authority while it plays,
//! device selection confirmed by reads, the audio balance, the commands.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, JoinSet};

use crate::audio::{self, AudioMixer};
use crate::cache::{Cache, Forget, Identity};
use crate::calls::{Audio, Control, Mode, PlayerAction};
use crate::catalog::{PlaylistInfo, PlaylistVersion};
use crate::media::{
    ConnectDevice, Device, Image, Item, KINDS, List, Maybe, Object, Playback, PlayerState, image,
    uri_value,
};
use crate::paste::{Open, PhonePaste};
use crate::router::{Engine, Player};
use crate::sp::{code, mono, now_ms, retry_after, sp, spe};
use crate::spotify::{Connection, Spotify};
use crate::state::{ChosenDevice, LocalPlayer, Page, Profile, State, Volumes};
use crate::store::{DISK, not_saved};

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
const BALANCE_HERE_ONLY: &str = "Balance works when Spotify plays on this handheld.";
const STILL_CONNECTING: &str = "The local player is still connecting. Check your internet connection, or stop the player in Settings and start it again.";
const NOT_OPENED: &str = "The local player did not open. Start it again in Settings.";
const NO_DEVICE: &str = "Choose an available playback device first.";
/// The key in a cache that keeps one answer.
pub(crate) const ONLY: &str = "";
pub(crate) const PROFILE_SECONDS: f64 = 3600.0;

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(if s.is_finite() { s.max(0.0) } else { 0.0 })
}

fn running(task: &RefCell<Option<JoinHandle<()>>>) -> bool {
    task.borrow().as_ref().is_some_and(|t| !t.is_finished())
}

/// Ends `task` and waits until it has let go of everything; a task does not wait for itself.
async fn end(task: Option<JoinHandle<()>>) {
    if let Some(task) = task
        && Some(task.id()) != tokio::task::try_id()
    {
        task.abort();
        let _ = task.await;
    }
}

/// What Spotify answered, by what was asked.
#[derive(Default)]
pub(crate) struct Answers {
    pub profile: Rc<Cache<Profile>>,
    /// None while nothing plays.
    pub playback: Rc<Cache<Option<Playback>>>,
    pub devices: Rc<Cache<Vec<Device>>>,
    pub queue: Rc<Cache<Vec<Item>>>,
    pub pages: Rc<Cache<Page>>,
    pub playlists: Rc<Cache<PlaylistInfo>>,
    pub saved: Rc<Cache<BTreeMap<String, bool>>>,
}

impl Answers {
    fn all(&self) -> [&dyn Forget; 7] {
        [
            &*self.profile,
            &*self.playback,
            &*self.devices,
            &*self.queue,
            &*self.pages,
            &*self.playlists,
            &*self.saved,
        ]
    }
}

/// What a command Spotify accepted made of the playback, shown until a read confirms it.
#[derive(Clone)]
struct Accepted {
    state: Playback,
    until: f64,
    generation: u64,
    epoch: u64,
    started_at: i64,
}

struct Selection {
    device: Device,
    pending: Cell<bool>,
    error: RefCell<Option<String>>,
    epoch: u64,
    until: Cell<f64>,
    waiting: Cell<bool>,
}

/// `GET /me`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Account {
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

/// What the panel's poll reads from Spotify in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Quick {
    Profile,
    Playback,
}

/// A background read that failed: until when it is not tried again.
struct Failure {
    identity: Identity,
    error: Error,
    until: f64,
}

pub struct Service {
    pub spotify: Rc<Spotify>,
    pub player: Rc<Player>,
    pub mixer: Option<Rc<AudioMixer>>,
    home: String,
    paste: Rc<PhonePaste>,
    audio_lock: Mutex<()>,
    command_lock: Mutex<()>,
    pub(crate) catalog_lock: Mutex<()>,
    pub(crate) timer_lock: Mutex<()>,
    pub(crate) answers: Answers,
    generation: Cell<u64>,
    accepted_playback: RefCell<Option<Accepted>>,
    /// For which account, and whether for music here, the balance was applied last.
    balance_target: Cell<Option<(u64, bool)>>,
    balance_error: RefCell<Option<String>>,
    balance_retry_at: Cell<f64>,
    /// The account and the device the balance waits for, and until when.
    balance_transfer: RefCell<Option<(u64, String, f64)>>,
    quick_epoch: Cell<u64>,
    quick_reads: RefCell<Vec<(Quick, Identity)>>,
    quick_errors: RefCell<HashMap<Quick, Failure>>,
    quick_startup_until: Cell<Option<f64>>,
    /// The background reads; the unload ends them.
    tasks: RefCell<JoinSet<()>>,
    balance_task: RefCell<Option<JoinHandle<()>>>,
    pub(crate) closed: Cell<bool>,
    // the catalog's
    pub(crate) timer_task: RefCell<Option<JoinHandle<()>>>,
    pub(crate) timer_deadline: Cell<Option<f64>>,
    pub(crate) timer_ends: Cell<Option<i64>>,
    pub(crate) timer_error: RefCell<Option<String>>,
    pub(crate) catalog_epoch: Cell<u64>,
    pub(crate) playlist_versions: RefCell<Vec<(String, PlaylistVersion)>>,
    // the local player's
    local_device_id: RefCell<Option<String>>,
    local_blocked: Cell<bool>,
    local_transfer_target: RefCell<Option<(u64, u64, String)>>,
    local_pause_revision: Cell<Option<i64>>,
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
        Rc::new_cyclic(|this: &std::rc::Weak<Self>| {
            let this = this.clone();
            let save: crate::paste::Save = Rc::new(move |client_id, key| {
                let this = this.clone();
                Box::pin(async move {
                    match this.upgrade() {
                        Some(service) => service.save_pasted(client_id, key).await,
                        None => Ok(()),
                    }
                })
            });
            Self {
                spotify,
                player,
                mixer,
                home,
                paste: PhonePaste::new(save),
                audio_lock: Mutex::default(),
                command_lock: Mutex::default(),
                catalog_lock: Mutex::default(),
                timer_lock: Mutex::default(),
                answers: Answers::default(),
                generation: Cell::default(),
                accepted_playback: RefCell::default(),
                balance_target: Cell::default(),
                balance_error: RefCell::default(),
                balance_retry_at: Cell::default(),
                balance_transfer: RefCell::default(),
                quick_epoch: Cell::new(epoch),
                quick_reads: RefCell::default(),
                quick_errors: RefCell::default(),
                quick_startup_until: Cell::default(),
                tasks: RefCell::default(),
                balance_task: RefCell::default(),
                closed: Cell::default(),
                timer_task: RefCell::default(),
                timer_deadline: Cell::default(),
                timer_ends: Cell::default(),
                timer_error: RefCell::default(),
                catalog_epoch: Cell::new(epoch),
                playlist_versions: RefCell::default(),
                local_device_id: RefCell::default(),
                local_blocked: Cell::default(),
                local_transfer_target: RefCell::default(),
                local_pause_revision: Cell::default(),
                device_selection: RefCell::default(),
                device_selection_task: RefCell::default(),
                auto_select_task: RefCell::default(),
                auto_select_generation: Cell::default(),
                auto_select_error: RefCell::default(),
                cloud_ready_at: Cell::default(),
            }
        })
    }

    fn local_device(&self) -> &'static str {
        self.player.local_device()
    }

    // ---- Spotify's answers -----------------------------------------------------------------------------------

    fn identity(&self) -> Identity {
        (self.generation.get(), self.spotify.epoch())
    }

    /// What `cache` keeps for `key`, else what `load` reads, kept for `seconds`.
    pub(crate) async fn cached<T: Clone + 'static>(
        &self,
        cache: &Rc<Cache<T>>,
        key: &str,
        seconds: f64,
        load: impl Future<Output = Result<T, Error>> + 'static,
    ) -> Result<T, Error> {
        if let Some(value) = cache.fresh(key) {
            return Ok(value);
        }
        let identity = self.identity();
        let value = cache.read(key, identity, load).await?;
        if identity == self.identity() {
            cache.keep(key, value.clone(), mono() + seconds);
        }
        Ok(value)
    }

    /// The playback last known, None also when Spotify said that nothing plays.
    fn known_playback(&self) -> Option<Playback> {
        self.answers.playback.get(ONLY)?.value
    }

    fn keep_playback(&self, state: Option<Playback>, seconds: f64) {
        self.answers.playback.keep(ONLY, state, mono() + seconds);
    }

    fn forget_error(&self, which: Quick) {
        self.quick_errors.borrow_mut().remove(&which);
    }

    // ---- auto-selection --------------------------------------------------------------------------------------

    /// Select the local receiver after the user explicitly starts its player.
    fn start_auto_select(self: &Rc<Self>) {
        if self.player.kind() == Engine::Flatpak && self.player.owned_device_id().is_none() {
            return; // the first link needs real desktop playback, not a guessed device name
        }
        if self.closed.get() || running(&self.auto_select_task) {
            return;
        }
        let generation = self.auto_select_generation.get() + 1;
        self.auto_select_generation.set(generation);
        *self.auto_select_error.borrow_mut() = None;
        let task = tokio::task::spawn_local(self.clone().auto_select_local(generation));
        *self.auto_select_task.borrow_mut() = Some(task);
    }

    async fn cancel_auto_select(&self) {
        self.auto_select_generation
            .set(self.auto_select_generation.get() + 1);
        let task = self.auto_select_task.borrow_mut().take();
        *self.auto_select_error.borrow_mut() = None;
        end(task).await;
    }

    async fn auto_select_local(self: Rc<Self>, generation: u64) {
        let result = dk::caught_async(self.auto_select_steps(generation)).await;
        if result.is_err() {
            *self.auto_select_error.borrow_mut() = Some(
                "The local playback device could not be selected. Stop the player in Settings and start it again."
                    .into(),
            );
        }
        let current = self.auto_select_task.borrow().as_ref().map(JoinHandle::id);
        if current == tokio::task::try_id() {
            self.auto_select_task.borrow_mut().take();
        }
        let succeeded = !self.closed.get()
            && generation == self.auto_select_generation.get()
            && self.auto_select_error.borrow().is_none();
        if succeeded && let Some(state) = self.local_playback(None, false) {
            self.schedule_balance(Some(&state), self.identity());
        }
    }

    async fn auto_select_steps(self: &Rc<Self>, generation: u64) -> Result<(), Error> {
        let deadline = mono() + AUTO_SELECT_TIMEOUT;
        let mut failures = 0;
        let (mut ready_since, mut active_since, mut activations): (Option<f64>, Option<f64>, u32) =
            (None, None, 0);
        let mut opened = false;
        let fail = |text: &str| *self.auto_select_error.borrow_mut() = Some(text.into());
        while !self.closed.get() && generation == self.auto_select_generation.get() {
            let status = self.player.status();
            let on = status.running || status.recovering;
            opened |= on;
            let ended = match status.engine {
                Engine::Soloist => status.error.is_some(), // the panel shows why
                Engine::Flatpak => opened,                 // the app was closed
            };
            if ended && !on {
                return Ok(());
            }
            if mono() >= deadline {
                fail(if on { STILL_CONNECTING } else { NOT_OPENED });
                return Ok(());
            }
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
                    self.schedule_quick_read(Quick::Profile);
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
                    self.player.local_command(&Control::Pause).await?;
                }
                self.local_blocked.set(false);
                *self.local_transfer_target.borrow_mut() = None;
                self.answers.playback.forget(ONLY);
                self.forget_error(Quick::Playback);
                (active_since, ready_since) = (None, Some(mono()));
                Ok(true)
            }
            .await;
            match attempt {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e) if e.is_refusal() => {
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

    fn audio_status(&self) -> Volumes {
        let store = &self.spotify.store;
        let mode = Maybe::<Mode>::read(store.get("audio_mode"));
        let mode = mode.unwrap_or(Mode::Separate);
        let balance = store.get("audio_balance").as_i64();
        let mut mixer = match &self.mixer {
            Some(mixer) => mixer.status(),
            None => audio::Status {
                supported: false,
                other_volume: 100,
                other_streams: 0,
                error: Some("Local audio control is unavailable.".into()),
            },
        };
        if mode == Mode::Balance && mixer.error.is_none() {
            mixer.error = self.balance_error.borrow().clone();
        }
        Volumes {
            mode,
            balance: balance.filter(|b| (0..=100).contains(b)).unwrap_or(50),
            mixer,
        }
    }

    fn usable_mixer(&self) -> Result<Rc<AudioMixer>, Error> {
        let mixer = self.mixer.clone().filter(|mixer| mixer.status().supported);
        mixer.ok_or_else(|| sp("Local audio control is unavailable.", "audio"))
    }

    /// A transaction and its rollback always address the same, local player: never a remote Connect device.
    async fn balance_volume(&self, state: &Playback, value: i64) -> Result<(), Error> {
        let volume = Control::Volume(value as f64);
        self.player.local_command(&volume).await?;
        let latest = self.answers.playback.get(ONLY).map(|kept| kept.value);
        let moved = |latest: Option<Playback>| {
            latest.as_ref().and_then(Playback::device_id) != state.device_id()
        };
        if latest.is_some_and(moved) {
            return Ok(());
        }
        self.invalidate_after(Some(&volume));
        self.show_change(&volume, state);
        Ok(())
    }

    async fn apply_balance(
        &self,
        mixer: &Rc<AudioMixer>,
        state: &Playback,
        settings: &Volumes,
        balance: i64,
        persist: bool,
    ) -> Result<(), Error> {
        let device = state.device.as_ref().filter(|device| !device.restricted);
        let device = device.ok_or_else(|| sp(NO_DEVICE, "no_device"))?;
        let previous = device.volume.as_ref().and_then(|volume| volume.as_i64());
        let previous = previous.filter(|v| device.supports_volume && (0..=100).contains(v));
        let previous = previous.ok_or_else(|| {
            sp(
                "This player does not support volume control; balance cannot be applied.",
                "audio",
            )
        })?;
        // The centre keeps both sources at full volume; each half of the slider lowers only the other side.
        let music_volume = (2 * balance).min(100);
        let other_volume = (2 * (100 - balance)).min(100);
        self.balance_volume(state, music_volume).await?;
        let mut changed = mixer.set_volume(other_volume).await;
        if changed.is_ok() && persist {
            changed = self.save_balance(balance);
        }
        if let Err(error) = changed {
            let others = mixer.set_volume(settings.mixer.other_volume).await;
            let music = self.balance_volume(state, previous).await;
            if others.is_err() || music.is_err() {
                return Err(sp(
                    "The balance change failed and some levels could not be restored. Check both volume controls.",
                    "audio",
                ));
            }
            if error.is_refusal() {
                return Err(error);
            }
            return Err(sp(
                "Cannot save the balance setting. The previous volumes were restored.",
                "audio",
            ));
        }
        self.balance_target.set(Some(self.balance_key(Some(state))));
        *self.balance_error.borrow_mut() = None;
        self.balance_retry_at.set(0.0);
        Ok(())
    }

    fn save_balance(&self, balance: i64) -> Result<(), Error> {
        self.spotify.store.update(&[
            ("audio_mode", json!(Mode::Balance)),
            ("audio_balance", json!(balance)),
        ])
    }

    /// Nothing to balance while Spotify plays elsewhere or not at all: the other apps play at full volume.
    async fn release_balance(&self) -> Result<(), Error> {
        if let Ok(mixer) = self.usable_mixer()
            && mixer.status().other_volume != 100
        {
            mixer.set_volume(100).await?;
        }
        self.balance_target.set(Some((self.spotify.epoch(), false)));
        *self.balance_error.borrow_mut() = None;
        self.balance_retry_at.set(0.0);
        Ok(())
    }

    /// The handheld stopped playing: the other apps get full volume now, not after the next Spotify read. A volume of
    /// their own (Separate) stays, but not when `signed_out`: the panel shows no player then.
    async fn release_here(&self, signed_out: bool) {
        let _audio = self.audio_lock.lock().await;
        if !signed_out && self.audio_status().mode != Mode::Balance {
            return;
        }
        if let Err(e) = self.release_balance().await {
            self.balance_failed(e, "Cannot restore the volume of other apps.");
        }
    }

    /// Shows a refusal's own text, `other` for anything else, and waits before the next try.
    fn balance_failed(&self, error: Error, other: &str) {
        let text = if error.is_refusal() {
            error.message()
        } else {
            other
        };
        *self.balance_error.borrow_mut() = Some(text.to_owned());
        self.balance_retry_at.set(mono() + 10.0);
    }

    /// The balance is applied once per local session (not per Connect ID) and released once elsewhere.
    fn balance_key(&self, state: Option<&Playback>) -> (u64, bool) {
        let here = state.is_some_and(Playback::plays_here);
        (self.spotify.epoch(), here)
    }

    /// Whether the balance has yet to follow `state`, None while nothing plays.
    fn balance_due(&self, state: Option<&Playback>) -> bool {
        self.audio_status().mode == Mode::Balance
            && self.balance_target.get() != Some(self.balance_key(state))
            && mono() >= self.balance_retry_at.get()
    }

    async fn sync_balance(
        &self,
        state: Option<&Playback>,
        identity: Identity,
    ) -> Result<(), Error> {
        if identity != self.identity() {
            return Ok(());
        }
        let reached = |(epoch, id, _): &(u64, String, f64)| {
            *epoch == self.spotify.epoch() && state.and_then(Playback::device_id) == Some(id)
        };
        self.balance_transfer.borrow_mut().take_if(|t| reached(t));
        if !self.balance_due(state) {
            return Ok(());
        }
        let _audio = self.audio_lock.lock().await;
        let _command = self.command_lock.lock().await;
        let settings = self.audio_status();
        if identity != self.identity()
            || settings.mode != Mode::Balance
            || self.balance_target.get() == Some(self.balance_key(state))
        {
            return Ok(());
        }
        let transfer = self.balance_transfer.borrow().clone();
        if let Some(transfer) = transfer
            && transfer.0 == self.spotify.epoch()
            && mono() < transfer.2
        {
            if !reached(&transfer) {
                return Ok(()); // Spotify can briefly report the device we just left
            }
            *self.balance_transfer.borrow_mut() = None;
        }
        let here = state.filter(|state| state.plays_here());
        let result = match (here, self.usable_mixer()) {
            (None, _) => self.release_balance().await,
            (Some(state), Ok(mixer)) => {
                let balance = settings.balance;
                self.apply_balance(&mixer, state, &settings, balance, false)
                    .await
            }
            (Some(_), Err(e)) => Err(e),
        };
        if let Err(e) = result {
            self.balance_failed(e, "Cannot apply the saved audio balance.");
        }
        Ok(())
    }

    pub async fn audio(&self, action: Audio) -> Result<(), Error> {
        if let Audio::Other(volume) | Audio::Balance(volume) = action
            && !(0..=100).contains(&volume)
        {
            return Err(sp("Choose a volume from 0 to 100.", "audio"));
        }
        let _audio = self.audio_lock.lock().await;
        let settings = self.audio_status();
        if let Audio::Other(volume) = action {
            if settings.mode != Mode::Separate {
                return Err(sp("Use the balance slider in Balance mode.", "audio"));
            }
            return self.usable_mixer()?.set_volume(volume).await;
        }
        let _command = self.command_lock.lock().await;
        let moved = match action {
            Audio::Mode(Mode::Separate) => {
                let separate = [("audio_mode", json!(Mode::Separate))];
                self.spotify.store.update(&separate).map_err(not_saved)?;
                self.player.soloist.adopt_volume();
                self.balance_target.set(None);
                *self.balance_error.borrow_mut() = None;
                return Ok(());
            }
            Audio::Balance(balance) => Some(balance),
            _ => None,
        };
        if moved.is_some() && settings.mode != Mode::Balance {
            return Err(sp("Select Balance mode first.", "audio"));
        }
        let mixer = self.usable_mixer()?;
        let state = self.local_playback(None, false);
        let balance = match (&state, settings.mode) {
            (Some(state), Mode::Separate) => balance_of(state, settings.mixer.other_volume),
            _ => moved.unwrap_or(settings.balance),
        };
        match state {
            Some(state) => {
                self.apply_balance(&mixer, &state, &settings, balance, true)
                    .await
            }
            None if moved.is_some() => Err(sp(BALANCE_HERE_ONLY, "audio")),
            None => {
                self.release_balance().await?;
                self.save_balance(balance).map_err(not_saved)
            }
        }
    }

    // ---- accepted commands -----------------------------------------------------------------------------------

    pub(crate) fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
        for answers in self.answers.all() {
            answers.clear();
        }
        *self.accepted_playback.borrow_mut() = None;
    }

    /// Keep an acknowledged pause or resume usable while Spotify's read API catches up.
    fn accept_transport(&self, state: &Playback, playing: bool, started_at: i64) {
        let now = now_ms();
        let mut accepted = state.clone();
        accepted.progress = state.progress_at(now);
        accepted.playing = playing;
        accepted.updated_at = now;
        let done = if playing { "pausing" } else { "resuming" };
        accepted.disallows.remove(done);
        self.generation.set(self.generation.get() + 1);
        // Pausing does not change the profile, library, queue or available devices.
        self.keep_playback(Some(accepted.clone()), 10.0);
        *self.accepted_playback.borrow_mut() = Some(Accepted {
            state: accepted,
            until: mono() + 30.0,
            generation: self.generation.get(),
            epoch: self.spotify.epoch(),
            started_at,
        });
    }

    /// Forgets what a command, or without one a change of the library, made old.
    pub(crate) fn invalidate_after(&self, control: Option<&Control>) {
        let pending = self.accepted_playback.borrow().clone();
        let profile = self.answers.profile.get(ONLY);
        self.invalidate();
        if let Some(profile) = profile {
            // A command never changes the account (a new account has a new epoch): no new GET /me after it.
            self.answers
                .profile
                .keep(ONLY, profile.value, profile.until);
        }
        let current = |p: &Accepted| p.until > mono() && p.epoch == self.spotify.epoch();
        let Some(mut pending) = pending.filter(current) else {
            return;
        };
        if let Some(control) = control {
            if control.changes_music() {
                return;
            }
            control.apply(&mut pending.state);
        }
        // Unrelated successful commands cannot resurrect an older playing state.
        pending.generation = self.generation.get();
        let until = (mono() + 10.0).min(pending.until);
        let state = Some(pending.state.clone());
        self.answers.playback.keep(ONLY, state, until);
        *self.accepted_playback.borrow_mut() = Some(pending);
    }

    /// Shows `state` with the new volume or position at once, unless an accepted state already does.
    fn show_change(&self, control: &Control, state: &Playback) {
        if self.accepted_playback.borrow().is_none() {
            let mut state = state.clone();
            control.apply(&mut state);
            self.keep_playback(Some(state), 10.0);
        }
    }

    /// The accepted state in place of `state`, which Spotify answered, while that may still be the older one.
    fn reconcile_playback(&self, state: Option<Playback>, generation: u64) -> Option<Playback> {
        let mut accepted = self.accepted_playback.borrow_mut();
        let Some(pending) = &*accepted else {
            return state;
        };
        let over = pending.epoch != self.spotify.epoch() || mono() >= pending.until;
        // An old request cannot confirm or cancel a newer accepted command.
        let answer = state.as_ref();
        let answered = answer.filter(|_| generation == pending.generation);
        let settled = answered.is_some_and(|state| {
            let other = state.device_id() != pending.state.device_id()
                || state.uri() != pending.state.uri()
                || state.device.as_ref().is_some_and(|d| d.restricted);
            // The same playing flag may belong to an earlier pause/resume cycle: a missing or skewed provider time
            // uses the bounded grace instead.
            let time = state.source_timestamp.as_ref().and_then(|t| t.as_f64());
            let fresh = time.is_some_and(|time| time >= pending.started_at as f64);
            other || fresh && state.playing == pending.state.playing
        });
        if over || settled {
            *accepted = None;
            return state;
        }
        Some(pending.state.clone())
    }

    // ---- device selection ------------------------------------------------------------------------------------

    fn device_selection_status(&self) -> Option<ChosenDevice> {
        let selection = self.device_selection.borrow().clone()?;
        let settled = !selection.pending.get() && !selection.waiting.get();
        if selection.epoch != self.spotify.epoch() || settled && mono() > selection.until.get() {
            *self.device_selection.borrow_mut() = None;
            return None;
        }
        Some(ChosenDevice {
            device: selection.device.clone(),
            pending: selection.pending.get(),
            error: selection.error.borrow().clone(),
            waiting_for_track: selection.waiting.get(),
        })
    }

    fn selection_pending(&self) -> bool {
        self.device_selection_status().is_some_and(|s| s.pending)
    }

    /// An empty Connect session cannot always be transferred: keep the acknowledged destination for the next
    /// explicit play, without claiming it is the active receiver yet or starting music.
    fn waiting_playback(&self) -> Option<Playback> {
        let selection = self.device_selection_status();
        let selection = selection.filter(|selection| selection.waiting_for_track)?;
        Some(Playback::chosen(&selection.device))
    }

    async fn cancel_device_selection(&self) {
        *self.device_selection.borrow_mut() = None;
        let task = self.device_selection_task.borrow_mut().take();
        end(task).await;
    }

    fn selection_current(&self, selection: &Rc<Selection>) -> bool {
        let current = self.device_selection.borrow();
        !self.closed.get()
            && current.as_ref().is_some_and(|s| Rc::ptr_eq(s, selection))
            && selection.epoch == self.spotify.epoch()
    }

    /// The selection of a waiting (`waiting`) or an unconfirmed device, while it is the last one.
    fn open_selection(&self, waiting: bool) -> Option<Rc<Selection>> {
        let selection = self.device_selection.borrow().clone();
        selection.filter(|selection| {
            let open = match waiting {
                true => &selection.waiting,
                false => &selection.pending,
            };
            open.get() && self.selection_current(selection)
        })
    }

    fn confirm_device_selection(
        self: &Rc<Self>,
        selection: &Rc<Selection>,
        state: Option<&Playback>,
    ) -> bool {
        let chosen = |device: &Device| device.active && device.id == selection.device.id;
        let state = state.filter(|state| state.device.as_ref().is_some_and(chosen));
        let Some(state) = state.filter(|_| self.selection_current(selection)) else {
            return false;
        };
        selection.pending.set(false);
        selection.waiting.set(false);
        *selection.error.borrow_mut() = None;
        selection.until.set(mono() + 15.0);
        self.keep_playback(Some(state.clone()), 10.0);
        self.forget_error(Quick::Playback);
        self.schedule_balance(Some(state), self.identity());
        true
    }

    fn start_device_selection(self: &Rc<Self>, selection: Rc<Selection>) {
        let task = self.clone().wait_device_selection(selection);
        *self.device_selection_task.borrow_mut() = Some(tokio::task::spawn_local(task));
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
                let read = tokio::time::timeout(secs(remaining), self.remote_playback()).await;
                let Ok(read) = read else { break };
                match read {
                    Ok(state) => {
                        if self.confirm_device_selection(&selection, state.as_ref()) {
                            self.fresh_playback(state.as_ref());
                            return Ok(());
                        }
                    }
                    Err(e) if e.is_refusal() => {
                        if ["auth", "restricted", "tls"].contains(&code(&e)) {
                            *selection.error.borrow_mut() = Some(e.message().to_owned());
                            break;
                        }
                    }
                    Err(_) => break,
                }
                let left = (deadline - mono()).max(0.0);
                tokio::time::sleep(secs(DEVICE_SELECTION_POLL.min(left))).await;
            }
            Ok(())
        })
        .await;
        if self.selection_current(&selection) && selection.pending.get() {
            selection.pending.set(false);
            selection.until.set(mono() + 30.0);
            selection.error.borrow_mut().get_or_insert_with(|| {
                "Spotify has not confirmed this device yet. Refresh the device list before retrying.".into()
            });
            self.answers.playback.forget(ONLY);
            self.answers.devices.forget(ONLY);
        }
    }

    async fn select_device(self: &Rc<Self>, id: &str) -> Result<(), Error> {
        if id != self.local_device() && !crate::flatpak::valid_connect_id(id) {
            return Err(spe("Invalid playback device."));
        }
        let devices = self.devices().await?;
        let mut devices = devices.into_iter();
        let Some(device) = devices.find(|d| d.id == id).filter(|d| !d.restricted) else {
            return Err(spe("That device is unavailable. Refresh the device list."));
        };
        let current = self
            .waiting_playback()
            .or_else(|| self.local_playback(None, false))
            .or_else(|| self.answers.playback.fresh(ONLY).flatten());
        let empty = current.is_some_and(|state| state.track.is_none() && !state.playing);
        self.cancel_device_selection().await;
        let epoch = self.spotify.epoch();
        let owned = self.player.owned_device_id();
        let local = owned.as_deref() == Some(id) || id == self.local_device();
        if local {
            let weak = Rc::downgrade(self);
            let allowed = move || {
                weak.upgrade()
                    .is_some_and(|s| !s.closed.get() && epoch == s.spotify.epoch())
            };
            self.player.activate_local(&allowed).await?;
        } else {
            let body = json!({"device_ids": [id], "play": false});
            self.spotify
                .request("PUT", "/me/player", &[], Some(&body))
                .await?;
        }
        self.check_epoch(epoch)?;
        self.invalidate_after(Some(&Control::Transfer(id.to_owned())));
        self.local_blocked.set(!local);
        *self.local_transfer_target.borrow_mut() =
            (!local).then(|| (epoch, self.generation.get(), id.to_owned()));
        if local {
            *self.local_device_id.borrow_mut() =
                Some(owned.unwrap_or_else(|| self.local_device().to_owned()));
        }
        let selection = Rc::new(Selection {
            device,
            pending: Cell::new(true),
            error: RefCell::new(None),
            epoch,
            until: Cell::new(mono() + 20.0),
            waiting: Cell::new(false),
        });
        *self.device_selection.borrow_mut() = Some(selection.clone());
        if self.audio_status().mode == Mode::Balance {
            *self.balance_transfer.borrow_mut() = Some((epoch, id.to_owned(), mono() + 30.0));
        }
        if local {
            let state = self.local_playback(None, false);
            if self.confirm_device_selection(&selection, state.as_ref()) {
                return Ok(());
            }
        } else if empty {
            selection.pending.set(false);
            selection.waiting.set(true);
            self.keep_playback(self.waiting_playback(), 3.0);
            return Ok(());
        }
        self.start_device_selection(selection);
        Ok(())
    }

    // ---- what plays ------------------------------------------------------------------------------------------

    fn clear_local(&self) {
        *self.local_device_id.borrow_mut() = None;
        self.local_blocked.set(false);
        *self.local_transfer_target.borrow_mut() = None;
        self.local_pause_revision.set(None);
    }

    /// `local_playback` with `remote` just read from Spotify, from which the player also learns its Connect device.
    fn fresh_playback(&self, remote: Option<&Playback>) -> Option<Playback> {
        self.player.observe_remote(remote);
        self.local_playback(remote, true)
    }

    /// What the local player plays, while it is the active receiver. `remote` is what Spotify says, by default as last
    /// known; `fresh` when it was read just now.
    fn local_playback(&self, remote: Option<&Playback>, fresh: bool) -> Option<Playback> {
        if self.waiting_playback().is_some() {
            return None;
        }
        let known = self.known_playback();
        let local = self.player.local_snapshot();
        let Some(local) = local.filter(|l| *l.is_active == Some(true)) else {
            self.clear_local();
            if known.is_some_and(|known| known.plays_here()) {
                self.answers.playback.forget(ONLY);
            }
            return None;
        };
        // The owned active local player is the authority: its Connect ID is associated only when the API's track and
        // device both match, never by the device's name alone. The track may have another address there.
        let remote = remote.or(known.as_ref());
        let track = remote.and_then(|remote| remote.track.as_ref());
        let same_track = (local.item.as_ref().zip(track)).is_some_and(|(a, b)| a.same_music(b));
        let device = remote.and_then(|remote| remote.device.as_ref());
        let device = device.filter(|device| {
            same_track
                && device.id != self.local_device()
                && device.active
                && device.name == local.device_name
        });
        if self.local_blocked.get() {
            // The first explicit transfer after startup has no local Connect ID yet: only an API read begun after
            // that transfer may establish it; a cached state or a late earlier read must not release this guard.
            let target = self.local_transfer_target.borrow().clone();
            let (epoch, generation, target) = target.filter(|_| fresh)?;
            let released = epoch == self.spotify.epoch() && generation <= self.generation.get();
            device.filter(|device| released && device.id == target)?;
            self.local_blocked.set(false);
            *self.local_transfer_target.borrow_mut() = None;
        }
        if let Some(device) = device {
            *self.local_device_id.borrow_mut() = Some(device.id.clone());
        }
        let id = self.local_device_id.borrow().clone();
        let state = local.playback(id.as_deref().unwrap_or(self.local_device()));
        let mut accepted = self.accepted_playback.borrow_mut();
        if let Some(pending) = accepted.as_ref().filter(|p| p.state.plays_here()) {
            if pending.epoch == self.spotify.epoch()
                && pending.until > mono()
                && self.local_pause_revision.get() == Some(local.revision)
            {
                return Some(pending.state.clone());
            }
            *accepted = None;
        }
        Some(state)
    }

    /// The account, and its personal data forgotten when it is another one than last time.
    pub(crate) async fn load_profile(self: Rc<Self>) -> Result<Profile, Error> {
        let epoch = self.spotify.epoch();
        let account: Account = self.spotify.get("/me", &[]).await?.unwrap_or_default();
        self.check_epoch(epoch)?;
        self.cloud_ready_at.set(Some(mono()));
        let saved = self.spotify.store.text("catalog_account_id");
        if let Some(id) = account.id.text()
            && saved.as_deref() != Some(id)
        {
            if saved.is_some() {
                self.clear_personal_data().await.map_err(not_saved)?;
            }
            self.spotify
                .store
                .update(&[("catalog_account_id", json!(id))])
                .map_err(not_saved)?;
        }
        let name = account.display_name.text().unwrap_or("Spotify listener");
        Ok(Profile {
            id: account.id.clone().0,
            name: name.to_owned(),
            image: image(&account.images),
        })
    }

    /// What Spotify says plays, None while nothing does.
    async fn remote_playback(&self) -> Result<Option<Playback>, Error> {
        let types = [("additional_types", "track,episode".into())];
        let state = self.spotify.get::<PlayerState>("/me/player", &types);
        Ok(state.await?.map(|state| state.playback()))
    }

    async fn load_playback(self: Rc<Self>) -> Result<Option<Playback>, Error> {
        let identity = self.identity();
        let state = self.remote_playback().await?;
        if let Some(selection) = self.open_selection(true) {
            if identity != self.identity() {
                return Ok(None);
            }
            if !self.confirm_device_selection(&selection, state.as_ref()) {
                if state.as_ref().is_none_or(|state| state.track.is_none()) {
                    return Ok(self.waiting_playback());
                }
                // A new real session on another receiver supersedes an idle choice.
                *self.device_selection.borrow_mut() = None;
                self.local_blocked.set(false);
                *self.local_transfer_target.borrow_mut() = None;
            }
        } else if let Some(selection) = self.open_selection(false)
            && (identity != self.identity()
                || !self.confirm_device_selection(&selection, state.as_ref()))
        {
            return Ok(None);
        }
        if identity.1 == self.spotify.epoch() {
            self.cloud_ready_at.set(Some(mono()));
        }
        let local = match identity == self.identity() {
            true => self.fresh_playback(state.as_ref()),
            false => self.local_playback(state.as_ref(), false),
        };
        Ok(local.or_else(|| self.reconcile_playback(state, identity.0)))
    }

    // ---- quick reads -----------------------------------------------------------------------------------------

    fn quick_current(&self, identity: Identity) -> bool {
        !self.closed.get() && identity == self.identity()
    }

    /// The local player started a moment ago and may not be known to Spotify yet.
    fn quick_startup_active(&self) -> bool {
        let until = self.quick_startup_until.get();
        until.is_some_and(|until| mono() < until) && self.player.status().running
    }

    fn shorten_startup_empty_cache(&self) {
        let kept = self.answers.playback.get(ONLY);
        if let Some(kept) = kept.filter(|kept| kept.value.is_none())
            && self.quick_startup_active()
            && let Some(until) = self.quick_startup_until.get()
        {
            let until = kept.until.min(mono() + 2.0).min(until);
            self.answers.playback.keep(ONLY, None, until);
        }
    }

    async fn read_profile(self: Rc<Self>) -> Result<(), Error> {
        let load = self.clone().load_profile();
        let profile = self.cached(&self.answers.profile, ONLY, PROFILE_SECONDS, load);
        profile.await.map(|_| ())
    }

    async fn read_playback(self: Rc<Self>) -> Result<(), Error> {
        let identity = self.identity();
        let load = self.clone().load_playback();
        let playback = &self.answers.playback;
        let state = self.cached(playback, ONLY, 10.0, load).await?;
        if !self.quick_current(identity) {
            return Ok(());
        }
        // An accepted state is shown no longer than it is believed.
        let accepted = self.accepted_playback.borrow().clone();
        if let Some(kept) = playback.get(ONLY)
            && let Some(accepted) = accepted.filter(|a| state.as_ref() == Some(&a.state))
        {
            let until = kept.until.min(accepted.until);
            playback.keep(ONLY, state.clone(), until);
        }
        self.shorten_startup_empty_cache();
        self.schedule_balance(state.as_ref(), identity);
        Ok(())
    }

    async fn quick_read(self: Rc<Self>, which: Quick, identity: Identity) {
        let result = match which {
            Quick::Profile => dk::caught_async(self.clone().read_profile()).await,
            Quick::Playback => dk::caught_async(self.clone().read_playback()).await,
        };
        let mut reads = self.quick_reads.borrow_mut();
        reads.retain(|read| *read != (which, identity));
        if !self.quick_current(identity) {
            return;
        }
        let Err(error) = result else {
            return self.forget_error(which);
        };
        // Failed reads must not multiply while the network starts; Spotify's own rate-limit deadline may ask for a
        // longer pause.
        let least = match code(&error) {
            "rate_limit" => 1.0,
            "auth" | "restricted" | "tls" | "setup" | "not_found" | DISK => 15.0,
            _ => 3.0,
        };
        let until = mono() + (retry_after(&error) as f64).max(least);
        let failure = Failure {
            identity,
            error,
            until,
        };
        self.quick_errors.borrow_mut().insert(which, failure);
    }

    fn schedule_quick_read(self: &Rc<Self>, which: Quick) {
        let (read, now) = ((which, self.identity()), mono());
        let fresh = match which {
            Quick::Profile => self.answers.profile.fresh(ONLY).is_some(),
            Quick::Playback => self.answers.playback.fresh(ONLY).is_some(),
        };
        let errors = self.quick_errors.borrow();
        let failed = errors.get(&which);
        if self.closed.get()
            || fresh
            || self.quick_reads.borrow().contains(&read)
            || failed.is_some_and(|f| f.identity == read.1 && f.until > now)
            || self.spotify.backoff_until() > now
        {
            return;
        }
        self.quick_reads.borrow_mut().push(read);
        let mut tasks = self.tasks.borrow_mut();
        while tasks.try_join_next().is_some() {}
        tasks.spawn_local(self.clone().quick_read(which, read.1));
    }

    /// Lets the balance follow `state`, None while nothing plays.
    fn schedule_balance(self: &Rc<Self>, state: Option<&Playback>, identity: Identity) {
        if running(&self.auto_select_task) && !state.is_some_and(Playback::plays_here) {
            return; // the start is still moving away from the previous receiver
        }
        if state.is_some_and(Playback::is_choice)
            || !self.quick_current(identity)
            || !self.balance_due(state)
            || running(&self.balance_task)
        {
            return;
        }
        // sync_balance keeps the command and audio locks and the account and device guards; its writes must not hold
        // up the panel's first answer.
        let (this, state) = (self.clone(), state.cloned());
        *self.balance_task.borrow_mut() = Some(tokio::task::spawn_local(async move {
            let _ = dk::caught_async(this.sync_balance(state.as_ref(), identity)).await;
        }));
    }

    /// The panel's poll: schedules the independent Spotify reads that are due, then returns `state()`.
    pub fn quick_snapshot(self: &Rc<Self>) -> State {
        if self.quick_epoch.get() != self.spotify.epoch() {
            self.invalidate();
            self.quick_errors.borrow_mut().clear();
            self.quick_epoch.set(self.spotify.epoch());
            self.quick_startup_until.set(None);
        }
        let status = self.player.status();
        let running = status.running;
        let on = running || status.recovering;
        let outdated = match self.auto_select_error.borrow().as_deref() {
            Some(NOT_OPENED) => on,
            Some(STILL_CONNECTING) => status.ready || !on,
            _ => !on,
        };
        if status.active || outdated {
            *self.auto_select_error.borrow_mut() = None;
        }
        // Without an account only Soloist itself tells that the music went to another device.
        let left = status.engine == Engine::Soloist && status.ready && !status.active;
        if !running || !self.spotify.connected() && left {
            // Nothing plays here, also when Spotify does not answer or the account is signed out.
            self.schedule_balance(None, self.identity());
        }
        if !self.spotify.connected() || self.closed.get() || self.selection_pending() {
            return self.state();
        }
        if self.quick_startup_until.get().is_none() && running {
            // Soloist may register with Connect shortly after its process starts: a brief negative-cache window
            // finds it without choosing a device.
            self.quick_startup_until.set(Some(mono() + 20.0));
        }
        self.shorten_startup_empty_cache();
        self.schedule_quick_read(Quick::Profile);
        self.schedule_quick_read(Quick::Playback);
        let identity = self.identity();
        let kept = self.answers.playback.get(ONLY);
        let known = kept.as_ref().and_then(|kept| kept.value.as_ref());
        if kept.is_some() && running {
            self.schedule_balance(known, identity);
        }
        if let Some(local) = self.local_playback(None, false) {
            // Cloud discovery stays due until its Connect ID is bound: unsupported local commands must never target
            // an arbitrary device.
            let until = match self.local_device_id.borrow().is_some() {
                true => mono() + 10.0,
                false => kept.map_or(f64::MAX, |kept| kept.until).min(mono() + 2.0),
            };
            self.schedule_balance(Some(&local), identity);
            self.answers.playback.keep(ONLY, Some(local), until);
        } else if known.is_some_and(Playback::plays_here) {
            self.schedule_quick_read(Quick::Playback);
        }
        self.state()
    }

    /// What the panel shows, read from memory only: never starts a Spotify read (`quick_snapshot` does).
    pub fn state(&self) -> State {
        self.catalog_identity();
        let store = &self.spotify.store;
        let client_id = store.text("setup_client_id");
        let client_id = client_id.or_else(|| store.text("client_id"));
        let mut state = State {
            connected: self.spotify.connected(),
            connecting: self.spotify.pending(),
            auth_error: self.spotify.auth_error.borrow().clone(),
            client_id: client_id.unwrap_or_default(),
            pasting: self.paste.status(),
            profile: None,
            playback: None,
            playback_error: None,
            player: LocalPlayer {
                status: self.player.status(),
                selecting: running(&self.auto_select_task),
                selection_error: self.auto_select_error.borrow().clone(),
            },
            audio: self.audio_status(),
            device_selection: self.device_selection_status(),
            home: self.home.clone(),
            pins: self.pin_uris(),
            sleep_timer: self.timer_status(),
            search_history: self.search_history(),
            needs_reauthorization: self.spotify.needs_reauthorization(),
            refreshing: false,
            playback_pending: false,
            retry_after: 0,
        };
        if !state.connected || self.closed.get() {
            return state;
        }
        state.profile = self.answers.profile.get(ONLY).map(|kept| kept.value);
        if state.device_selection.as_ref().is_some_and(|s| s.pending) {
            (state.playback_pending, state.refreshing) = (true, true);
            return state;
        }
        let kept = self.answers.playback.get(ONLY);
        state.playback = self.local_playback(None, false);
        if state.playback.is_some() {
            return state;
        }
        let identity = self.identity();
        let read = (Quick::Playback, identity);
        let pending = self.quick_reads.borrow().contains(&read);
        state.playback_pending = pending || kept.is_none();
        // A missing or slow profile never forces fast polling once playback (even an explicit "no active device")
        // has settled.
        state.refreshing = pending || running(&self.balance_task);
        let mut retry_at = self.spotify.backoff_until();
        if let Some(kept) = kept.as_ref().filter(|kept| kept.value.is_none())
            && self.quick_startup_active()
        {
            retry_at = retry_at.max(kept.until);
        }
        let errors = self.quick_errors.borrow();
        let failure = errors.get(&Quick::Playback);
        if let Some(failure) = failure.filter(|f| f.identity == identity) {
            let text = match failure.error.is_refusal() {
                true => failure.error.message(),
                false => "Cannot read playback right now.",
            };
            state.playback_error = Some(text.to_owned());
            retry_at = retry_at.max(failure.until);
        }
        state.retry_after = (retry_at - mono()).ceil().max(0.0) as i64;
        state.playback = kept.and_then(|kept| kept.value);
        if state.playback.as_ref().is_some_and(Playback::plays_here) {
            state.playback = None;
            (state.playback_pending, state.refreshing) = (true, true);
        }
        state
    }

    // ---- account and player ----------------------------------------------------------------------------------

    /// Begin a Spotify sign-in; the answer holds the address the handheld's browser opens.
    pub async fn connect(&self, client_id: &str) -> Result<Connection, Error> {
        self.cancel_device_selection().await;
        self.spotify.begin_auth(client_id).await
    }

    pub async fn cancel_connect(&self) {
        self.spotify.cancel_auth().await;
    }

    /// Open the phone page for the Client ID and the Soloist key; the answer holds the QR's address.
    pub async fn paste_start(&self) -> Result<Open, Error> {
        self.paste.start().await
    }

    pub fn paste_cancel(&self) {
        self.paste.cancel();
    }

    /// Store what the phone sent, only if every sent value is valid; messages are read on the phone.
    async fn save_pasted(
        &self,
        client_id: Option<String>,
        key: Option<String>,
    ) -> Result<(), Error> {
        if let Some(id) = &client_id
            && !crate::sp::is_client_id(id)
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
            self.player.save_key(key).await?;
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
        self.clear_personal_data().await.map_err(not_saved)?;
        self.spotify.disconnect().await.map_err(not_saved)?;
        self.invalidate();
        let forgotten = self.player.forget_session().await;
        self.release_here(true).await;
        forgotten
    }

    /// Switch the local player; everything bound to the previous receiver is dropped.
    async fn set_engine(self: &Rc<Self>, engine: Engine) -> Result<(), Error> {
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        {
            let _command = self.command_lock.lock().await;
            self.player.set_engine(engine).await?;
            self.invalidate();
            *self.local_device_id.borrow_mut() = None;
            self.local_blocked.set(false);
            *self.local_transfer_target.borrow_mut() = None;
            self.balance_target.set(None);
            *self.balance_transfer.borrow_mut() = None;
        }
        if self.player.status().running {
            self.start_auto_select();
        }
        Ok(())
    }

    async fn start_player(self: &Rc<Self>) -> Result<(), Error> {
        self.player.start(true).await?;
        self.start_auto_select();
        Ok(())
    }

    async fn stop_player(&self) -> Result<(), Error> {
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        self.player.stop(true).await?;
        self.release_here(false).await;
        Ok(())
    }

    /// The install refuses a running player: stop it for the update and start it again only if it ran.
    async fn update_player(self: &Rc<Self>) -> Result<(), Error> {
        if self.player.kind() == Engine::Flatpak {
            return Err(sp(
                "Update Spotify (Flatpak) from Discover in Desktop mode.",
                "player",
            ));
        }
        if !self.player.status().running {
            return self.player.install().await;
        }
        self.stop_player().await?;
        let installed = self.player.install().await;
        self.start_player().await?; // a failed restart matters more than why the install failed
        installed
    }

    pub async fn player_action(self: &Rc<Self>, action: PlayerAction) -> Result<(), Error> {
        match action {
            PlayerAction::Install => self.player.install().await,
            PlayerAction::Start => self.start_player().await,
            PlayerAction::Stop => self.stop_player().await,
            PlayerAction::Update => self.update_player().await,
            PlayerAction::Open => self.player.open_app().await,
            PlayerAction::Key(key) => self.player.save_key(&key).await,
            PlayerAction::Engine(engine) => self.set_engine(engine).await,
        }
    }

    pub async fn devices(self: &Rc<Self>) -> Result<Vec<Device>, Error> {
        let own = self.player.owned_device_id();
        let local_ready = self.player.status().ready;
        let spotify = self.spotify.clone();
        let load = async move {
            let found = spotify.get::<Devices>("/me/player/devices", &[]).await?;
            let found = found.unwrap_or_default().devices;
            Ok(found.each().filter_map(ConnectDevice::device).collect())
        };
        let loaded = self.cached(&self.answers.devices, ONLY, 3.0, load).await;
        let mut devices = match loaded {
            Err(e) if e.is_refusal() && local_ready => vec![],
            loaded => loaded?,
        };
        if local_ready {
            let id = own.unwrap_or_else(|| self.local_device().to_owned());
            let active = self.player.local_active() && !self.local_blocked.get();
            match devices.iter_mut().find(|device| device.id == id) {
                Some(found) => found.active = active,
                None => {
                    let local = Device {
                        id,
                        name: self.player.device_name(),
                        kind: "Computer".into(),
                        active,
                        restricted: false,
                        volume: None,
                        supports_volume: true,
                    };
                    devices.insert(0, local);
                }
            }
        }
        let selection = self.device_selection_status();
        if let Some(selection) = selection.filter(|s| !s.pending && s.error.is_none()) {
            for device in &mut devices {
                device.active = device.id == selection.device.id;
            }
        }
        Ok(devices)
    }

    pub async fn queue(&self) -> Result<Vec<Item>, Error> {
        if self.local_playback(None, false).is_some()
            && let Some(queue) = self.player.local_queue()
        {
            return Ok(queue);
        }
        let spotify = self.spotify.clone();
        let load = async move {
            let queue = spotify.get::<Queue>("/me/player/queue", &[]).await?;
            let queue = queue.unwrap_or_default().queue;
            Ok(queue.each().filter_map(Object::item).collect())
        };
        self.cached(&self.answers.queue, ONLY, 8.0, load).await
    }

    // ---- commands --------------------------------------------------------------------------------------------

    pub async fn command(self: &Rc<Self>, control: &Control) -> Result<(), Error> {
        let epoch = self.spotify.epoch();
        if let Control::Transfer(id) = control {
            self.cancel_auto_select().await;
            let _audio = self.audio_lock.lock().await;
            let _command = self.command_lock.lock().await;
            self.check_epoch(epoch)?;
            return self.select_device(id).await;
        }
        let _command = self.command_lock.lock().await;
        self.check_epoch(epoch)?;
        if let Control::Save(uri) | Control::Unsave(uri) = control {
            let uris = [("uris", uri_value(uri, KINDS)?)];
            let method = match control {
                Control::Save(_) => "PUT",
                _ => "DELETE",
            };
            self.spotify
                .request(method, "/me/library", &uris, None)
                .await?;
            self.invalidate_after(Some(control));
            return Ok(());
        }
        if self.selection_pending() {
            return Err(sp(
                "The playback device is connecting. Please wait for confirmation.",
                "pending",
            ));
        }
        if matches!(control, Control::Volume(_)) && self.audio_status().mode == Mode::Balance {
            return Err(sp("Use the balance slider in Balance mode.", "audio"));
        }
        self.control_player(control).await
    }

    /// The Web API's request for `control` on `device`: the method, the path, the parameters and the body.
    async fn request_for(
        &self,
        control: &Control,
        state: &Playback,
        device: &Device,
    ) -> Result<Request, Error> {
        let wrong = || spe("Invalid playback value.");
        let whole = |value: f64| (value as i64).to_string();
        let (mut body, mut param) = (None, None);
        let (method, path) = match control {
            Control::Pause => ("PUT", "pause"),
            Control::Resume => ("PUT", "play"),
            Control::Next => ("POST", "next"),
            Control::Previous => ("POST", "previous"),
            Control::Play(play) => {
                body = Some(self.play_body(play).await?);
                ("PUT", "play")
            }
            Control::Queue(uri) => {
                param = Some(("uri", uri_value(uri, &["track", "episode"])?));
                ("POST", "queue")
            }
            Control::Volume(volume) => {
                if !(0.0..=100.0).contains(volume) {
                    return Err(wrong());
                }
                if !device.supports_volume {
                    return Err(spe("This device does not support remote volume control."));
                }
                param = Some(("volume_percent", whole(*volume)));
                ("PUT", "volume")
            }
            Control::Seek(position) => {
                let end = state.track.as_ref().and_then(|t| t.duration.as_f64());
                if !(0.0..=end.unwrap_or(0.0)).contains(position) {
                    return Err(wrong());
                }
                param = Some(("position_ms", whole(*position)));
                ("PUT", "seek")
            }
            Control::Shuffle(on) => {
                param = Some(("state", on.to_string()));
                ("PUT", "shuffle")
            }
            Control::Repeat(mode) => {
                param = Some(("state", mode.name().to_owned()));
                ("PUT", "repeat")
            }
            Control::Save(_) | Control::Unsave(_) | Control::Transfer(_) => {
                return Err(spe("Unsupported playback command."));
            }
        };
        let mut params = vec![];
        if device.id != self.local_device() {
            params.push(("device_id", device.id.clone()));
        }
        params.extend(param);
        Ok(Request {
            method,
            path: format!("/me/player/{path}"),
            params,
            body,
        })
    }

    async fn control_player(self: &Rc<Self>, control: &Control) -> Result<(), Error> {
        let epoch = self.spotify.epoch();
        // Each action goes to the device the last confirmed snapshot showed.
        let shown = self
            .waiting_playback()
            .or_else(|| self.local_playback(None, false));
        let state = match (shown, self.answers.playback.get(ONLY)) {
            (Some(shown), _) => Some(shown),
            (None, Some(kept)) => kept.value,
            (None, None) => self.remote_playback().await?,
        };
        let device = state.as_ref().and_then(|state| state.device.clone());
        let (Some(state), Some(device)) = (state, device.filter(|d| !d.restricted)) else {
            return Err(sp(NO_DEVICE, "no_device"));
        };
        let mut request = self.request_for(control, &state, &device).await?;
        let started_at = now_ms();
        self.check_epoch(epoch)?;
        let mut used_local = false;
        if state.plays_here() {
            match self.player.local_command(control).await {
                Ok(()) => used_local = true,
                Err(e) if code(&e) == "local_unavailable" => {
                    if device.id == self.local_device() {
                        if !self.player.local_active() {
                            return Err(e);
                        }
                        let id = self.find_local_device().await?;
                        request.params.insert(0, ("device_id", id));
                    }
                }
                Err(e) => return Err(e), // never replay an unconfirmed local write through the cloud
            }
        }
        if !used_local {
            self.check_epoch(epoch)?;
            let Request {
                method,
                path,
                params,
                body,
            } = &request;
            self.spotify
                .request(method, path, params, body.as_ref())
                .await?;
        }
        match control {
            Control::Pause | Control::Resume => {
                let playing = matches!(control, Control::Resume);
                self.accept_transport(&state, playing, started_at);
                let revision = state.revision().filter(|_| used_local);
                self.local_pause_revision.set(revision);
            }
            _ => self.invalidate_after(Some(control)),
        }
        if matches!(control, Control::Volume(_) | Control::Seek(_)) {
            self.show_change(control, &state);
        }
        if matches!(control, Control::Play(_) | Control::Resume)
            && let Some(selection) = self.open_selection(true)
        {
            selection.waiting.set(false);
            selection.pending.set(true);
            self.start_device_selection(selection);
        }
        Ok(())
    }

    /// The Connect ID of the player that plays here, asked of Spotify.
    async fn find_local_device(&self) -> Result<String, Error> {
        let remote = self.remote_playback().await?;
        let found = self.local_playback(remote.as_ref(), false);
        let id = found.as_ref().and_then(Playback::device_id);
        let id = id.filter(|id| *id != self.local_device());
        id.map(str::to_owned).ok_or_else(|| {
            sp(
                "Spotify has not identified the local playback device yet. Please try again in a moment.",
                "no_device",
            )
        })
    }

    // ---- the end ---------------------------------------------------------------------------------------------

    fn end_reads(&self) {
        self.tasks.borrow_mut().abort_all();
        for answers in self.answers.all() {
            answers.close();
        }
    }

    /// End everything for the unload: background work is cancelled, the sign-in and phone servers close, Soloist
    /// ends and the other apps' volume is restored while it exits; what time is left goes to a refresh of the sign-in
    /// that waits for its answer. Settings and the account stay. Before an update or an uninstall it runs twice: the
    /// second run tries a failed restore again, but does not wait for the refresh once more.
    pub async fn abandon(&self) {
        let end = mono() + UNLOAD_SECONDS;
        let again = self.closed.replace(true);
        *self.device_selection.borrow_mut() = None;
        self.auto_select_generation
            .set(self.auto_select_generation.get() + 1);
        for task in [
            &self.device_selection_task,
            &self.auto_select_task,
            &self.timer_task,
            &self.balance_task,
        ] {
            if let Some(task) = task.borrow_mut().take() {
                task.abort();
            }
        }
        self.end_reads();
        self.paste.abandon();
        self.spotify.abandon();
        let restore = async {
            if let Some(mixer) = &self.mixer {
                mixer.abandon().await;
            }
        };
        self.player.abandon(restore).await;
        if !again {
            let left = (end - mono()).min(REFRESH_SECONDS);
            self.spotify.finish_refresh(left).await;
        }
    }

    /// A full close while the runtime still runs.
    pub async fn close(&self) {
        self.closed.set(true);
        self.paste.abandon();
        self.cancel_device_selection().await;
        self.cancel_auto_select().await;
        self.close_timer().await;
        self.end_reads();
        let balance = self.balance_task.borrow_mut().take();
        end(balance).await;
        if let Some(mixer) = &self.mixer {
            mixer.close().await;
        }
        self.invalidate();
    }
}

/// The balance that sounds like the two volumes of Separate, never louder. It lowers one side only: with both lowered
/// the music keeps its volume.
fn balance_of(state: &Playback, other_volume: i64) -> i64 {
    let music = state.device.as_ref().and_then(|d| d.volume.as_ref());
    match music.and_then(|volume| volume.as_i64()) {
        Some(music) if music < 100 => music / 2,
        _ => 100 - other_volume / 2,
    }
}

/// What `request_for` made of a command.
struct Request {
    method: &'static str,
    path: String,
    params: Vec<(&'static str, String)>,
    body: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    use crate::audio::tests::{PipeWire, over, stream};
    use crate::calls::tests::control;
    use crate::soloist::tests::{Server, TRACK};
    use crate::spotify::tests::{Fake, PANIC, limited, on_disk, online, rotated, signed_in};
    use crate::store::{NOT_SAVED, Store};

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

    fn remote(data: &Value) -> Playback {
        let state = Maybe::<PlayerState>::read(data.clone());
        state.0.unwrap().playback()
    }

    fn show(service: &Service, data: &Value) {
        service.keep_playback(Some(remote(data)), 10.0);
    }

    async fn play_here(service: &Service, server: &Server) {
        let local = crate::soloist::tests::client(server).await;
        crate::player::tests::runs(&service.player.soloist, local);
    }

    async fn pause(service: &Rc<Service>) -> Result<(), Error> {
        service.command(&Control::Pause).await
    }

    fn shown_playing(service: &Service) -> bool {
        service.state().playback.unwrap().playing
    }

    #[test]
    fn the_panel_never_gets_a_secret() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        let store = &service.spotify.store;
        for key in ["access_token", "refresh_token", "soloist_key"] {
            store.update(&[(key, json!("SECRET"))]).unwrap();
        }
        let state = json!(service.state());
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
            assert!(!shown_playing(&service));
            // Spotify still reports the moment before the pause
            let read = service.clone().load_playback().await.unwrap();
            assert!(!read.unwrap().playing);
            // after the grace Spotify is believed again
            let accepted = || service.accepted_playback.borrow_mut();
            accepted().as_mut().unwrap().until = 0.0;
            let state = Some(remote(&on_phone()));
            let read = service.reconcile_playback(state, service.generation.get());
            assert!(read.unwrap().playing);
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
                ("queue", json!("spotify:album:0123456789abcdefABCDEF")),
            ] {
                let control = control(command, value.clone()).unwrap();
                let refused = service.command(&control).await;
                assert!(refused.is_err(), "{command} {value}");
            }
            assert!(fake.sent.borrow().is_empty());

            // refused by Spotify: the panel keeps showing what plays
            pause(&service).await.unwrap_err();
            assert!(shown_playing(&service));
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
                service.quick_snapshot();
                tokio::task::yield_now().await;
            }
            let state = service.quick_snapshot();
            assert!(state.playback_error.is_some());
            assert!(state.retry_after > 0);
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
            assert_eq!(service.state().client_id, id);
        });
    }

    #[test]
    fn signing_out_forgets_the_account_and_keeps_the_settings() {
        for mode in [Mode::Balance, Mode::Separate] {
            signing_out(mode);
        }
    }

    fn signing_out(mode: Mode) {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        let store = service.spotify.store.clone();
        store
            .update(&[
                ("audio_mode", json!(mode)),
                ("audio_balance", json!(80)),
                ("soloist_key", json!("key")),
                ("search_history", json!(["jazz"])),
            ])
            .unwrap();
        crate::testing::block_local(async {
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(40).await.unwrap();
            service.player_action(PlayerAction::Stop).await.unwrap();
            let stopped = if mode == Mode::Separate { 0.4 } else { 1.0 };
            assert_eq!(pipewire.gain(10), stopped);
            mixer.set_volume(40).await.unwrap();
            service.disconnect().await.unwrap();
        });
        assert_eq!(store.get("audio_mode"), json!(mode));
        assert_eq!(store.get("audio_other_volume"), json!(100));
        for key in ["access_token", "refresh_token", "soloist_key"] {
            assert_eq!(store.get(key), Value::Null, "{key}");
        }
        assert_eq!(store.get("search_history"), json!([]));
        assert_eq!(store.get("audio_balance"), json!(80));
        assert_eq!(pipewire.gain(10), 1.0); // nothing plays here any more
    }

    /// The disk refuses each write of it in turn: it says so, the memory agrees with the file, and it works later.
    #[test]
    fn a_sign_out_that_the_disk_stops_halfway_says_so_and_can_be_repeated() {
        const KEYS: [&str; 5] = [
            "access_token",
            "refresh_token",
            "soloist_key",
            "search_history",
            "flatpak_device_id",
        ];
        let mut refused = 0;
        for step in 0.. {
            let dir = crate::testing::Scratch::new();
            let (service, _) = service(&dir, &[]);
            let store = service.spotify.store.clone();
            store.update(&KEYS.map(|key| (key, json!("x")))).unwrap();
            let kept = |store: &Store| KEYS.map(|key| store.get(key));
            let file = || kept(&Store::new(&dir.path().join("settings")).unwrap());
            let sign_out = || crate::testing::block_local(service.disconnect());
            dk::fs::fault::fail_at_step(step, dk::fs::fault::ENOSPC);
            let answer = sign_out();
            let reached = dk::fs::fault::steps().len() > step;
            dk::fs::fault::clear();
            store.save_kept(); // "the player is off", which is written later
            assert_eq!(kept(&store), file(), "step {step}");
            if let Err(e) = answer {
                assert_eq!(e.message(), NOT_SAVED, "step {step}");
                refused += 1;
                sign_out().unwrap();
            }
            assert_eq!(file()[..3], [Value::Null, Value::Null, Value::Null]);
            if !reached {
                break;
            }
        }
        assert!(refused >= 4, "{refused}"); // the personal data, the account and both players
    }

    #[test]
    fn an_unconfirmed_local_command_is_not_repeated_through_spotify() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            pause(&service).await.unwrap();
            assert!(!shown_playing(&service));
            server.hang_up.set(true);
            let next = service.command(&Control::Next).await;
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
            let balance = async |value: i64| service.audio(Audio::Balance(value)).await;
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
    fn choosing_the_balance_does_not_make_the_music_louder() {
        for (music, other, balance, sounds) in [
            (55, 100, 27, (54, 1.0)),
            (0, 100, 0, (0, 1.0)),
            (100, 100, 50, (100, 1.0)),
            (100, 40, 80, (100, 0.4)),
            (99, 100, 49, (98, 1.0)),
            (55, 40, 27, (54, 1.0)), // one slider cannot lower both
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, _, pipewire) = balancing(&dir);
            let store = service.spotify.store.clone();
            let settings = [
                ("audio_mode", json!("separate")),
                ("audio_balance", json!(90)),
            ];
            store.update(&settings).unwrap();
            crate::testing::block_local(async {
                let choose = async || service.audio(Audio::Mode(Mode::Balance)).await.unwrap();
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                let local = service.player.soloist.local.borrow().clone().unwrap();
                let volume = |v: i64| json!({"type": "volume_changed", "volume": v});
                local.event(&volume(music));
                service
                    .mixer
                    .clone()
                    .unwrap()
                    .set_volume(other)
                    .await
                    .unwrap();
                choose().await;
                assert_eq!(
                    store.get("audio_balance"),
                    json!(balance),
                    "{music} {other}"
                );
                let sent = server.commands.borrow().last().unwrap()["volume"].clone();
                assert_eq!((sent, pipewire.gain(10)), (json!(sounds.0), sounds.1));
                // chosen again, the slider stays where it is
                local.event(&volume(10));
                choose().await;
                assert_eq!(store.get("audio_balance"), json!(balance));
            });
        }
    }

    #[test]
    fn a_start_stops_waiting_when_the_player_ended_for_good() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let soloist = &service.player.soloist;
            let waits = async || {
                service.start_auto_select();
                tokio::time::sleep(secs(0.1)).await;
                let waits = service.state().player.selecting;
                assert_eq!(service.state().player.selection_error, None);
                service.cancel_auto_select().await;
                waits
            };
            assert!(waits().await);
            *soloist.error.borrow_mut() = Some("The local player stopped.".into());
            assert!(!waits().await);
            // while it runs, or is about to again, the wait goes on
            *soloist.process.borrow_mut() = Some(crate::player::tests::process());
            assert!(waits().await);
            *soloist.process.borrow_mut() = None;
            let again = crate::soloist::SoloistClient::new(Box::new(|| None), Box::new(|| true));
            again.start();
            *soloist.local.borrow_mut() = Some(again.clone());
            assert!(waits().await);
            again.close().await;
        });
    }

    #[test]
    fn music_on_another_device_gives_the_game_its_volume_back() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(40).await.unwrap();
            let refused = service.audio(Audio::Balance(80)).await;
            assert_eq!(refused.unwrap_err().message(), BALANCE_HERE_ONLY);
            let phone = remote(&on_phone());
            let identity = service.identity();
            service.sync_balance(Some(&phone), identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 1.0);
            // once per change: what the user sets afterwards is left alone
            mixer.set_volume(70).await.unwrap();
            service.sync_balance(Some(&phone), identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.7);
        });
        assert!(fake.sent.borrow().is_empty()); // never the other device's volume
    }

    /// Spotify stops playing here and nowhere else starts: `end` closes the player that `start` made play here.
    fn the_game_is_loud_again_after(
        engine: Engine,
        start: impl AsyncFn(&Service, &Server),
        end: impl Fn(&Service),
    ) {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            service.player.set_engine(engine).await.unwrap();
            start(&service, &server).await;
            let nothing = || (204, Value::Null);
            let answers = [(200, json!({"id": "me"})), nothing(), nothing(), nothing()];
            fake.answers.borrow_mut().extend(answers);
            fake.gate.add_permits(4);

            // the balance is applied to the music here
            service.mixer.clone().unwrap().set_volume(40).await.unwrap();
            let here = Some((service.spotify.epoch(), true));
            service.balance_target.set(here);
            for _ in 0..5 {
                assert!(service.quick_snapshot().playback.unwrap().plays_here());
                tokio::time::sleep(secs(0.02)).await;
            }
            assert_eq!(pipewire.gain(10), 0.4);

            end(&service);
            for _ in 0..40 {
                service.quick_snapshot();
                tokio::time::sleep(secs(0.05)).await;
                if pipewire.gain(10) == 1.0 {
                    break;
                }
            }
            let state = service.quick_snapshot();
            assert!(state.playback.is_none());
            assert_eq!(pipewire.gain(10), 1.0);
            assert_eq!(state.audio.mixer.other_volume, 100);
        });
    }

    #[test]
    fn the_game_is_loud_again_when_soloist_is_gone() {
        the_game_is_loud_again_after(Engine::Soloist, play_here, |service| {
            *service.player.soloist.local.borrow_mut() = None;
        });
    }

    #[test]
    fn the_game_is_loud_again_when_the_spotify_app_is_closed() {
        use crate::flatpak::tests::{closed, plays};
        let start = async |service: &Service, _: &Server| plays(&service.player.flatpak);
        the_game_is_loud_again_after(Engine::Flatpak, start, |service| {
            closed(&service.player.flatpak);
        });
    }

    /// The player ended while Spotify does not answer, or after the account was signed out.
    #[test]
    fn the_game_is_loud_again_without_an_answer_from_spotify() {
        for signed_in in [true, false] {
            let dir = crate::testing::Scratch::new();
            let (service, fake, pipewire) = balancing(&dir);
            fake.gate.forget_permits(99);
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                service.mixer.clone().unwrap().set_volume(40).await.unwrap();
                let here = Some((service.spotify.epoch(), true));
                service.balance_target.set(here);
                let polls = async || {
                    for _ in 0..5 {
                        service.quick_snapshot();
                        tokio::time::sleep(secs(0.02)).await;
                    }
                };
                polls().await;
                if !signed_in {
                    let ended = [("refresh_token", Value::Null)];
                    service.spotify.store.update(&ended).unwrap();
                    polls().await;
                }
                assert_eq!(pipewire.gain(10), 0.4, "it still plays");
                *service.player.soloist.local.borrow_mut() = None;
                *service.player.soloist.process.borrow_mut() = None;
                polls().await;
                assert_eq!(pipewire.gain(10), 1.0, "signed in: {signed_in}");
            });
        }
    }

    #[test]
    fn the_game_is_loud_again_when_the_music_leaves_after_the_sign_in_ended() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(40).await.unwrap();
            let ended = [("refresh_token", Value::Null)];
            service.spotify.store.update(&ended).unwrap();
            let local = service.player.soloist.local.borrow().clone().unwrap();
            let gain = async || {
                for _ in 0..5 {
                    service.quick_snapshot();
                    tokio::time::sleep(secs(0.02)).await;
                }
                pipewire.gain(10)
            };
            assert_eq!(gain().await, 0.4, "it still plays");
            local.connected.set(false);
            assert_eq!(gain().await, 0.4, "not known while it reconnects");
            local.connected.set(true);
            local.event(&json!({"type": "device_changed", "is_active": false}));
            assert_eq!(gain().await, 1.0);
        });
    }

    #[test]
    fn a_late_connection_ends_the_message_that_it_is_still_connecting() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let soloist = &service.player.soloist;
            let says = |text: &str| {
                *service.auto_select_error.borrow_mut() = Some(text.into());
                service.quick_snapshot().player.selection_error
            };
            *soloist.process.borrow_mut() = Some(crate::player::tests::process());
            assert_eq!(says(STILL_CONNECTING).as_deref(), Some(STILL_CONNECTING));
            *soloist.process.borrow_mut() = None;
            let again = crate::soloist::SoloistClient::new(Box::new(|| None), Box::new(|| true));
            again.start();
            *soloist.local.borrow_mut() = Some(again.clone());
            assert!(says(STILL_CONNECTING).is_some(), "it reconnects");
            again.close().await;
            assert_eq!(says("Choose it again."), None, "it is off");
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            assert_eq!(says(STILL_CONNECTING), None);
            assert_eq!(says("Choose it again."), None);
            // connected, and the music is elsewhere: only the other reason still holds
            let local = service.player.soloist.local.borrow().clone().unwrap();
            local.event(&json!({"type": "device_changed", "is_active": false}));
            assert_eq!(says(STILL_CONNECTING), None);
            assert!(says("Choose it again.").is_some());
        });
    }

    /// The music plays on in Separate at the volume of the balance: the next start is not louder than that.
    #[test]
    fn a_volume_that_stays_when_separate_is_chosen_is_kept() {
        for (here, kept) in [(true, 20), (false, 80)] {
            let dir = crate::testing::Scratch::new();
            let (service, _, _) = balancing(&dir);
            let store = &service.spotify.store;
            store.update(&[("music_volume", json!(80))]).unwrap();
            crate::testing::block_local(async {
                let soloist = &service.player.soloist;
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                let local = soloist.local.borrow().clone().unwrap();
                service.audio(Audio::Balance(10)).await.unwrap();
                local.event(&json!({"type": "volume_changed", "volume": 20}));
                let left = json!({"type": "device_changed", "is_active": false});
                if !here {
                    local.event(&left);
                }
                let separate = Audio::Mode(Mode::Separate);
                service.audio(separate).await.unwrap();
                assert_eq!(store.get("music_volume"), json!(kept));
                // the music comes back at that volume, now in Separate
                local.event(&json!({"type": "device_changed", "is_active": true}));
                *soloist.process.borrow_mut() = None;
                soloist.stop(false).await.unwrap();
                assert_eq!(store.get("music_volume"), json!(20));
            });
        }
    }

    /// Spotify can say that nothing plays while the music moves to the handheld.
    #[test]
    fn nothing_playing_during_a_change_of_device_keeps_the_balance() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let mixer = service.mixer.clone().unwrap();
            mixer.set_volume(40).await.unwrap();
            let until = |seconds| Some((service.spotify.epoch(), "here".into(), mono() + seconds));
            *service.balance_transfer.borrow_mut() = until(30.0);
            let identity = service.identity();
            service.sync_balance(None, identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 0.4);
            *service.balance_transfer.borrow_mut() = until(0.0);
            service.sync_balance(None, identity).await.unwrap();
            assert_eq!(pipewire.gain(10), 1.0);
        });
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
            let transfer = |id: &str| Control::Transfer(id.into());
            let car = service.command(&transfer("car")).await;
            assert!(car.is_err() && fake.writes().is_empty());

            service.command(&transfer("tv")).await.unwrap();
            assert_eq!(code(&pause(&service).await.unwrap_err()), "pending");
            let task = service.device_selection_task.borrow_mut().take().unwrap();
            let ended = tokio::time::timeout(secs(10.0), task).await;
            ended.expect("the device was not confirmed").unwrap();
            let state = service.state();
            assert_eq!(state.playback.unwrap().device.unwrap().id, "tv");
            let selection = state.device_selection.unwrap();
            assert!(!selection.pending && selection.error.is_none());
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
        mixer.set_volume(40).await.unwrap();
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
            tokio::time::pause(); // the waits take no time: they are counted apart from the work
            let (start, waits) = (mono(), tokio::time::Instant::now());
            let took = || mono() - start + waits.elapsed().as_secs_f64();
            service.abandon().await;
            assert!((3.4..3.6).contains(&took()), "{}", took());
            assert_eq!(pipewire.gain(10), 1.0);
            // an update and an uninstall do it once more
            service.abandon().await;
            assert!(took() < 3.7, "{}", took());
        });
    }

    #[test]
    fn the_uninstall_tries_again_to_restore_the_other_apps() {
        let dir = crate::testing::Scratch::new();
        crate::testing::block_local(async {
            let (service, _, pipewire, _) = refreshing(&dir).await;
            *pipewire.fail.borrow_mut() = (0..100).collect();
            service.abandon().await;
            assert_eq!(pipewire.gain(10), 0.4);
            pipewire.fail.borrow_mut().clear();
            service.abandon().await;
            assert_eq!(pipewire.gain(10), 1.0);
        });
    }

    // ---- time, polls and devices for the tests below ---------------------------------------------------------

    /// `seconds` go by for everything that is kept until a time.
    fn pass(service: &Service, seconds: f64) {
        fn older<T: Clone + 'static>(cache: &Cache<T>, seconds: f64) {
            if let Some(kept) = cache.get(ONLY) {
                cache.keep(ONLY, kept.value, kept.until - seconds);
            }
        }
        older(&service.answers.profile, seconds);
        older(&service.answers.playback, seconds);
        older(&service.answers.devices, seconds);
        older(&service.answers.queue, seconds);
        for failure in service.quick_errors.borrow_mut().values_mut() {
            failure.until -= seconds;
        }
        if let Some(accepted) = service.accepted_playback.borrow_mut().as_mut() {
            accepted.until -= seconds;
        }
        if let Some(selection) = service.device_selection.borrow().as_ref() {
            selection.until.set(selection.until.get() - seconds);
        }
        if let Some(transfer) = service.balance_transfer.borrow_mut().as_mut() {
            transfer.2 -= seconds;
        }
        let earlier = |time: &Cell<Option<f64>>| time.set(time.get().map(|t| t - seconds));
        earlier(&service.quick_startup_until);
        earlier(&service.cloud_ready_at);
        let retry_at = service.balance_retry_at.get();
        service.balance_retry_at.set(retry_at - seconds);
    }

    /// The account is known for good: a poll asks only what plays.
    fn know_account(service: &Service) {
        let me = Profile {
            id: None,
            name: "Me".into(),
            image: None,
        };
        service.answers.profile.keep(ONLY, me, f64::INFINITY);
    }

    /// An open panel, until the reads it started are over.
    async fn poll(service: &Rc<Service>) -> State {
        for _ in 0..50 {
            service.quick_snapshot();
            tokio::task::yield_now().await;
        }
        service.quick_snapshot()
    }

    /// How often Spotify was asked what plays.
    fn reads(fake: &Fake) -> usize {
        let sent = fake.sent.borrow();
        let reads = sent.iter().filter(|s| s.starts_with("GET /me/player?"));
        reads.count()
    }

    /// `state` with these values, each at its JSON pointer.
    fn with(mut state: Value, changes: &[(&str, Value)]) -> Value {
        for (at, value) in changes {
            *state.pointer_mut(at).expect(at) = value.clone();
        }
        state
    }

    /// `on_phone`, but on the TV.
    fn on_tv() -> Value {
        with(on_phone(), &[("/device/id", json!("tv"))])
    }

    /// `GET /me/player` with the music of `play_here`: Spotify calls this handheld "abc".
    fn on_handheld() -> Value {
        let device = [
            ("/device/id", json!("abc")),
            ("/device/name", json!("SpotiDeck")),
        ];
        with(on_phone(), &device)
    }

    /// `GET /me/player/devices`.
    fn found() -> (u16, Value) {
        let device =
            |id: &str, name: &str| json!({"id": id, "name": name, "is_active": id == "phone"});
        let all = [
            device("phone", "Phone"),
            device("tv", "TV"),
            device("abc", "SpotiDeck"),
        ];
        (200, json!({ "devices": all }))
    }

    fn accepted() -> (u16, Value) {
        (204, Value::Null)
    }

    const OTHER_TRACK: &str = "spotify:track:ABCDEF0123456789abcdef";
    const ALBUM: &str = "spotify:album:0123456789abcdefABCDEF";

    async fn transfer(service: &Rc<Service>, id: &str) -> Result<(), Error> {
        service.command(&Control::Transfer(id.into())).await
    }

    /// The TV was chosen; Spotify has not confirmed it, or it waits for something to play.
    fn choose_tv(service: &Service, waiting: bool) {
        let device = remote(&on_tv()).device.unwrap();
        *service.device_selection.borrow_mut() = Some(Rc::new(Selection {
            device,
            pending: Cell::new(!waiting),
            error: RefCell::default(),
            epoch: service.spotify.epoch(),
            until: Cell::new(mono() + 20.0),
            waiting: Cell::new(waiting),
        }));
    }

    /// The wait for the chosen device ends.
    async fn selection_ends(service: &Service) {
        let task = service.device_selection_task.borrow_mut().take().unwrap();
        crate::player::tests::soon(task).await.unwrap();
    }

    fn shown_device(service: &Service) -> Option<String> {
        service.state().playback?.device.map(|device| device.id)
    }

    /// The names of the commands the local player got.
    fn commands(server: &Server) -> Vec<String> {
        let commands = server.commands.borrow();
        let names = commands
            .iter()
            .map(|c| c["command"].as_str().unwrap().into());
        names.collect()
    }

    fn local_event(service: &Service, event: &Value) {
        let local = service.player.soloist.local.borrow().clone().unwrap();
        local.event(event);
    }

    fn active(is_active: bool) -> Value {
        json!({"type": "device_changed", "is_active": is_active})
    }

    // ---- reads -----------------------------------------------------------------------------------------------

    #[test]
    fn spotify_is_asked_again_when_its_answer_is_old() {
        for (status, answer, seconds) in [
            (200, on_phone(), 10.0),
            (204, Value::Null, 10.0),
            (500, json!({}), 3.0),
            (403, json!({}), 15.0),
            (404, json!({}), 15.0),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[(status, answer), (200, on_tv())]);
            know_account(&service);
            crate::testing::block_local(async {
                let state = poll(&service).await;
                assert_eq!(state.playback_error.is_some(), status >= 400, "{status}");
                pass(&service, seconds - 1.0);
                poll(&service).await;
                assert_eq!(reads(&fake), 1, "{status}");
                pass(&service, 1.0);
                let state = poll(&service).await;
                assert_eq!(reads(&fake), 2, "{status}");
                assert_eq!(state.playback_error, None);
                assert_eq!(shown_device(&service).as_deref(), Some("tv"));
            });
        }
    }

    #[test]
    fn a_pause_that_spotify_asked_for_is_kept() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(200, on_phone())]);
        know_account(&service);
        crate::testing::block_local(async {
            // a command was refused with it: the panel says when it goes on, not that a read failed
            limited(&service.spotify, 5.0);
            let state = poll(&service).await;
            assert!(state.playback_pending && !state.refreshing);
            assert_eq!((state.playback_error, state.retry_after), (None, 5));
            // a read that was on its way waits only as long as it was told
            limited(&service.spotify, 0.9);
            let read = (Quick::Playback, service.identity());
            service.clone().quick_read(read.0, read.1).await;
            assert!(fake.sent.borrow().is_empty());
            limited(&service.spotify, 0.0);
            pass(&service, 1.0);
            assert!(poll(&service).await.playback.is_some());
        });
    }

    #[test]
    fn the_panel_knows_when_something_is_being_read() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, _) = balancing(&dir);
        know_account(&service);
        fake.gate.forget_permits(99);
        fake.answers.borrow_mut().push_back((200, on_phone()));
        *service.player.soloist.process.borrow_mut() = Some(crate::player::tests::process());
        crate::testing::block_local(async {
            let state = poll(&service).await;
            assert!(state.playback_pending && state.refreshing);
            fake.gate.add_permits(1);
            let state = poll(&service).await;
            assert!(!state.playback_pending && !state.refreshing);
            // signed out: nothing of the account is shown
            let ended = [("refresh_token", Value::Null)];
            service.spotify.store.update(&ended).unwrap();
            let state = service.state();
            assert!(state.playback.is_none() && state.profile.is_none());
        });
    }

    #[test]
    fn a_read_from_before_a_change_does_not_hide_a_later_error() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(200, on_phone())]);
        know_account(&service);
        fake.gate.forget_permits(99);
        crate::testing::block_local(async {
            poll(&service).await;
            service.invalidate_after(None);
            let failure = Failure {
                identity: service.identity(),
                error: spe("Failed."),
                until: mono() + 30.0,
            };
            let errors = &service.quick_errors;
            errors.borrow_mut().insert(Quick::Playback, failure);
            fake.gate.add_permits(1);
            let state = poll(&service).await;
            assert_eq!(state.playback_error.as_deref(), Some("Failed."));
            assert_eq!(reads(&fake), 1);
        });
    }

    /// Spotify learns of a player only some time after its start.
    #[test]
    fn nothing_playing_is_doubted_while_the_player_starts() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        let process = || Some(crate::player::tests::process());
        know_account(&service);
        fake.answers.borrow_mut().extend(vec![accepted(); 9]);
        crate::testing::block_local(async {
            let asked_after = async |seconds| {
                pass(&service, seconds);
                poll(&service).await;
                reads(&fake)
            };
            *service.player.soloist.process.borrow_mut() = process();
            assert_eq!(asked_after(0.0).await, 1);
            assert_eq!(service.state().retry_after, 2);
            assert_eq!(asked_after(1.0).await, 1);
            assert_eq!(asked_after(1.0).await, 2);
            // it ended: no need to hurry
            *service.player.soloist.process.borrow_mut() = None;
            assert_eq!(asked_after(2.0).await, 3);
            assert_eq!(asked_after(5.0).await, 3);
            *service.player.soloist.process.borrow_mut() = process();
            assert_eq!(asked_after(5.0).await, 4);
            // 20 seconds after the start the answer is believed like any other
            assert_eq!(asked_after(6.0).await, 5);
            assert_eq!(asked_after(9.0).await, 5);
            assert_eq!(asked_after(1.0).await, 6);
        });
    }

    #[test]
    fn spotify_is_asked_for_the_handhelds_id_until_it_is_known() {
        let dir = crate::testing::Scratch::new();
        let answers = [accepted(), (200, on_handheld())];
        let (service, fake) = service(&dir, &answers);
        know_account(&service);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            for (seconds, asked, id) in [
                (0.0, 0, crate::media::LOCAL_DEVICE),
                (1.0, 0, crate::media::LOCAL_DEVICE),
                (1.0, 1, crate::media::LOCAL_DEVICE),
                (2.0, 2, "abc"),
                (0.0, 2, "abc"),
                (9.0, 2, "abc"),
            ] {
                pass(&service, seconds);
                poll(&service).await;
                let shown = shown_device(&service);
                assert_eq!((reads(&fake), shown.as_deref()), (asked, Some(id)));
            }
        });
    }

    #[test]
    fn the_queue_is_read_from_spotify_and_kept_for_a_moment() {
        let dir = crate::testing::Scratch::new();
        let queue = |uri: &str| (200, json!({"queue": [{"type": "track", "uri": uri}]}));
        let (service, _) = service(&dir, &[queue(TRACK), queue(OTHER_TRACK)]);
        crate::testing::block_local(async {
            for (seconds, uri) in [(0.0, TRACK), (7.0, TRACK), (1.0, OTHER_TRACK)] {
                pass(&service, seconds);
                let queue = service.queue().await.unwrap();
                let uris: Vec<_> = queue.iter().map(|item| &*item.uri).collect();
                assert_eq!(uris, [uri]);
            }
        });
    }

    // ---- commands --------------------------------------------------------------------------------------------

    #[test]
    fn a_command_is_sent_and_shown_before_spotify_is_asked_again() {
        for (command, value, request, at, shown) in [
            (
                "volume",
                json!(40),
                "volume?device_id=phone&volume_percent=40",
                "/device/volume",
                json!(40),
            ),
            (
                "seek",
                json!(5000),
                "seek?device_id=phone&position_ms=5000",
                "/progress",
                json!(5000),
            ),
            (
                "pause",
                Value::Null,
                "pause?device_id=phone",
                "/playing",
                json!(false),
            ),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[accepted(), (200, on_phone())]);
            know_account(&service);
            crate::testing::block_local(async {
                show(&service, &on_phone());
                let control = control(command, value).unwrap();
                service.command(&control).await.unwrap();
                assert_eq!(fake.writes(), [format!("PUT /me/player/{request}")]);
                pass(&service, 9.0);
                let state = json!(poll(&service).await.playback);
                assert_eq!(state.pointer(at), Some(&shown), "{command}");
                assert_eq!(reads(&fake), 0, "{command}");
                pass(&service, 1.0);
                poll(&service).await;
                assert_eq!(reads(&fake), 1, "{command}");
            });
        }
    }

    #[test]
    fn an_item_is_kept_in_the_library_and_removed_from_it() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[accepted(), accepted()]);
        crate::testing::block_local(async {
            for command in ["save", "unsave"] {
                let control = control(command, json!(TRACK)).unwrap();
                service.command(&control).await.unwrap();
            }
        });
        let request =
            |method| format!("{method} /me/library?uris={}", crate::sp::quote_plus(TRACK));
        assert_eq!(fake.writes(), [request("PUT"), request("DELETE")]);
    }

    #[test]
    fn only_the_volume_belongs_to_the_balance() {
        for (mode, command, allowed) in [
            ("separate", "volume", true),
            ("separate", "next", true),
            ("balance", "volume", false),
            ("balance", "next", true),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[accepted()]);
            let store = &service.spotify.store;
            store.update(&[("audio_mode", json!(mode))]).unwrap();
            // the mode without a mixer: its own reason is shown
            assert!(service.state().audio.mixer.error.is_some());
            crate::testing::block_local(async {
                show(&service, &on_phone());
                let value = if command == "volume" {
                    json!(40)
                } else {
                    Value::Null
                };
                let done = service.command(&control(command, value).unwrap()).await;
                assert_eq!(done.is_ok(), allowed, "{mode} {command}");
                assert_eq!(fake.writes().len(), usize::from(allowed));
            });
        }
    }

    #[test]
    fn a_pause_is_believed_for_half_a_minute_also_after_another_command() {
        let dir = crate::testing::Scratch::new();
        let late = (200, on_phone()); // Spotify goes on telling of the time before the pause
        let answers = [accepted(), accepted(), late.clone(), late.clone(), late];
        let (service, fake) = service(&dir, &answers);
        know_account(&service);
        crate::testing::block_local(async {
            show(&service, &on_phone());
            pause(&service).await.unwrap();
            service.command(&Control::Volume(40.0)).await.unwrap();
            for (seconds, asked, playing, volume) in [
                (9.0, 0, false, 40),
                (1.0, 1, false, 40),
                (15.0, 2, false, 40),
                (4.0, 2, false, 40),
                (1.0, 3, true, 80),
            ] {
                pass(&service, seconds);
                let state = poll(&service).await.playback.unwrap();
                assert_eq!((reads(&fake), state.playing), (asked, playing));
                assert_eq!(state.device.unwrap().volume, Some(volume.into()));
            }
        });
    }

    #[test]
    fn an_old_pause_does_not_come_back_with_another_command() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[accepted(), accepted()]);
        crate::testing::block_local(async {
            show(&service, &on_phone());
            pause(&service).await.unwrap();
            pass(&service, 30.0);
            show(&service, &on_tv());
            service.command(&Control::Volume(40.0)).await.unwrap();
            assert_eq!(shown_device(&service).as_deref(), Some("tv"));
        });
    }

    #[test]
    fn after_a_pause_spotify_is_believed_when_it_knows_more() {
        let now = ("/timestamp", json!(now_ms() + 60_000));
        let paused = ("/is_playing", json!(false));
        for (what, changes, believed) in [
            ("before the pause", vec![], false),
            ("an earlier pause", vec![paused.clone()], false),
            ("this pause", vec![paused, now.clone()], true),
            ("still playing", vec![now], false),
            ("another device", vec![("/device/id", json!("tv"))], true),
            (
                "another track",
                vec![("/item/uri", json!(OTHER_TRACK))],
                true,
            ),
            (
                "no control",
                vec![("/device/is_restricted", json!(true))],
                true,
            ),
        ] {
            let mut answer = with(on_phone(), &[("/progress_ms", json!(77000))]);
            answer["device"]["is_restricted"] = json!(false);
            let answer = with(answer, &changes);
            let dir = crate::testing::Scratch::new();
            let (service, _) = service(&dir, &[accepted(), (200, answer.clone())]);
            crate::testing::block_local(async {
                show(&service, &on_phone());
                let before = service.generation.get();
                pause(&service).await.unwrap();
                // whatever it says, an answer from before the pause knows nothing of it
                let old = service.reconcile_playback(Some(remote(&answer)), before);
                assert_ne!(old.unwrap().progress, 77000.into(), "{what}");
                let read = service.clone().load_playback().await.unwrap().unwrap();
                assert_eq!(read.progress == 77000.into(), believed, "{what}");
            });
        }
    }

    #[test]
    fn a_pause_here_is_shown_until_the_player_tells_more() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            pause(&service).await.unwrap();
            assert!(!shown_playing(&service));
            // resumed on a phone
            let playing = json!({"type": "playback_changed", "status": "playing"});
            local_event(&service, &playing);
            assert!(shown_playing(&service));
        });
    }

    /// Soloist cannot play from a place in an album: Spotify does it, on this handheld and no other device.
    #[test]
    fn what_the_player_cannot_do_is_asked_of_spotify_for_this_handheld() {
        let play = control("play", json!({"uri": TRACK, "contextUri": ALBUM})).unwrap();
        let sent = format!(
            r#"PUT /me/player/play?device_id=abc {{"context_uri":"{ALBUM}","offset":{{"uri":"{TRACK}"}}}}"#
        );
        for (known, answers, played) in [
            (true, vec![accepted()], true),
            (false, vec![(200, on_handheld()), accepted()], true),
            (false, vec![(200, on_phone())], false),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &answers);
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                if known {
                    show(&service, &on_handheld());
                }
                let done = service.command(&play).await;
                let refused = done.as_ref().map_err(code).err();
                assert_eq!(refused, (!played).then_some("no_device"));
                assert_eq!(fake.writes(), vec![sent.clone(); usize::from(played)]);
                assert_eq!(fake.sent.borrow().len(), answers.len());
                assert!(server.commands.borrow().is_empty());

                // what the player may have done is not repeated, although Spotify could
                show(&service, &on_handheld());
                assert_eq!(shown_device(&service).as_deref(), Some("abc"));
                server.hang_up.set(true);
                let next = service.command(&Control::Next).await;
                assert_eq!(code(&next.unwrap_err()), "local_uncertain");
                assert_eq!(fake.sent.borrow().len(), answers.len());
            });
        }
    }

    /// Spotify may name another release of the recording that plays here, with an address of its own.
    #[test]
    fn a_track_with_two_addresses_still_tells_which_device_this_handheld_is() {
        let play = control("play", json!({"uri": TRACK, "contextUri": ALBUM})).unwrap();
        let titled = |title: &str| {
            let artist = |name: &str| {
                json!({"entity": {"entity_type": "artist",
                                  "decorations": {"identity": {"name": name}}}})
            };
            json!({"type": "playback_state", "is_active": true, "status": "playing",
                   "item": {"uri": TRACK, "entity_type": "track", "decorations": {
                       "identity": {"name": title}, "creators": [artist("One"), artist("Two")]}}})
        };
        let song = |title: &str, artists: [&str; 2]| {
            let artists = artists.map(|name| json!({ "name": name }));
            json!({"type": "track", "uri": OTHER_TRACK, "name": title, "artists": artists})
        };
        let episode = json!({"type": "episode", "uri": "spotify:episode:ABCDEF0123456789abcdef",
                             "name": "Song", "show": {"name": "One, Two"}});
        for (what, title, item, played) in [
            ("the same", "Song", song("Song", ["One", "Two"]), true),
            (
                "another title",
                "Song",
                song("Other", ["One", "Two"]),
                false,
            ),
            (
                "another artist",
                "Song",
                song("Song", ["One", "Three"]),
                false,
            ),
            ("no title", "", song("", ["One", "Two"]), false),
            ("an episode", "Song", episode, false),
        ] {
            let dir = crate::testing::Scratch::new();
            let answer = with(on_handheld(), &[("/item", item)]);
            let (service, fake) = service(&dir, &[(200, answer), accepted()]);
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                local_event(&service, &titled(title));
                let done = service.command(&play).await;
                let refused = done.as_ref().map_err(code).err();
                assert_eq!(refused, (!played).then_some("no_device"), "{what}");
                let writes = fake.writes();
                assert_eq!(writes.len(), usize::from(played), "{what}");
                let here = "PUT /me/player/play?device_id=abc ";
                assert!(writes.iter().all(|sent| sent.starts_with(here)), "{what}");
            });
        }
    }

    // ---- choosing a device -----------------------------------------------------------------------------------

    #[test]
    fn the_devices_show_this_handheld_and_where_the_music_is() {
        let listed = |devices: &[Device]| -> Vec<(String, bool)> {
            devices.iter().map(|d| (d.id.clone(), d.active)).collect()
        };
        let of = |list: &[(&str, bool)]| -> Vec<(String, bool)> {
            list.iter()
                .map(|(id, active)| ((*id).into(), *active))
                .collect()
        };
        const HERE: &str = crate::media::LOCAL_DEVICE;
        let own = "0123456789abcdef0123456789abcdef01234567";
        let phone = |id: &str| json!({"id": id, "name": "A device", "is_active": false});
        let list = |ids: &[&str]| {
            let devices: Vec<_> = ids.iter().map(|id| phone(id)).collect();
            (200, json!({ "devices": devices }))
        };
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(500, json!({})), (500, json!({}))]);
        crate::testing::block_local(async {
            service.devices().await.unwrap_err();
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            // it can be chosen also while Spotify does not answer
            let devices = service.devices().await.unwrap();
            assert_eq!(listed(&devices), of(&[(HERE, true)]));

            let again = async |answer| {
                fake.answers.borrow_mut().push_back(answer);
                pass(&service, 3.0);
                listed(&service.devices().await.unwrap())
            };
            let both = of(&[(HERE, true), ("phone", false)]);
            assert_eq!(again(list(&["phone"])).await, both);
            local_event(&service, &active(false));
            let both = of(&[(HERE, false), ("phone", false)]);
            assert_eq!(again(list(&["phone"])).await, both);
            // Spotify lists it itself, under the ID that the player saved
            local_event(&service, &active(true));
            let session = dir.path().join("player/session");
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join(".device_id"), own).unwrap();
            let both = of(&[("phone", false), (own, true)]);
            assert_eq!(again(list(&["phone", own])).await, both);
            // the device just chosen, which Spotify's list does not show as active yet
            choose_tv(&service, false);
            let selection = service.device_selection.borrow().clone().unwrap();
            selection.pending.set(false);
            let all = of(&[("phone", false), ("tv", true), (own, false)]);
            assert_eq!(again(list(&["phone", "tv", own])).await, all);
        });
    }

    #[test]
    fn an_address_that_is_no_device_is_not_even_looked_for() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        crate::testing::block_local(async {
            for id in ["", "../phone", "a b"] {
                transfer(&service, id).await.unwrap_err();
            }
        });
        assert!(fake.sent.borrow().is_empty());
    }

    #[test]
    fn a_device_waits_for_music_only_when_there_is_none() {
        for (track, playing, waits) in [
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            let mut before = with(on_phone(), &[("/is_playing", json!(playing))]);
            if !track {
                before["item"] = Value::Null;
            }
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[found(), accepted()]);
            fake.gate.forget_permits(97);
            crate::testing::block_local(async {
                show(&service, &before);
                transfer(&service, "tv").await.unwrap();
                let chosen = service.state().device_selection.unwrap();
                let what = format!("track {track}, playing {playing}");
                assert_eq!(chosen.waiting_for_track, waits, "{what}");
                assert_eq!(chosen.pending, !waits, "{what}");
            });
        }
    }

    #[test]
    fn a_device_chosen_in_silence_gets_what_is_played_next() {
        let dir = crate::testing::Scratch::new();
        let answers = [found(), accepted(), accepted(), accepted(), (200, on_tv())];
        let (service, fake) = service(&dir, &answers);
        know_account(&service);
        crate::testing::block_local(async {
            let mut silence = with(on_phone(), &[("/is_playing", json!(false))]);
            silence["item"] = Value::Null;
            show(&service, &silence);
            transfer(&service, "tv").await.unwrap();
            // for as long as nothing plays, also when Spotify says so
            for (seconds, asked) in [(0.0, 0), (30.0, 1)] {
                pass(&service, seconds);
                let state = poll(&service).await;
                assert_eq!(reads(&fake), asked);
                assert!(state.device_selection.unwrap().waiting_for_track);
                assert_eq!(shown_device(&service).as_deref(), Some("tv"));
            }
            service.command(&Control::Resume).await.unwrap();
            let play = "PUT /me/player/play?device_id=tv";
            assert_eq!(fake.writes().last().map(String::as_str), Some(play));
            assert!(service.selection_pending());
            selection_ends(&service).await;
            assert!(shown_playing(&service) && !service.selection_pending());
            // confirmed once: the next command does not start it again
            fake.answers.borrow_mut().push_back(accepted());
            service.command(&Control::Resume).await.unwrap();
            assert!(!service.selection_pending());
        });
    }

    #[test]
    fn music_that_starts_elsewhere_ends_the_wait_of_a_chosen_device() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[(200, on_phone())]);
        know_account(&service);
        crate::testing::block_local(async {
            choose_tv(&service, true);
            let state = poll(&service).await;
            assert!(state.device_selection.is_none());
            assert_eq!(shown_device(&service).as_deref(), Some("phone"));
        });
    }

    #[test]
    fn a_chosen_device_is_pending_until_confirmed_and_then_shown_for_a_moment() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(200, on_phone()), (200, on_tv())]);
        know_account(&service);
        crate::testing::block_local(async {
            choose_tv(&service, false);
            pass(&service, 30.0);
            assert!(poll(&service).await.device_selection.unwrap().pending);
            assert!(fake.sent.borrow().is_empty()); // the choice does its own reads
            let read = async || service.clone().load_playback().await.unwrap();
            assert!(read().await.is_none() && service.selection_pending());
            assert_eq!(read().await.unwrap().device_id(), Some("tv"));
            let shown = || service.state().device_selection.map(|s| s.pending);
            pass(&service, 14.0);
            assert_eq!(shown(), Some(false));
            pass(&service, 1.0);
            assert_eq!(shown(), None);
        });
    }

    #[test]
    fn an_answer_from_before_the_choice_does_not_confirm_it() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[(200, on_tv())]);
        fake.gate.forget_permits(99);
        crate::testing::block_local(async {
            let read = tokio::task::spawn_local(service.clone().load_playback());
            fake.asked.notified().await;
            choose_tv(&service, false);
            service.invalidate();
            fake.gate.add_permits(1);
            assert!(read.await.unwrap().unwrap().is_none());
            assert!(service.selection_pending());
        });
    }

    #[test]
    fn a_device_that_spotify_never_confirms_is_given_up_after_20_seconds() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[found(), accepted()]);
        fake.gate.forget_permits(97);
        crate::testing::block_local(async {
            tokio::time::pause();
            transfer(&service, "tv").await.unwrap();
            let start = tokio::time::Instant::now();
            selection_ends(&service).await;
            let waited = start.elapsed().as_secs_f64();
            assert!((19.0..20.1).contains(&waited), "{waited}");
            let shown = || service.state().device_selection.map(|s| s.error.is_some());
            assert_eq!(shown(), Some(true));
            pass(&service, 29.0);
            assert_eq!(shown(), Some(true));
            pass(&service, 1.0);
            assert_eq!(shown(), None);
        });
    }

    #[test]
    fn a_failed_read_ends_the_wait_for_a_device_only_when_more_reads_do_not_help() {
        for (failure, confirmed) in [
            (vec![(500, json!({}))], true),
            (vec![(404, json!({}))], true),
            (vec![(403, json!({}))], false),
            (vec![(PANIC, Value::Null), rotated()], false),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[found(), accepted()]);
            crate::testing::block_local(async {
                tokio::time::pause();
                limited(&service.spotify, -1.0); // a pause that Spotify asked for is over
                transfer(&service, "tv").await.unwrap();
                let status = failure[0].0;
                if status == PANIC {
                    // in the refresh of the sign-in
                    let old = [("expires_at", json!(0))];
                    service.spotify.store.update(&old).unwrap();
                }
                fake.answers.borrow_mut().extend(failure);
                fake.answers.borrow_mut().push_back((200, on_tv()));
                selection_ends(&service).await;
                let chosen = service.state().device_selection.unwrap();
                assert!(!chosen.pending);
                assert_eq!(chosen.error.is_none(), confirmed, "{status}");
            });
        }
    }

    #[test]
    fn a_choice_of_the_account_before_changes_nothing_in_the_new_one() {
        for during_read in [true, false] {
            let dir = crate::testing::Scratch::new();
            let answers = [found(), accepted(), (200, on_phone())];
            let (service, fake) = service(&dir, &answers);
            fake.gate.forget_permits(if during_read { 97 } else { 96 });
            crate::testing::block_local(async {
                tokio::time::pause();
                transfer(&service, "tv").await.unwrap();
                tokio::time::sleep(secs(0.1)).await;
                assert_eq!(reads(&fake), 1);
                service.spotify.close().await; // the account changes
                service.catalog_identity();
                show(&service, &on_phone());
                fake.gate.add_permits(9);
                selection_ends(&service).await;
                assert_eq!(reads(&fake), 1);
                assert_eq!(shown_device(&service).as_deref(), Some("phone"));
            });
        }
    }

    #[test]
    fn choosing_this_handheld_starts_no_music_and_applies_the_balance() {
        let own = "0123456789abcdef0123456789abcdef01234567";
        for id in [crate::media::LOCAL_DEVICE, own] {
            let dir = crate::testing::Scratch::new();
            let (service, fake, pipewire) = balancing(&dir);
            let balance = [("audio_balance", json!(80))];
            service.spotify.store.update(&balance).unwrap();
            if id == own {
                let session = dir.path().join("player/session");
                std::fs::create_dir_all(&session).unwrap();
                std::fs::write(session.join(".device_id"), own).unwrap();
            }
            fake.answers.borrow_mut().push_back(found());
            crate::testing::block_local(async {
                let server = Server::start(false).await;
                play_here(&service, &server).await;
                // not any more when the plugin is unloaded while it looks for the device
                fake.gate.forget_permits(99);
                let unload = async {
                    fake.asked.notified().await;
                    service.closed.set(true);
                    fake.gate.add_permits(1);
                };
                let (refused, ()) = tokio::join!(transfer(&service, id), unload);
                refused.unwrap_err();
                assert!(server.commands.borrow().is_empty());
                service.closed.set(false);

                transfer(&service, id).await.unwrap();
                assert_eq!(shown_device(&service).as_deref(), Some(id));
                assert!(!service.selection_pending());
                crate::player::tests::until("the balance", || pipewire.gain(10) == 0.4).await;
                assert_eq!(commands(&server), ["activate", "set_volume"]);
            });
            assert!(fake.writes().is_empty());
        }
    }

    /// The handheld was chosen by the ID that only Spotify knew: from then on its own state is shown again.
    #[test]
    fn the_player_is_shown_again_when_spotify_names_it_as_the_chosen_device() {
        let is = |at: &'static str, value: Value| vec![(at, value)];
        for (what, changes, here) in [
            ("it", vec![], true),
            ("another track", is("/item/uri", json!(OTHER_TRACK)), false),
            ("another ID", is("/device/id", json!("tv")), false),
            ("not active", is("/device/is_active", json!(false)), false),
            ("another name", is("/device/name", json!("TV")), false),
            ("another account", vec![], false),
        ] {
            let dir = crate::testing::Scratch::new();
            let (service, fake) = service(&dir, &[found(), accepted()]);
            fake.gate.forget_permits(97);
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                transfer(&service, "abc").await.unwrap();
                service.cancel_device_selection().await;
                assert_eq!(shown_device(&service), None, "{what}");
                let devices = service.devices();
                fake.answers.borrow_mut().push_back(found());
                fake.gate.add_permits(1);
                let devices = devices.await.unwrap();
                assert!(!devices.iter().any(|d| d.id != "phone" && d.active));
                if what == "another account" {
                    service.spotify.close().await;
                }
                let answer = with(on_handheld(), &changes);
                // not by what was known before
                let known = service.local_playback(Some(&remote(&answer)), false);
                assert!(known.is_none(), "{what}");
                fake.answers.borrow_mut().push_back((200, answer));
                fake.gate.add_permits(1);
                let read = service.clone().load_playback().await.unwrap();
                assert_eq!(read.unwrap().plays_here(), here, "{what}");
            });
        }
    }

    #[test]
    fn music_that_comes_back_from_another_device_is_shown() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[found(), accepted()]);
        fake.gate.forget_permits(97);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            transfer(&service, "tv").await.unwrap();
            service.cancel_device_selection().await;
            assert_eq!(shown_device(&service), None);
            local_event(&service, &active(false));
            assert_eq!(shown_device(&service), None);
            local_event(&service, &active(true)); // chosen on a phone
            assert!(service.state().playback.unwrap().plays_here());
        });
    }

    #[test]
    fn a_stop_ends_the_choice_of_a_device() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            choose_tv(&service, false);
            service.player_action(PlayerAction::Stop).await.unwrap();
            assert!(service.state().device_selection.is_none());
        });
    }

    // ---- the balance -----------------------------------------------------------------------------------------

    #[test]
    fn a_change_of_device_leaves_the_game_quiet_for_half_a_minute_at_most() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        fake.answers.borrow_mut().extend([found(), accepted()]);
        fake.gate.forget_permits(97);
        crate::testing::block_local(async {
            service.mixer.clone().unwrap().set_volume(40).await.unwrap();
            transfer(&service, "abc").await.unwrap();
            // Spotify names the old device for a while
            for (seconds, gain) in [(0.0, 0.4), (29.0, 0.4), (1.0, 1.0)] {
                pass(&service, seconds);
                let (phone, identity) = (remote(&on_phone()), service.identity());
                service.sync_balance(Some(&phone), identity).await.unwrap();
                assert_eq!(pipewire.gain(10), gain, "{seconds}");
            }
        });
    }

    #[test]
    fn a_device_that_waits_for_music_does_not_change_the_game() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        know_account(&service);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            local_event(&service, &active(false));
            service.mixer.clone().unwrap().set_volume(40).await.unwrap();
            choose_tv(&service, true);
            service.keep_playback(service.waiting_playback(), 10.0);
            poll(&service).await;
            assert_eq!(pipewire.gain(10), 0.4);
        });
    }

    #[test]
    fn the_game_waits_for_the_start_that_moves_the_music_here() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        know_account(&service);
        crate::testing::block_local(async {
            service.mixer.clone().unwrap().set_volume(40).await.unwrap();
            show(&service, &on_phone());
            service.start_auto_select();
            poll(&service).await;
            assert_eq!(pipewire.gain(10), 0.4);
            service.cancel_auto_select().await;
            poll(&service).await;
            assert_eq!(pipewire.gain(10), 1.0);
        });
    }

    #[test]
    fn a_read_that_finds_the_music_elsewhere_releases_the_game() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        fake.answers.borrow_mut().push_back((200, on_phone()));
        crate::testing::block_local(async {
            service.mixer.clone().unwrap().set_volume(40).await.unwrap();
            service.clone().read_playback().await.unwrap();
            crate::player::tests::until("a release", || pipewire.gain(10) == 1.0).await;
        });
    }

    #[test]
    fn a_balance_that_waited_too_long_changes_nothing() {
        for what in ["another state", "Separate", "already applied"] {
            let dir = crate::testing::Scratch::new();
            let (service, _, pipewire) = balancing(&dir);
            crate::testing::block_local(async {
                let mixer = service.mixer.clone().unwrap();
                mixer.set_volume(40).await.unwrap();
                let (phone, identity) = (remote(&on_phone()), service.identity());
                let held = service.audio_lock.lock().await;
                let change = async {
                    tokio::task::yield_now().await;
                    match what {
                        "another state" => service.invalidate(),
                        "Separate" => {
                            let separate = [("audio_mode", json!("separate"))];
                            service.spotify.store.update(&separate).unwrap();
                        }
                        _ => {
                            let key = service.balance_key(Some(&phone));
                            service.balance_target.set(Some(key));
                        }
                    }
                    drop(held);
                };
                let sync = service.sync_balance(Some(&phone), identity);
                tokio::join!(sync, change).0.unwrap();
                assert_eq!(pipewire.gain(10), 0.4, "{what}");
            });
        }
    }

    #[test]
    fn a_balance_that_failed_says_so_and_is_tried_again_after_ten_seconds() {
        let dir = crate::testing::Scratch::new();
        let (service, fake, pipewire) = balancing(&dir);
        know_account(&service);
        fake.gate.forget_permits(99);
        let balance = [("audio_balance", json!(80))];
        service.spotify.store.update(&balance).unwrap();
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            server.refuse.set("set_volume");
            let polls = async |seconds| {
                pass(&service, seconds);
                for _ in 0..10 {
                    service.quick_snapshot();
                    tokio::time::sleep(secs(0.02)).await;
                }
                service.state().audio.mixer.error
            };
            assert!(polls(0.0).await.unwrap().contains("rejected"));
            assert!(polls(9.0).await.is_some());
            assert_eq!(commands(&server), ["set_volume"]);
            server.refuse.set("");
            polls(1.0).await;
            crate::player::tests::until("the balance", || pipewire.gain(10) == 0.4).await;
            assert_eq!(polls(0.0).await, None);
        });
    }

    #[test]
    fn a_balance_that_cannot_be_undone_says_so() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            service.audio(Audio::Balance(80)).await.unwrap();
            *pipewire.fail.borrow_mut() = (0..100).collect();
            let refused = service.audio(Audio::Balance(20)).await.unwrap_err();
            assert!(refused.message().contains("could not be restored"));
        });
    }

    #[test]
    fn a_volume_that_cannot_be_given_back_is_not_changed() {
        let dir = crate::testing::Scratch::new();
        let (service, _, pipewire) = balancing(&dir);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            local_event(&service, &json!({"type": "volume_changed", "volume": 150}));
            let refused = service.audio(Audio::Balance(80)).await;
            assert_eq!(code(&refused.unwrap_err()), "audio");
            assert!(server.commands.borrow().is_empty());
            assert_eq!(pipewire.writes.get(), 0);
        });
    }

    #[test]
    fn the_balance_does_not_hide_where_the_music_went() {
        let dir = crate::testing::Scratch::new();
        let (service, _, _) = balancing(&dir);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            show(&service, &on_phone());
            service.audio(Audio::Balance(80)).await.unwrap();
            local_event(&service, &active(false));
            assert_eq!(shown_device(&service).as_deref(), Some("phone"));
        });
    }

    // ---- after the start of the player -----------------------------------------------------------------------

    #[test]
    fn a_started_player_becomes_the_device_without_music_and_then_gets_the_balance() {
        for refused in [false, true] {
            let dir = crate::testing::Scratch::new();
            let (service, fake, pipewire) = balancing(&dir);
            let balance = [("audio_balance", json!(80))];
            service.spotify.store.update(&balance).unwrap();
            crate::testing::block_local(async {
                let server = Server::start(false).await;
                play_here(&service, &server).await;
                server.refuse.set(if refused { "pause" } else { "" });
                let start = mono();
                service.start_auto_select();
                let asked = || !server.commands.borrow().is_empty();
                crate::player::tests::until("the activation", asked).await;
                let waited = mono() - start;
                assert!(waited >= AUTO_SELECT_SETTLE, "{waited}");
                let ended = || !service.state().player.selecting;
                crate::player::tests::until("the end", ended).await;
                if refused {
                    // the music plays on: the reason is shown, and nothing else is changed
                    tokio::time::sleep(secs(0.1)).await;
                    assert!(service.state().player.selection_error.is_some());
                    assert_eq!(pipewire.gain(10), 1.0);
                    assert_eq!(commands(&server), ["activate", "pause"]);
                } else {
                    let balanced = || pipewire.gain(10) == 0.4;
                    crate::player::tests::until("the balance", balanced).await;
                    assert_eq!(service.state().player.selection_error, None);
                    assert_eq!(commands(&server), ["activate", "pause", "set_volume"]);
                }
            });
            assert!(fake.sent.borrow().is_empty());
        }
    }

    /// Soloist can be active for a moment while it loads its saved session.
    #[test]
    fn a_start_does_not_trust_a_device_that_is_active_for_a_moment() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            let paused = json!({"type": "playback_changed", "status": "paused"});
            local_event(&service, &paused);
            service.start_auto_select();
            tokio::time::sleep(secs(0.1)).await;
            assert!(service.state().player.selecting);
            local_event(&service, &active(false));
            let asked = || commands(&server) == ["activate", "pause"];
            crate::player::tests::until("the activation", asked).await;
        });
    }

    #[test]
    fn a_start_leaves_music_that_plays_here_alone() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(true).await;
            play_here(&service, &server).await;
            service.start_auto_select();
            tokio::time::sleep(secs(0.1)).await;
            assert!(!service.state().player.selecting);
            assert!(server.commands.borrow().is_empty());
        });
    }

    #[test]
    fn a_device_that_became_active_meanwhile_is_not_paused_again() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        crate::testing::block_local(async {
            let server = Server::start(false).await;
            play_here(&service, &server).await;
            let held = service.command_lock.lock().await;
            service.start_auto_select();
            tokio::time::sleep(secs(1.4)).await; // it waits for the command before it
            let paused = json!({"type": "playback_changed", "status": "paused"});
            local_event(&service, &paused);
            local_event(&service, &active(true));
            drop(held);
            let ended = || !service.state().player.selecting;
            crate::player::tests::until("the end", ended).await;
            assert!(server.commands.borrow().is_empty());
        });
    }

    /// The desktop app runs, known to Spotify as "desk", while the music is on a phone.
    fn desktop(service: &Service) -> JoinHandle<()> {
        let flatpak = service.player.flatpak.clone();
        tokio::task::spawn_local(async move {
            loop {
                crate::flatpak::tests::plays(&flatpak);
                flatpak.observe_remote(Some(&remote(&on_phone())));
                tokio::time::sleep(secs(0.2)).await;
            }
        })
    }

    /// The desktop app is the local player, and linked.
    fn linked(dir: &crate::testing::Scratch, spotify: Rc<Spotify>) -> Rc<Service> {
        let store = spotify.store.clone();
        let desk = [
            ("player_engine", json!("flatpak")),
            ("flatpak_device_id", json!("desk")),
        ];
        store.update(&desk).unwrap();
        let player = Player::new(store, &dir.path().join("player"));
        Service::new(spotify, player, None, String::new())
    }

    /// `service` for `desktop`, on a clock that skips the waits.
    fn with_desktop(
        answers: &[(u16, Value)],
        token: bool,
        test: impl AsyncFnOnce(&Rc<Service>, &Fake),
    ) {
        let dir = crate::testing::Scratch::new();
        let (spotify, fake) = match token {
            true => online(dir.path(), answers),
            false => signed_in(dir.path(), 0, answers),
        };
        let service = linked(&dir, spotify);
        crate::testing::block_local(async {
            tokio::time::pause();
            let app = desktop(&service);
            tokio::task::yield_now().await;
            service.start_auto_select();
            test(&service, &fake).await;
            app.abort();
        });
    }

    const TO_DESK: &str = r#"PUT /me/player {"device_ids":["desk"],"play":false}"#;

    /// The start is over; its reason when it failed.
    async fn start_ends(service: &Service) -> Option<String> {
        let ended = || !service.state().player.selecting;
        crate::player::tests::until("the end", ended).await;
        service.state().player.selection_error
    }

    #[test]
    fn a_player_that_spotify_does_not_know_yet_is_chosen_again_with_growing_pauses() {
        let unknown = vec![(404, json!({})); 9];
        with_desktop(&unknown, true, async |service, fake| {
            let times = RefCell::new(vec![]);
            let asked = async {
                loop {
                    fake.asked.notified().await;
                    times.borrow_mut().push(tokio::time::Instant::now());
                }
            };
            let error = tokio::select! {
                error = start_ends(service) => error,
                () = asked => None,
            };
            let pause = |pair: &[tokio::time::Instant]| (pair[1] - pair[0]).as_secs_f64();
            let pauses: Vec<f64> = times.borrow().windows(2).map(pause).collect();
            for (pause, wanted) in pauses.iter().zip(AUTO_SELECT_RETRIES) {
                assert!((pause - wanted).abs() < 0.1, "{pauses:?}");
            }
            assert!(error.unwrap().contains("still registering"));
            assert_eq!(fake.writes(), [TO_DESK; 6]);
        });
    }

    #[test]
    fn a_player_that_does_not_stay_active_is_chosen_twice_at_most() {
        let taken = vec![accepted(); 9];
        with_desktop(&taken, true, async |service, fake| {
            let error = start_ends(service).await;
            assert!(error.unwrap().contains("did not stay active"));
            assert_eq!(fake.writes(), [TO_DESK; 2]);
        });
    }

    #[test]
    fn a_bug_during_the_start_is_not_shown_as_it_is() {
        with_desktop(&[(PANIC, Value::Null)], false, async |service, fake| {
            fake.gate.add_permits(1);
            let error = start_ends(service).await;
            assert!(error.unwrap().contains("Stop the player in Settings"));
        });
    }

    #[test]
    fn a_stop_during_the_start_takes_no_music_afterwards() {
        with_desktop(&[rotated(), accepted()], false, async |service, fake| {
            fake.asked.notified().await; // for a new access token
            service.player_action(PlayerAction::Stop).await.unwrap();
            fake.gate.add_permits(9);
            tokio::time::sleep(secs(5.0)).await;
            assert_eq!(on_token(service), json!("a1"));
        });
        fn on_token(service: &Service) -> Value {
            assert_eq!(service.spotify.store.get("refresh_token"), json!("new"));
            let fake = crate::spotify::tests::FAKE
                .with_borrow(Clone::clone)
                .unwrap();
            assert!(fake.writes().is_empty());
            service.spotify.store.get("access_token")
        }
    }

    #[test]
    fn a_start_waits_two_minutes_for_the_sign_in() {
        with_desktop(&[], true, async |service, fake| {
            let ended = [("refresh_token", Value::Null)];
            service.spotify.store.update(&ended).unwrap();
            let clock = crate::sp::tests::Clock;
            for seconds in [0.0, 2.0, 113.0] {
                clock.pass(seconds, seconds);
                tokio::time::sleep(secs(1.0)).await;
                let player = service.state().player;
                assert_eq!((player.selecting, player.selection_error), (true, None));
            }
            clock.pass(6.0, 6.0);
            assert_eq!(start_ends(service).await.as_deref(), Some(STILL_CONNECTING));
            assert!(fake.sent.borrow().is_empty());
        });
    }

    /// The app stays at its sign-in window until the user closes it, before or after the start gave up.
    #[test]
    fn a_closed_app_leaves_no_message_of_its_start() {
        for gave_up in [false, true] {
            let dir = crate::testing::Scratch::new();
            let service = linked(&dir, online(dir.path(), &[]).0);
            let flatpak = &service.player.flatpak;
            crate::testing::block_local(async {
                tokio::time::pause();
                let clock = crate::sp::tests::Clock;
                let shown = async || {
                    tokio::time::sleep(secs(1.0)).await;
                    let player = service.quick_snapshot().player;
                    (player.selecting, player.selection_error)
                };
                service.start_auto_select();
                assert_eq!(shown().await, (true, None), "it opens");
                crate::flatpak::tests::opened(flatpak);
                assert_eq!(shown().await, (true, None), "it is open");
                if gave_up {
                    clock.pass(120.0, 120.0);
                    assert_eq!(shown().await, (false, Some(STILL_CONNECTING.into())));
                }
                crate::flatpak::tests::closed(flatpak);
                assert_eq!(shown().await, (false, None), "closed, {gave_up}");
            });
        }
    }

    #[test]
    fn an_app_that_never_opened_is_to_be_started_again() {
        let dir = crate::testing::Scratch::new();
        let service = linked(&dir, online(dir.path(), &[]).0);
        crate::testing::block_local(async {
            tokio::time::pause();
            service.start_auto_select();
            tokio::time::sleep(secs(1.0)).await;
            let clock = crate::sp::tests::Clock;
            clock.pass(120.0, 120.0);
            assert_eq!(start_ends(&service).await.as_deref(), Some(NOT_OPENED));
            let says = || service.quick_snapshot().player.selection_error;
            assert_eq!(says().as_deref(), Some(NOT_OPENED));
            crate::flatpak::tests::opened(&service.player.flatpak);
            assert_eq!(says(), None);
        });
    }

    #[test]
    fn a_start_asks_spotify_nothing_before_the_player_is_connected() {
        let dir = crate::testing::Scratch::new();
        let (service, fake) = service(&dir, &[]);
        crate::testing::block_local(async {
            service.start_auto_select();
            tokio::time::sleep(secs(0.1)).await;
            assert!(service.state().player.selecting);
        });
        assert!(fake.sent.borrow().is_empty());
    }

    /// Only an answer of Spotify just now proves that the network works and the player itself is stuck.
    #[test]
    fn a_player_stuck_at_its_sign_in_is_restarted_when_spotify_answers() {
        for cancelled in [false, true] {
            let dir = crate::testing::Scratch::new();
            let (service, _) = service(&dir, &[accepted()]);
            know_account(&service);
            crate::testing::block_local(async {
                let server = Server::start(true).await;
                play_here(&service, &server).await;
                let soloist = &service.player.soloist;
                let lock = crate::player::tests::signed_out(soloist);
                tokio::time::pause();
                service.cloud_ready_at.set(Some(mono() - 31.0));
                service.start_auto_select();
                tokio::time::sleep(secs(2.0)).await;
                assert!(soloist.running());

                let held = lock.lock().await;
                service.clone().load_playback().await.unwrap();
                tokio::time::sleep(secs(1.0)).await;
                if cancelled {
                    service.cancel_auto_select().await;
                }
                drop(held);
                tokio::time::sleep(secs(1.0)).await;
                assert_eq!(soloist.local.borrow().is_some(), cancelled);
            });
        }
    }

    // ---- account, updates and the end ------------------------------------------------------------------------

    #[test]
    fn a_cancelled_sign_in_and_phone_page_are_closed() {
        let dir = crate::testing::Scratch::new();
        let (service, _) = service(&dir, &[]);
        let port = &crate::spotify::tests::SIGN_IN_PORT;
        let _port = port.lock().unwrap_or_else(|e| e.into_inner());
        crate::testing::block_local(async {
            let id = "0123456789abcdef0123456789abcdef";
            assert!(service.connect(id).await.is_ok());
            assert!(service.state().connecting);
            service.cancel_connect().await;
            assert!(!service.state().connecting);
            if service.paste_start().await.is_ok() {
                // on a private network
                assert!(service.state().pasting.is_some());
                service.paste_cancel();
                assert!(service.state().pasting.is_none());
            }
        });
    }

    /// The download itself cannot start here: the player's folder is a file.
    #[test]
    fn an_update_stops_a_running_player_first() {
        for (engine, runs) in [
            (Engine::Soloist, true),
            (Engine::Soloist, false),
            (Engine::Flatpak, false),
        ] {
            let dir = crate::testing::Scratch::new();
            std::fs::write(dir.path().join("player"), "").unwrap();
            let (service, _, pipewire) = balancing(&dir);
            crate::testing::block_local(async {
                service.player.set_engine(engine).await.unwrap();
                service.mixer.clone().unwrap().set_volume(40).await.unwrap();
                tokio::time::pause();
                if runs {
                    let process = Some(crate::player::tests::process());
                    *service.player.soloist.process.borrow_mut() = process;
                }
                let refused = service.player_action(PlayerAction::Update).await;
                let refused = refused.unwrap_err();
                let discover = refused.message().contains("Discover in Desktop mode");
                assert_eq!(discover, engine == Engine::Flatpak);
                // the stop gives the game its volume back
                assert_eq!(pipewire.gain(10), if runs { 1.0 } else { 0.4 });
                assert!(!service.player.soloist.running());
            });
        }
    }

    #[test]
    fn the_end_leaves_no_read_no_start_and_no_quiet_game() {
        for unload in [true, false] {
            let dir = crate::testing::Scratch::new();
            let (service, fake, pipewire) = balancing(&dir);
            fake.gate.forget_permits(99);
            crate::testing::block_local(async {
                service.mixer.clone().unwrap().set_volume(40).await.unwrap();
                let this = service.clone();
                let read = tokio::task::spawn_local(async move { this.devices().await });
                fake.asked.notified().await;
                match unload {
                    true => service.abandon().await,
                    false => service.close().await,
                }
                assert_eq!(pipewire.gain(10), 1.0);
                // Spotify never answers, and nobody waits for it
                let read = tokio::time::timeout(secs(5.0), read).await;
                assert!(read.expect("it still waits").unwrap().is_err());
                service.start_auto_select();
                assert!(!service.state().player.selecting);
            });
        }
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
                let act = async |action: PlayerAction| {
                    dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
                    let done = service.player_action(action).await;
                    dk::fs::fault::clear();
                    done.unwrap_or_else(|e| panic!("{engine}: {e:?}"));
                };
                act(PlayerAction::Start).await;
                assert!(service.auto_select_task.borrow().is_some(), "{engine}");
                assert_eq!(store.get("player_enabled"), json!(true), "{engine}");
                assert_eq!(saved(), Value::Null, "{engine}");
                store.save_kept();
                assert_eq!(saved(), json!(true), "{engine}");

                let mixer = service.mixer.clone().unwrap();
                mixer.set_volume(40).await.unwrap();
                *service.player.soloist.error.borrow_mut() = Some("old".into());
                act(PlayerAction::Stop).await;
                assert_eq!(pipewire.gain(10), 1.0, "{engine}");
                assert!(!service.player.soloist.running(), "{engine}");
                if engine == "soloist" {
                    assert_eq!(*service.player.soloist.error.borrow(), None);
                }
                assert_eq!(store.get("player_enabled"), json!(false), "{engine}");
                assert_eq!(saved(), json!(true), "{engine}");
                store.save_kept();
                assert_eq!(saved(), json!(false), "{engine}");
            });
        }
    }
}
