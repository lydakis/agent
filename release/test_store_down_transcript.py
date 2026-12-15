"""The way back from a spoken message's voice conversation (schema 129):
messages no longer carry the talk they came out of."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromTranscript(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, text TEXT NOT NULL, spoken INTEGER,"
            " transcript TEXT);"
            "INSERT INTO messages VALUES (1,'Add the branch to the footer',1,"
            "'user: the branch in the footer\nassistant: Send that?\nuser: yes'),"
            "(2,'and the docs',1,NULL),(3,'no, wait',NULL,NULL);"
            "PRAGMA user_version=129;")
        conn.close()

    def test_messages_keep_their_words_and_lose_the_talk(self):
        self.assertEqual(store_down.down(self.store, 128), 129)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (128,))
            columns = {row[1] for row in conn.execute("PRAGMA table_info(messages)")}
            self.assertNotIn("transcript", columns)
            self.assertEqual(conn.execute("SELECT id,text,spoken FROM messages ORDER BY id").fetchall(),
                             [(1, "Add the branch to the footer", 1), (2, "and the docs", 1),
                              (3, "no, wait", None)])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
