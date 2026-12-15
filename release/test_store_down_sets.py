"""The way back from tool sets (schema 121): each agent keeps the tools it
has as its own list, and what it chose goes."""
import hashlib
import json
import sqlite3
import unittest
from unittest.mock import patch

import store_down


def tool(name, description="A tool."):
    return {"name": name, "description": description, "parameters": {"type": "object"}}


def kept(conn, tools):
    text = json.dumps(tools, separators=(",", ":"))
    digest = hashlib.sha256(text.encode()).hexdigest()
    conn.execute("INSERT OR IGNORE INTO tool_lists(digest,tools) VALUES (?,?)", (digest, text))
    return digest


class BackFromSets(unittest.TestCase):
    def setUp(self):
        self.conn = sqlite3.connect(":memory:", isolation_level=None)
        self.addCleanup(self.conn.close)
        self.conn.executescript(
            "CREATE TABLE tool_lists(digest TEXT PRIMARY KEY, tools TEXT NOT NULL);"
            "CREATE TABLE tool_sets(name TEXT PRIMARY KEY, digest TEXT NOT NULL,"
            " inherit INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;"
            "CREATE TABLE turn_sets(turn INTEGER PRIMARY KEY, sets TEXT NOT NULL);"
            "CREATE TABLE bots(id INTEGER PRIMARY KEY, name TEXT, declared TEXT,"
            " configure_pending TEXT, tool_choice TEXT, gates TEXT, settings TEXT);")

    def add(self, name, own=None, choice=None, pending=None):
        digest = kept(self.conn, own) if own else None
        self.conn.execute("INSERT INTO bots(name,declared,tool_choice,configure_pending) VALUES (?,?,?,?)",
                          (name, digest, json.dumps(choice) if choice else None,
                           json.dumps(pending) if pending else None))

    def tools(self, name):
        (digest,) = self.conn.execute("SELECT declared FROM bots WHERE name=?", (name,)).fetchone()
        if digest is None:
            return []
        (text,) = self.conn.execute("SELECT tools FROM tool_lists WHERE digest=?", (digest,)).fetchone()
        self.assertEqual(hashlib.sha256(text.encode()).hexdigest(), digest)
        return [(t["name"], t["description"]) for t in json.loads(text)]

    def test_each_agent_keeps_the_tools_it_has_as_its_own_list(self):
        base = kept(self.conn, [tool("memory"), tool("exec", "Run.")])
        later = kept(self.conn, [tool("exec", "Run it.")])
        self.conn.executemany("INSERT INTO tool_sets(name,digest) VALUES (?,?)", [("base", base), ("later", later)])
        self.add("Lead", own=[tool("note")], choice={"sets": ["base", "later", "gone"]})
        self.add("Task", choice={"sets": ["base"], "select": {"remove": ["exec"]}})
        self.add("Exact", own=[tool("private")], choice={"sets": ["base"], "select": ["memory"]})
        self.add("Plain", own=[tool("note")])
        self.add("Kept", own=[tool("note")], pending={"sets": ["later"], "instructions": "Hi."})
        # One that follows a set, with a configure kept that only declares.
        self.add("Declares", own=[tool("note")], choice={"sets": ["later"]},
                 pending={"declare": [tool("private")], "instructions": "Hi."})
        # A running turn was kept to the sets as they were before one changed.
        shown = kept(self.conn, [tool("exec", "Run, as it was.")])
        self.conn.execute("INSERT INTO turn_sets(turn,sets) VALUES (7,?)",
                          (json.dumps({"base": [base, True], "later": [shown, True]}),))
        store_down.back_121(self.conn)
        self.assertEqual(self.tools("Lead"), [("memory", "A tool."), ("exec", "Run it."), ("note", "A tool.")])
        self.assertEqual(self.tools("Task"), [("memory", "A tool.")])
        self.assertEqual(self.tools("Exact"), [("memory", "A tool.")])
        self.assertEqual(self.tools("Plain"), [("note", "A tool.")])
        # A configure kept for a turn's end that chose is taken in, and the
        # rest of it stays for that end.
        self.assertEqual(self.tools("Kept"), [("exec", "Run it."), ("note", "A tool.")])
        (pending,) = self.conn.execute("SELECT configure_pending FROM bots WHERE name='Kept'").fetchone()
        self.assertEqual(json.loads(pending), {"instructions": "Hi."})
        self.assertEqual(self.tools("Declares"), [("exec", "Run it."), ("private", "A tool.")])
        (pending,) = self.conn.execute("SELECT configure_pending FROM bots WHERE name='Declares'").fetchone()
        self.assertEqual(json.loads(pending), {"instructions": "Hi."})
        # The sets go, and lists no agent holds go with them.
        columns = [row[1] for row in self.conn.execute("PRAGMA table_info(bots)")]
        self.assertNotIn("tool_choice", columns)
        self.assertEqual(self.conn.execute("SELECT name FROM sqlite_master WHERE name IN ('tool_sets','turn_sets')")
                         .fetchall(), [])
        held = {d for (d,) in self.conn.execute("SELECT declared FROM bots WHERE declared IS NOT NULL")}
        listed = {d for (d,) in self.conn.execute("SELECT digest FROM tool_lists")}
        self.assertEqual(listed, held)

    def test_a_configure_kept_for_a_turn_s_end_loses_its_sandboxed_text(self):
        boxed = {**tool("run", "Runs."), "description_sandboxed": "Runs boxed."}
        given = kept(self.conn, [boxed])
        # Agents that chose no set, each with a configure kept that declares
        # a tool with text for a sandbox: as a list, and by digest.
        self.add("Listed", own=[tool("note")], pending={"declare": [boxed], "instructions": "Hi."})
        self.add("ByDigest", own=[tool("note")], pending={"declare": given})
        self.conn.execute("UPDATE bots SET settings='{\"sandbox\":\"read-only\"}' WHERE name='ByDigest'")
        store_down.back_121(self.conn)
        self.assertEqual(self.tools("Listed"), [("note", "A tool.")])
        pending = dict(self.conn.execute("SELECT name,configure_pending FROM bots"))
        self.assertEqual(json.loads(pending["Listed"]),
                         {"declare": [tool("run", "Runs.")], "instructions": "Hi."})
        digest = json.loads(pending["ByDigest"])["declare"]
        (text,) = self.conn.execute("SELECT tools FROM tool_lists WHERE digest=?", (digest,)).fetchone()
        self.assertEqual(json.loads(text), [tool("run", "Runs boxed.")])
        self.assertEqual(self.conn.execute("SELECT count(*) FROM tool_lists WHERE tools LIKE "
                                           "'%description_sandboxed%'").fetchone(), (0,))

    def test_a_gate_kept_for_a_turn_s_end_names_the_tools_of_its_sets(self):
        acts = kept(self.conn, [tool("browser"), tool("desktop")])
        self.conn.execute("INSERT INTO tool_sets(name,digest) VALUES ('acts',?)", (acts,))
        self.add("Lead", own=[tool("note")], choice={"sets": ["acts"]},
                 pending={"approve": ["note"], "approve_sets": ["acts"], "approver": "manual"})
        self.add("Other", own=[tool("note")],
                 pending={"approve_sets": ["acts"], "approver": "manual", "approve_expire_ms": 5})
        store_down.back_121(self.conn)
        (pending,) = self.conn.execute("SELECT configure_pending FROM bots WHERE name='Lead'").fetchone()
        self.assertEqual(json.loads(pending), {"approve": ["note", "browser", "desktop"], "approver": "manual"})
        # One that follows none of them would hold nothing: no gate.
        (pending,) = self.conn.execute("SELECT configure_pending FROM bots WHERE name='Other'").fetchone()
        self.assertEqual(json.loads(pending), {"approve": []})

