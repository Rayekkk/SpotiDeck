// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The local Soloist player: download and install, its key given on stdin, the child that dies
//! with the plugin, recovery after a crash, and its WebSocket client.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use dk::net::{Cancel, NetError, Options, Redirects};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::calls::Control;
use crate::media::{Item, LocalState};
use crate::router::{Build, Engine, Status};
use crate::soloist::{Command, Event, SoloistClient, commands};
use crate::sp::{mono, sp, today};
use crate::store::{Store, create_private};

const DOWNLOAD_HOSTS: &[&str] = &["soloist-builds.spotifycdn.com"];
const DOWNLOAD_LIMIT: usize = 200 * 1024 * 1024;
/// The whole download: 200 MB at about 250 kB/s.
const DOWNLOAD_SECONDS: u64 = 900;
/// Soloist's time to exit after SIGTERM on the unload, then SIGKILL.
const STOP_SECONDS: f64 = 1.0;
/// A Soloist build stops working 90 days after its build date (exit code 10).
const BUILD_DAYS: i64 = 90;
/// The panel asks for an update this many days before.
const WARN_DAYS: i64 = 14;
const RECOVERY_DELAYS: [f64; 3] = [1.0, 3.0, 10.0];
const LOGIN_GRACE: f64 = 15.0;
const LOGIN_RESTART_LIMIT: u32 = 2;
const SELECTION_READY_TIMEOUT: f64 = 8.0;

/// The download for this processor (`std::env::consts::ARCH`).
fn download_url(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("https://soloist-builds.spotifycdn.com/soloist_release_x86_64.tar.gz"),
        "aarch64" => Some("https://soloist-builds.spotifycdn.com/soloist_release_arm64.tar.gz"),
        _ => None,
    }
}

/// The build date in `soloist --version` output: its first ISO date, else a Unix timestamp in seconds; None when
/// it has neither (a day number).
pub fn build_date(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let value = |from: usize, to: usize| text[from..to].parse::<i64>().ok();
    for i in 0..b.len() {
        if i > 0 && digit(i - 1) {
            continue;
        }
        // (?<!\d)(20\d\d)-(\d\d)-(\d\d)
        if b[i..].starts_with(b"20")
            && digit(i + 2)
            && digit(i + 3)
            && b.get(i + 4) == Some(&b'-')
            && digit(i + 5)
            && digit(i + 6)
            && b.get(i + 7) == Some(&b'-')
            && digit(i + 8)
            && digit(i + 9)
        {
            let (y, m, d) = (
                value(i, i + 4)?,
                value(i + 5, i + 7)?,
                value(i + 8, i + 10)?,
            );
            let day = dk::time::days(y, m, d);
            return (dk::time::civil(day) == (y, m, d)).then_some(day); // None for a day no month has
        }
    }
    for i in 0..b.len() {
        // (?<!\d)(1[6-9]\d{8})(?!\d)
        if (i > 0 && digit(i - 1)) || b[i] != b'1' || !(b'6'..=b'9').contains(b.get(i + 1)?) {
            continue;
        }
        if (2..10).all(|k| digit(i + k)) && !digit(i + 10) {
            return Some(value(i, i + 10)?.div_euclid(86400));
        }
    }
    None
}

fn not_saved() -> Error {
    sp(
        "Could not save the player on this handheld. Check free space and retry.",
        "player",
    )
}

/// Only Spotify's download host, never a redirect; the unload cancels it.
fn download_options(cancel: &Cancel) -> Options<'static> {
    Options {
        redirects: Redirects::Never,
        deadline: Duration::from_secs(DOWNLOAD_SECONDS),
        cancel: Some(cancel.clone()),
        limit: DOWNLOAD_LIMIT,
        ..Options::hosts(DOWNLOAD_HOSTS)
    }
}

fn download_error(e: &NetError) -> Error {
    if e.kind == dk::net::TOO_LARGE {
        return sp("The player download exceeded the size limit.", "player");
    }
    if e.message.starts_with(dk::net::NOT_SAVED) {
        return not_saved();
    }
    if dk::net::is_certificate_error(e) {
        return sp(
            "Could not verify Spotify's secure download. Check your handheld's date and system certificates.",
            "player",
        );
    }
    sp(
        "Could not download the player from Spotify. Check your connection and retry.",
        "player",
    )
}

/// Atomic beside the destination: a failed or killed install keeps the previous player.
fn save_player(archive: &mut std::fs::File, binary: &Path) -> Result<(), Error> {
    let mut write = |output: &mut std::fs::File| extract_binary(archive, output);
    let options = dk::fs::WriteOptions {
        mode: Some(0o700),
        ..Default::default()
    };
    match dk::fs::write_atomic(binary, dk::fs::Content::Writer(&mut write), &options) {
        Ok(_) => Ok(()),
        Err(e) if e.is_refusal() => Err(e),
        Err(_) => Err(not_saved()),
    }
}

/// Write only a regular ELF executable named `soloist` from the archive into `output`; never archive paths or links.
pub fn extract_binary(
    archive: &mut std::fs::File,
    output: &mut std::fs::File,
) -> Result<(), Error> {
    use std::io::{Read, Seek, Write};
    let invalid = || {
        sp(
            "The player download did not contain a valid executable.",
            "player",
        )
    };
    let failed = || {
        sp(
            "Could not download the player from Spotify. Check your connection and retry.",
            "player",
        )
    };
    let mut found = None;
    {
        archive.rewind().map_err(|_| failed())?;
        let mut bundle = tar::Archive::new(flate2::read::GzDecoder::new(&mut *archive));
        for (index, entry) in bundle.entries().map_err(|_| failed())?.enumerate() {
            let entry = entry.map_err(|_| failed())?;
            let path = entry.path().map_err(|_| failed())?.into_owned();
            if path.file_name().is_some_and(|n| n == "soloist") {
                if found.is_some() {
                    return Err(invalid());
                }
                let regular = matches!(
                    entry.header().entry_type(),
                    tar::EntryType::Regular
                        | tar::EntryType::Continuous
                        | tar::EntryType::GNUSparse
                );
                found = Some((index, regular, entry.size()));
            }
        }
    }
    let Some((wanted, regular, size)) = found else {
        return Err(invalid());
    };
    if !regular || !(16..=150 * 1024 * 1024).contains(&size) {
        return Err(invalid());
    }
    archive.rewind().map_err(|_| failed())?;
    let mut bundle = tar::Archive::new(flate2::read::GzDecoder::new(&mut *archive));
    let mut entries = bundle.entries().map_err(|_| failed())?;
    let mut source = entries
        .nth(wanted)
        .ok_or_else(failed)?
        .map_err(|_| failed())?;
    let mut magic = [0u8; 4];
    source.read_exact(&mut magic).map_err(|_| failed())?;
    if &magic != b"\x7fELF" {
        return Err(sp(
            "The player download is not a Linux executable.",
            "player",
        ));
    }
    output.write_all(&magic)?;
    // only the system's own errors (a full disk) have a number; a damaged archive has none
    std::io::copy(&mut source, output).map_err(|e| match e.raw_os_error() {
        Some(_) => e.into(),
        None => failed(),
    })?;
    Ok(())
}

/// A started Soloist: its pid, and its exit status once a reaper has seen it.
pub struct Proc {
    pub pid: u32,
    returncode: Cell<Option<i32>>,
    exited: Event,
}

impl Proc {
    pub fn returncode(&self) -> Option<i32> {
        self.returncode.get()
    }

    /// Wait at most `timeout`: the exit status, or None when it still runs.
    pub async fn wait(&self, timeout: f64) -> Option<i32> {
        if self.returncode.get().is_none() {
            let _ = tokio::time::timeout(
                Duration::from_secs_f64(timeout.max(0.0)),
                self.exited.wait(),
            )
            .await;
        }
        self.returncode.get()
    }

    pub fn signal(&self, kill: bool) {
        #[cfg(unix)]
        if self.returncode.get().is_none() {
            use nix::sys::signal::Signal;
            // the child is not reaped before its status is stored, so its pid cannot be reused meanwhile
            let signal = if kill {
                Signal::SIGKILL
            } else {
                Signal::SIGTERM
            };
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.pid as i32), signal);
        }
        #[cfg(not(unix))]
        let _ = kill;
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return -signal;
    }
    status.code().unwrap_or(-1)
}

pub struct Soloist {
    store: Rc<Store>,
    directory: PathBuf,
    binary: PathBuf,
    pub process: RefCell<Option<Rc<Proc>>>,
    pub error: RefCell<Option<String>>,
    lock: Rc<Mutex<()>>,
    local_control_lock: Mutex<()>,
    monitor: RefCell<Option<JoinHandle<()>>>,
    pub local: RefCell<Option<Rc<SoloistClient>>>,
    stderr_task: RefCell<Option<JoinHandle<()>>>,
    recovery: RefCell<Option<JoinHandle<()>>>,
    recovering: Cell<bool>,
    /// Not saved yet.
    chosen_volume: Cell<Option<i64>>,
    wanted: Cell<bool>,
    generation: Cell<u64>,
    attempts: Cell<usize>,
    fatal: Cell<bool>,
    started_at: Cell<f64>,
    login_attempts: Cell<u32>,
    abandoned: Cancel,
    /// The installed build's last valid day, read once per install and plugin start.
    valid_until: Cell<Option<i64>>,
    /// The player exited with code 10.
    build_expired: Cell<bool>,
    pub supported: bool,
}

impl Soloist {
    pub fn new(store: Rc<Store>, directory: &Path) -> Rc<Self> {
        Rc::new(Self {
            store,
            directory: directory.to_owned(),
            binary: directory.join("player").join("soloist"),
            process: RefCell::new(None),
            error: RefCell::new(None),
            lock: Rc::new(Mutex::new(())),
            local_control_lock: Mutex::new(()),
            monitor: RefCell::new(None),
            local: RefCell::new(None),
            stderr_task: RefCell::new(None),
            recovery: RefCell::new(None),
            recovering: Cell::new(false),
            chosen_volume: Cell::new(None),
            wanted: Cell::new(false),
            generation: Cell::new(0),
            attempts: Cell::new(0),
            fatal: Cell::new(false),
            started_at: Cell::new(0.0),
            login_attempts: Cell::new(0),
            abandoned: Cancel::new(),
            valid_until: Cell::new(None),
            build_expired: Cell::new(false),
            supported: cfg!(target_os = "linux") && download_url(std::env::consts::ARCH).is_some(),
        })
    }

    fn installed(&self) -> bool {
        self.binary.is_file() && !self.binary.is_symlink()
    }

    pub fn running(&self) -> bool {
        self.process
            .borrow()
            .as_ref()
            .is_some_and(|p| p.returncode().is_none())
    }

    pub fn status(&self) -> Status {
        let today = today();
        let until = self.valid_until.get();
        let expired = self.build_expired.get() || until.is_some_and(|u| today > u);
        let local = self.local.borrow().clone();
        let connected = local.as_ref().is_some_and(|l| l.connected.get());
        let reconnecting = |l: &Rc<SoloistClient>| l.task_running() == Some(true) && !connected;
        Status {
            engine: Engine::Soloist,
            supported: self.supported,
            installed: self.installed(),
            build: Some(Build {
                build_valid_until: until.map(crate::sp::iso_date),
                build_expired: expired,
                build_expiring: expired || until.is_some_and(|u| u - today <= WARN_DAYS),
            }),
            has_key: self.key().is_some(),
            paired: self.store.get("soloist_paired") == json!(true),
            linked: None,
            running: self.running(),
            ws_connected: connected,
            ready: connected && local.as_ref().is_some_and(|l| l.logged_in.get()),
            active: self.local_active(),
            recovering: self.recovering.get() || local.as_ref().is_some_and(reconnecting),
            error: self.error.borrow().clone(),
        }
    }

