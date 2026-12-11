"""The way back from relations (schema 124): they, and what each fork read
them of, leave the store for a file beside it, which the daemon reads back
when it brings the store forward again."""
from contextlib import closing
import json
import os
import sqlite3
import stat
import tempfile
import unittest
from unittest.mock import patch

import store_down


class BackFromRelations(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE relations(id INTEGER PRIMARY KEY, bot_id INTEGER NOT NULL,"
            " kind TEXT NOT NULL, node INTEGER NOT NULL, call_id TEXT, at INTEGER, message INTEGER,"
            " body TEXT, author TEXT, request_id TEXT, written_ms INTEGER NOT NULL);"
            "CREATE INDEX relations_node ON relations(node);"
            "CREATE TABLE forks(bot_id INTEGER NOT NULL, source INTEGER NOT NULL,"
            " node INTEGER NOT NULL, upto INTEGER NOT NULL, PRIMARY KEY(bot_id,source)) WITHOUT ROWID;"
            "INSERT INTO relations VALUES (1,1,'opened',5,'call-1',5,NULL,'{\"q\":1}',"
            " '{\"from\":{\"bot\":\"Lead\",\"turn\":3}}',NULL,10);"
            "INSERT INTO relations VALUES (2,1,'answer',5,'call-1',NULL,9,NULL,NULL,NULL,11);"
            "INSERT INTO forks VALUES (2,1,5,2);"
            "PRAGMA user_version=124;")
        conn.close()
        os.chmod(self.store, 0o640)

    def test_relations_leave_for_a_file_beside_the_store(self):
        self.assertEqual(store_down.down(self.store, 123), 124)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (123,))
            self.assertEqual(conn.execute("SELECT name FROM sqlite_master WHERE name IN"
                                          " ('relations','relations_node','forks')").fetchall(), [])
        finally:
            conn.close()
        kept = self.store + ".relations.jsonl"
        self.assertEqual(stat.S_IMODE(os.stat(kept).st_mode), 0o640)
        with open(kept) as f:
            rows = [json.loads(line) for line in f]
        self.assertEqual(rows, [
            {"id": 1, "bot_id": 1, "kind": "opened", "node": 5, "call_id": "call-1", "at": 5, "message": None,
             "body": '{"q":1}', "author": '{"from":{"bot":"Lead","turn":3}}', "request_id": None,
             "written_ms": 10},
            {"id": 2, "bot_id": 1, "kind": "answer", "node": 5, "call_id": "call-1", "at": None, "message": 9,
             "body": None, "author": None, "request_id": None, "written_ms": 11},
            {"bot_id": 2, "source": 1, "node": 5, "upto": 2, "fork": True}])

    def test_sonny_s_margin_is_not_ready_going_forward(self):
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "INSERT INTO relations VALUES (3,1,'sonny.margin',5,'call-2',5,NULL,'{}',NULL,'m.5',12);"
            "INSERT INTO relations VALUES (4,1,'sonny.margin.ready',1,NULL,1,NULL,NULL,NULL,'margin-ready',13);")
        conn.close()
        store_down.down(self.store, 123)
        with open(self.store + ".relations.jsonl") as f:
            rows = [json.loads(line) for line in f]
        self.assertEqual([r.get("kind", "fork") for r in rows],
                         ["opened", "answer", "sonny.margin", "fork"])

    def test_a_failed_rename_keeps_the_relations_in_the_store(self):
        record = self.store + ".sonny-migrated"
        with open(record, "w") as f:
            f.write("ask-relations\nreaction-relations\n")
        with patch.object(os, "replace", side_effect=OSError("rename failed")):
            with self.assertRaisesRegex(OSError, "rename failed"):
                store_down.down(self.store, 123)
        with open(record) as f:
            self.assertEqual(f.read(), "ask-relations\nreaction-relations\n")
        with closing(sqlite3.connect(self.store)) as conn:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (124,))
            self.assertEqual(conn.execute("SELECT count(*) FROM relations").fetchone(), (2,))
        self.assertFalse(os.path.exists(self.store + ".relations.jsonl.partial"))
        # Tried again, every row leaves for the file.
        store_down.down(self.store, 123)
        with open(self.store + ".relations.jsonl") as f:
            rows = [json.loads(line) for line in f]
        self.assertEqual([r.get("kind", "fork") for r in rows], ["opened", "answer", "fork"])

    def test_sonny_writes_its_asks_relations_again_going_forward(self):
        record = self.store + ".sonny-migrated"
        with open(record, "w") as f:
            f.write("tool-sets\nask-relations\nreaction-relations\n")
        store_down.down(self.store, 123)
        with open(record) as f:
            self.assertEqual(f.read(), "tool-sets\n")

    def test_a_dry_run_leaves_the_relations_in_the_store(self):
        record = self.store + ".sonny-migrated"
        with open(record, "w") as f:
            f.write("ask-relations\n")
        store_down.down(self.store, 123, dry=True)
        with open(record) as f:
            self.assertEqual(f.read(), "ask-relations\n")
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("SELECT count(*) FROM relations").fetchone(), (2,))
        finally:
            conn.close()
        self.assertEqual([name for name in os.listdir(self.dir.name) if "relations.jsonl" in name], [])


if __name__ == "__main__":
    unittest.main()
