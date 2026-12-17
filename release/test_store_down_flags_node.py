"""Reverting schema 135 removes only the `flags_node` index."""
from contextlib import closing
from pathlib import Path
import sqlite3
import tempfile
import unittest

import store_down


class BackFromFlagsNode(unittest.TestCase):
    def test_dry_run_and_downgrade_drop_only_flags_node(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "store.sqlite"
            with closing(sqlite3.connect(path)) as conn:
                conn.executescript(
                    "CREATE TABLE flags(bot_id INTEGER NOT NULL, flag TEXT NOT NULL,"
                    " node INTEGER NOT NULL, call_id TEXT NOT NULL, relation INTEGER NOT NULL,"
                    " PRIMARY KEY(bot_id,flag,node,call_id)) WITHOUT ROWID;"
                    "CREATE INDEX flags_flag ON flags(flag,relation,bot_id);"
                    "CREATE INDEX flags_node ON flags(node);"
                    "INSERT INTO flags VALUES (1,'needs-review',42,'c1',7);"
                    "PRAGMA user_version=135;")
            for dry in (True, False):
                self.assertEqual(store_down.down(str(path), 134, dry=dry), 135)
                with closing(sqlite3.connect(path)) as conn:
                    self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (135 if dry else 134,))
                    indexes = {r[1] for r in conn.execute("PRAGMA index_list(flags)") if r[1].startswith("flags_")}
                    self.assertEqual(indexes, {"flags_flag", "flags_node"} if dry else {"flags_flag"})
                    self.assertEqual(conn.execute("SELECT * FROM flags").fetchall(), [(1, "needs-review", 42, "c1", 7)])


if __name__ == "__main__":
    unittest.main()