    fn key(&self) -> Option<String> {
        self.store.text("soloist_key")
    }

    pub fn local_active(&self) -> bool {
        let local = self.local.borrow();
        local
            .as_ref()
            .is_some_and(|l| l.connected.get() && l.logged_in.get() && l.active.get())
            && self.running()
    }

    pub fn local_snapshot(&self) -> Option<LocalState> {
        let local = self.local.borrow().clone()?;
        match self.running() {
            true => local.snapshot(),
            false => None,
        }
    }

    pub fn local_queue(&self) -> Option<Vec<Item>> {
        if !self.local_active() {
            return None;
        }
        let local = self.local.borrow().clone()?;
        local.queue.borrow().clone()
    }

    fn recovery_pending(&self) -> bool {
        self.recovering.get()
            || self
                .recovery
                .borrow()
                .as_ref()
                .is_some_and(|r| !r.is_finished())
            || (self.wanted.get()
                && self
                    .monitor
                    .borrow()
                    .as_ref()
                    .is_some_and(|m| !m.is_finished()))
    }

    pub async fn local_command(&self, control: &Control) -> Result<(), Error> {
        let commands = commands(control)?;
        let _control = self.local_control_lock.lock().await;
        let local = self.local.borrow().clone();
        let Some(local) = local.filter(|_| self.local_active()) else {
            return Err(sp(
                "The local player is not the active playback device.",
                "local_unavailable",
            ));
        };
        for command in commands {
            local.request(command.clone(), None).await?;
            if let Command::Seek { position_ms } = command {
                local.accept_seek(position_ms);
            }
            if let Command::SetVolume { volume } = command {
                local.volume.set(Some(volume));
                self.choose_volume(volume);
                self.keep_volume();
            }
        }
        Ok(())
    }

    /// A volume of Separate is the user's choice, wherever it was set; the one of Balance is not.
    fn choose_volume(&self, volume: i64) {
        if self.store.get("audio_mode") != json!("balance") {
            self.chosen_volume.set(Some(volume));
        }
    }

    /// Saves the last chosen volume, with which this player starts next time.
    fn keep_volume(&self) {
        if let Some(volume) = self.chosen_volume.take().map(|volume| json!(volume))
            && volume != self.store.get("music_volume")
        {
            self.store.keep(&[("music_volume", volume)]);
        }
    }

    /// Separate was chosen: the volume the music has here stays, and is a volume of Separate from now on.
    pub fn adopt_volume(&self) {
        let local = self.local.borrow().clone();
        if let Some(local) = local.filter(|_| self.local_active())
            && let Some(volume) = local.volume.get()
        {
            self.choose_volume(volume);
            self.keep_volume();
        }
    }

    fn follow_volume(self: &Rc<Self>, local: &SoloistClient) {
        let this = Rc::downgrade(self);
        *local.on_volume.borrow_mut() = Some(Box::new(move |volume| {
            if let Some(player) = this.upgrade() {
                player.choose_volume(volume);
            }
        }));
    }

    /// Takes the client of a player that ends.
    fn retire_local(&self) -> Option<Rc<SoloistClient>> {
        self.keep_volume();
        self.local.borrow_mut().take()
    }

    /// Select this owned Soloist receiver without sending play.
    pub async fn activate_local(self: &Rc<Self>, allowed: &dyn Fn() -> bool) -> Result<(), Error> {
        let _control = self.local_control_lock.lock().await;
        if !allowed() {
            return Err(sp(
                "Local device selection was cancelled.",
                "local_cancelled",
            ));
        }
        // Reloads or a short disconnection need no trip to Settings; an explicit Stop is respected, play never sent.
        if self.store.get("player_enabled") == json!(true) {
            self.start(false).await?;
        }
        let local = self.local.borrow().clone();
        let process = self.process.borrow().clone();
        let generation = self.generation.get();
        let current = || {
            let same_local = match (&local, self.local.borrow().as_ref()) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            let same_process = match (&process, self.process.borrow().as_ref()) {
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                _ => false,
            };
            same_local
                && same_process
                && process.as_ref().is_some_and(|p| p.returncode().is_none())
                && generation == self.generation.get()
                && allowed()
        };
        let deadline = mono() + SELECTION_READY_TIMEOUT;
        while let Some(l) = &local {
            if !(current() && (!l.connected.get() || !l.logged_in.get()) && mono() < deadline) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        match &local {
            Some(l) if current() && l.connected.get() && l.logged_in.get() => {
                l.activate(&current).await
            }
            _ => Err(sp(
                "The local player is not ready for device selection.",
                "local_unavailable",
            )),
        }
    }

    pub fn owned_device_id(&self) -> Option<String> {
        let value = runtime_text(&self.directory.join("session").join(".device_id"))?;
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        let uuid = {
            let parts: Vec<&str> = value.split('-').collect();
            parts.len() == 5 && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| hex(p, *n))
        };
        (hex(&value, 40) || uuid).then_some(value)
    }

    /// Retry a stuck, previously paired start only after the caller proved the network works. A failed restart is
    /// returned.
    pub async fn recover_login(
        self: &Rc<Self>,
        allowed: Rc<dyn Fn() -> bool>,
    ) -> Result<bool, Error> {
        let this = self.clone();
        let cancelled = Rc::new(Cell::new(false));
        let flag = cancelled.clone();
        // In a task of its own: a caller that goes away still leaves no orphan behind.
        let transition = tokio::task::spawn_local(async move {
            let lock = this.lock.clone();
            let _lock = lock.lock().await;
            let local = this.local.borrow().clone();
            if !this.wanted.get()
                || !this.running()
                || local
                    .as_ref()
                    .is_none_or(|l| !l.connected.get() || l.logged_in.get())
                || this.fatal.get()
                || this.store.get("soloist_paired") != json!(true)
                || this.login_attempts.get() >= LOGIN_RESTART_LIMIT
                || mono() - this.started_at.get() < LOGIN_GRACE
                || !allowed()
            {
                return Ok(false);
            }
            this.login_attempts.set(this.login_attempts.get() + 1);
            this.stop_locked(false).await?;
            if flag.get() || !allowed() {
                return Ok(false);
            }
            this.wanted.set(true);
            let restarted = this.launch(this.generation.get()).await;
            if flag.get() {
                let _ = this.stop_locked(false).await; // the caller went away: own nothing it started
                return Ok(false);
            }
            restarted.map(|()| true)
        });
        let guard = Flag(cancelled);
        let result = transition.await.unwrap_or(Ok(false));
        drop(guard);
        result
    }

    async fn read_build(&self) -> Option<i64> {
        let env = dk::process::session_env(&[]);
        let done = dk::process::run(
            &[self.binary.as_os_str(), "--version".as_ref()],
            Duration::from_secs(5),
            dk::process::Options {
                env: Some(env),
                ..Default::default()
            },
        )
        .await
        .ok()?;
        if done.returncode == 10 {
            self.build_expired.set(true);
        }
        let built = match done.returncode {
            0 => build_date(&format!("{} {}", done.stdout_text(), done.stderr_text())),
            _ => None,
        };
        built.map(|day| day + BUILD_DAYS)
    }

    /// Give Soloist its key on stdin (`setup-api-key`), so the key is never in its argv, which `ps` shows.
    async fn save_key_to(&self, state: &Path) -> bool {
        let key = self.key().unwrap_or_default();
        let env = dk::process::session_env(&[]);
        let done = dk::process::run(
            &[
                self.binary.as_os_str(),
                "setup-api-key".as_ref(),
                "--data-dir".as_ref(),
                state.as_os_str(),
            ],
            Duration::from_secs(10),
            dk::process::Options {
                env: Some(env),
                input: Some(key.into_bytes()),
                ..Default::default()
            },
        )
        .await;
        done.is_ok_and(|d| d.returncode == 0)
    }

    pub async fn initialize(&self) {
        if self.supported && self.installed() {
            self.valid_until.set(self.read_build().await);
        }
    }

    pub async fn install(&self) -> Result<(), Error> {
        if !self.supported {
            return Err(sp(
                "The local player requires Linux x86_64 or AArch64.",
                "player",
            ));
        }
        {
            let _lock = self.lock.lock().await;
            self.refuse_update_while_running()?;
        }
        // Outside the lock: Stop and the unload never wait for a slow download, and the unload cancels it.
        let mut archive = self.download().await?;
        {
            let _lock = self.lock.lock().await;
            self.refuse_update_while_running()?;
            let binary = self.binary.clone();
            dk::blocking(move || save_player(&mut archive, &binary)).await?;
        }
        *self.error.borrow_mut() = None;
        self.build_expired.set(false);
        self.valid_until.set(self.read_build().await);
        Ok(())
    }

    fn refuse_update_while_running(&self) -> Result<(), Error> {
        if self.running() || self.recovery_pending() {
            return Err(sp("Stop the local player before updating it.", "player"));
        }
        Ok(())
    }

    async fn download(&self) -> Result<std::fs::File, Error> {
        let folder = self.binary.parent().expect("a file in a folder").to_owned();
        let _ = create_private(&folder); // a failure surfaces on use
        let options = download_options(&self.abandoned);
        let url = download_url(std::env::consts::ARCH).expect("supported");
        dk::net::spool(url, &folder, None, &options, None)
            .await
            .map_err(|e| download_error(&e))
    }

    pub async fn save_key(&self, key: &str) -> Result<(), Error> {
        let odd = |c: char| c.is_whitespace() || c.is_control();
        if !(8..=4096).contains(&key.chars().count()) || key.chars().any(odd) {
            return Err(sp("Paste a valid personal Spotify Soloist key.", "player"));
        }
        let _lock = self.lock.lock().await;
        if self.running() || self.recovery_pending() {
            return Err(sp("Stop the player before changing its key.", "player"));
        }
        let key = [("soloist_key", json!(key))];
        self.store.update(&key).map_err(crate::store::not_saved)?;
        *self.error.borrow_mut() = None; // it asks to check the key that was replaced
        Ok(())
    }

    pub async fn start(self: &Rc<Self>, persist: bool) -> Result<(), Error> {
        let _lock = self.lock.lock().await;
        if !self.supported {
            return Err(sp(
                "The local player requires a supported Linux handheld.",
                "player",
            ));
        }
        #[cfg(unix)]
        if nix::unistd::geteuid().is_root() {
            return Err(sp(
                "The audio player must run as the desktop user. Install this plugin without the root flag.",
                "player",
            ));
        }
        if self.running() {
            let local = self.local.borrow().clone();
            if let Some(local) = local
                && local.task_running() == Some(false)
            {
                local.closed.set(false);
                local.start();
            }
            return Ok(());
        }
        if !self.installed() || self.key().is_none() {
            return Err(sp(
                "Install the player and save your Soloist key first.",
                "player",
            ));
        }
        self.wanted.set(true);
        self.generation.set(self.generation.get() + 1);
        self.attempts.set(0);
        self.cancel_recovery().await;
        *self.error.borrow_mut() = None;
        self.launch(self.generation.get()).await?;
        if persist {
            self.store.keep(&[("player_enabled", json!(true))]);
        }
        Ok(())
    }

