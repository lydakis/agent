"""The way back from spoken words (schema 125): messages, and the nodes
they became, no longer say their words were spoken."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromSpoken(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE messages(id INTEGER PRIMARY KEY, text TEXT NOT NULL, spoken INTEGER);"
            "CREATE TABLE senders(node INTEGER PRIMARY KEY, bot TEXT, bot_id INTEGER, turn INTEGER,"
            " origin TEXT, person TEXT, quotes TEXT, attached INTEGER, spoken INTEGER);"
            "INSERT INTO messages VALUES (1,'run the tests',1),(2,'and the docs',1),(3,'no, wait',NULL);"
            # The person's spoken words, kept for that alone; a named
            # person's; and a client's typed ones.
            "INSERT INTO senders(node,spoken) VALUES (10,1);"
            "INSERT INTO senders(node,person,spoken) VALUES (11,'ana',1);"
            "INSERT INTO senders(node,origin) VALUES (12,'schedule');"
            "PRAGMA user_version=125;")
        conn.close()

    def test_messages_and_their_nodes_no_longer_say_they_were_spoken(self):
        self.assertEqual(store_down.down(self.store, 124), 125)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (124,))
            for table in ("messages", "senders"):
                columns = {row[1] for row in conn.execute(f"PRAGMA table_info({table})")}
                self.assertNotIn("spoken", columns)
            self.assertEqual(conn.execute("SELECT count(*) FROM messages").fetchone(), (3,))
            self.assertEqual(conn.execute("SELECT node,person,origin FROM senders ORDER BY node").fetchall(),
                             [(11, "ana", None), (12, None, "schedule")])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
