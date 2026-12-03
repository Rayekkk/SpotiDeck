import json
import os
import tempfile
import unittest
from pathlib import Path
from spotideck.storage import Store


class PrivateStorageTests(unittest.TestCase):
    def test_nonfinite_values_cannot_replace_a_valid_account(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Store(directory)
            store.update(refresh_token="fixture")
            before = store.path.read_bytes()
            for invalid in (float('nan'), float('inf')):
                with self.assertRaises(ValueError):
                    store.update(audio_balance=invalid)
                self.assertEqual(store.path.read_bytes(), before)
                self.assertEqual(store.data, {"refresh_token": "fixture"})

    def test_the_old_phone_sign_in_certificate_is_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            old = Path(directory) / 'phone-login'
            old.mkdir()
            (old / 'private-key.pem').write_text('fixture', encoding='ascii')
            Store(directory)
            self.assertFalse(old.exists())

    def test_damaged_account_starts_from_its_last_good_copy(self):
        for damaged in ('{"audio_balance": NaN}', 'not json', '[]'):
            with self.subTest(damaged=damaged), tempfile.TemporaryDirectory() as directory:
                Store(directory).update(refresh_token='fixture')
                (Path(directory) / 'account.json').write_text(damaged, encoding='utf-8')
                recovered = Store(directory)
                self.assertEqual((recovered.data, recovered.status), ({'refresh_token': 'fixture'}, 'recovered'))
                self.assertEqual(Store(directory).status, 'ok')
                self.assertEqual(json.loads((Path(directory) / 'account.json').read_text()), {'refresh_token': 'fixture'})

    def test_damaged_account_without_a_copy_starts_signed_out_instead_of_failing(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'account.json'
            path.write_text('{"audio_balance": NaN}', encoding='utf-8')
            store = Store(directory)
            self.assertEqual((store.data, store.status), ({}, 'lost'))
            self.assertIn('NaN', path.read_text())  # replaced only by the next save
            store.update(player_engine='soloist')
            self.assertEqual(Store(directory).data, {'player_engine': 'soloist'})

    def test_temp_files_of_an_interrupted_older_save_are_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            leftover = Path(directory) / '.account-k3j2h1'
            leftover.write_text('{"refresh_token": "fixture"}')
            Store(directory)
            self.assertFalse(leftover.exists())

    @unittest.skipUnless(os.name == 'posix', 'POSIX permissions')
    def test_saved_account_is_private(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Store(Path(directory) / 'settings')
            store.update(refresh_token='fixture')
            for path in (store.path, store.path.with_name('account.json.last-good')):
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(store.directory.stat().st_mode & 0o777, 0o700)

    @unittest.skipUnless(os.name == 'posix', 'POSIX symlink test')
    def test_linked_account_file_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            elsewhere = Path(directory) / 'elsewhere.json'
            elsewhere.write_text('{"refresh_token": "planted"}')
            settings = Path(directory) / 'settings'
            settings.mkdir()
            (settings / 'account.json').symlink_to(elsewhere)
            with self.assertRaises(OSError):
                Store(settings)

    @unittest.skipUnless(os.name == 'posix', 'POSIX ownership and permissions')
    def test_existing_credentials_and_directory_become_private(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'settings'
            root.mkdir(mode=0o755)
            path = root / 'account.json'
            path.write_text(json.dumps({'refresh_token': 'fixture'}))
            path.chmod(0o644)
            store = Store(root)
            self.assertEqual(root.stat().st_mode & 0o777, 0o700)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(store.data['refresh_token'], 'fixture')

    @unittest.skipUnless(os.name == 'posix', 'POSIX symlink test')
    def test_linked_settings_directory_is_rejected_before_read_or_write(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / 'target'
            target.mkdir()
            link = Path(directory) / 'settings'
            link.symlink_to(target, target_is_directory=True)
            with self.assertRaises(ValueError):
                Store(link)
            self.assertEqual(list(target.iterdir()), [])
