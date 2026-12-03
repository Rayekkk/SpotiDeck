"""The account settings (tokens, Client ID, Soloist key) as a secret dk_fs store: written atomically with a
last-good copy, 0600 in a 0700 folder of this user, never through a symbolic link. Never store credentials in the
plugin directory."""
import json
import shutil
from pathlib import Path

import dk_fs

MAX_BYTES = 65536  # of the settings as compact JSON
FILE_BYTES = 4 * MAX_BYTES  # the same settings as dk_fs writes them (indented)
OLD_TEMP_PREFIX = ".account-"  # temp files of SpotiDeck 1.1 and older, left behind by a killed write
OLD_PHONE_LOGIN = "phone-login"


class Store:
    def __init__(self, directory):
        self.directory = Path(directory)
        if self.directory.is_symlink():
            raise ValueError("The settings directory must not be a symbolic link.")
        self.directory.mkdir(parents=True, exist_ok=True, mode=0o700)
        self.path = self.directory / "account.json"
        for leftover in self.directory.glob(OLD_TEMP_PREFIX + "*"):
            if leftover.is_file() and not leftover.is_symlink():
                leftover.unlink(missing_ok=True)
        # The certificate and private key of the phone sign-in that SpotiDeck 1.1 had.
        old_phone_login = self.directory / OLD_PHONE_LOGIN
        if old_phone_login.is_dir() and not old_phone_login.is_symlink():
            shutil.rmtree(old_phone_login, ignore_errors=True)
        # A damaged file comes back from its last-good copy; with none, SpotiDeck starts signed out
        # instead of refusing to start. An unsafe file or folder (a link, another user's) still raises.
        loaded = dk_fs.load_json(str(self.path), {}, FILE_BYTES, validate=dk_fs.require_object, secret=True)
        self.data, self.status = loaded.value, loaded.status  # status: "ok" | "missing" | "recovered" | "lost"

    def update(self, **values):
        updated = {**self.data, **values}
        if len(json.dumps(updated, ensure_ascii=False, allow_nan=False).encode("utf-8")) > MAX_BYTES:
            raise ValueError("Cannot save account settings.")
        dk_fs.write_json(str(self.path), updated, limit=FILE_BYTES, secret=True)
        self.data = updated