    fn session_directory(&self, name: &str) -> Result<PathBuf, Error> {
        let path = self.directory.join(name);
        let _ = create_private(&path); // a failure surfaces on use
        let unsafe_dir = || sp("The player data directory is unsafe.", "player");
        if path.is_symlink()
            || dk::fs::realpath(&path).parent() != Some(&dk::fs::realpath(&self.directory))
        {
            return Err(unsafe_dir());
        }
        let metadata = std::fs::metadata(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if metadata.uid() != nix::unistd::geteuid().as_raw() {
                return Err(sp(
                    "The player data directory belongs to another user.",
                    "player",
                ));
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(not(unix))]
        let _ = metadata;
        Ok(path)
    }

    fn endpoint(&self, process: &Rc<Proc>, generation: u64) -> Option<u16> {
        let current = self
            .process
            .borrow()
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(p, process));
        if generation != self.generation.get() || !current || process.returncode().is_some() {
            return None;
        }
        let state = self.directory.join("session");
        let address = runtime_text(&state.join("ws.addr"));
        let port = runtime_text(&state.join("ws.port"))?;
        if address.as_deref() != Some("127.0.0.1")
            || port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        // A PID file, when this Soloist build writes one, must name our child.
        let pid_path = state.join("soloist.pid");
        if pid_path.exists() || pid_path.is_symlink() {
            let pid = runtime_text(&pid_path);
            if pid != Some(process.pid.to_string()) {
                return None;
            }
        }
        let value: u64 = port.parse().ok()?;
        u16::try_from(value).ok().filter(|v| *v >= 1)
    }

    async fn launch(self: &Rc<Self>, generation: u64) -> Result<(), Error> {
        // A manual Start can win the race with the previous child's exit watcher: retire it first.
        if let Some(local) = self.retire_local() {
            local.close().await;
        }
        let tasks: Vec<JoinHandle<()>> = [
            self.monitor.borrow_mut().take(),
            self.stderr_task.borrow_mut().take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        let state = self.session_directory("session")?;
        let cache = self.session_directory("cache")?;
        // A killed loader can leave Soloist holding the session lock: retire that verified orphan first.
        crate::owner::retire_orphan(
            &self.binary,
            &state,
            runtime_text(&state.join("soloist.pid")).as_deref(),
        )
        .await?;
        // Old discovery files must never attach us to a previous child.
        for name in ["ws.addr", "ws.port"] {
            let path = state.join(name);
            if path.is_symlink() {
                return Err(sp("The player endpoint file is unsafe.", "player"));
            }
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        self.fatal.set(false);
        let percent = |value: Value| value.as_i64().filter(|v| (0..=100).contains(v));
        let initial_volume = match self.store.get("audio_mode") == json!("balance") {
            true => {
                percent(self.store.get_or("audio_balance", json!(50))).map(|b| (2 * b).min(100))
            }
            false => percent(self.store.get("music_volume")),
        }
        .unwrap_or(50);
        // An older build without setup-api-key still gets the key as an argument.
        let key: Vec<String> = match self.save_key_to(&state).await {
            true => vec![],
            false => vec!["--api-key".into(), self.key().unwrap_or_default()],
        };
        let env = dk::process::session_env(&[]);
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(["--device-name", "SpotiDeck"])
            .args(&key)
            .arg("--data-dir")
            .arg(&state)
            .arg("--cache-dir")
            .arg(&cache)
            .args(["--cache-size", "256", "--initial-volume"])
            .arg(initial_volume.to_string())
            .args(["--ws", "127.0.0.1:0"])
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        // Soloist gets SIGTERM when the plugin dies, even when the loader kills it.
        dk::sys::die_with_plugin(&mut command);
        if self.abandoned.is_cancelled() {
            // the unload ended the player while this launch awaited: it must not own a new one
            return Err(sp("The local player was closed.", "player"));
        }
        let mut child = command.spawn().map_err(|_| {
            sp(
                "Could not start the player. Update it and check your Linux audio session.",
                "player",
            )
        })?;
        let process = Rc::new(Proc {
            pid: child.id().unwrap_or(0),
            returncode: Cell::new(None),
            exited: Event::default(),
        });
        let stderr = child.stderr.take();
        let reaped = process.clone();
        tokio::task::spawn_local(async move {
            let code = child.wait().await.map(exit_code).unwrap_or(-1);
            reaped.returncode.set(Some(code));
            reaped.exited.set();
        });
        *self.process.borrow_mut() = Some(process.clone());
        self.started_at.set(mono());
        let (this, owned) = (Rc::downgrade(self), process.clone());
        let endpoint = Box::new(move || this.upgrade()?.endpoint(&owned, generation));
        let (this, owned) = (Rc::downgrade(self), process.clone());
        let alive = Box::new(move || {
            this.upgrade().is_some_and(|p| {
                p.wanted.get()
                    && p.generation.get() == generation
                    && p.process
                        .borrow()
                        .as_ref()
                        .is_some_and(|q| Rc::ptr_eq(q, &owned))
                    && owned.returncode().is_none()
            })
        });
        let local = SoloistClient::new(endpoint, alive);
        self.follow_volume(&local);
        *self.local.borrow_mut() = Some(local.clone());
        let (this, owned, client) = (Rc::downgrade(self), process.clone(), Rc::downgrade(&local));
        *local.on_login.borrow_mut() = Some(Box::new(move || {
            let (Some(p), Some(client)) = (this.upgrade(), client.upgrade()) else {
                return;
            };
            let current = p
                .local
                .borrow()
                .as_ref()
                .is_some_and(|l| Rc::ptr_eq(l, &client))
                && p.process
                    .borrow()
                    .as_ref()
                    .is_some_and(|q| Rc::ptr_eq(q, &owned))
                && p.generation.get() == generation;
            if current
                && p.store.get("soloist_paired") != json!(true)
                && p.store.update(&[("soloist_paired", json!(true))]).is_err()
            {
                *p.error.borrow_mut() = Some(
                    "Could not save the local pairing status. Check free space and settings permissions.".into(),
                );
            }
        }));
        local.start();
        let stderr_task = stderr.map(|stream| {
            let this = self.clone();
            tokio::task::spawn_local(async move { this.read_stderr(stream, generation).await })
        });
        *self.stderr_task.borrow_mut() = stderr_task;
        let this = self.clone();
        let watched = (process.clone(), local.clone());
        *self.monitor.borrow_mut() = Some(tokio::task::spawn_local(async move {
            this.watch(watched.0, generation, watched.1).await;
        }));
        self.recovering.set(false);
        Ok(())
    }

    async fn read_stderr(&self, mut stream: tokio::process::ChildStderr, generation: u64) {
        // Bounded chunks only to classify fatal start errors; never kept or logged (they may hold the key).
        let mut tail: Vec<u8> = vec![];
        let mut chunk = vec![0u8; 4096];
        while generation == self.generation.get() {
            let n = match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let text: Vec<u8> = tail
                .iter()
                .chain(&chunk[..n])
                .map(u8::to_ascii_lowercase)
                .collect();
            let markers: [&[u8]; 8] = [
                b"invalid api key",
                b"invalid api-key",
                b"invalid key",
                b"api key expired",
                b"api key rejected",
                b"unauthorized api",
                b"build expired",
                b"build has expired",
            ];
            if markers
                .iter()
                .any(|m| text.windows(m.len()).any(|w| w == *m))
            {
                self.fatal.set(true);
            }
            tail = text[text.len().saturating_sub(128)..].to_vec();
        }
    }

    fn exit_message(code: i32) -> &'static str {
        match code {
            10 => "This Spotify player build has expired. Install an update in Settings.",
            _ => "The local player stopped. Check your key and update the player in Settings.",
        }
    }

    fn is_current(&self, process: &Rc<Proc>, generation: u64) -> bool {
        self.process
            .borrow()
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(p, process))
            && generation == self.generation.get()
    }

    async fn watch(self: Rc<Self>, process: Rc<Proc>, generation: u64, local: Rc<SoloistClient>) {
        let code = loop {
            if let Some(code) = process.wait(3600.0).await {
                break code;
            }
        };
        if !self.is_current(&process, generation) {
            return;
        }
        local.close().await;
        let stderr = self.stderr_task.borrow_mut().take();
        if let Some(mut stderr) = stderr
            && tokio::time::timeout(Duration::from_millis(500), &mut stderr)
                .await
                .is_err()
        {
            stderr.abort();
        }
        if !self.is_current(&process, generation) || !self.wanted.get() {
            return;
        }
        *self.error.borrow_mut() = Some(Self::exit_message(code).into());
        self.build_expired
            .set(self.build_expired.get() || code == 10);
        // An early general failure is usually a bad key or setup: never loop on it.
        let since = mono() - self.started_at.get();
        let fatal = self.fatal.get() || code == 0 || code == 10 || (code == 1 && since < 10.0);
        if since > 300.0 {
            self.attempts.set(0);
        }
        if self.wanted.get() && !fatal && self.attempts.get() < RECOVERY_DELAYS.len() {
            self.recovering.set(true);
            let this = self.clone();
            *self.recovery.borrow_mut() = Some(tokio::task::spawn_local(async move {
                this.recover(generation, process).await
            }));
        }
    }

    async fn recover(self: Rc<Self>, generation: u64, previous: Rc<Proc>) {
        let delay = RECOVERY_DELAYS[self.attempts.get()];
        self.attempts.set(self.attempts.get() + 1);
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
        let _lock = self.lock.lock().await;
        if !self.wanted.get() || !self.is_current(&previous, generation) {
            return;
        }
        match self.launch(generation).await {
            Ok(()) => *self.error.borrow_mut() = None,
            Err(_) => {
                self.recovering.set(false);
                *self.error.borrow_mut() = Some(
                    "The local player could not recover. Start it again from Settings.".into(),
                );
            }
        }
    }

    async fn cancel_recovery(&self) {
        let task = self.recovery.borrow_mut().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.recovering.set(false);
    }

    pub async fn stop(&self, persist: bool) -> Result<(), Error> {
        let _lock = self.lock.lock().await;
        self.stop_locked(persist).await
    }