class SonnysRecord(unittest.TestCase):
    def test_a_partly_converted_store_forgets_its_preflight_with_the_step(self):
        import tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as folder:
            record = Path(folder) / "state.sqlite.sonny-migrated"
            record.write_text('other\ntool-sets:["memory"]\n')
            store_down.forget(record, "ask-relations")
            self.assertIn("memory", record.read_text())
            store_down.forget(record, "tool-sets")
            self.assertEqual(record.read_text(), "other\n")

    def test_the_record_of_moving_onto_sets_loses_that_line_alone(self):
        import os
        import tempfile
        with tempfile.TemporaryDirectory() as folder:
            record = os.path.join(folder, "state.sqlite.sonny-migrated")
            before = "cleanup-moved\ntool-sets\nstart-gone\n"
            with open(record, "w") as f:
                f.write(before)
            with patch.object(os, "fsync", side_effect=OSError("disk full")):
                with self.assertRaisesRegex(OSError, "disk full"):
                    store_down.forget(record, "tool-sets")
            with open(record) as f:
                self.assertEqual(f.read(), before)
            self.assertEqual(os.listdir(folder), [os.path.basename(record)])
            store_down.forget(record, "tool-sets")
            with open(record) as f:
                self.assertEqual(f.read(), "cleanup-moved\nstart-gone\n")
            # None to forget, or no record: nothing changes.
            store_down.forget(record, "tool-sets")
            store_down.forget(os.path.join(folder, "missing"), "tool-sets")
            self.assertFalse(os.path.exists(os.path.join(folder, "missing")))



if __name__ == "__main__":
    unittest.main()
