"""Reverting schema 138: turns no longer keep their bot's permissions block,
and the setting that turns it off goes."""
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromPermissions(unittest.TestCase):
    def test_downgrade_drops_the_blocks_and_the_setting(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            off = json.dumps({"include_permissions_instructions": False, "network": True})
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE nodes(id INTEGER PRIMARY KEY, permissions INTEGER);"
                    "CREATE TABLE permissions(id INTEGER PRIMARY KEY AUTOINCREMENT,"
                    " text TEXT NOT NULL UNIQUE, base INTEGER NOT NULL, prefixes TEXT NOT NULL);"
                    "CREATE INDEX nodes_permissions ON nodes(permissions) WHERE permissions IS NOT NULL;"
                    "CREATE TABLE bots(name TEXT PRIMARY KEY, settings TEXT, configure_pending TEXT, creation TEXT);"
                    "INSERT INTO permissions VALUES (1, '<permissions instructions>', 7, '[]');"
                    "INSERT INTO nodes VALUES (1, 1), (2, NULL);"
                    "PRAGMA user_version=138;")
                conn.execute("INSERT INTO bots VALUES ('Bob', ?, ?, ?)",
                             (off, json.dumps({"settings": json.loads(off)}),
                              json.dumps({"request": {"settings": json.loads(off)}})))
                conn.commit()
            self.assertEqual(store_down.down(str(path), 137), 138)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (137,))
                self.assertEqual(conn.execute(
                    "SELECT name FROM sqlite_master WHERE name LIKE '%permissions%'").fetchall(), [])
                self.assertEqual(conn.execute("SELECT * FROM nodes").fetchall(), [(1,), (2,)])
                settings, pending, creation = conn.execute(
                    "SELECT settings,configure_pending,creation FROM bots").fetchone()
                self.assertEqual(json.loads(settings), {"network": True})
                self.assertEqual(json.loads(pending), {"settings": {"network": True}})
                self.assertEqual(json.loads(creation), {"request": {"settings": {"network": True}}})


if __name__ == "__main__":
    unittest.main()