    async fn stop_locked(&self, persist: bool) -> Result<(), Error> {
        self.wanted.set(false);
        self.generation.set(self.generation.get() + 1);
        self.cancel_recovery().await;
        if let Some(local) = self.retire_local() {
            local.close().await;
        }
        let process = self.process.borrow_mut().take();
        if let Some(process) = process.filter(|p| p.returncode().is_none()) {
            process.signal(false);
            if process.wait(5.0).await.is_none() {
                process.signal(true);
                process.wait(3600.0).await;
            }
        }
        let tasks: Vec<JoinHandle<()>> = [
            self.monitor.borrow_mut().take(),
            self.stderr_task.borrow_mut().take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        if persist {
            self.store.keep(&[("player_enabled", json!(false))]);
        }
        *self.error.borrow_mut() = None;
        Ok(())
    }

    /// End Soloist for the unload: SIGTERM now, `meanwhile` (the mixer's restore) while it exits, then SIGKILL if it
    /// still runs STOP_SECONDS after the signal. A download in progress is cancelled.
    pub async fn abandon(&self, meanwhile: impl Future<Output = ()>) {
        self.abandoned.cancel();
        self.wanted.set(false);
        self.generation.set(self.generation.get() + 1);
        self.recovering.set(false);
        for task in [
            self.recovery.borrow_mut().take(),
            self.monitor.borrow_mut().take(),
            self.stderr_task.borrow_mut().take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        if let Some(local) = self.retire_local() {
            local.abandon();
        }
        let deadline = mono() + STOP_SECONDS;
        let process = self.process.borrow_mut().take();
        let process = process.filter(|p| p.returncode().is_none());
        if let Some(process) = &process {
            process.signal(false);
        }
        meanwhile.await;
        if let Some(process) = process
            && process.wait(deadline - mono()).await.is_none()
        {
            process.signal(true);
        }
    }

    pub async fn forget_session(&self) -> Result<(), Error> {
        self.stop(true).await?;
        let _lock = self.lock.lock().await;
        let session = self.directory.join("session");
        if session.is_symlink()
            || dk::fs::realpath(&session).parent() != Some(&dk::fs::realpath(&self.directory))
        {
            return Err(sp(
                "Cannot clear the player session because its path is unsafe.",
                "player",
            ));
        }
        if session.exists() {
            let removed = session.clone();
            dk::blocking(move || Ok(std::fs::remove_dir_all(removed)?)).await?;
        }
        let forgotten = [
            ("soloist_key", Value::Null),
            ("soloist_paired", json!(false)),
        ];
        self.store
            .update(&forgotten)
            .map_err(crate::store::not_saved)
    }
}

/// Sets the flag when dropped: the caller of a shielded task went away.
struct Flag(Rc<Cell<bool>>);

impl Drop for Flag {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

/// A small runtime file of this user (no link, a regular file of at most 64 bytes), stripped; None otherwise.
pub fn runtime_text(path: &Path) -> Option<String> {
    if path.is_symlink() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != nix::unistd::geteuid().as_raw() {
            return None;
        }
    }
    let mut data = vec![];
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 65), &mut data).ok()?;
    if !data.is_ascii() {
        return None;
    }
    let text = String::from_utf8(data).ok()?;
    Some(text.trim().to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::soloist::tests::{Server, client};
    use crate::sp::code;
    use crate::sp::tests::{few, generated};
    use crate::testing::{Scratch, block_local};
    use proptest::prelude::*;
    use proptest::sample::Index;

    /// `player` as it is while Soloist runs, over a client connected to a test server.
    pub fn runs(player: &Rc<Soloist>, local: Rc<SoloistClient>) {
        player.follow_volume(&local);
        *player.local.borrow_mut() = Some(local);
        *player.process.borrow_mut() = Some(process());
    }

    pub fn process() -> Rc<Proc> {
        Rc::new(Proc {
            pid: i32::MAX as u32, // no such process: a signal reaches nobody
            returncode: Cell::new(None),
            exited: Event::default(),
        })
    }

    /// `player`, which runs and was paired before, has lost its sign-in. Gives the lock of its starts and stops.
    pub fn signed_out(player: &Soloist) -> Rc<Mutex<()>> {
        player.wanted.set(true);
        let paired = [("soloist_paired", json!(true))];
        player.store.update(&paired).unwrap();
        let local = player.local.borrow().clone().unwrap();
        local.event(&json!({"type": "auth_state", "logged_in": false}));
        player.lock.clone()
    }

    /// Not installed, not running.
    pub fn player(dir: &Scratch) -> Rc<Soloist> {
        let store = Store::new(&dir.path().join("settings")).unwrap();
        Soloist::new(store, &dir.path().join("p"))
    }

    /// `work`, which would wait for ever if the player were broken.
    pub async fn soon<T>(work: impl Future<Output = T>) -> T {
        let limit = Duration::from_secs(60);
        tokio::time::timeout(limit, work).await.expect("no end")
    }

    pub async fn until(what: &str, done: impl Fn() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(std::time::Instant::now() < end, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_player_keeps_the_volume_it_had_when_it_ended() {
        let dir = Scratch::new();
        block_local(async {
            let player = player(&dir);
            let kept = || player.store.get("music_volume");
            let server = Server::start(true).await;
            let changed = |volume: i64| json!({"type": "volume_changed", "volume": volume});
            let volume = |volume| Control::Volume(volume);

            runs(&player, client(&server).await);
            player.local_command(&volume(80.0)).await.unwrap();
            assert_eq!(kept(), json!(80)); // at once: the handheld may lose its power
            // turned down on a phone: the next start is not louder than that
            let local = player.local.borrow().clone().unwrap();
            local.event(&changed(20));
            assert_eq!(kept(), json!(80));
            *player.process.borrow_mut() = None;
            player.stop(false).await.unwrap();
            assert_eq!(kept(), json!(20));

            // the unload keeps it too, and not what a device that is not active says
            runs(&player, client(&server).await);
            let local = player.local.borrow().clone().unwrap();
            local.event(&changed(35));
            local.event(&json!({"type": "device_changed", "is_active": false}));
            local.event(&changed(90));
            *player.process.borrow_mut() = None;
            player.abandon(async {}).await;
            assert_eq!(kept(), json!(35));

            // the volume of the balance is no choice of a music volume
            let balance = [("audio_mode", json!("balance"))];
            player.store.update(&balance).unwrap();
            runs(&player, client(&server).await);
            player.local_command(&volume(100.0)).await.unwrap();
            *player.process.borrow_mut() = None;
            // it ended by itself, and only then Separate was chosen
            let separate = [("audio_mode", json!("separate"))];
            player.store.update(&separate).unwrap();
            player.stop(false).await.unwrap();
            assert_eq!(kept(), json!(35));

            // the mode when it was set counts: chosen in Separate, ended in Balance
            runs(&player, client(&server).await);
            let local = player.local.borrow().clone().unwrap();
            local.event(&changed(25));
            player.store.update(&balance).unwrap();
            local.event(&changed(90));
            *player.process.borrow_mut() = None;
            player.stop(false).await.unwrap();
            assert_eq!(kept(), json!(25));
        });
    }

    #[test]
    fn a_new_key_ends_the_message_about_the_old_one() {
        let dir = Scratch::new();
        block_local(async {
            let player = player(&dir);
            *player.error.borrow_mut() = Some(Soloist::exit_message(1).into());
            player.build_expired.set(true);
            player.save_key("short").await.unwrap_err();
            assert!(player.status().error.is_some());
            player.save_key("another-key").await.unwrap();
            assert_eq!(player.status().error, None);
            assert!(player.status().build.unwrap().build_expired); // a key does not renew the build
        });
    }

    #[test]
    fn a_start_in_progress_launches_nothing_after_the_unload() {
        let dir = crate::testing::Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        let player = Soloist::new(store, &dir.path().join("player"));
        crate::testing::block_local(async {
            player.abandon(async {}).await;
            let error = player.launch(player.generation.get()).await.unwrap_err();
            assert_eq!(error.message(), "The local player was closed.");
            assert!(player.process.borrow().is_none());
        });
    }

    /// A player archive with a 64 KB ELF program.
    fn archive() -> Vec<u8> {
        let mut program = b"\x7fELF".to_vec();
        program.resize(65536, 7);
        let mut header = tar::Header::new_gnu();
        header.set_size(program.len() as u64);
        header.set_mode(0o755);
        let gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::none());
        let mut bundle = tar::Builder::new(gz);
        bundle
            .append_data(&mut header, "soloist", program.as_slice())
            .unwrap();
        bundle.into_inner().unwrap().finish().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_is_not_called_a_connection_problem() {
        if nix::unistd::geteuid().is_root() {
            return; // root writes into the read-only folder below
        }
        let dir = crate::testing::Scratch::new();
        let path = dir.path().join("a.tgz");
        std::fs::write(&path, archive()).unwrap();
        let mut full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let e = extract_binary(&mut std::fs::File::open(&path).unwrap(), &mut full).unwrap_err();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        // no file can be made in its folder: the download ends before it asks the network
        std::fs::create_dir_all(dir.path().join("p/player")).unwrap();
        let locked = std::os::unix::fs::PermissionsExt::from_mode(0o500);
        std::fs::set_permissions(dir.path().join("p/player"), locked).unwrap();
        let player = Soloist::new(store, &dir.path().join("p"));
        let d = crate::testing::block_local(player.download()).unwrap_err();
        assert_eq!(e.errno(), Some(28)); // install() words every error of the system as not_saved()
        assert_eq!(d.message(), not_saved().message());
    }

    #[test]
    fn build_dates_are_read_like_2x() {
        let day = |y, m, d| dk::time::days(y, m, d);
        assert_eq!(
            build_date("soloist 2.0.0.1 build 1796303251 (20261203) (g9ed23c064a) (linux/x86_64)"),
            Some(day(2026, 12, 3))
        );
        assert_eq!(build_date("built 2026-11-20 x"), Some(day(2026, 11, 20)));
        assert_eq!(build_date("built 2026-02-30 1796303251"), None);
        assert_eq!(build_date("v12026-11-20"), None);
        assert_eq!(build_date("nothing 12345"), None);
        assert_eq!(crate::sp::iso_date(day(2027, 3, 3)), "2027-03-03");
    }

    #[test]
    fn signing_out_forgets_the_key_and_the_players_session() {
        let dir = crate::testing::Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        store
            .update(&[
                ("soloist_key", json!("key")),
                ("soloist_paired", json!(true)),
            ])
            .unwrap();
        let home = dir.path().join("p");
        std::fs::create_dir_all(home.join("session/credentials")).unwrap();
        std::fs::create_dir_all(home.join("player")).unwrap();
        let player = Soloist::new(store.clone(), &home);
        crate::testing::block_local(player.forget_session()).unwrap();
        assert!(!home.join("session").exists() && home.join("player").exists());
        assert_eq!(store.get("soloist_key"), Value::Null);
        assert_eq!(json!(player.status())["paired"], json!(false));
    }

    proptest! {
        #![proptest_config(generated())]

        #[test]
        fn a_build_date_is_found_in_any_text(
            day in 10957i64..47482, // 2000 to 2099
            seconds in 1_600_000_000i64..2_000_000_000,
            before in "([a-zż (]|12 ){0,8}",
            after in "([a-zż )]| 34){0,8}",
        ) {
            let date = crate::sp::iso_date(day);
            prop_assert_eq!(build_date(&format!("{before}{date}{after}")), Some(day));
            prop_assert_eq!(build_date(&format!("{before}{seconds}{after}")), Some(seconds / 86400));
            prop_assert_eq!(build_date(&format!("{seconds} {date}")), Some(day));
        }

        #[test]
        fn any_version_text_gives_a_plausible_day_or_none(text in any::<String>(), near in "([0-9-]|20|-|ż){0,24}") {
            for text in [text, near] {
                prop_assert!(build_date(&text).is_none_or(|day| (10957..47482).contains(&day)));
            }
        }
    }

    /// What `extract_binary` writes for this download.
    fn extracted(download: &[u8]) -> Result<Vec<u8>, Error> {
        let dir = crate::testing::Scratch::new();
        let (from, to) = (dir.path().join("a.tgz"), dir.path().join("soloist"));
        std::fs::write(&from, download).unwrap();
        let mut output = std::fs::File::create(&to).unwrap();
        extract_binary(&mut std::fs::File::open(&from).unwrap(), &mut output)?;
        Ok(std::fs::read(&to).unwrap())
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn the_program_is_taken_whole_from_the_download_or_not_at_all(
            body in prop::collection::vec(any::<u8>(), 12..3000),
            others in prop::collection::vec(("[a-z]{1,6}", any::<Vec<u8>>()), 0..4),
            place in any::<Index>(),
            at in any::<Index>(),
            bytes in any::<Vec<u8>>(),
        ) {
            let program = [b"\x7fELF".as_slice(), &body].concat();
            let mut files: Vec<_> = others.into_iter().map(|(n, d)| (format!("docs/{n}"), d)).collect();
            files.insert(place.index(files.len() + 1), ("build/soloist".into(), program.clone()));
            let mut bundle = tar::Builder::new(flate2::write::GzEncoder::new(vec![], flate2::Compression::fast()));
            for (name, data) in &files {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                bundle.append_data(&mut header, name, data.as_slice()).unwrap();
            }
            let download = bundle.into_inner().unwrap().finish().unwrap();
            prop_assert_eq!(&extracted(&download).unwrap(), &program);
            if let Ok(read) = extracted(&download[..at.index(download.len())]) {
                prop_assert_eq!(&read, &program); // only the end of the archive is missing
            }
            prop_assert!(extracted(&bytes).is_err());
        }

        #[test]
        fn runtime_files_give_short_plain_text_or_nothing(
            bytes in any::<Vec<u8>>(),
            text in "[ \n]{0,2}[!-~]{0,62}[ \n]{0,2}",
        ) {
            let dir = crate::testing::Scratch::new();
            let path = dir.path().join("ws.port");
            prop_assert_eq!(runtime_text(&path), None);
            std::fs::write(&path, &bytes).unwrap();
            prop_assert!(runtime_text(&path).is_none_or(|t| t.is_ascii() && t.len() <= 64));
            std::fs::write(&path, &text).unwrap();
            prop_assert_eq!(runtime_text(&path), (text.len() <= 64).then(|| text.trim().to_owned()));
        }
    }

    #[test]
    fn every_day_of_the_calendar_is_a_build_date_and_nothing_else_is() {
        for (y, m) in (2000..2100).flat_map(|y| (0..=13).map(move |m| (y, m))) {
            for d in 0..=32 {
                let exists =
                    (1..=12).contains(&m) && dk::time::civil(dk::time::days(y, m, d)) == (y, m, d);
                let text = format!("{y}-{m:02}-{d:02}");
                let expected = exists.then(|| dk::time::days(y, m, d));
                assert_eq!(build_date(&text), expected, "{text}");
            }
        }
    }

    #[test]
    fn a_build_time_is_a_number_of_exactly_ten_digits() {
        for (text, day) in [
            ("1600000000", Some(18518)),
            ("1999999999", Some(23148)),
            ("1599999999", None),
            ("2000000000", None),
            ("160000000", None),
            ("16000000000", None),
            ("21600000000", None),
            ("17 old builds 1600000000", Some(18518)),
            ("17", None),
        ] {
            assert_eq!(build_date(text), day, "{text}");
        }
    }

    #[test]
    fn the_download_comes_from_spotify_for_this_processor() {
        for (arch, name) in [("x86_64", "_x86_64."), ("aarch64", "_arm64.")] {
            let url = download_url(arch).unwrap();
            dk::net::check_url(url, Some(DOWNLOAD_HOSTS)).unwrap();
            assert!(url.contains(name), "{url}");
        }
        assert_eq!(download_url("riscv64"), None);
    }

    #[test]
    fn the_download_is_bounded_and_never_redirected() {
        let cancel = Cancel::new();
        let options = download_options(&cancel);
        assert_eq!(options.hosts, Some(DOWNLOAD_HOSTS));
        assert_eq!(options.redirects, Redirects::Never);
        assert_eq!(options.limit, 209_715_200);
        assert_eq!(options.deadline, Duration::from_secs(900));
        cancel.cancel();
        assert!(options.cancel.unwrap().is_cancelled());
    }

    #[test]
    fn a_failed_download_says_why() {
        let failed = |kind, message: &str, tls| {
            let message = message.into();
            let status = None;
            download_error(&NetError {
                kind,
                message,
                status,
                tls,
            })
            .message()
            .to_owned()
        };
        let size = failed("TooLarge", "the answer is too large", false);
        assert_eq!(size, "The player download exceeded the size limit.");
        let disk = failed("NetError", dk::net::NOT_SAVED, false);
        assert_eq!(disk, not_saved().message());
        let certificate = failed("NetError", "could not connect", true);
        assert!(certificate.contains("date and system certificates"));
        let other = failed("NetError", "could not connect", false);
        assert!(other.contains("Check your connection"), "{other}");
    }

    #[test]
    fn a_saved_player_can_run_and_a_failed_save_says_why() {
        let dir = Scratch::new();
        let packed = dir.path().join("a.tgz");
        std::fs::write(&packed, archive()).unwrap();
        let binary = dir.path().join("soloist");
        let save =
            |from: &Path, to: &Path| save_player(&mut std::fs::File::open(from).unwrap(), to);
        save(&packed, &binary).unwrap();
        let saved = std::fs::read(&binary).unwrap();
        assert!(saved.starts_with(b"\x7fELF"));
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&binary).unwrap().permissions();
            assert_eq!(
                std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
                0o700
            );
        }

        // a bad download keeps its own reason, a system error is named as the disk
        let bad = dir.path().join("bad.tgz");
        std::fs::write(&bad, "not an archive").unwrap();
        let error = save(&bad, &binary).unwrap_err();
        assert!(error.message().contains("Check your connection"));
        assert_eq!(std::fs::read(&binary).unwrap(), saved);
        let nowhere = packed.join("soloist"); // its folder is a file
        let error = save(&packed, &nowhere).unwrap_err();
        assert_eq!(error.message(), not_saved().message());
    }

    #[test]
    fn a_build_works_to_its_last_day_and_warns_for_14_days() {
        let dir = Scratch::new();
        let player = player(&dir);
        let shown = || {
            let status = json!(player.status());
            (
                status["buildExpiring"] == json!(true),
                status["buildExpired"] == json!(true),
            )
        };
        assert_eq!(shown(), (false, false)); // no date is known
        loop {
            let now = today();
            let seen = [15, 14, 1, 0, -1].map(|left| {
                player.valid_until.set(Some(now + left));
                shown()
            });
            if today() == now {
                let (fine, warned, expired) = ((false, false), (true, false), (true, true));
                assert_eq!(seen, [fine, warned, warned, warned, expired]);
                break;
            }
        }
        player.valid_until.set(Some(today() + 60));
        player.build_expired.set(true); // the player itself said so
        assert_eq!(shown(), (true, true));
    }

    #[test]
    fn the_player_is_active_only_while_it_runs_connected_and_signed_in() {
        let dir = Scratch::new();
        let player = player(&dir);
        assert!(!player.running() && !player.local_active());
        block_local(async {
            let server = Server::start(true).await;
            let local = client(&server).await;
            runs(&player, local.clone());
            *local.queue.borrow_mut() = Some(vec![]);
            assert!(player.local_active());
            assert_eq!(player.local_queue(), Some(vec![]));
            for part in [&local.connected, &local.logged_in, &local.active] {
                part.set(false);
                assert!(!player.local_active());
                assert_eq!(player.local_queue(), None);
                part.set(true);
            }
            let process = player.process.borrow().clone().unwrap();
            process.returncode.set(Some(0));
            assert!(!player.running() && !player.local_active());
            assert_eq!(player.local_queue(), None);
        });
    }

    #[test]
    fn the_key_and_the_program_change_only_while_the_player_is_stopped() {
        let dir = Scratch::new();
        let mut player = player(&dir);
        Rc::get_mut(&mut player).unwrap().supported = true;
        player.abandoned.cancel(); // no download reaches the network
        block_local(async {
            let check = async |what: &str, free: bool| {
                let key = format!("the key {what}").replace(' ', "-");
                let saved = player.save_key(&key).await;
                let installed = player.install().await.unwrap_err();
                let refused = "Stop the local player before updating it.";
                assert_eq!(installed.message() != refused, free, "{what}");
                assert_eq!(saved.is_ok(), free, "{what}");
                assert_eq!(player.store.get("soloist_key") == key, free, "{what}");
            };
            let waits = || Some(tokio::task::spawn_local(std::future::pending()));
            let ended = async || {
                let task = tokio::task::spawn_local(async {});
                until("the end of a task", || task.is_finished()).await;
                Some(task)
            };
            check("idle", true).await;
            player.recovering.set(true);
            check("recovering", false).await;
            player.recovering.set(false);
            *player.recovery.borrow_mut() = waits();
            check("about to recover", false).await;
            *player.recovery.borrow_mut() = ended().await;
            check("recovered", true).await;
            *player.monitor.borrow_mut() = waits();
            check("stopped", true).await;
            player.wanted.set(true);
            check("crashed just now", false).await;
            *player.monitor.borrow_mut() = ended().await;
            check("crashed for good", true).await;
            *player.process.borrow_mut() = Some(process());
            check("running", false).await;
        });
    }

    #[test]
    fn only_a_plausible_key_is_saved() {
        let dir = Scratch::new();
        let player = player(&dir);
        block_local(async {
            for (key, good) in [
                (json!("1234567"), false),
                (json!("12345678"), true),
                (json!("ż".repeat(4096)), true),
                (json!("x".repeat(4097)), false),
                (json!("1234 5678"), false),
                (json!("12345678\n"), false),
            ] {
                player.store.update(&[("soloist_key", json!(""))]).unwrap();
                assert_eq!(
                    player.save_key(key.as_str().unwrap()).await.is_ok(),
                    good,
                    "{key}"
                );
                assert_eq!(player.store.get("soloist_key") == key, good, "{key}");
            }
        });
    }

    #[test]
    fn an_update_that_fails_keeps_the_installed_player() {
        let dir = Scratch::new();
        let mut player = player(&dir);
        let folder = dir.path().join("p/player");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("soloist"), "old").unwrap();
        block_local(async {
            for (supported, message) in [
                (false, "The local player requires Linux x86_64 or AArch64."),
                (
                    true,
                    "Could not download the player from Spotify. Check your connection and retry.",
                ),
            ] {
                Rc::get_mut(&mut player).unwrap().supported = supported;
                player.abandon(async {}).await; // the unload: the download ends before it connects
                let error = player.install().await.unwrap_err();
                assert_eq!(error.message(), message);
                let old = std::fs::read_to_string(folder.join("soloist")).unwrap();
                assert_eq!(old, "old");
                // on Windows the unfinished file goes once its writer has ended
                let files = || std::fs::read_dir(&folder).unwrap().count();
                until("the end of the download's file", || files() == 1).await;
            }
        });
    }

