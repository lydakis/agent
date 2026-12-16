"""Reverting schema 133: bots no longer have the interrupt_agent tool."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromInterruptAgent(unittest.TestCase):
    def test_downgrade_drops_the_tool_wherever_it_stands_in_the_list(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE bots(name TEXT PRIMARY KEY, tools TEXT NOT NULL);"
                    "INSERT INTO bots VALUES ('p.lead','read,close_agent,interrupt_agent');"
                    "INSERT INTO bots VALUES ('p.fix','interrupt_agent,read');"
                    "INSERT INTO bots VALUES ('p.mid','read,interrupt_agent,wait');"
                    "INSERT INTO bots VALUES ('p.plain','read,wait');"
                    "PRAGMA user_version=133;")
            self.assertEqual(store_down.down(str(path), 132), 133)
            with closing(sqlite3.connect(path)) as conn:
                self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (132,))
                self.assertEqual(
                    dict(conn.execute("SELECT name, tools FROM bots")),
                    {"p.lead": "read,close_agent", "p.fix": "read",
                     "p.mid": "read,wait", "p.plain": "read,wait"})


if __name__ == "__main__":
    unittest.main()
