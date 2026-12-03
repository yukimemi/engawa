"""Resource lifetime regression checks for the release smoke harness."""
import gc
import json
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from peers import peer, stored


CHILD = """
import json, sqlite3, sys, time
from pathlib import Path
mode, directory = sys.argv[1:]
db = sqlite3.connect(Path(directory) / 'history.sqlite3')
db.execute('CREATE TABLE records (room, id, dead)')
db.commit()
print('invalid JSON' if mode == 'invalid' else json.dumps({'url': '', 'token': ''}), flush=True)
sys.stdin.read()
if mode == 'hang':
    time.sleep(60)
db.close()
sys.exit(7 if mode in ('exit', 'invalid') else 0)
"""


class Lifecycle(unittest.TestCase):
    def test_stored_closes_connection_without_gc(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / 'history.sqlite3'
            with closing(sqlite3.connect(path)) as db:
                db.execute('CREATE TABLE records (room, id, dead)')
                db.execute("INSERT INTO records VALUES ('room', 'post', 0)")
                db.commit()
            enabled = gc.isenabled()
            gc.disable()
            try:
                self.assertEqual(stored(root, 'room', 'post'), (1,))
                self.assertIsNone(stored(root, 'room', 'missing'))
                path.unlink()
            finally:
                if enabled:
                    gc.enable()

    def exercise_peer(self, mode, error=None, body_error=None):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'peer'
            processes = []

            def launch(args, **kwargs):
                proc = subprocess.Popen([sys.executable, '-c', CHILD, mode, str(root)], **kwargs)
                processes.append(proc)
                return proc

            def run():
                with peer('unused', root, launcher=launch, shutdown_timeout=1):
                    if body_error is not None:
                        raise body_error

            if error is None:
                run()
            else:
                with self.assertRaises(error) as caught:
                    run()
                if body_error is not None:
                    self.assertIs(caught.exception, body_error)
                if mode == 'invalid':
                    self.assertIn('engawa exited 7', str(caught.exception.__notes__))
                if mode == 'hang' and body_error is not None:
                    self.assertIn('TimeoutExpired', str(caught.exception.__notes__))
            proc = processes[0]
            self.assertIsNotNone(proc.returncode)
            self.assertTrue(proc.stdin.closed)
            self.assertTrue(proc.stdout.closed)
            shutil.rmtree(root)

    def test_clean_exit(self):
        self.exercise_peer('normal')

    def test_nonzero_exit(self):
        self.exercise_peer('exit', AssertionError)

    def test_invalid_startup(self):
        self.exercise_peer('invalid', json.JSONDecodeError)

    def test_timeout_is_failure(self):
        self.exercise_peer('hang', subprocess.TimeoutExpired)

    def test_body_error_survives_forced_shutdown(self):
        self.exercise_peer('hang', ValueError, ValueError('original failure'))

    def test_body_error_survives_clean_shutdown(self):
        self.exercise_peer('normal', ValueError, ValueError('original failure'))


if __name__ == '__main__':
    unittest.main()