    #[test]
    fn an_unusual_download_is_refused() {
        type File<'a> = (&'a str, tar::EntryType, &'a [u8]);
        let elf = |size: usize| [b"\x7fELF".to_vec(), vec![7; size - 4]].concat();
        let packed = |files: &[File]| {
            let gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
            let mut bundle = tar::Builder::new(gz);
            for (name, kind, data) in files {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_size(data.len() as u64);
                bundle.append_data(&mut header, name, *data).unwrap();
            }
            bundle.into_inner().unwrap().finish().unwrap()
        };
        let file = tar::EntryType::Regular;
        for size in [16, 2 * 1024 * 1024] {
            let program = elf(size);
            let read = extracted(&packed(&[("soloist", file, &program)])).unwrap();
            assert!(read == program, "{size}");
        }
        let (program, short) = (elf(64), elf(15));
        let script = b"#!/bin/sh\necho not a program\n";
        let cases: [(&str, &[File]); 6] = [
            ("no player", &[("other", file, &program)]),
            (
                "two players",
                &[("a/soloist", file, &program), ("b/soloist", file, &program)],
            ),
            ("a link", &[("soloist", tar::EntryType::Symlink, &program)]),
            ("a pipe", &[("soloist", tar::EntryType::Fifo, &program)]),
            ("too short", &[("soloist", file, &short)]),
            ("a script", &[("soloist", file, script)]),
        ];
        for (what, files) in cases {
            assert!(extracted(&packed(files)).is_err(), "{what}");
        }
    }

