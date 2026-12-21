"""Reverting schema 137: the hosts sandboxed calls reached go, with the step index; their calls stay."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromAuditHosts(unittest.TestCase):
    def test_downgrade_drops_the_hosts_and_keeps_the_calls(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE audit(id INTEGER PRIMARY KEY AUTOINCREMENT, turn INTEGER, call_id TEXT,"
                    " step TEXT, tool TEXT NOT NULL);"
                    "CREATE INDEX audit_steps ON audit(turn,call_id,step) WHERE step IS NOT NULL;"
                    "CREATE TABLE audit_hosts(audit INTEGER NOT NULL, host TEXT NOT NULL,"
                    " port INTEGER NOT NULL, protocol TEXT NOT NULL, reason TEXT NOT NULL,"
                    " first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, count INTEGER NOT NULL,"
                    " PRIMARY KEY(audit,host,port,protocol,reason)) WITHOUT ROWID;"
                    "INSERT INTO audit(tool) VALUES ('shell');"
                    "INSERT INTO audit_hosts VALUES (1, 'example.com', 443, 'https_connect', 'allow', 5, 9, 2);"
                    "PRAGMA user_version=137;")
            self.assertEqual(store_down.down(str(path), 136), 137)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (136,))
                self.assertEqual(conn.execute(
                    "SELECT name FROM sqlite_master WHERE name IN ('audit_hosts','audit_steps')").fetchall(), [])
                self.assertEqual(conn.execute("SELECT id, tool FROM audit").fetchall(), [(1, "shell")])


if __name__ == "__main__":
    unittest.main()
