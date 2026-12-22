// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The account settings (tokens, Client ID, Soloist key) as a secret `dk::fs` store: written atomically with a
//! last-good copy, 0600 in a 0700 folder of this user, never through a symbolic link. The file and its format are those
//! of 2.x, so an account signed in there stays signed in; keys this version does not know stay in it.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use dk::Error;
use dk::fs::{Json, Status};
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use crate::sp::sp;

/// Shown when the disk refused the settings.
pub const NOT_SAVED: &str = "Could not save this on your handheld. Check free space and retry.";
/// The kind of that refusal.
pub const DISK: &str = "disk";
/// Of the settings as compact JSON.
const MAX_BYTES: usize = 65536;
/// The same settings as dk::fs writes them (indented).
const FILE_BYTES: usize = 4 * MAX_BYTES;
/// Temp files of SpotiDeck 1.1 and older, left behind by a killed write.
const OLD_TEMP_PREFIX: &str = ".account-";
/// The certificate and private key of the phone sign-in that SpotiDeck 1.1 had.
const OLD_PHONE_LOGIN: &str = "phone-login";
/// Between two tries to write what could not be saved (a full disk).
const RETRY: Duration = Duration::from_secs(30);

pub struct Store {
    me: Weak<Self>,
    path: PathBuf,
    data: RefCell<Map<String, Value>>,
    pub status: Status,
    /// `data` holds something the file does not.
    unsaved: Cell<bool>,
    /// Writes it later; there is none while everything is saved.
    retry: RefCell<Option<JoinHandle<()>>>,
    closed: Cell<bool>,
}

fn options() -> Json<'static> {
    Json {
        limit: FILE_BYTES,
        validate: Some(&dk::json::require_object),
        secret: true,
        ..Json::default()
    }
}

impl Store {
    pub fn new(directory: &Path) -> Result<Rc<Self>, Error> {
        if directory.is_symlink() {
            return Err(Error::new(
                dk::fs::UNSAFE_PATH,
                "The settings directory must not be a symbolic link.",
            ));
        }
        create_private(directory)?;
        let path = directory.join("account.json");
        if let Ok(entries) = std::fs::read_dir(directory) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let leftover = entry.path();
                if name.to_string_lossy().starts_with(OLD_TEMP_PREFIX)
                    && leftover.is_file()
                    && !leftover.is_symlink()
                {
                    let _ = std::fs::remove_file(&leftover);
                }
            }
        }
        let old = directory.join(OLD_PHONE_LOGIN);
        if old.is_dir() && !old.is_symlink() {
            let _ = std::fs::remove_dir_all(&old);
        }
        // A damaged file comes back from its last-good copy; with none, SpotiDeck starts signed out instead of
        // refusing to start. An unsafe file or folder (a link, another user's) still fails.
        let loaded = dk::fs::load_json(&path, Value::Object(Map::new()), &options())?;
        let data = match loaded.value {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        Ok(Rc::new_cyclic(|me| Self {
            me: me.clone(),
            path,
            data: RefCell::new(data),
            status: loaded.status,
            unsaved: Cell::new(false),
            retry: RefCell::new(None),
            closed: Cell::new(false),
        }))
    }

    /// The value of `key`, null for none.
    pub fn get(&self, key: &str) -> Value {
        self.data.borrow().get(key).cloned().unwrap_or(Value::Null)
    }

    /// The text of `key`, None also for an empty one or a value that is no text (a damaged file).
    pub fn text(&self, key: &str) -> Option<String> {
        let data = self.data.borrow();
        let text = data.get(key)?.as_str()?;
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// The value of `key`, `default` for none.
    pub fn get_or(&self, key: &str, default: Value) -> Value {
        self.data.borrow().get(key).cloned().unwrap_or(default)
    }

    /// Everything or nothing is saved.
    pub fn update(&self, values: &[(&str, Value)]) -> Result<(), Error> {
        let updated = self.with(values);
        if dk::json::dumps(&Value::Object(updated.clone()), None).len() > MAX_BYTES {
            return Err(Error::other("Cannot save account settings."));
        }
        self.write(updated)
    }

    /// `update` for what has already happened, such as a new refresh token that ended the old one or a started player:
    /// used from now on even when it cannot be saved yet, and written again every RETRY until it is, or with any
    /// `update`. Not held to MAX_BYTES: the file has room for more, and a refusal would lose the token.
    pub fn keep(&self, values: &[(&str, Value)]) {
        let updated = self.with(values);
        *self.data.borrow_mut() = updated;
        self.unsaved.set(true);
        self.save_kept();
        if self.unsaved.get() && !self.closed.get() && self.retry.borrow().is_none() {
            dk::plugin::warn!(
                "The account settings could not be saved yet; trying again every 30 s"
            );
            let store = self.me.clone();
            *self.retry.borrow_mut() = Some(tokio::task::spawn_local(async move {
                loop {
                    tokio::time::sleep(RETRY).await;
                    let Some(store) = store.upgrade() else { return };
                    store.save_kept(); // ends this task once it is saved
                }
            }));
        }
    }

    /// Writes what `keep` could not save.
    pub fn save_kept(&self) {
        if self.unsaved.get() {
            let data = self.data.borrow().clone();
            let _ = self.write(data);
        }
    }

    /// For the unload: one more try, and no later ones.
    pub fn close(&self) {
        self.closed.set(true);
        self.save_kept();
        self.end_retry();
    }

    fn end_retry(&self) {
        if let Some(retry) = self.retry.borrow_mut().take() {
            retry.abort();
        }
    }

    fn with(&self, values: &[(&str, Value)]) -> Map<String, Value> {
        let mut updated = self.data.borrow().clone();
        for (key, value) in values {
            updated.insert((*key).to_owned(), value.clone());
        }
        updated
    }

    fn write(&self, data: Map<String, Value>) -> Result<(), Error> {
        #[cfg(test)]
        tests::on_trial(tests::Moment::Before);
        let data = Value::Object(data);
        dk::fs::write_json(&self.path, &data, &options())?;
        if let Value::Object(data) = data {
            *self.data.borrow_mut() = data;
        }
        #[cfg(test)]
        tests::on_trial(tests::Moment::After);
        self.unsaved.set(false);
        self.end_retry();
        Ok(())
    }
}