    #[test]
    fn runtime_files_are_small_files_of_this_user() {
        let dir = Scratch::new();
        let path = dir.path().join("ws.port");
        for (size, read) in [(64, true), (65, false)] {
            std::fs::write(&path, "1".repeat(size)).unwrap();
            assert_eq!(runtime_text(&path).is_some(), read, "{size}");
        }
        assert_eq!(runtime_text(dir.path()), None);
        #[cfg(target_os = "linux")]
        {
            let link = dir.path().join("link");
            std::fs::write(&path, "1").unwrap();
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(runtime_text(&link), None);
            if !nix::unistd::geteuid().is_root() {
                let roots = Path::new("/proc/sys/kernel/ostype");
                assert!(std::fs::read(roots).is_ok());
                assert_eq!(runtime_text(roots), None);
            }
            // a pipe nobody writes to must not block the plugin
            let pipe = dir.path().join("pipe");
            let made = std::process::Command::new("mkfifo").arg(&pipe).status();
            assert!(made.unwrap().success());
            let (sender, answer) = std::sync::mpsc::channel();
            std::thread::spawn(move || sender.send(runtime_text(&pipe)));
            assert_eq!(answer.recv_timeout(Duration::from_secs(30)), Ok(None));
        }
    }

    #[test]
    fn only_a_device_id_is_taken_for_one() {
        let dir = Scratch::new();
        let player = player(&dir);
        assert_eq!(player.owned_device_id(), None);
        std::fs::create_dir_all(dir.path().join("p/session")).unwrap();
        let hex = "0123456789abcdefABCD0123456789abcdefABCD";
        let uuid = "01234567-89ab-cdef-ABCD-0123456789ab";
        for (text, good) in [
            (hex.to_owned(), true),
            (uuid.to_owned(), true),
            (hex[1..].to_owned(), false),
            (format!("{hex}0"), false),
            (hex.replace('A', "g"), false),
            (uuid.replace("ef", "eg"), false),
            (uuid[1..].to_owned(), false),
            (format!("{uuid}-0123"), false),
            (uuid[..23].to_owned(), false),
            (String::new(), false),
        ] {
            std::fs::write(dir.path().join("p/session/.device_id"), &text).unwrap();
            assert_eq!(player.owned_device_id(), good.then_some(text));
        }
    }

    #[test]
    fn the_port_comes_only_from_the_players_own_running_process() {
        let dir = Scratch::new();
        let player = player(&dir);
        let session = dir.path().join("p/session");
        std::fs::create_dir_all(&session).unwrap();
        let write = |name: &str, text: &str| std::fs::write(session.join(name), text).unwrap();
        let own = process();
        *player.process.borrow_mut() = Some(own.clone());
        let port = || player.endpoint(&own, 0);
        assert_eq!(port(), None);
        write("ws.addr", "127.0.0.1\n");
        for (text, expected) in [
            ("43210\n", Some(43210)),
            ("1", Some(1)),
            ("65535", Some(65535)),
            ("0", None),
            ("65536", None),
            ("99999999999999999999999", None),
            ("+80", None),
            ("80x", None),
            ("", None),
        ] {
            write("ws.port", text);
            assert_eq!(port(), expected, "{text:?}");
        }
        write("ws.port", "43210");
        for address in ["0.0.0.0", "192.168.1.5", ""] {
            write("ws.addr", address);
            assert_eq!(port(), None, "{address:?}");
        }
        std::fs::remove_file(session.join("ws.addr")).unwrap();
        assert_eq!(port(), None);
        write("ws.addr", "127.0.0.1");

        write("soloist.pid", "4321");
        assert_eq!(port(), None);
        write("soloist.pid", &own.pid.to_string());
        assert_eq!(port(), Some(43210));
        #[cfg(unix)]
        {
            let pid = session.join("soloist.pid");
            std::fs::remove_file(&pid).unwrap();
            std::os::unix::fs::symlink("nowhere", &pid).unwrap();
            assert_eq!(port(), None);
            std::fs::remove_file(&pid).unwrap();
        }

        assert_eq!(player.endpoint(&own, 1), None); // an earlier or later start
        assert_eq!(player.endpoint(&process(), 0), None);
        own.returncode.set(Some(0));
        assert_eq!(port(), None);
    }

    /// Selects the local player while it signs in, with `change` made in the meantime: the answer and what was sent.
    async fn selected(change: impl Fn(&Soloist, &Cell<bool>)) -> (Result<(), Error>, Vec<Value>) {
        let dir = Scratch::new();
        let player = player(&dir);
        let server = Server::start(false).await;
        let local = client(&server).await;
        runs(&player, local.clone());
        local.logged_in.set(false);
        let wanted = Cell::new(true);
        let allowed = || wanted.get();
        let (answer, ()) = soon(async {
            tokio::join!(player.activate_local(&allowed), async {
                change(&player, &wanted);
                local.logged_in.set(true);
            })
        })
        .await;
        local.close().await;
        let sent = server.commands.borrow().clone();
        (answer, sent)
    }

    #[test]
    fn choosing_this_device_waits_for_the_sign_in_and_plays_nothing() {
        block_local(async {
            let (answer, sent) = selected(|_, _| ()).await;
            answer.unwrap();
            assert_eq!(sent, [json!({"type": "command", "command": "activate"})]);
        });
    }

    #[test]
    fn choosing_this_device_ends_when_the_player_or_the_choice_changes() {
        type Change = fn(&Soloist, &Cell<bool>);
        let changes: [(&str, Change); 5] = [
            ("cancelled", |_, allowed| allowed.set(false)),
            ("a newer start", |p, _| p.generation.set(7)),
            ("another process", |p, _| {
                *p.process.borrow_mut() = Some(process());
            }),
            ("exited", |p, _| {
                let process = p.process.borrow().clone().unwrap();
                process.returncode.set(Some(0));
            }),
            ("no client", |p, _| *p.local.borrow_mut() = None),
        ];
        block_local(async {
            for (what, change) in changes {
                let (answer, sent) = selected(change).await;
                assert_eq!(code(&answer.unwrap_err()), "local_unavailable", "{what}");
                assert!(sent.is_empty(), "{what}");
            }
        });
    }

    #[test]
    fn choosing_a_ready_device_does_not_wait_and_a_silent_one_is_given_up() {
        let dir = Scratch::new();
        let player = player(&dir);
        block_local(async {
            let server = Server::start(true).await;
            let local = client(&server).await;
            runs(&player, local.clone());
            let cancelled = player.activate_local(&|| false).await.unwrap_err();
            assert_eq!(code(&cancelled), "local_cancelled");
            // well before SELECTION_READY_TIMEOUT
            let ready = player.activate_local(&|| true);
            let ready = tokio::time::timeout(Duration::from_secs(7), ready).await;
            ready.unwrap().unwrap();
            local.logged_in.set(false);
            let clock = crate::sp::tests::Clock;
            let second = || (clock.pass(1.0, 1.0), true).1; // each time it is asked
            let error = soon(player.activate_local(&second)).await.unwrap_err();
            assert_eq!(
                error.message(),
                "The local player is not ready for device selection."
            );
            assert!(server.commands.borrow().is_empty());
            local.close().await;
        });
    }

    #[test]
    fn a_player_is_restarted_for_its_sign_in_only_when_that_can_help() {
        let dir = Scratch::new();
        let player = player(&dir);
        block_local(async {
            let server = Server::start(false).await;
            let local = client(&server).await;
            let exited = || {
                let process = player.process.borrow().clone().unwrap();
                process.returncode.set(Some(0));
            };
            let unpaired = || {
                let never = [("soloist_paired", json!(false))];
                player.store.update(&never).unwrap();
            };
            let changes: [(&str, &dyn Fn()); 10] = [
                ("stopped", &|| player.wanted.set(false)),
                ("exited", &exited),
                ("no client", &|| *player.local.borrow_mut() = None),
                ("not connected", &|| local.connected.set(false)),
                ("signed in", &|| local.logged_in.set(true)),
                ("a bad key", &|| player.fatal.set(true)),
                ("never signed in", &unpaired),
                ("tried twice", &|| player.login_attempts.set(2)),
                ("just started", &|| player.started_at.set(mono())),
                ("not allowed", &|| ()),
            ];
            for (what, change) in changes {
                runs(&player, local.clone());
                player.wanted.set(true);
                player.fatal.set(false);
                player.login_attempts.set(0);
                player.started_at.set(mono() - 60.0);
                let paired = [("soloist_paired", json!(true))];
                player.store.update(&paired).unwrap();
                local.connected.set(true);
                local.logged_in.set(false);
                change();
                let before = player.process.borrow().clone().unwrap();
                let allowed = what != "not allowed";
                let done = soon(player.recover_login(Rc::new(move || allowed))).await;
                assert!(!done.unwrap(), "{what}");
                let after = player.process.borrow().clone().unwrap();
                assert!(Rc::ptr_eq(&before, &after), "{what}");
                assert_eq!(player.generation.get(), 0, "{what}"); // nothing was stopped
            }
            local.close().await;
        });
    }
}

/// The player with a program of the test's own in place of Soloist.
#[cfg(all(test, target_os = "linux"))]
mod program_tests {
    use super::tests::{player, process, soon, until};
    use super::*;
    use crate::soloist::tests::Server;
    use crate::sp::code;
    use crate::testing::{Scratch, block_local};

    /// A player whose program is a script. It runs `version`, `setup` or `play` from the test's folder; a `play` that
    /// ends with STAY runs until that folder is gone, so none outlives its test.
    struct Fake {
        player: Rc<Soloist>,
        dir: Scratch,
    }

    const STAY: &str = "echo > ready; while [ -e calls ]; do sleep 0.05; done";
    const KEY: &str = "the-secret-key";
    const STOPPED: &str =
        "The local player stopped. Check your key and update the player in Settings.";
    const EXPIRED: &str = "This Spotify player build has expired. Install an update in Settings.";

    impl Fake {
        fn new() -> Self {
            let dir = Scratch::new();
            let player = player(&dir);
            player.store.update(&[("soloist_key", json!(KEY))]).unwrap();
            let fake = Self { player, dir };
            let program = "case $1 in --version) . ./version ;; setup-api-key) . ./setup ;; \
                           *) printf '%s\\n' \"$@\" > args; echo >> calls; . ./play ;; esac";
            let path = fake.dir.path().display();
            fake.write(
                "program",
                &format!("#!/bin/sh\ncd '{path}' || exit 1\n{program}\n"),
            );
            fake.write("version", "echo soloist 2.0 build 2026-11-20");
            fake.write("setup", "echo \"$*\" > setup-args; cat > key");
            fake.write("play", STAY);
            std::fs::create_dir_all(fake.dir.path().join("p/player")).unwrap();
            // `install` writes it: a file this process writes could still be open in a program that another test starts
            // at that moment, and then it does not run ("Text file busy")
            let mut copy = std::process::Command::new("install");
            copy.args(["-m", "700"])
                .arg(fake.dir.path().join("program"));
            assert!(copy.arg(&fake.player.binary).status().unwrap().success());
            fake
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
        }

