// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The local Soloist player (2.x's `player.py`): download and install, its key given on stdin, the child that dies
//! with the plugin, recovery after a crash, and its WebSocket client.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use dk::Error;
use dk::net::{Cancel, Options, Redirects};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::soloist::{Event, SoloistClient, command_messages};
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

/// The download for this processor.
fn download_url() -> Option<&'static str> {
    match std::env::consts::ARCH {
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
            let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
            let days = [
                31,
                if leap { 29 } else { 28 },
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ];
            if !(1..=12).contains(&m) || d < 1 || d > days[(m - 1) as usize] {
                return None; // datetime.date refuses it: Python gives up here
            }
            return Some(dk::time::days(y, m, d));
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

    /// `process.wait()`, at most `timeout`: the exit status, or None when it still runs.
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
            wanted: Cell::new(false),
            generation: Cell::new(0),
            attempts: Cell::new(0),
            fatal: Cell::new(false),
            started_at: Cell::new(0.0),
            login_attempts: Cell::new(0),
            abandoned: Cancel::new(),
            valid_until: Cell::new(None),
            build_expired: Cell::new(false),
            supported: cfg!(target_os = "linux") && download_url().is_some(),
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

    pub fn status(&self) -> Value {
        let today = today();
        let until = self.valid_until.get();
        let expired = self.build_expired.get() || until.is_some_and(|u| today > u);
        let local = self.local.borrow().clone();
        json!({"installed": self.installed(),
        "buildValidUntil": until.map(crate::sp::iso_date),
        "buildExpired": expired,
        "buildExpiring": expired || until.is_some_and(|u| u - today <= WARN_DAYS),
        "running": self.running(),
        "hasKey": dk::py::truthy(&self.store.get("soloist_key")),
        "error": *self.error.borrow(),
        "paired": self.store.get("soloist_paired") == json!(true),
        "supported": self.supported,
        "wsConnected": local.as_ref().is_some_and(|l| l.connected.get()),
        "ready": local.as_ref().is_some_and(|l| l.connected.get() && l.logged_in.get()),
        "active": self.local_active(),
        "recovering": self.recovering.get() || local.as_ref().is_some_and(|l| {
            l.task_running() == Some(true) && !l.connected.get()
        })})
    }

    pub fn local_active(&self) -> bool {
        let local = self.local.borrow();
        local
            .as_ref()
            .is_some_and(|l| l.connected.get() && l.logged_in.get() && l.active.get())
            && self.running()
    }

    pub fn local_snapshot(&self) -> Option<Value> {
        let local = self.local.borrow().clone()?;
        match self.running() {
            true => local.snapshot(),
            false => None,
        }
    }

    pub fn local_queue(&self) -> Option<Value> {
        if !self.local_active() {
            return None;
        }
        let local = self.local.borrow().clone()?;
        let queue = local.queue.borrow().clone()?;
        Some(queue.get("upcoming").cloned().unwrap_or(json!([])))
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

    pub async fn local_command(&self, command: &str, value: &Value) -> Result<Value, Error> {
        let messages = command_messages(command, value)?;
        let _control = self.local_control_lock.lock().await;
        let local = self.local.borrow().clone();
        let Some(local) = local.filter(|_| self.local_active()) else {
            return Err(sp(
                "The local player is not the active playback device.",
                "local_unavailable",
            ));
        };
        for (operation, fields) in messages {
            local.request(operation, fields, false, None).await?;
        }
        if command == "seek" {
            local.accept_seek(crate::sp::trunc(value));
        }
        Ok(json!({"accepted": true}))
    }

    /// Select this owned Soloist receiver without sending play.
    pub async fn activate_local(
        self: &Rc<Self>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<Value, Error> {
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
    /// returned, as 2.x raised it.
    pub async fn recover_login(
        self: &Rc<Self>,
        allowed: Rc<dyn Fn() -> bool>,
    ) -> Result<bool, Error> {
        let this = self.clone();
        let cancelled = Rc::new(Cell::new(false));
        let flag = cancelled.clone();
        // In a task of its own, like 2.x's shield: a caller that goes away still leaves no orphan behind.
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
        let key = dk::py::str_of_marked(&self.store.get("soloist_key"));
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
            let installed = tokio::task::spawn_blocking(move || {
                // Atomic beside the destination: a failed or killed install keeps the previous player.
                let mut write = |output: &mut std::fs::File| extract_binary(&mut archive, output);
                let options = dk::fs::WriteOptions {
                    mode: Some(0o700),
                    ..Default::default()
                };
                dk::fs::write_atomic(&binary, dk::fs::Content::Writer(&mut write), &options)
            })
            .await
            .map_err(crate::service::panicked)?;
            match installed {
                Ok(_) => {}
                Err(e) if crate::sp::is_sp(&e) => return Err(e),
                Err(_) => return Err(not_saved()),
            }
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
        let options = Options {
            redirects: Redirects::Never,
            deadline: Duration::from_secs(DOWNLOAD_SECONDS),
            cancel: Some(self.abandoned.clone()),
            limit: DOWNLOAD_LIMIT,
            ..Options::hosts(DOWNLOAD_HOSTS)
        };
        let url = download_url().expect("supported");
        match dk::net::spool(url, &folder, None, &options, None).await {
            Ok(file) => Ok(file),
            Err(e) if e.kind == "TooLarge" => {
                Err(sp("The player download exceeded the size limit.", "player"))
            }
            Err(e) if e.message.starts_with("the file could not be saved") => Err(not_saved()),
            Err(e) if dk::net::is_certificate_error(&e) => Err(sp(
                "Could not verify Spotify's secure download. Check your handheld's date and system certificates.",
                "player",
            )),
            Err(_) => Err(sp(
                "Could not download the player from Spotify. Check your connection and retry.",
                "player",
            )),
        }
    }

    pub async fn save_key(&self, key: &Value) -> Result<(), Error> {
        let valid = key.as_str().is_some_and(|k| {
            (8..=4096).contains(&k.chars().count()) && !k.chars().any(dk::py::is_space)
        });
        if !valid {
            return Err(sp("Paste a valid personal Spotify Soloist key.", "player"));
        }
        let _lock = self.lock.lock().await;
        if self.running() || self.recovery_pending() {
            return Err(sp("Stop the player before changing its key.", "player"));
        }
        self.store.update(&[("soloist_key", key.clone())])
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
        if !self.installed() || !dk::py::truthy(&self.store.get("soloist_key")) {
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
            self.store.keep(&[("player_enabled", json!(true))])?;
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
        let local = self.local.borrow_mut().take();
        if let Some(local) = local {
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
        let balance = self.store.get_or("audio_balance", json!(50));
        let initial_volume = match (
            self.store.get("audio_mode") == json!("balance"),
            crate::sp::int(&balance),
        ) {
            (true, Some(b)) if (0..=100).contains(&b) => (2 * b).min(100),
            _ => 50,
        };
        // An older build without setup-api-key still gets the key as an argument.
        let key: Vec<String> = match self.save_key_to(&state).await {
            true => vec![],
            false => vec![
                "--api-key".into(),
                dk::py::str_of_marked(&self.store.get("soloist_key")),
            ],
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
            Err(e) if crate::sp::is_sp(&e) || e.is_os() => {
                self.recovering.set(false);
                *self.error.borrow_mut() = Some(
                    "The local player could not recover. Start it again from Settings.".into(),
                );
            }
            Err(_) => {
                self.recovering.set(false);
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
        let local = self.local.borrow_mut().take();
        if let Some(local) = local {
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
            self.store.keep(&[("player_enabled", json!(false))])?;
        }
        *self.error.borrow_mut() = None;
        Ok(())
    }

    /// End Soloist for the unload: SIGTERM now, `meanwhile` (the mixer's restore) while it exits, then SIGKILL if it
    /// still runs STOP_SECONDS after the signal. A download in progress is cancelled.
    pub async fn abandon(
        &self,
        meanwhile: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>,
    ) {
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
        if let Some(local) = self.local.borrow_mut().take() {
            local.abandon();
        }
        let deadline = mono() + STOP_SECONDS;
        let process = self.process.borrow_mut().take();
        let process = process.filter(|p| p.returncode().is_none());
        if let Some(process) = &process {
            process.signal(false);
        }
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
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
            tokio::task::spawn_blocking(move || std::fs::remove_dir_all(removed))
                .await
                .map_err(crate::service::panicked)??;
        }
        self.store.update(&[
            ("soloist_key", Value::Null),
            ("soloist_paired", json!(false)),
        ])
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
    Some(dk::py::strip(&text).to_owned())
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
    pub fn runs(player: &Soloist, local: Rc<SoloistClient>) {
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

    /// Not installed, not running.
    pub fn player(dir: &Scratch) -> Rc<Soloist> {
        let store = Rc::new(Store::new(&dir.path().join("settings")).unwrap());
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
    fn a_start_in_progress_launches_nothing_after_the_unload() {
        let dir = crate::testing::Scratch::new();
        let store = Rc::new(Store::new(&dir.path().join("settings")).unwrap());
        let player = Soloist::new(store, &dir.path().join("player"));
        crate::testing::block_local(async {
            player.abandon(None).await;
            let error = player.launch(player.generation.get()).await.unwrap_err();
            assert_eq!(error.message(), "The local player was closed.");
            assert!(player.process.borrow().is_none());
        });
    }

    /// A player archive with a 64 KB ELF program.
    #[cfg(target_os = "linux")]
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
        let store = Rc::new(Store::new(&dir.path().join("settings")).unwrap());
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
        let store = Rc::new(Store::new(&dir.path().join("settings")).unwrap());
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
        assert_eq!(player.status()["paired"], json!(false));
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
        let url = download_url().unwrap();
        let name = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            name => name,
        };
        dk::net::check_url(url, Some(DOWNLOAD_HOSTS)).unwrap();
        assert!(url.contains(name), "{url}");
    }

    #[test]
    fn a_build_works_to_its_last_day_and_warns_for_14_days() {
        let dir = Scratch::new();
        let player = player(&dir);
        let shown = || {
            let status = player.status();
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
            *local.queue.borrow_mut() = Some(json!({"upcoming": ["next"]}));
            assert!(player.local_active());
            assert_eq!(player.local_queue(), Some(json!(["next"])));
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
                let key = json!(format!("the key {what}").replace(' ', "-"));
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
                (json!(12345678), false),
                (Value::Null, false),
            ] {
                player.store.update(&[("soloist_key", json!(""))]).unwrap();
                assert_eq!(player.save_key(&key).await.is_ok(), good, "{key}");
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
                player.abandon(None).await; // the unload: the download ends before it connects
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
    async fn selected(
        change: impl Fn(&Soloist, &Cell<bool>),
    ) -> (Result<Value, Error>, Vec<Value>) {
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
            assert_eq!(answer.unwrap(), json!({"accepted": true, "active": true}));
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
            assert_eq!(ready.unwrap().unwrap()["active"], json!(true));
            local.logged_in.set(false);
            let error = soon(player.activate_local(&|| true)).await.unwrap_err();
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
