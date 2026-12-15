// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! The account settings (tokens, Client ID, Soloist key) as a secret `dk::fs` store: written atomically with a
//! last-good copy, 0600 in a 0700 folder of this user, never through a symbolic link (2.x's `storage.py`, the same
//! file and format, so an account signed in with 2.x stays signed in).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use dk::Error;
use dk::fs::{Json, Status};
use serde_json::{Map, Value};

/// Of the settings as compact JSON.
const MAX_BYTES: usize = 65536;
/// The same settings as dk::fs writes them (indented).
const FILE_BYTES: usize = 4 * MAX_BYTES;
/// Temp files of SpotiDeck 1.1 and older, left behind by a killed write.
const OLD_TEMP_PREFIX: &str = ".account-";
/// The certificate and private key of the phone sign-in that SpotiDeck 1.1 had.
const OLD_PHONE_LOGIN: &str = "phone-login";

pub struct Store {
    path: PathBuf,
    data: RefCell<Map<String, Value>>,
    pub status: Status,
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
    pub fn new(directory: &Path) -> Result<Self, Error> {
        if directory.is_symlink() {
            return Err(Error::new(
                "ValueError",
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
        Ok(Self {
            path,
            data: RefCell::new(data),
            status: loaded.status,
        })
    }

    /// `store.data.get(key)`.
    pub fn get(&self, key: &str) -> Value {
        self.data.borrow().get(key).cloned().unwrap_or(Value::Null)
    }

    /// `store.data.get(key, default)`.
    pub fn get_or(&self, key: &str, default: Value) -> Value {
        self.data.borrow().get(key).cloned().unwrap_or(default)
    }

    /// `store.update(**values)`: everything or nothing is saved.
    pub fn update(&self, values: &[(&str, Value)]) -> Result<(), Error> {
        let mut updated = self.data.borrow().clone();
        for (key, value) in values {
            updated.insert((*key).to_owned(), value.clone());
        }
        let updated = Value::Object(updated);
        if dk::json::dumps(&updated, None).len() > MAX_BYTES {
            return Err(Error::new("ValueError", "Cannot save account settings."));
        }
        dk::fs::write_json(&self.path, &updated, &options())?;
        if let Value::Object(map) = updated {
            *self.data.borrow_mut() = map;
        }
        Ok(())
    }
}

/// `directory.mkdir(parents=True, exist_ok=True, mode=0o700)`.
fn create_private(directory: &Path) -> Result<(), Error> {
    if let Some(parent) = directory.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent); // Python's parents: the umask's mode
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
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
mod tests {
    use super::*;
    use crate::py::Scratch;
    use serde_json::json;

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
}