/// `error` of an `update` as the refusal that names the disk, when that is what refused it. An unsafe path is refused,
/// not full: free space would not help.
pub fn not_saved(error: Error) -> Error {
    if !error.is_os() || error.name() == dk::fs::UNSAFE_PATH {
        return error;
    }
    let errno = error.errno().unwrap_or(0);
    dk::plugin::warn!("The account settings could not be saved (errno {errno})");
    sp(NOT_SAVED, DISK)
}

/// Makes the folder for this user only (0700), and its parents.
pub(crate) fn create_private(directory: &Path) -> Result<(), Error> {
    if let Some(parent) = directory.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent); // with the umask's mode
    }
    #[cfg_attr(not(unix), allow(unused_mut, reason = "the mode is set on Unix only"))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(directory) {
        Ok(()) => Ok(()),
        Err(_) if directory.is_dir() => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sp::tests::{any_json, cut, few};
    use crate::testing::Scratch;
    use proptest::prelude::*;
    use serde_json::json;

    /// A bug while the file is written: before or after it has changed.
    #[derive(Clone, Copy, PartialEq)]
    pub enum Moment {
        Before,
        After,
    }

    thread_local! {
        /// The next write has one.
        pub static BUG: Cell<Option<Moment>> = const { Cell::new(None) };
    }

    pub fn on_trial(moment: Moment) {
        if BUG.get() == Some(moment) {
            BUG.set(None);
            panic!("on trial");
        }
    }

    #[test]
    fn only_a_disk_that_refuses_is_named() {
        let dir = Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        let save = |text: &str| store.update(&[("k", json!(text))]).map_err(not_saved);
        for errno in [dk::fs::fault::ENOSPC, 5, 30] {
            dk::fs::fault::fail_after_bytes(0, errno); // full, broken, read-only
            let refused = save("new");
            dk::fs::fault::clear();
            let refused = refused.unwrap_err();
            assert!(refused.is_refusal());
            assert_eq!(refused.message(), NOT_SAVED);
            assert_eq!(store.get("k"), Value::Null);
        }
        let long = save(&"x".repeat(MAX_BYTES)).unwrap_err();
        assert_eq!(long.message(), "Cannot save account settings.");
        for other in [long, Error::new(dk::fs::UNSAFE_PATH, "/x"), dk::panicked()] {
            let name = other.name().to_owned();
            let same = not_saved(other);
            assert!(!same.is_refusal() && same.name() == name, "{same:?}");
        }
    }

    #[test]
    fn values_are_saved_and_read_back() {
        let dir = Scratch::new();
        let store = Store::new(&dir.path().join("settings")).unwrap();
        assert_eq!(store.status, Status::Missing);
        store
            .update(&[("client_id", json!("a")), ("expires_at", json!(0))])
            .unwrap();
        store.update(&[("client_id", json!("b"))]).unwrap();
        let again = Store::new(&dir.path().join("settings")).unwrap();
        assert_eq!(again.get("client_id"), json!("b"));
        let text = std::fs::read_to_string(dir.path().join("settings/account.json")).unwrap();
        assert_eq!(text, "{\n \"client_id\": \"b\",\n \"expires_at\": 0\n}\n");
        let big = "x".repeat(MAX_BYTES);
        assert_eq!(
            store.update(&[("k", json!(big))]).unwrap_err().message(),
            "Cannot save account settings."
        );
        assert_eq!(store.get("k"), Value::Null);
    }

    #[test]
    fn settings_that_fit_are_saved_however_long_their_file_gets() {
        let dir = Scratch::new();
        let folder = dir.path().join("settings");
        let many = json!(vec![0; 20_000]); // 40 KB, and 100 KB with the file's line breaks
        let store = Store::new(&folder).unwrap();
        store.update(&[("many", many.clone())]).unwrap();
        assert_eq!(Store::new(&folder).unwrap().get("many"), many);
    }

    #[test]
    fn settings_of_exactly_the_limit_are_saved_and_one_byte_more_is_not() {
        let dir = Scratch::new();
        let store = Store::new(dir.path()).unwrap();
        let around = dk::json::dumps(&json!({"k": ""}), None).len();
        let most = json!("x".repeat(MAX_BYTES - around));
        store.update(&[("k", most.clone())]).unwrap();
        let more = json!("y".repeat(MAX_BYTES - around + 1));
        assert!(store.update(&[("k", more)]).is_err());
        assert_eq!(store.get("k"), most);
        assert_eq!(Store::new(dir.path()).unwrap().get("k"), most);
    }

    #[test]
    fn a_new_token_is_kept_also_in_full_settings() {
        let dir = Scratch::new();
        let store = Store::new(dir.path()).unwrap();
        let around = dk::json::dumps(&json!({"refresh_token": "old", "k": ""}), None).len();
        let most = json!("x".repeat(MAX_BYTES - around));
        store
            .update(&[("refresh_token", json!("old")), ("k", most)])
            .unwrap();
        store.keep(&[("refresh_token", json!("longer"))]);
        assert_eq!(store.text("refresh_token"), Some("longer".into()));
        let again = Store::new(dir.path()).unwrap();
        assert_eq!(again.text("refresh_token"), Some("longer".into()));
        assert!(again.update(&[("other", json!(1))]).is_err());
        again.update(&[("k", Value::Null)]).unwrap(); // there is a way out
    }

    #[test]
    fn a_text_is_read_only_from_a_text() {
        let dir = Scratch::new();
        let store = Store::new(dir.path()).unwrap();
        for (value, text) in [
            (json!("a"), Some("a")),
            (json!(""), None),
            (json!(5), None),
            (json!(["a"]), None),
            (Value::Null, None),
        ] {
            store.update(&[("k", value)]).unwrap();
            assert_eq!(store.text("k").as_deref(), text);
        }
        assert_eq!(store.text("none"), None);
    }

    #[test]
    fn a_file_too_large_to_be_ours_is_not_read() {
        let dir = Scratch::new();
        let file = json!({"client_id": "a", "k": "x".repeat(FILE_BYTES)}).to_string();
        std::fs::write(dir.path().join("account.json"), file).unwrap();
        let store = Store::new(dir.path()).unwrap();
        assert_eq!(
            (store.status, store.get("client_id")),
            (Status::Lost, Value::Null)
        );
    }

    #[test]
    fn the_folder_is_made_with_its_parents_and_a_file_in_its_place_is_an_error() {
        let dir = Scratch::new();
        let folder = dir.path().join("a/b");
        create_private(&folder).unwrap();
        assert!(folder.is_dir());
        create_private(&folder).unwrap(); // already there
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(create_private(&file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_the_account() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new();
        let folder = dir.path().join("settings");
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let files = ["account.json", "account.json.last-good"].map(|name| folder.join(name));
        let private = || {
            assert_eq!(mode(&folder), 0o700);
            for file in &files {
                assert_eq!(mode(file), 0o600, "{file:?}");
            }
        };
        create_private(&folder).unwrap();
        assert_eq!(mode(&folder), 0o700); // from the start, the player's folders too
        let store = Store::new(&folder).unwrap();
        store.update(&[("refresh_token", json!("token"))]).unwrap();
        private();

        // opened to everyone by something else
        let open = |path: &Path, mode| {
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
        };
        open(&folder, 0o755);
        files.iter().for_each(|file| open(file, 0o644));
        Store::new(&folder).unwrap();
        private();

        // never through a link, which could lead to another user's file
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::rename(&files[0], &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &files[0]).unwrap();
        assert!(Store::new(&folder).is_err());
    }

    /// Runs `test` with a clock that skips the waits.
    fn paused(test: impl Future<Output = ()>) {
        crate::testing::block_local(async {
            tokio::time::pause();
            test.await;
        });
    }

    #[test]
    fn what_cannot_be_saved_is_tried_again_every_30_seconds_and_logged_once() {
        const CHILD: &str = "SPOTIDECK_TEST_LOG";
        if std::env::var_os(CHILD).is_none() {
            // the log goes to stderr of the whole process
            let mut again = std::process::Command::new(std::env::current_exe().unwrap());
            again.env(CHILD, "1");
            let name = "store::tests::what_cannot_be_saved_is_tried_again_every_30_seconds_and_logged_once";
            let log = crate::testing::run_alone(again, name);
            assert_eq!(log.matches("could not be saved yet").count(), 1, "{log}");
            return;
        }
        let dir = Scratch::new();
        let store = Store::new(dir.path()).unwrap();
        let file = dir.path().join("account.json");
        let saved = || Store::new(dir.path()).unwrap().get("refresh_token");
        paused(async {
            dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
            store.keep(&[("refresh_token", json!("newer"))]);
            store.keep(&[("refresh_token", json!("new"))]);
            tokio::time::sleep(RETRY * 3 + RETRY / 2).await;
            dk::fs::fault::clear();
            assert_eq!(saved(), Value::Null);
            // nobody asks for anything meanwhile
            tokio::time::sleep(RETRY / 2 + RETRY / 10).await;
            assert_eq!(saved(), json!("new"));
            // and nothing is written any more
            assert!(!store.unsaved.get() && store.retry.borrow().is_none());
            std::fs::remove_file(&file).unwrap();
            tokio::time::sleep(RETRY * 3).await;
            assert!(!file.exists());
        });
    }

    #[test]
    fn nothing_is_tried_again_after_an_update_or_the_unload() {
        for unload in [false, true] {
            let dir = Scratch::new();
            let store = Store::new(dir.path()).unwrap();
            let file = dir.path().join("account.json");
            paused(async {
                dk::fs::fault::fail_after_bytes(0, dk::fs::fault::ENOSPC);
                store.keep(&[("refresh_token", json!("new"))]);
                if unload {
                    store.close();
                    store.keep(&[("refresh_token", json!("newer"))]);
                    dk::fs::fault::clear();
                } else {
                    dk::fs::fault::clear();
                    store.update(&[("other", json!(1))]).unwrap();
                    std::fs::remove_file(&file).unwrap(); // it was saved with the update
                }
                assert!(store.retry.borrow().is_none());
                tokio::time::sleep(RETRY * 3).await;
                assert!(!file.exists(), "{unload}");
            });
        }
    }

    /// Without the floats serde_json reads back one bit off, far below what any setting here needs.
    fn exact() -> impl Strategy<Value = Value> {
        any_json().prop_filter("read back one bit off", |v| {
            serde_json::from_str::<Value>(&v.to_string()).is_ok_and(|read| read == *v)
        })
    }

    proptest! {
        #![proptest_config(few())]

        #[test]
        fn any_saved_value_reads_back(value in exact(), other in exact()) {
            let dir = Scratch::new();
            let folder = dir.path().join("settings");
            let store = Store::new(&folder).unwrap();
            store.update(&[("value", value.clone()), ("client_id", json!("a"))]).unwrap();
            let again = Store::new(&folder).unwrap();
            prop_assert_eq!(again.get("value"), value);
            again.update(&[("other", other.clone())]).unwrap();
            let last = Store::new(&folder).unwrap();
            prop_assert_eq!((last.get("other"), last.get("client_id")), (other, json!("a")));
        }

        #[test]
        fn a_damaged_file_comes_back_from_its_copy_or_starts_signed_out(
            bytes in any::<Vec<u8>>(),
            foreign in any_json().prop_filter("not settings", |v| !v.is_object()),
            at in any::<prop::sample::Index>(),
        ) {
            let dir = Scratch::new();
            let folder = dir.path().join("settings");
            let saved = [("refresh_token", json!("token")), ("client_id", json!("ż"))];
            Store::new(&folder).unwrap().update(&saved).unwrap();
            let path = folder.join("account.json");
            let copy = folder.join("account.json.last-good");
            let good = std::fs::read_to_string(&path).unwrap();
            let start = cut(good.trim_end(), &at).as_bytes().to_vec();
            for damaged in [bytes, foreign.to_string().into_bytes(), start] {
                std::fs::write(&path, &damaged).unwrap();
                std::fs::write(&copy, &good).unwrap();
                prop_assert_eq!(Store::new(&folder).unwrap().get("refresh_token"), json!("token"));
                std::fs::write(&path, &damaged).unwrap();
                std::fs::write(&copy, &damaged).unwrap();
                let store = Store::new(&folder).unwrap();
                prop_assert_eq!(store.get("refresh_token"), Value::Null);
                store.update(&saved).unwrap(); // and it can sign in again
            }
        }
    }
}
