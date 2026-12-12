"""The way back from the history index (schema 128): the index beside the
store goes, and the store stays as it was. A copy put back in the store's
place drops it too, since it was built for the store being replaced."""
import os
import sqlite3
import tempfile
import unittest

import store_down

SIDECARS = ("-index", "-index-wal", "-index-shm")


class BackFromTheIndex(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE bots(name TEXT PRIMARY KEY, id INTEGER NOT NULL);"
            "CREATE TABLE nodes(id INTEGER PRIMARY KEY, item BLOB NOT NULL);"
            "INSERT INTO bots VALUES ('shop.lead',1);"
            "INSERT INTO nodes VALUES (1,'{}');"
            "PRAGMA user_version=128;")
        conn.close()
        for suffix in SIDECARS:
            with open(self.store + suffix, "wb") as f:
                f.write(b"index")

    def left(self):
        return [suffix for suffix in SIDECARS if os.path.exists(self.store + suffix)]

    def read(self, sql):
        conn = sqlite3.connect(self.store)
        try:
            return conn.execute(sql).fetchall()
        finally:
            conn.close()

    def test_the_index_goes_and_the_store_stays(self):
        self.assertEqual(store_down.down(self.store, 127), 128)
        self.assertEqual(self.left(), [])
        self.assertEqual(self.read("PRAGMA user_version"), [(127,)])
        self.assertEqual(self.read("SELECT id,item FROM nodes"), [(1, "{}")])

    def test_a_dry_run_keeps_the_index(self):
        store_down.down(self.store, 127, dry=True)
        self.assertEqual(self.left(), list(SIDECARS))
        self.assertEqual(self.read("PRAGMA user_version"), [(128,)])

    def test_a_copy_put_back_drops_the_index(self):
        copy = self.store + ".schema-127.backup"
        conn = sqlite3.connect(self.store)
        conn.execute("VACUUM INTO ?", (copy,))
        conn.close()
        at, _ = store_down.restore(self.store, copy)
        self.assertEqual(at, 128)
        self.assertEqual(self.left(), [])
        self.assertEqual(self.read("SELECT id FROM nodes"), [(1,)])


if __name__ == "__main__":
    unittest.main()
