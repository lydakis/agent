"""An older daemon cannot supervise commands waiting on disk."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

import store_down


class BackFromDisk(unittest.TestCase):
    def test_an_uncaptured_step_must_be_recovered_before_downgrade(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory) / "state.sqlite"
            conn = sqlite3.connect(store)
            conn.executescript(
                "CREATE TABLE disk_preflight(audit INTEGER PRIMARY KEY);"
                "INSERT INTO disk_preflight VALUES(3); PRAGMA user_version=134;")
            for dry in (True, False):
                with self.assertRaisesRegex(SystemExit, "recover pending disk"):
                    store_down.down(store, 133, dry=dry)
            self.assertEqual(conn.execute('SELECT audit FROM disk_preflight').fetchall(), [(3,)])
            conn.execute('DELETE FROM disk_preflight')
            conn.commit()
            self.assertEqual(store_down.down(store, 133), 134)
            self.assertFalse(conn.execute("SELECT 1 FROM sqlite_master WHERE name='disk_preflight'").fetchall())
            conn.close()

    def test_only_the_projection_goes_on_the_way_back_to_132(self):
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory) / "state.sqlite"
            conn = sqlite3.connect(store)
            conn.executescript(
                "CREATE TABLE disk_waits(process INTEGER PRIMARY KEY,request TEXT);"
                "CREATE TABLE disk_probes(process INTEGER PRIMARY KEY);"
                "CREATE TRIGGER disk_promote AFTER UPDATE ON disk_waits BEGIN SELECT 1; END;"
                "INSERT INTO disk_waits VALUES(9,'kept'); INSERT INTO disk_probes VALUES(9);"
                "PRAGMA user_version=133;")
            self.assertEqual(store_down.down(store, 132), 133)
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (132,))
            self.assertEqual(conn.execute("SELECT * FROM disk_waits").fetchall(), [(9, 'kept')])
            self.assertFalse(conn.execute("SELECT 1 FROM sqlite_master WHERE name IN ('disk_probes','disk_promote')").fetchall())
            conn.close()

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