        fn has(&self, name: &str) -> bool {
            self.dir.path().join(name).exists()
        }

        /// How many times the player was started.
        fn starts(&self) -> usize {
            self.read("calls").len()
        }

        /// Its arguments, read once it runs.
        async fn args(&self) -> Vec<String> {
            until("ready", || self.has("ready")).await;
            std::fs::remove_file(self.dir.path().join("ready")).unwrap();
            self.read("args").lines().map(str::to_owned).collect()
        }

        fn process(&self) -> Rc<Proc> {
            self.player.process.borrow().clone().unwrap()
        }

        fn local(&self) -> Rc<SoloistClient> {
            self.player.local.borrow().clone().unwrap()
        }

        async fn start(&self) {
            soon(self.player.start(false)).await.unwrap();
        }

        async fn stop(&self) {
            soon(self.player.stop(false)).await.unwrap();
        }

        /// The players started from now on name `server` as their local API.
        fn serves(&self, server: &Server) {
            let port = server.port;
            let files = "echo 127.0.0.1 > p/session/ws.addr; echo $$ > p/session/soloist.pid";
            self.write(
                "play",
                &format!("{files}; echo {port} > p/session/ws.port; {STAY}"),
            );
        }

        /// Until the player's state was read over its local API.
        async fn connected(&self) {
            until("a connection", || {
                let local = self.player.local.borrow().clone();
                local.is_some_and(|l| l.snapshot().is_some())
            })
            .await;
        }

        /// Until the end of the player is dealt with.
        async fn watched(&self) {
            until("the end of the player", || {
                let monitor = self.player.monitor.borrow();
                monitor.as_ref().is_some_and(JoinHandle::is_finished)
            })
            .await;
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            if let Some(process) = self.player.process.borrow().as_ref() {
                process.signal(true);
            }
        }
    }

    fn plays(test: impl AsyncFnOnce(&Fake)) {
        if nix::unistd::geteuid().is_root() {
            return; // Soloist never starts as root
        }
        block_local(async { test(&Fake::new()).await });
    }

