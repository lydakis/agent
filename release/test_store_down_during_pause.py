"""The way back from messages the person sent while the daemon was paused
(schema 137): messages no longer say so."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromDuringPause(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, text TEXT NOT NULL, during_pause INTEGER);"
            "INSERT INTO messages VALUES (1,'why did you pull the cord?',1),(2,'hello',NULL);"
            "PRAGMA user_version=137;")
        conn.close()

    def test_messages_no_longer_say_they_were_sent_during_a_pause(self):
        self.assertEqual(store_down.down(self.store, 136), 137)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (136,))
            columns = {row[1] for row in conn.execute("PRAGMA table_info(messages)")}
            self.assertNotIn("during_pause", columns)
            self.assertEqual(conn.execute("SELECT id,text FROM messages ORDER BY id").fetchall(),
                             [(1, "why did you pull the cord?"), (2, "hello")])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
