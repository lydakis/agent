"""Reverting schema 130: the ready messages not held lose their index, and
a kind's events go back to `events_kind_cursor`."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromKindAndReadyIndexes(unittest.TestCase):
    def test_downgrade_swaps_the_event_index_back_and_keeps_the_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE messages(id INTEGER PRIMARY KEY, status TEXT NOT NULL, held TEXT);"
                    "CREATE TABLE events(id INTEGER PRIMARY KEY, bot TEXT NOT NULL, kind TEXT NOT NULL);"
                    "CREATE INDEX messages_unheld_ready ON messages(id) WHERE status='ready' AND held IS NULL;"
                    "CREATE INDEX events_kind_bot_cursor ON events(kind,id,bot);"
                    "INSERT INTO messages VALUES (1,'ready',NULL);"
                    "INSERT INTO events VALUES (1,'p.lead','done');"
                    "PRAGMA user_version=130;")
            self.assertEqual(store_down.down(str(path), 129), 130)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (129,))
                indexes = {r[0]: r[1] for r in conn.execute("SELECT name, sql FROM sqlite_master WHERE type='index'")}
                self.assertEqual(set(indexes), {"events_kind_cursor"})
                self.assertIn("(kind,id)", indexes["events_kind_cursor"].replace(" ", ""))
                self.assertEqual(conn.execute("SELECT * FROM events").fetchall(), [(1, "p.lead", "done")])


if __name__ == "__main__":
    unittest.main()
