"""An older daemon cannot supervise commands waiting on disk."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

import store_down


class BackFromDisk(unittest.TestCase):
    def test_a_downgrade_requires_an_empty_queue(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory) / "state.sqlite"
            conn = sqlite3.connect(store)
            conn.executescript(
                "CREATE TABLE bots(name TEXT PRIMARY KEY, closed_ms INTEGER);"
                "CREATE TABLE disk_waits(process INTEGER PRIMARY KEY);"
                "CREATE TABLE disk_usage(id INTEGER PRIMARY KEY);"
                "CREATE TRIGGER disk_close AFTER UPDATE OF closed_ms ON bots BEGIN SELECT 1; END;"
                "INSERT INTO disk_waits VALUES(42);"
                "PRAGMA user_version=132;")
            with self.assertRaisesRegex(SystemExit, "stop pending disk-intensive"):
                store_down.down(store, 131, dry=True)
            with self.assertRaisesRegex(SystemExit, "stop pending disk-intensive"):
                store_down.down(store, 131)
            self.assertEqual(conn.execute("SELECT process FROM disk_waits").fetchall(), [(42,)])
            conn.execute("DELETE FROM disk_waits")
            conn.commit()
            self.assertEqual(store_down.down(store, 131), 132)
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (131,))
            self.assertFalse(conn.execute("SELECT name FROM sqlite_master WHERE name LIKE 'disk_%'").fetchall())
            conn.close()
