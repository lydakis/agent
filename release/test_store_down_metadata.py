"""The way back from metadata (schema 133): what each bot holds, and every
change of it, leave the store for a file beside it, which the daemon reads
back when it brings the store forward again."""
import json
import os
import sqlite3
import stat
import tempfile
import unittest

import store_down


class BackFromMetadata(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE bots(name TEXT PRIMARY KEY, id INTEGER, metadata TEXT);"
            "INSERT INTO bots VALUES ('Bob',1,'{\"app.title\":\"Fix the signup page\"}');"
            "CREATE TABLE metadata(bot_id INTEGER NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,"
            " PRIMARY KEY(bot_id,key)) WITHOUT ROWID;"
            "CREATE INDEX metadata_value ON metadata(key,value);"
            "CREATE TABLE metadata_changes(id INTEGER PRIMARY KEY, bot_id INTEGER NOT NULL,"
            " message INTEGER, changes TEXT NOT NULL, written_ms INTEGER NOT NULL);"
            "CREATE INDEX metadata_changes_bot ON metadata_changes(bot_id,id);"
            "INSERT INTO metadata VALUES (1,'app.title','\"Fix the signup page\"');"
            "INSERT INTO metadata_changes VALUES (1,1,NULL,'{\"app.title\":\"Fix the login page\"}',10);"
            "INSERT INTO metadata_changes VALUES (2,1,9,'{\"app.title\":\"Fix the signup page\"}',11);"
            "PRAGMA user_version=133;")
        conn.close()
        os.chmod(self.store, 0o640)

    def test_metadata_leaves_for_a_file_beside_the_store(self):
        self.assertEqual(store_down.down(self.store, 132), 133)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (132,))
            self.assertEqual(conn.execute("SELECT name FROM sqlite_master WHERE name LIKE 'metadata%'")
                             .fetchall(), [])
            self.assertEqual([row[1] for row in conn.execute("PRAGMA table_info(bots)")], ['name', 'id'])
        finally:
            conn.close()
        kept = self.store + ".metadata.jsonl"
        self.assertEqual(stat.S_IMODE(os.stat(kept).st_mode), 0o640)
        self.assertFalse(os.path.exists(kept + ".partial"))
        with open(kept) as f:
            rows = [json.loads(line) for line in f]
        self.assertEqual(rows, [
            {"bot_id": 1, "key": "app.title", "value": '"Fix the signup page"'},
            {"id": 1, "bot_id": 1, "message": None, "changes": '{"app.title":"Fix the login page"}',
             "written_ms": 10},
            {"id": 2, "bot_id": 1, "message": 9, "changes": '{"app.title":"Fix the signup page"}',
             "written_ms": 11}])

    def test_a_dry_run_keeps_the_store_and_writes_no_file(self):
        self.assertEqual(store_down.down(self.store, 132, dry=True), 133)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (133,))
            self.assertEqual(conn.execute("SELECT COUNT(*) FROM metadata").fetchone(), (1,))
        finally:
            conn.close()
        self.assertFalse(os.path.exists(self.store + ".metadata.jsonl"))
        self.assertFalse(os.path.exists(self.store + ".metadata.jsonl.partial"))


if __name__ == "__main__":
    unittest.main()
