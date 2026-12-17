"""Reverting schema 136: the digests the summarizer wrote of tool results go."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromDigests(unittest.TestCase):
    def test_downgrade_drops_the_digests(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE nodes(id INTEGER PRIMARY KEY);"
                    "CREATE TABLE digests(node INTEGER NOT NULL REFERENCES nodes(id),"
                    " setup INTEGER NOT NULL, text TEXT NOT NULL, until INTEGER, PRIMARY KEY(node,setup)) WITHOUT ROWID;"
                    "INSERT INTO nodes VALUES (1);"
                    "INSERT INTO digests VALUES (1, -7, 'a digest', NULL);"
                    "PRAGMA user_version=136;")
            self.assertEqual(store_down.down(str(path), 135), 136)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (135,))
                self.assertEqual(conn.execute(
                    "SELECT name FROM sqlite_master WHERE name='digests'").fetchall(), [])
                self.assertEqual(conn.execute("SELECT id FROM nodes").fetchall(), [(1,)])


if __name__ == "__main__":
    unittest.main()
