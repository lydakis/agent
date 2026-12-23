"""Reverting schema 139: the audit trail's index by agent goes; its rows stay."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromTheAuditIndexByAgent(unittest.TestCase):
    def test_downgrade_drops_the_index_and_keeps_the_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE audit(id INTEGER PRIMARY KEY AUTOINCREMENT, bot TEXT NOT NULL);"
                    "CREATE INDEX audit_bot ON audit(bot);"
                    "INSERT INTO audit(bot) VALUES ('p.lead');"
                    "PRAGMA user_version=139;")
            self.assertEqual(store_down.down(str(path), 138), 139)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (138,))
                self.assertEqual(conn.execute("SELECT name FROM sqlite_master WHERE type='index'").fetchall(), [])
                self.assertEqual(conn.execute("SELECT * FROM audit").fetchall(), [(1, "p.lead")])


if __name__ == "__main__":
    unittest.main()
