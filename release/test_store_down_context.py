"""The way back from each agent's context kept on its row (schema 127):
the columns go, and every agent and its other columns stay."""
import os
import sqlite3
import tempfile
import unittest

import store_down


class BackFromContext(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.store = os.path.join(self.dir.name, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript(
            "CREATE TABLE bots(name TEXT PRIMARY KEY, id INTEGER NOT NULL, tokens_used INTEGER,"
            " context_tokens INTEGER, context_window INTEGER);"
            "INSERT INTO bots VALUES ('shop.lead',1,9000,4200,200000),('shop.task',2,0,NULL,NULL);"
            "PRAGMA user_version=127;")
        conn.close()

    def test_agents_no_longer_keep_their_context(self):
        self.assertEqual(store_down.down(self.store, 126), 127)
        conn = sqlite3.connect(self.store)
        try:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (126,))
            columns = {row[1] for row in conn.execute("PRAGMA table_info(bots)")}
            self.assertNotIn("context_tokens", columns)
            self.assertNotIn("context_window", columns)
            self.assertEqual(conn.execute("SELECT name,id,tokens_used FROM bots ORDER BY id").fetchall(),
                             [("shop.lead", 1, 9000), ("shop.task", 2, 0)])
        finally:
            conn.close()


if __name__ == "__main__":
    unittest.main()
