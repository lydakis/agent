"""The way back from messages sent in the person's place (schema 129):
messages no longer say so."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromAsPerson(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, text TEXT NOT NULL, origin TEXT, as_person INTEGER);"
            "INSERT INTO messages VALUES (1,'run the nightly check','automation',1),(2,'a note','lookout',NULL);"
            "PRAGMA user_version=129;")
        conn.close()

    def test_messages_no_longer_say_they_were_sent_in_the_person_s_place(self):
        self.assertEqual(store_down.down(self.store, 128), 129)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (128,))
            columns = {row[1] for row in conn.execute("PRAGMA table_info(messages)")}
            self.assertNotIn("as_person", columns)
            self.assertEqual(conn.execute("SELECT id,origin FROM messages ORDER BY id").fetchall(),
                             [(1, "automation"), (2, "lookout")])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
