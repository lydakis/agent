"""Reverting schema 131 forgets only the latest-close pointer."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromCloseCursor(unittest.TestCase):
    def test_dry_run_and_downgrade_keep_the_close_state_and_event(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE bots(name TEXT PRIMARY KEY, closed_ms INTEGER, last_close_cursor INTEGER);"
                    "CREATE TABLE events(id INTEGER PRIMARY KEY, kind TEXT);"
                    "INSERT INTO events VALUES (9,'closed');"
                    "INSERT INTO bots VALUES ('done',123,9);"
                    "PRAGMA user_version=131;")
            for dry in (True, False):
                self.assertEqual(store_down.down(str(path), 130, dry=dry), 131)
                with closing(sqlite3.connect(path)) as conn:
                    self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (131 if dry else 130,))
                    row = conn.execute("SELECT * FROM bots").fetchone()
                    self.assertEqual(row, ("done", 123, 9) if dry else ("done", 123))
                    self.assertEqual(conn.execute("SELECT * FROM events").fetchone(), (9, "closed"))
