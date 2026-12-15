"""Reverting schema 129 removes only the open-bot indexes."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromOpenBots(unittest.TestCase):
    def test_dry_run_and_downgrade_preserve_the_rows_and_history_index(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            sidecar = Path(str(path) + "-index")
            sidecar.write_bytes(b"history index")
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE bots(name TEXT PRIMARY KEY, created_by_id INTEGER, closed_ms INTEGER);"
                    "CREATE INDEX bots_maker ON bots(created_by_id,name) WHERE created_by_id IS NOT NULL;"
                    "CREATE INDEX bots_open ON bots(name) WHERE closed_ms IS NULL;"
                    "CREATE INDEX bots_open_maker ON bots(created_by_id,name)"
                    " WHERE closed_ms IS NULL AND created_by_id IS NOT NULL;"
                    "INSERT INTO bots VALUES ('lead',NULL,NULL),('old',1,75);"
                    "PRAGMA user_version=129;")
            for dry in (True, False):
                self.assertEqual(store_down.down(str(path), 128, dry=dry), 129)
                with closing(sqlite3.connect(path)) as conn:
                    self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (129 if dry else 128,))
                    indexes = {r[1] for r in conn.execute("PRAGMA index_list(bots)") if r[1].startswith("bots_")}
                    self.assertEqual(indexes, {"bots_maker", "bots_open", "bots_open_maker"} if dry else {"bots_maker"})
                    self.assertEqual(conn.execute("SELECT * FROM bots ORDER BY name").fetchall(),
                                     [("lead", None, None), ("old", 1, 75)])
                self.assertEqual(sidecar.read_bytes(), b"history index")