    /// Moves the clock of the waits (not `mono`).
    async fn skip(seconds: f64) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs_f64(seconds)).await;
        tokio::time::resume();
    }

    #[test]
    fn the_key_goes_to_the_player_on_stdin_only() {
        plays(async |fake| {
            let path = |name: &str| fake.dir.path().join(name).display().to_string();
            let expected = [
                "--device-name",
                "SpotiDeck",
                "--data-dir",
                &path("p/session"),
                "--cache-dir",
                &path("p/cache"),
                "--cache-size",
                "256",
                "--initial-volume",
                "50",
                "--ws",
                "127.0.0.1:0",
            ];
            fake.start().await;
            assert_eq!(fake.args().await, expected);
            assert_eq!(fake.read("key"), KEY);
            let setup = format!("setup-api-key --data-dir {}\n", path("p/session"));
            assert_eq!(fake.read("setup-args"), setup);
            assert!(fake.player.running());
            assert!(!json!(fake.player.status()).to_string().contains(KEY));
            fake.stop().await;

            // a build without setup-api-key
            fake.write("setup", "exit 2");
            fake.start().await;
            let args = fake.args().await;
            assert_eq!(args[2..4], ["--api-key", KEY]);
            assert_eq!([&args[..2], &args[4..]].concat(), expected);
            fake.stop().await;
        });
    }

    #[test]
    fn the_player_starts_at_the_volume_of_the_balance_or_its_last_one() {
        plays(async |fake| {
            for (mode, balance, music, volume) in [
                ("balance", json!(0), json!(70), "0"),
                ("balance", json!(30), json!(70), "60"),
                ("balance", json!(80), json!(70), "100"),
                ("balance", json!(101), json!(70), "50"),
                ("balance", json!(-1), json!(70), "50"),
                ("separate", json!(30), Value::Null, "50"),
                ("separate", json!(30), json!(70), "70"),
                ("separate", json!(30), json!(0), "0"),
                ("separate", json!(30), json!(101), "50"),
                ("separate", json!(30), json!("70"), "50"),
            ] {
                let settings = [
                    ("audio_mode", json!(mode)),
                    ("audio_balance", balance),
                    ("music_volume", music),
                ];
                fake.player.store.update(&settings).unwrap();
                fake.start().await;
                let args = fake.args().await;
                let at = args.iter().position(|a| a == "--initial-volume").unwrap();
                assert_eq!(args[at + 1], volume, "{settings:?}");
                fake.stop().await;
            }
        });
    }

    #[test]
    fn the_players_programs_run_in_the_users_session() {
        const CHILD: &str = "SPOTIDECK_TEST_HOME";
        if std::env::var_os(CHILD).is_none() {
            // HOME belongs to the whole process: the test runs again in one that has only this test.
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            again.env(CHILD, "1").env("HOME", "/nowhere");
            let name = "player::program_tests::the_players_programs_run_in_the_users_session";
            crate::testing::run_alone(again, name);
            return;
        }
        plays(async |fake| {
            for name in ["version", "setup", "play"] {
                let script = fake.read(name);
                fake.write(name, &format!("echo \"$HOME\" > {name}-home; {script}"));
            }
            soon(fake.player.initialize()).await;
            fake.start().await;
            fake.args().await;
            let env = dk::process::session_env(&[]);
            let home = env[std::ffi::OsStr::new("HOME")].to_string_lossy();
            assert_ne!(home, "/nowhere");
            for name in ["version", "setup", "play"] {
                assert_eq!(fake.read(&format!("{name}-home")).trim(), home, "{name}");
            }
            fake.stop().await;
        });
    }

    #[test]
    fn a_build_lasts_90_days_from_its_date() {
        plays(async |fake| {
            for (script, until) in [
                ("echo soloist 2.0 build 2026-11-20", json!("2027-02-18")),
                ("echo soloist 2.0 build 2026-11-20 >&2", json!("2027-02-18")),
                ("echo build 2026-11-20; exit 10", Value::Null),
                ("echo build 2026-11-20; exit 3", Value::Null),
                ("echo soloist 2.0", Value::Null),
            ] {
                fake.player.build_expired.set(false);
                fake.write("version", script);
                soon(fake.player.initialize()).await;
                let status = json!(fake.player.status());
                assert_eq!(status["buildValidUntil"], until, "{script}");
                // the date itself is checked against today elsewhere
                let refused = fake.player.build_expired.get();
                assert_eq!(refused, script.ends_with("exit 10"), "{script}");
            }
        });
    }

    #[test]
    fn nothing_runs_on_an_unsupported_handheld() {
        plays(async |fake| {
            let store = fake.player.store.clone();
            let mut player = Soloist::new(store, &fake.dir.path().join("p"));
            Rc::get_mut(&mut player).unwrap().supported = false;
            soon(player.initialize()).await;
            assert_eq!(json!(player.status())["buildValidUntil"], Value::Null);
            assert!(soon(player.start(false)).await.is_err());
            assert_eq!(fake.starts(), 0);
        });
    }

    #[test]
    fn a_start_that_is_not_safe_or_not_ready_runs_nothing() {
        use std::os::unix::fs::symlink;
        plays(async |fake| {
            let player = &fake.player;
            let refused = async |what: &str| {
                assert!(soon(player.start(true)).await.is_err(), "{what}");
                assert!(player.process.borrow().is_none(), "{what}");
                assert_eq!(player.store.get("player_enabled"), Value::Null, "{what}");
                assert_eq!(fake.starts(), 0, "{what}");
            };
            player.store.update(&[("soloist_key", json!(""))]).unwrap();
            refused("no key").await;
            player.store.update(&[("soloist_key", json!(KEY))]).unwrap();
            let (binary, kept) = (&player.binary, fake.dir.path().join("kept"));
            std::fs::rename(binary, &kept).unwrap();
            assert_eq!(json!(player.status())["installed"], json!(false));
            refused("not installed").await;
            symlink(&kept, binary).unwrap();
            assert_eq!(json!(player.status())["installed"], json!(false));
            refused("a link to a program").await;
            std::fs::remove_file(binary).unwrap();
            std::fs::rename(&kept, binary).unwrap();
            assert_eq!(json!(player.status())["installed"], json!(true));

            // a link to a folder beside it
            let session = fake.dir.path().join("p/session");
            let beside = fake.dir.path().join("p/beside");
            std::fs::create_dir(&beside).unwrap();
            fake.write("p/beside/file", "kept");
            symlink(&beside, &session).unwrap();
            refused("a link to a session").await;
            assert!(soon(player.forget_session()).await.is_err());
            assert_eq!(fake.read("p/beside/file"), "kept");
            assert_eq!(player.store.get("soloist_key"), json!(KEY));
            let unset = [("player_enabled", Value::Null)];
            player.store.update(&unset).unwrap();
            std::fs::remove_file(&session).unwrap();

            // old discovery files that cannot be removed would lead to another player
            std::fs::create_dir_all(session.join("ws.port")).unwrap();
            refused("an old port that stays").await;
            std::fs::remove_dir(session.join("ws.port")).unwrap();
            symlink("nowhere", session.join("ws.port")).unwrap();
            refused("a link to a port").await;
        });
    }

    #[test]
    fn a_player_that_keeps_crashing_is_started_again_three_times_with_pauses() {
        plays(async |fake| {
            let player = &fake.player;
            fake.write("play", "exit 3");
            fake.start().await;
            let mut began = tokio::time::Instant::now();
            for (done, delay) in [1, 3, 10].into_iter().enumerate() {
                until("a crash", || player.attempts.get() == done + 1).await;
                assert_eq!(json!(player.status())["recovering"], json!(true));
                assert_eq!(json!(player.status())["error"], json!(STOPPED));
                let delay = Duration::from_secs(delay);
                let early = began + delay - Duration::from_millis(20);
                tokio::time::pause();
                let left = early.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::advance(left).await;
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                assert!(player.lock.try_lock().is_ok(), "started before {delay:?}");
                assert_eq!(fake.starts(), done + 1);
                began = tokio::time::Instant::now();
                tokio::time::advance(delay).await;
                tokio::time::resume();
                until("a new start", || fake.starts() == done + 2).await;
            }
            until("the last crash", || {
                !player.recovering.get() && !player.running()
            })
            .await;
            fake.watched().await;
            assert_eq!(json!(player.status())["recovering"], json!(false));
            assert_eq!(json!(player.status())["error"], json!(STOPPED));
            assert!(!player.recovery_pending());
            skip(60.0).await;
            assert_eq!(fake.starts(), 4);
        });
    }

    #[test]
    fn only_a_crash_that_a_new_start_can_mend_leads_to_one() {
        let split = "printf 'Invalid API' >&2; sleep 0.1; printf ' key' >&2; exit 3";
        let cases = [
            // what it does, how long it ran, earlier recoveries, started again
            ("exit 3", 0.0, 0, true),
            ("exit 0", 0.0, 0, false),
            ("exit 10", 0.0, 0, false),
            ("exit 10", 60.0, 0, false),
            ("exit 1", 0.0, 0, false), // a bad key or setup
            ("exit 1", 60.0, 0, true),
            ("kill -HUP $$", 0.0, 0, true), // signal 1 is not exit code 1
            ("kill -USR1 $$", 0.0, 0, true), // signal 10 is not exit code 10
            ("echo Invalid API key >&2; exit 3", 60.0, 0, false),
            (split, 60.0, 0, false),
            ("echo No audio device >&2; exit 3", 60.0, 0, true),
            ("exit 3", 200.0, 3, false),
            ("exit 3", 400.0, 3, true), // it worked again in between
        ];
        plays(async |fake| {
            let player = &fake.player;
            for (n, (script, ran, attempts, again)) in cases.into_iter().enumerate() {
                let what = format!("{script}, {ran} s, {attempts}");
                player.build_expired.set(false);
                fake.write("play", script);
                fake.start().await;
                player.started_at.set(player.started_at.get() - ran);
                player.attempts.set(attempts);
                fake.watched().await;
                let expired = script == "exit 10";
                let message = if expired { EXPIRED } else { STOPPED };
                let status = json!(player.status());
                assert_eq!(status["error"], json!(message), "{what}");
                assert_eq!(status["buildExpired"], json!(expired), "{what}");
                assert_eq!(status["recovering"], json!(again), "{what}");
                assert_eq!(player.recovery_pending(), again, "{what}");
                // Stop, also during the pause before a new start
                fake.stop().await;
                assert_eq!(json!(player.status())["recovering"], json!(false), "{what}");
                assert_eq!(json!(player.status())["error"], Value::Null, "{what}");
                skip(20.0).await;
                assert!(!player.recovery_pending(), "{what}");
                assert_eq!(fake.starts(), n + 1, "{what}");
            }
        });
    }

    #[test]
    fn a_player_no_longer_wanted_is_not_started_again() {
        plays(async |fake| {
            let player = &fake.player;
            fake.write("play", "exit 3");
            // no longer wanted when it ends
            fake.start().await;
            player.wanted.set(false);
            fake.watched().await;
            assert!(player.recovery.borrow().is_none());
            assert_eq!(json!(player.status())["error"], Value::Null);
            // replaced when it ends
            fake.start().await;
            player.generation.set(player.generation.get() + 1);
            fake.watched().await;
            assert!(player.recovery.borrow().is_none());
            // no longer wanted, or replaced, after the pause
            type Change = fn(&Soloist);
            let changes: [Change; 2] = [
                |p| p.wanted.set(false),
                |p| p.generation.set(p.generation.get() + 1),
            ];
            for (n, change) in changes.into_iter().enumerate() {
                fake.start().await;
                until("the pause", || player.attempts.get() == 1).await;
                change(player);
                skip(1.0).await;
                until("the end of the recovery", || {
                    let recovery = player.recovery.borrow();
                    recovery.as_ref().is_some_and(JoinHandle::is_finished)
                })
                .await;
                assert_eq!(fake.starts(), n + 3);
            }
        });
    }

    #[test]
    fn a_recovery_that_cannot_start_the_player_says_so() {
        plays(async |fake| {
            let player = &fake.player;
            fake.write("play", "exit 3");
            fake.start().await;
            until("the pause", || player.attempts.get() == 1).await;
            std::fs::remove_file(&player.binary).unwrap();
            skip(1.0).await;
            until("the failure", || !player.recovering.get()).await;
            let error = "The local player could not recover. Start it again from Settings.";
            assert_eq!(json!(player.status())["error"], json!(error));
            assert_eq!(fake.starts(), 1);
        });
    }

    #[test]
    fn a_player_that_ignores_stop_is_killed() {
        plays(async |fake| {
            fake.write("play", &format!("trap 'echo > asked' TERM; {STAY}"));
            fake.start().await;
            fake.args().await;
            let process = fake.process();
            soon(async {
                tokio::join!(fake.stop(), async {
                    until("the request", || fake.has("asked")).await;
                    assert!(process.returncode().is_none());
                    skip(5.0).await;
                })
            })
            .await;
            assert_eq!(process.returncode(), Some(-9));
            assert!(!fake.player.running());
        });
    }

    #[test]
    fn the_unload_gives_the_player_one_second_and_then_kills_it() {
        plays(async |fake| {
            // the shell answers the signal once its `sleep` ends
            fake.write(
                "play",
                &format!("trap 'echo > closed; exit 0' TERM; {STAY}"),
            );
            fake.start().await;
            fake.args().await;
            let process = fake.process();
            soon(fake.player.abandon(async {})).await;
            assert_eq!(soon(process.wait(30.0)).await, Some(0));
            assert!(fake.has("closed"), "killed before it could close");
        });
        plays(async |fake| {
            fake.write("play", &format!("trap '' TERM; {STAY}"));
            fake.start().await;
            fake.args().await;
            let process = fake.process();
            let restored = Rc::new(Cell::new(None));
            let at = restored.clone();
            let mixer = Box::pin(async move {
                tokio::time::sleep(Duration::from_secs_f64(STOP_SECONDS + 0.1)).await;
                tokio::time::pause(); // any more waiting moves the clock at once
                at.set(Some(tokio::time::Instant::now()));
            });
            soon(fake.player.abandon(mixer)).await;
            let waited = restored.get().unwrap().elapsed();
            tokio::time::resume();
            assert!(waited < Duration::from_millis(500), "{waited:?}");
            assert_eq!(soon(process.wait(30.0)).await, Some(-9));
        });
    }

    #[test]
    fn a_player_that_cannot_sign_in_is_restarted_twice_at_most() {
        plays(async |fake| {
            let server = Server::start(false).await;
            fake.serves(&server);
            fake.start().await;
            for round in 1..=3 {
                fake.connected().await;
                assert_eq!(json!(fake.player.status())["paired"], json!(true));
                let local = fake.local();
                local.event(&json!({"type": "auth_state", "logged_in": false}));
                fake.player.started_at.set(mono() - 60.0);
                let process = fake.process();
                let done = soon(fake.player.recover_login(Rc::new(|| true))).await;
                assert_eq!(done.unwrap(), round < 3, "{round}");
                assert_eq!(process.returncode().is_some(), round < 3, "{round}");
                assert!(fake.player.running(), "{round}");
            }
            assert_eq!(fake.starts(), 3);
            fake.stop().await;
            assert!(server.commands.borrow().is_empty());
        });
    }

    #[test]
    fn a_restart_that_is_cancelled_starts_nothing() {
        plays(async |fake| {
            let server = Server::start(false).await;
            fake.serves(&server);
            let waits = "until [ -e go ] || [ ! -e calls ]; do sleep 0.02; done";
            let trap = format!("trap 'echo > asked; {waits}; exit 0' TERM");
            fake.write("play", &format!("{trap}; {}", fake.read("play")));
            for (n, caller_stays) in [true, false].into_iter().enumerate() {
                fake.start().await;
                fake.connected().await;
                let local = fake.local();
                local.event(&json!({"type": "auth_state", "logged_in": false}));
                fake.player.started_at.set(mono() - 60.0);
                let allowed = Rc::new(Cell::new(true));
                let asked = allowed.clone();
                let mut restart = Box::pin(fake.player.recover_login(Rc::new(move || asked.get())));
                tokio::select! {
                    _ = &mut restart => panic!("it did not wait for the player"),
                    () = until("the request", || fake.has("asked")) => {}
                }
                if caller_stays {
                    allowed.set(false);
                    fake.write("go", "");
                    assert!(!soon(restart).await.unwrap());
                } else {
                    drop(restart);
                    fake.write("go", "");
                }
                let _done = soon(fake.player.lock.lock()).await;
                assert!(!fake.player.running());
                assert_eq!(fake.starts(), n + 1);
                for name in ["go", "asked"] {
                    std::fs::remove_file(fake.dir.path().join(name)).unwrap();
                }
            }
        });
    }

    #[test]
    fn only_the_current_player_is_saved_as_signed_in() {
        plays(async |fake| {
            let server = Server::start(true).await;
            fake.serves(&server);
            fake.start().await;
            fake.connected().await;
            let (player, local, own) = (&fake.player, fake.local(), fake.process());
            let signs_in = || {
                let unpaired = [("soloist_paired", json!(false))];
                player.store.update(&unpaired).unwrap();
                local.on_login.borrow().as_ref().unwrap()();
                json!(player.status())["paired"] == json!(true)
            };
            assert!(signs_in());
            player.generation.set(player.generation.get() + 1);
            assert!(!signs_in(), "a newer start");
            player.generation.set(player.generation.get() - 1);
            *player.process.borrow_mut() = Some(process());
            assert!(!signs_in(), "another process");
            *player.process.borrow_mut() = Some(own);
            *player.local.borrow_mut() = None;
            assert!(!signs_in(), "another client");
            *player.local.borrow_mut() = Some(local.clone());
            assert!(signs_in());
            assert_eq!(json!(player.status())["error"], Value::Null);
            fake.stop().await;
        });
    }

    #[test]
    fn a_lost_connection_comes_back_only_to_the_current_player() {
        plays(async |fake| {
            let server = Server::start(true).await;
            fake.serves(&server);
            let player = &fake.player;
            for what in ["stopped", "a newer start", "another process"] {
                server.hang_up.set(false);
                fake.start().await;
                fake.connected().await;
                let (local, own) = (fake.local(), fake.process());
                let (generation, starts) = (player.generation.get(), fake.starts());
                match what {
                    "stopped" => player.wanted.set(false),
                    "a newer start" => player.generation.set(generation + 1),
                    _ => *player.process.borrow_mut() = Some(process()),
                }
                server.hang_up.set(true);
                let sent = local.request(Command::Pause, None);
                assert!(soon(sent).await.is_err(), "{what}");
                // more than 15 s when it tries again until it gives up
                let ended = until("the end", || local.task_running() == Some(false));
                let ended = tokio::time::timeout(Duration::from_secs(10), ended).await;
                *player.process.borrow_mut() = Some(own.clone());
                assert!(ended.is_ok(), "{what}");

                player.wanted.set(true);
                player.generation.set(generation);
                // Start connects again to a player that still runs
                server.hang_up.set(false);
                fake.start().await;
                fake.connected().await;
                assert!(Rc::ptr_eq(&own, &fake.process()), "{what}");
                assert_eq!(fake.starts(), starts, "{what}");
                fake.stop().await;
            }
        });
    }

    #[test]
    fn choosing_this_device_starts_the_player_only_when_it_was_left_on() {
        plays(async |fake| {
            let server = Server::start(false).await;
            fake.serves(&server);
            let store = &fake.player.store;
            for enabled in [Value::Null, json!(false)] {
                store.update(&[("player_enabled", enabled)]).unwrap();
                let answer = soon(fake.player.activate_local(&|| true)).await;
                assert_eq!(code(&answer.unwrap_err()), "local_unavailable");
                assert_eq!(fake.starts(), 0);
            }
            store.update(&[("player_enabled", json!(true))]).unwrap();
            soon(fake.player.activate_local(&|| true)).await.unwrap();
            assert_eq!(fake.starts(), 1);
            let sent = [json!({"type": "command", "command": "activate"})];
            assert_eq!(*server.commands.borrow(), sent);
            fake.stop().await;
        });
    }
}
