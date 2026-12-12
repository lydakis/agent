"""The way back from schema 128's indexes: the partial indexes for open
agents and unheld ready messages go, and `events_kind_bot_cursor` goes
back to `events_kind_cursor`."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromIndexes(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE bots(name TEXT PRIMARY KEY, id INTEGER NOT NULL, created_by_id INTEGER, closed_ms INTEGER);"
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, status TEXT NOT NULL, held TEXT);"
            "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, bot TEXT NOT NULL, kind TEXT NOT NULL);"
            "CREATE INDEX bots_open ON bots(name) WHERE closed_ms IS NULL;"
            "CREATE INDEX bots_open_maker ON bots(created_by_id, name) WHERE closed_ms IS NULL AND created_by_id IS NOT NULL;"
            "CREATE INDEX messages_unheld_ready ON messages(id) WHERE status='ready' AND held IS NULL;"
            "CREATE INDEX events_kind_bot_cursor ON events(kind,id,bot);"
            "INSERT INTO bots VALUES ('shop.lead',1,NULL,NULL),('shop.old',2,1,100);"
            "INSERT INTO messages VALUES (1,'ready',NULL);"
            "INSERT INTO events(bot,kind) VALUES ('shop.lead','done');"
            "PRAGMA user_version=128;")
        conn.close()

    def test_schema_128_indexes_revert_to_127(self):
        self.assertEqual(store_down.down(self.store, 127), 128)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (127,))
            indexes = {
                row[0]: row[1]
                for row in conn.execute("SELECT name, sql FROM sqlite_master WHERE type='index'")
            }
            for dropped in ("bots_open", "bots_open_maker", "messages_unheld_ready", "events_kind_bot_cursor"):
                self.assertNotIn(dropped, indexes)
            self.assertIn("events_kind_cursor", indexes)
            self.assertIn("(kind,id)", indexes["events_kind_cursor"].replace(" ", ""))
            self.assertEqual(conn.execute("SELECT name,id FROM bots ORDER BY id").fetchall(),
                             [("shop.lead", 1), ("shop.old", 2)])
            self.assertEqual(conn.execute("SELECT bot,kind FROM events").fetchall(),
                             [("shop.lead", "done")])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
