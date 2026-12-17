import contextlib
import fcntl
import glob
import hashlib
import io
import json
import os
import shutil
import sqlite3
import stat
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import store_down

# The store 0.10.2 made, kept here for the way back: tests/fixtures holds
# only the last two releases' stores, and this one stays as they move on.
FIXTURES = Path(__file__).resolve().parent / "fixtures"

UP_111 = """
DROP INDEX nodes_turn;
CREATE INDEX nodes_turn ON nodes(turn) WHERE turn IS NOT NULL;
ALTER TABLE bots ADD COLUMN family_start INTEGER;
CREATE INDEX bots_family_start ON bots(family_start) WHERE family_start IS NOT NULL;
CREATE TABLE switches(id INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id INTEGER, node INTEGER, root INTEGER, first INTEGER, left INTEGER,
    back INTEGER NOT NULL, from_provider TEXT NOT NULL, from_family TEXT NOT NULL,
    from_model TEXT NOT NULL, from_reasoning TEXT, to_provider TEXT NOT NULL,
    to_family TEXT NOT NULL, to_model TEXT NOT NULL, to_reasoning TEXT,
    compaction INTEGER, state TEXT NOT NULL, at_ms INTEGER NOT NULL);
CREATE INDEX switches_bot ON switches(bot_id,id);
CREATE INDEX switches_left ON switches(left) WHERE left IS NOT NULL;
CREATE TABLE translated(node INTEGER PRIMARY KEY, source INTEGER NOT NULL);
CREATE INDEX translated_source ON translated(source);
CREATE TABLE worded(node INTEGER PRIMARY KEY, item BLOB NOT NULL);
CREATE TABLE translating(id INTEGER PRIMARY KEY, bot_id INTEGER UNIQUE, tip INTEGER);
PRAGMA user_version=111;
"""

UP_112 = """
ALTER TABLE turns ADD COLUMN restarts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE turns ADD COLUMN restart_head INTEGER;
PRAGMA user_version=112;
"""

UP_113 = """
ALTER TABLE nodes ADD COLUMN effort TEXT;
PRAGMA user_version=113;
"""

UP_114 = """
CREATE TABLE texts(id INTEGER PRIMARY KEY, digest TEXT NOT NULL UNIQUE,
    text TEXT NOT NULL, events INTEGER NOT NULL DEFAULT 0);
CREATE TABLE kept_instructions(id INTEGER PRIMARY KEY REFERENCES bots(id),
    instructions INTEGER NOT NULL, compaction_instructions INTEGER);
ALTER TABLE nodes ADD COLUMN packed INTEGER;
ALTER TABLE bots ADD COLUMN packed_node INTEGER;
"""

UP_115 = """
CREATE TABLE stop_notes(node INTEGER PRIMARY KEY REFERENCES nodes(id));
PRAGMA user_version=115;
"""

UP_116 = """
ALTER TABLE messages ADD COLUMN speed TEXT;
ALTER TABLE turns ADD COLUMN speed TEXT;
PRAGMA user_version=116;
"""

UP_117 = """
ALTER TABLE answers ADD COLUMN parent TEXT;
ALTER TABLE answers ADD COLUMN audit INTEGER;
PRAGMA user_version=117;
"""

UP_118 = """
CREATE TABLE step_calls(id INTEGER PRIMARY KEY, turn INTEGER NOT NULL, call_id TEXT NOT NULL,
    name TEXT NOT NULL, arguments TEXT NOT NULL, output TEXT, failed INTEGER);
CREATE UNIQUE INDEX step_calls_call ON step_calls(turn,call_id);
CREATE TABLE stepped_calls(node INTEGER NOT NULL, call_id TEXT NOT NULL, turn INTEGER NOT NULL,
    PRIMARY KEY(node,call_id)) WITHOUT ROWID;
CREATE INDEX stepped_calls_turn ON stepped_calls(turn);
PRAGMA user_version=118;
"""

UP_120 = """
ALTER TABLE turns ADD COLUMN cut INTEGER NOT NULL DEFAULT 0;
CREATE TABLE cut_replies(node INTEGER PRIMARY KEY REFERENCES nodes(id), facts TEXT NOT NULL);
PRAGMA user_version=120;
"""

UP_121 = """
ALTER TABLE bots ADD COLUMN tool_choice TEXT;
CREATE TABLE tool_sets(name TEXT PRIMARY KEY, digest TEXT NOT NULL,
    inherit INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
CREATE INDEX tool_sets_digest ON tool_sets(digest);
CREATE TABLE turn_sets(turn INTEGER PRIMARY KEY, sets TEXT NOT NULL);
PRAGMA user_version=121;
"""

UP_122 = """
CREATE TABLE turn_models_tier(turn INTEGER NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    model TEXT NOT NULL, speed TEXT NOT NULL DEFAULT 'standard',
    tier TEXT NOT NULL DEFAULT 'standard', input_tokens INTEGER NOT NULL DEFAULT 0,
    cached_input_tokens INTEGER NOT NULL DEFAULT 0, cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
    timed_rounds INTEGER NOT NULL DEFAULT 0, timed_output_tokens INTEGER NOT NULL DEFAULT 0,
    model_ms INTEGER NOT NULL DEFAULT 0, first_token_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(turn,model,speed,tier)) WITHOUT ROWID;
INSERT INTO turn_models_tier(turn,model,speed,input_tokens,cached_input_tokens,cache_write_tokens,
    cache_write_1h_tokens,output_tokens,timed_rounds,timed_output_tokens,model_ms,first_token_ms)
  SELECT turn,model,speed,input_tokens,cached_input_tokens,cache_write_tokens,cache_write_1h_tokens,
    output_tokens,timed_rounds,timed_output_tokens,model_ms,first_token_ms FROM turn_models;
DROP TABLE turn_models;
ALTER TABLE turn_models_tier RENAME TO turn_models;
PRAGMA user_version=122;
"""

# What a configure kept for a turn's end carries, whole, as 113 kept it.
KEPT = {"instructions": "New rules.", "declare": [{"name": "exec", "description": "Run it."}],
        "settings": {"speed": None}}


def packer():
    """zstd as the daemon packs (level 3), or None with no module for it."""
    try:
        from compression import zstd
    except ImportError:
        pass
    else:
        return lambda item: zstd.compress(item, 3)
    try:
        import zstandard
    except ImportError:
        return None
    return zstandard.ZstdCompressor(level=3).compress


def keep(conn, text):
    digest = hashlib.sha256(text.encode()).hexdigest()
    conn.execute("INSERT OR IGNORE INTO texts(digest,text) VALUES (?,?)", (digest, text))
    return conn.execute("SELECT id FROM texts WHERE digest=?", (digest,)).fetchone()[0]


class StoreDownTest(unittest.TestCase):
    """The way back on the store 0.10.2 made; tests/test_release_stores.py
    opens what it leaves with each release's own daemon."""

    def setUp(self):
        self.folder = self.enterContext(tempfile.TemporaryDirectory())
        self.store = os.path.join(self.folder, "state.sqlite")
        conn = sqlite3.connect(self.store)
        conn.executescript((FIXTURES / "store-v0.10.2.sql").read_text())
        # 109 differs from 108 only in that no list says `lift`, as none
        # 0.10.2 wrote does.
        # 110 adds each bot's profile.
        conn.execute("ALTER TABLE bots ADD COLUMN profile TEXT")
        conn.execute("UPDATE bots SET profile='reviewer' WHERE name='Helper'")
        conn.execute("PRAGMA user_version=110")
        # 111 as the daemon makes it (src/store/db.rs), with Helper switched
        # to the other family: its newest prompt written again on a branch
        # from the root, holding the same turn, and Helper moved onto it.
        conn.executescript(UP_111)
        node, turn = conn.execute(
            "SELECT n.id,n.turn FROM nodes n JOIN turns t ON t.id=n.turn"
            " WHERE t.bot='Helper' ORDER BY n.id DESC LIMIT 1"
        ).fetchone()
        conn.execute("CREATE TEMP TABLE copy AS SELECT * FROM nodes WHERE id=?", (node,))
        conn.execute("UPDATE copy SET id=(SELECT max(id)+1 FROM nodes),parent=NULL,depth=0")
        conn.execute("INSERT INTO nodes SELECT * FROM copy")
        self.switched = conn.execute("SELECT max(id) FROM nodes").fetchone()[0]
        self.original, self.turn = node, turn
        conn.execute("UPDATE bots SET head=?1,family_start=?1 WHERE name='Helper'", (self.switched,))
        conn.execute(
            "INSERT INTO switches(bot_id,node,left,back,from_provider,from_family,from_model,"
            "to_provider,to_family,to_model,state,at_ms) SELECT id,?,?,0,'openai','responses','a',"
            "'anthropic','anthropic','b','{}',0 FROM bots WHERE name='Helper'",
            (self.switched, node),
        )
        # 112 counts each turn's cut-offs; one turn was cut off twice.
        conn.executescript(UP_112)
        conn.execute("UPDATE turns SET restarts=2,restart_head=? WHERE id=?", (self.switched, turn))
        # 113 keeps each prompt's effort on its node; the switched one asked for more.
        conn.executescript(UP_113)
        conn.execute("UPDATE nodes SET effort='high' WHERE id=?", (self.switched,))
        conn.execute(
            "UPDATE bots SET settings=json_set(coalesce(settings,'{}'),'$.namespace','fixture')"
            " WHERE name='Helper'"
        )
        conn.execute(
            "UPDATE bots SET creation=json_object('request',json_object('op','create','settings',"
            "json_object('namespace','fixture','speeds',json_object('openai/*',json_array('fast')),"
            "'sandbox','read-only'))) WHERE name='Helper'"
        )
        # 114 keeps each text bots hold once, by a small id, and packs the
        # items of agents idle a week: Helper's longest here.
        self.instructions = dict(conn.execute("SELECT id,instructions FROM bot_instructions"))
        conn.executescript(UP_114)
        for bot, text in self.instructions.items():
            conn.execute("INSERT INTO kept_instructions(id,instructions) VALUES (?,?)", (bot, keep(conn, text)))
        conn.executescript("DROP TABLE bot_instructions;"
                           "ALTER TABLE kept_instructions RENAME TO bot_instructions;"
                           "CREATE INDEX bot_instructions_text ON bot_instructions(instructions);")
        held = {"instructions": keep(conn, KEPT["instructions"]),
                "declare": keep(conn, json.dumps(KEPT["declare"], separators=(",", ":"), sort_keys=True))}
        stored = {"bot_id": 1, "running_turn": 7, "configure_pending": {"settings": {"speed": None}},
                  "texts": held}
        conn.execute("INSERT INTO events(bot,kind,data) VALUES ('Lead','configure_pending',?)",
                     (json.dumps(stored, separators=(",", ":")),))
        self.event = conn.execute("SELECT max(id) FROM events").fetchone()[0]
        self.packed_node, self.item = conn.execute(
            "SELECT n.id,n.item FROM nodes n JOIN turns t ON t.id=n.turn WHERE t.bot='Helper'"
            " ORDER BY length(n.item) DESC LIMIT 1").fetchone()
        pack = packer()
        if pack:
            conn.execute("UPDATE nodes SET item=?,packed=? WHERE id=?",
                         (pack(bytes(self.item)), len(self.item), self.packed_node))
        conn.execute("PRAGMA user_version=114")
        # 115 marks the note a stopped turn left: here, on Lead's head.
        conn.executescript(UP_115)
        self.stop_note = conn.execute("SELECT head FROM bots WHERE name='Lead'").fetchone()[0]
        conn.execute("INSERT INTO stop_notes(node) VALUES (?)", (self.stop_note,))
        # 116 keeps the speed a message names: Helper's last asked for fast.
        conn.executescript(UP_116)
        conn.execute("UPDATE messages SET speed='fast' WHERE id=?", (self.turn,))
        conn.execute("UPDATE turns SET speed='fast' WHERE id=?", (self.turn,))
        # 117 lets a command call a declared tool: one waits, beside a call
        # of the model's own.
        conn.executescript(UP_117)
        conn.execute("INSERT INTO answers(turn,call_id,tag,name,arguments,expires_ms) VALUES (?,?,?,?,?,?)",
                     (self.turn, "m1", "host", "exec", "{}", 0))
        conn.execute("INSERT INTO answers(turn,call_id,tag,name,arguments,expires_ms,parent) VALUES (?,?,?,?,?,?,?)",
                     (self.turn, "c1/c1", "host", "exec", "{}", 0, "c1"))
        # 118 keeps a script's steps with their call: one here.
        conn.executescript(UP_118)
        conn.execute("INSERT INTO step_calls(turn,call_id,name,arguments,output,failed) VALUES (?,?,?,?,?,?)",
                     (self.turn, "c1/1", "echo", "{}", "hi", 0))
        conn.execute("INSERT INTO stepped_calls(node,call_id,turn) VALUES (?,?,?)", (1, "c1", self.turn))
        # 119 lets a companion name the daemon's variables it keeps: one does.
        conn.execute("INSERT INTO companions(name,spec) VALUES (?,?)",
                     ("named", '{"command":"helper","args":[],"env":{"A":"1"},"env_vars":["SSH_AUTH_SOCK"],"cwd":null}'))
        conn.execute("INSERT INTO companions(name,spec) VALUES (?,?)",
                     ("whole", '{"command":"helper","args":[],"env":{},"cwd":null}'))
        conn.execute("PRAGMA user_version=119")
        # 120 keeps a reply the output cap cut, marked: one here.
        conn.executescript(UP_120)
        conn.execute("INSERT INTO cut_replies(node,facts) VALUES (?,?)", (1, '{"limit":"max_tokens"}'))
        conn.execute("UPDATE turns SET cut=1 WHERE id=?", (self.turn,))
        # 121 lets a bot follow tool sets: Helper follows one, above its own list.
        conn.executescript(UP_121)
        shared = '[{"name":"shared","description":"From a set.","parameters":{"type":"object"}}]'
        digest = hashlib.sha256(shared.encode()).hexdigest()
        conn.execute("INSERT INTO tool_lists(digest,tools) VALUES (?,?)", (digest, shared))
        conn.execute("INSERT INTO tool_sets(name,digest) VALUES ('base',?)", (digest,))
        conn.execute("""UPDATE bots SET tool_choice='{"sets":["base"]}' WHERE name='Helper'""")
        # 122 files long-context calls under a tier of their own: one turn
        # has both, and Helper names its thresholds.
        conn.executescript(UP_122)
        self.spent = conn.execute(
            "SELECT model,speed,input_tokens,output_tokens,timed_rounds FROM turn_models"
            " WHERE turn=? ORDER BY model,speed", (self.turn,)).fetchall()
        model, speed = self.spent[0][:2]
        conn.execute(
            "INSERT INTO turn_models(turn,model,speed,tier,input_tokens,output_tokens,timed_rounds)"
            " VALUES (?,?,?,'long',300000,10,1)", (self.turn, model, speed))
        long = '{"openai/*":272000}'
        conn.execute("UPDATE bots SET settings=json_set(coalesce(settings,'{}'),'$.long_context',json(?)),"
                     " configure_pending=json_object('settings',json_object('long_context',json(?))),"
                     " creation=json_set(creation,'$.request.settings.long_context',json(?))"
                     " WHERE name='Helper'", (long, long, long))
        conn.commit()
        conn.close()

    def read(self, sql):
        conn = sqlite3.connect(self.store)
        try:
            return conn.execute(sql).fetchall()
        finally:
            conn.close()

    def down(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            store_down.main([self.store, *args])
        return json.loads(out.getvalue())

    def test_a_bot_that_followed_a_set_keeps_its_tools_as_its_own(self):
        [(before,)] = self.read("SELECT declared FROM bots WHERE name='Helper'")
        own = json.loads(self.read(f"SELECT tools FROM tool_lists WHERE digest='{before}'")[0][0]) if before else []
        self.assertEqual(self.down("120")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(120,)])
        [(digest,)] = self.read("SELECT declared FROM bots WHERE name='Helper'")
        [(tools,)] = self.read(f"SELECT tools FROM tool_lists WHERE digest='{digest}'")
        self.assertEqual([t["name"] for t in json.loads(tools)], ["shared"] + [t["name"] for t in own])
        self.assertNotIn("tool_choice", {row[1] for row in self.read("PRAGMA table_info(bots)")})
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name LIKE 'tool_sets%'"), [])

    def test_a_failure_to_clear_sonnys_tool_set_marker_rolls_back_the_downgrade(self):
        record = Path(self.store + ".sonny-migrated")
        record.mkdir()  # Cannot read the marker.
        with self.assertRaises(IsADirectoryError):
            self.down("120")
        self.assertEqual(self.read("PRAGMA user_version"), [(122,)])
        self.assertEqual(self.read("SELECT name FROM tool_sets"), [("base",)])
        record.rmdir()
        self.assertEqual(self.down("120")["from"], 122)

    def test_a_gate_that_named_sets_names_their_tools_and_a_sandboxed_text_stays_shown(self):
        conn = sqlite3.connect(self.store)
        acts = ('[{"name":"browser","description":"Opens.","description_sandboxed":"Opens boxed.",'
                '"parameters":{"type":"object"}}]')
        digest = hashlib.sha256(acts.encode()).hexdigest()
        conn.execute("INSERT INTO tool_lists(digest,tools) VALUES (?,?)", (digest, acts))
        conn.execute("INSERT INTO tool_sets(name,digest) VALUES ('acts',?)", (digest,))
        conn.execute("""UPDATE bots SET tool_choice='{"sets":["base","acts"]}',
                        settings=json_set(coalesce(settings,'{}'),'$.sandbox','read-only'),
                        gates='[{"tag":"manual","tools":[],"sets":["acts","later"]}]' WHERE name='Helper'""")
        conn.commit()
        conn.close()
        self.down("120")
        [(declared, gates)] = self.read("SELECT declared,gates FROM bots WHERE name='Helper'")
        [(tools,)] = self.read(f"SELECT tools FROM tool_lists WHERE digest='{declared}'")
        [browser] = [t for t in json.loads(tools) if t["name"] == "browser"]
        self.assertEqual(browser, {"name": "browser", "description": "Opens boxed.",
                                   "parameters": {"type": "object"}})
        self.assertEqual(json.loads(gates), [{"tag": "manual", "tools": ["browser"]}])
        # No list left holds the field the older daemon refuses.
        self.assertEqual(self.read("SELECT count(*) FROM tool_lists WHERE tools LIKE '%description_sandboxed%'"),
                         [(0,)])

    def test_long_context_rows_sum_into_their_model_s_and_the_setting_goes(self):
        self.assertEqual(self.down("121")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(121,)])
        self.assertNotIn("tier", {row[1] for row in self.read("PRAGMA table_info(turn_models)")})
        spent = self.read(
            "SELECT model,speed,input_tokens,output_tokens,timed_rounds FROM turn_models"
            f" WHERE turn={self.turn} ORDER BY model,speed")
        (model, speed, input, output, rounds), *rest = self.spent
        self.assertEqual(spent, [(model, speed, input + 300000, output + 10, rounds + 1), *rest])
        for column, path in (("settings", "$.long_context"),
                             ("configure_pending", "$.settings.long_context"),
                             ("creation", "$.request.settings.long_context")):
            self.assertEqual(self.read(f"SELECT json_type({column},'{path}') FROM bots WHERE name='Helper'"),
                             [(None,)])
        # The rest of what the bot was made with stays.
        self.assertEqual(self.read("SELECT json_extract(creation,'$.request.settings.namespace')"
                                   " FROM bots WHERE name='Helper'"), [("fixture",)])

    def test_cut_marks_go_and_the_replies_stay(self):
        nodes = self.read("SELECT count(*) FROM nodes")
        self.assertEqual(self.down("119")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(119,)])
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name='cut_replies'"), [])
        self.assertNotIn("cut", {row[1] for row in self.read("PRAGMA table_info(turns)")})
        self.assertEqual(self.read("SELECT count(*) FROM nodes"), nodes)

    def test_companions_no_longer_name_the_variables_they_keep(self):
        self.assertEqual(self.down("118")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(118,)])
        specs = dict(self.read("SELECT name,spec FROM companions"))
        self.assertEqual(json.loads(specs["named"]),
                         {"command": "helper", "args": [], "env": {"A": "1"}, "cwd": None})
        self.assertEqual(specs["whole"], '{"command":"helper","args":[],"env":{},"cwd":null}')

    def test_kept_steps_go(self):
        self.assertEqual(self.down("117")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(117,)])
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name LIKE 'step%_calls%'"), [])

    def test_commands_calls_go(self):
        self.assertEqual(self.down("116")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(116,)])
        columns = {row[1] for row in self.read("PRAGMA table_info(answers)")}
        self.assertFalse({"parent", "audit"} & columns)
        self.assertEqual(self.read("SELECT count(*) FROM answers WHERE call_id='c1/c1'"), [(0,)])
        self.assertEqual(self.read("SELECT count(*) FROM answers WHERE call_id='m1'"), [(1,)])

    def test_messages_and_turns_lose_their_speed(self):
        self.assertEqual(self.down("115")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(115,)])
        for table in ("messages", "turns"):
            self.assertNotIn("speed", {row[1] for row in self.read(f"PRAGMA table_info({table})")})
        self.assertEqual(self.read(f"SELECT count(*) FROM turns WHERE id={self.turn}"), [(1,)])

    def test_stop_notes_stay_in_history_unmarked(self):
        node = self.read(f"SELECT item FROM nodes WHERE id={self.stop_note}")
        self.assertEqual(self.down("114")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(114,)])
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name='stop_notes'"), [])
        # The model reads the same history as before.
        self.assertEqual(self.read(f"SELECT item FROM nodes WHERE id={self.stop_note}"), node)

    @unittest.skipUnless(packer(), "needs Python 3.14, or the zstandard module")
    def test_packed_messages_and_texts_come_back_whole(self):
        self.assertEqual(self.read(f"SELECT packed FROM nodes WHERE id={self.packed_node}"), [(len(self.item),)])
        self.assertEqual(self.down("113")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(113,)])
        self.assertEqual(self.read(f"SELECT item FROM nodes WHERE id={self.packed_node}"), [(self.item,)])
        self.assertNotIn("packed", {row[1] for row in self.read("PRAGMA table_info(nodes)")})
        self.assertNotIn("packed_node", {row[1] for row in self.read("PRAGMA table_info(bots)")})
        self.assertEqual(dict(self.read("SELECT id,instructions FROM bot_instructions")), self.instructions)
        [(data,)] = self.read(f"SELECT data FROM events WHERE id={self.event}")
        self.assertEqual(json.loads(data), {"bot_id": 1, "running_turn": 7, "configure_pending": KEPT})
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name LIKE 'texts%'"
                                   " OR name LIKE 'bot_instructions_%'"), [])

    def test_packed_messages_need_a_way_to_unpack(self):
        if not packer():
            self.skipTest("nothing here packs")
        real = store_down.unpacker
        store_down.unpacker = lambda: None
        try:
            with self.assertRaises(SystemExit) as refused:
                self.down("113")
        finally:
            store_down.unpacker = real
        self.assertIn("packed messages need Python 3.14", str(refused.exception))
        # Taken back as one transaction: the store is as it was.
        self.assertEqual(self.read("PRAGMA user_version"), [(122,)])

    def test_prompts_lose_their_effort(self):
        self.assertEqual(self.down("112")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(112,)])
        self.assertNotIn("effort", {row[1] for row in self.read("PRAGMA table_info(nodes)")})
        self.assertEqual(self.read(f"SELECT count(*) FROM nodes WHERE id={self.switched}"), [(1,)])

    def test_turns_lose_their_count_of_cut_offs(self):
        self.assertEqual(self.down("111")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(111,)])
        columns = {row[1] for row in self.read("PRAGMA table_info(turns)")}
        self.assertFalse({"restarts", "restart_head"} & columns)
        self.assertEqual(self.read(f"SELECT count(*) FROM turns WHERE id={self.turn}"), [(1,)])

    def test_a_switched_agent_stays_where_it_is_and_each_turn_has_one_node(self):
        self.assertEqual(self.down("110")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(110,)])
        self.assertEqual(self.read(f"SELECT id FROM nodes WHERE turn={self.turn}"), [(self.switched,)])
        self.assertEqual(self.read(f"SELECT turn FROM nodes WHERE id={self.original}"), [(None,)])
        self.assertEqual(self.read("SELECT head FROM bots WHERE name='Helper'"), [(self.switched,)])
        self.assertNotIn("family_start", {row[1] for row in self.read("PRAGMA table_info(bots)")})
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name IN ('switches','translated','translating','worded','bots_family_start')"), [])
        self.assertEqual(self.read("SELECT sql LIKE 'CREATE UNIQUE INDEX%' FROM sqlite_master WHERE name='nodes_turn'"),
                         [(1,)])

    def test_back_to_0_10_1_s_shape(self):
        self.assertEqual(self.down("106")["from"], 122)
        self.assertEqual(self.read("PRAGMA user_version"), [(106,)])
        columns = {row[1] for row in self.read("PRAGMA table_info(bots)")}
        self.assertTrue({"instructions", "compaction_instructions"} <= columns)
        self.assertNotIn("profile", columns)
        self.assertEqual(self.read("SELECT name FROM sqlite_master WHERE name='bot_instructions'"), [])
        self.assertEqual(self.read("SELECT DISTINCT instructions FROM bots"), [("Test agent.",)])
        self.assertEqual(self.read("SELECT count(*) FROM bots WHERE json_type(settings,'$.namespace') IS NOT NULL"),
                         [(0,)])
        # A keyed creation's record keeps only what 0.10.1 could have sent.
        self.assertEqual(self.read("SELECT json_extract(creation,'$.request.settings') FROM bots"
                                   " WHERE name='Helper'"), [('{"sandbox":"read-only"}',)])
        lists = self.read("SELECT tools FROM tool_lists")
        self.assertTrue(lists and all('"yields"' not in tools for (tools,) in lists))
        self.assertTrue(any('"lift":true' in tools for (tools,) in lists))
        # Every bot names a list the store keeps.
        self.assertEqual(self.read("SELECT count(*) FROM bots WHERE declared IS NOT NULL"
                                   " AND declared NOT IN (SELECT digest FROM tool_lists)"), [(0,)])
        self.assertEqual(len(glob.glob(self.store + ".schema-122.*.backup")), 1)

    def test_to_0_10_2_only_the_settings_it_refuses_go(self):
        lists = self.read("SELECT * FROM tool_lists")
        self.down("108")
        self.assertEqual(self.read("PRAGMA user_version"), [(108,)])
        self.assertEqual(self.read("SELECT * FROM tool_lists"), lists)
        self.assertNotIn("profile", {row[1] for row in self.read("PRAGMA table_info(bots)")})
        self.assertEqual(self.read("SELECT count(*) FROM bot_instructions"), [(4,)])

    def test_the_copy_has_the_stores_permissions_whatever_the_umask(self):
        # As the daemon's own copy before it migrates: a private store's
        # copy is private, and at no point readable by anyone else.
        umask = os.umask(0o022)
        self.addCleanup(os.umask, umask)
        for mode in (0o600, 0o640):
            with self.subTest(mode=oct(mode)):
                for old in glob.glob(self.store + ".*.backup"):
                    os.unlink(old)
                os.chmod(self.store, mode)
                made = []
                vacuum = store_down.back_up

                def watched(conn, store, copy):
                    real = conn.execute

                    class Conn:
                        def execute(self, sql, *args):
                            if sql.startswith("VACUUM INTO"):
                                made.append(stat.S_IMODE(os.stat(copy).st_mode))
                            return real(sql, *args)
                    return vacuum(Conn(), store, copy)

                store_down.back_up = watched
                try:
                    self.down("111")
                finally:
                    store_down.back_up = vacuum
                [copy] = glob.glob(self.store + ".schema-122.*.backup")
                self.assertEqual(stat.S_IMODE(os.stat(copy).st_mode), mode)
                # Already the store's before the copy is written.
                self.assertEqual(made, [mode])
                self.assertEqual(stat.S_IMODE(os.stat(self.store + ".owner-lock").st_mode), 0o600)
                with contextlib.closing(sqlite3.connect(copy)) as conn:
                    self.assertEqual(conn.execute("PRAGMA user_version").fetchone(), (122,))
                # The next pass starts from 122 again.
                Path(self.store).write_bytes(Path(copy).read_bytes())

    def test_a_copy_that_fails_is_removed(self):
        os.chmod(self.store, 0o600)

        def vacuum(conn, store, copy):
            class Conn:
                def execute(self, sql, *args):
                    raise sqlite3.OperationalError("disk full")
            return back_up(Conn(), store, copy)

        back_up = store_down.back_up
        store_down.back_up = vacuum
        try:
            with self.assertRaisesRegex(sqlite3.OperationalError, "disk full"):
                self.down("111")
        finally:
            store_down.back_up = back_up
        self.assertEqual(glob.glob(self.store + ".*.backup"), [])
        self.assertEqual(self.read("PRAGMA user_version"), [(122,)])

    def test_help_says_how_to_use_it(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            store_down.main(["--help"])
        self.assertIn("store_down.py STORE SCHEMA [--dry-run]", out.getvalue())

    def test_a_dry_run_writes_nothing(self):
        before = Path(self.store).read_bytes()
        self.assertTrue(self.down("106", "--dry-run")["dry_run"])
        self.assertEqual(Path(self.store).read_bytes(), before)
        self.assertEqual(glob.glob(self.store + ".*.backup"), [])

    def packed_copy(self):
        """The store as it is now, copied and packed as the daemon keeps
        its copy before it migrates: STORE.schema-122.backup.zst."""
        plain = self.store + ".plain"
        conn = sqlite3.connect(self.store)
        try:
            conn.execute("VACUUM INTO ?", (plain,))
        finally:
            conn.close()
        copy = self.store + ".schema-122.backup.zst"
        try:
            from compression import zstd
        except ImportError:
            import zstandard
            with open(plain, "rb") as source, open(copy, "wb") as out:
                zstandard.ZstdCompressor(level=3, write_checksum=True).copy_stream(source, out)
        else:
            options = {zstd.CompressionParameter.compression_level: 3,
                       zstd.CompressionParameter.checksum_flag: 1}
            with open(plain, "rb") as source, zstd.open(copy, "wb", options=options) as out:
                shutil.copyfileobj(source, out)
        os.unlink(plain)
        return copy

    @unittest.skipUnless(store_down.unpacked_file(), "needs Python 3.14, or the zstandard module")
    def test_a_packed_copy_takes_the_stores_place_and_the_store_is_kept_aside(self):
        os.chmod(self.store, 0o640)
        before = self.read("SELECT id,item FROM nodes ORDER BY id")
        copy = self.packed_copy()
        # Work the daemon did after the copy, which the copy does not hold.
        conn = sqlite3.connect(self.store)
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("DELETE FROM nodes WHERE id=?", (self.original,))
        conn.commit()
        conn.close()
        out = self.down("--restore", copy)
        self.assertEqual((out["schema"], out["dry_run"]), (122, False))
        self.assertEqual(self.read("SELECT id,item FROM nodes ORDER BY id"), before)
        self.assertEqual(self.read("PRAGMA integrity_check"), [("ok",)])
        self.assertEqual(stat.S_IMODE(os.stat(self.store).st_mode), 0o640)
        # The store as it was is aside, the later work in it.
        [aside] = glob.glob(self.store + ".schema-122.*.backup")
        self.assertTrue(os.path.samefile(out["store_copy"], aside))
        with contextlib.closing(sqlite3.connect(aside)) as conn:
            self.assertEqual(conn.execute("SELECT count(*) FROM nodes WHERE id=?", (self.original,)).fetchone(),
                             (0,))
        self.assertTrue(os.path.exists(copy))
        self.assertEqual(list(Path(self.folder).glob(".agent-restore-*")), [])

    def test_an_unpacked_copy_from_an_older_release_is_put_back_too(self):
        before = self.read("SELECT id,item FROM nodes ORDER BY id")
        copy = self.store + ".schema-115.backup"
        conn = sqlite3.connect(self.store)
        conn.execute("VACUUM INTO ?", (copy,))
        conn.execute("DELETE FROM nodes WHERE id=?", (self.original,))
        conn.commit()
        conn.close()
        # Two restores in the same second must keep a separate backup each time.
        with patch.object(store_down.time, "time", return_value=1_000_000):
            first = self.down("--restore", copy)
            second = self.down("--restore", copy)
        self.assertEqual((first["schema"], second["schema"]), (122, 122))
        self.assertNotEqual(first["store_copy"], second["store_copy"])
        self.assertEqual(self.read("SELECT id,item FROM nodes ORDER BY id"), before)

    def test_restore_keeps_a_copy_named_like_the_staging_file(self):
        copy = self.store + ".restore.partial"
        with contextlib.closing(sqlite3.connect(self.store)) as conn:
            conn.execute("VACUUM INTO ?", (copy,))
            conn.execute("DELETE FROM nodes WHERE id=?", (self.original,))
            conn.commit()
        saved = Path(copy).read_bytes()
        current = Path(self.store).read_bytes()
        os.chmod(self.store, 0o640)
        self.assertTrue(self.down("--restore", copy, "--dry-run")["dry_run"])
        self.assertEqual(Path(self.store).read_bytes(), current)
        self.assertEqual(Path(copy).read_bytes(), saved)
        self.assertEqual(self.down("--restore", copy)["schema"], 122)
        self.assertEqual(Path(self.store).read_bytes(), saved)
        self.assertEqual(Path(copy).read_bytes(), saved)
        self.assertEqual(stat.S_IMODE(os.stat(self.store).st_mode), 0o640)

    @unittest.skipUnless(store_down.unpacked_file(), "needs Python 3.14, or the zstandard module")
    def test_a_copy_that_does_not_unpack_whole_changes_nothing(self):
        copy = self.packed_copy()
        data = Path(copy).read_bytes()
        # A byte flipped in the middle: the frame's checksum fails.
        Path(copy).write_bytes(data[:len(data) // 2] + bytes([data[len(data) // 2] ^ 1]) + data[len(data) // 2 + 1:])
        before = Path(self.store).read_bytes()
        with self.assertRaises(Exception):
            self.down("--restore", copy)
        self.assertEqual(Path(self.store).read_bytes(), before)
        self.assertEqual(glob.glob(self.store + ".*.backup"), [])
        self.assertEqual(list(Path(self.folder).glob(".agent-restore-*")), [])

    @unittest.skipUnless(store_down.unpacked_file(), "needs Python 3.14, or the zstandard module")
    def test_a_dry_restore_checks_the_copy_and_changes_nothing(self):
        copy = self.packed_copy()
        before = Path(self.store).read_bytes()
        out = self.down("--restore", copy, "--dry-run")
        self.assertEqual((out["schema"], out["store_copy"], out["dry_run"]), (122, None, True))
        self.assertEqual(Path(self.store).read_bytes(), before)
        self.assertEqual(glob.glob(self.store + ".*.backup"), [])
        self.assertEqual(list(Path(self.folder).glob(".agent-restore-*")), [])

    @unittest.skipUnless(store_down.unpacked_file(), "needs Python 3.14, or the zstandard module")
    def test_a_copy_in_a_folder_whose_name_means_something_in_a_uri_is_put_back(self):
        folder = os.path.join(self.folder, "stores #1 ?a=b %20")
        os.mkdir(folder)
        store = os.path.join(folder, "state.sqlite")
        os.rename(self.store, store)
        self.store = store
        copy = self.packed_copy()
        out = self.down("--restore", copy)
        self.assertEqual((out["schema"], out["dry_run"]), (122, False))
        self.assertEqual(self.read("PRAGMA integrity_check"), [("ok",)])

    def test_an_empty_copy_is_refused_and_changes_nothing(self):
        copy = self.store + ".schema-115.backup"
        Path(copy).write_bytes(b"")
        before = Path(self.store).read_bytes()
        with self.assertRaisesRegex(SystemExit, "is not a store the daemon kept"):
            self.down("--restore", copy)
        self.assertEqual(Path(self.store).read_bytes(), before)
        self.assertEqual(glob.glob(self.store + ".*.backup"), [copy])
        self.assertEqual(list(Path(self.folder).glob(".agent-restore-*")), [])

    def test_a_restore_onto_a_held_store_is_refused(self):
        copy = self.store + ".schema-115.backup"
        conn = sqlite3.connect(self.store)
        conn.execute("VACUUM INTO ?", (copy,))
        conn.close()
        before = Path(self.store).read_bytes()
        with open(self.store + ".owner-lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(SystemExit, "a daemon holds this store"):
                self.down("--restore", copy)
        self.assertEqual(Path(self.store).read_bytes(), before)

    def test_a_held_store_or_a_schema_out_of_reach_is_refused(self):
        with open(self.store + ".owner-lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(SystemExit, "a daemon holds this store"):
                self.down("106")
        for to in ("105", "123"):
            with self.assertRaisesRegex(SystemExit, "goes back to 106 through 122"):
                self.down(to)
        os.link(self.store, self.store + ".alias")
        with self.assertRaisesRegex(SystemExit, "another hard link"):
            self.down("106")
        self.assertEqual(self.read("PRAGMA user_version"), [(122,)])



class PackedStepsDownTest(unittest.TestCase):
    """135 -> 134 on the two tables it changes: every packed argument and
    output back to the text it was, and the columns gone."""

    def setUp(self):
        self.conn = sqlite3.connect(":memory:")
        self.conn.executescript(
            "CREATE TABLE bots(id INTEGER PRIMARY KEY, name TEXT, packed_turn INTEGER, packed_step TEXT);"
            "CREATE TABLE step_calls(id INTEGER PRIMARY KEY, turn INTEGER NOT NULL, call_id TEXT NOT NULL,"
            "    name TEXT NOT NULL, arguments TEXT NOT NULL, output TEXT, failed INTEGER,"
            "    arguments_packed INTEGER, output_packed INTEGER);"
            "INSERT INTO bots VALUES (1,'Bob',7,'script-0/2');")
        self.rows = [(1, '{"patch":"' + "+ a line\\n" * 300 + '"}', "applied"),
                     (2, '{"cmd":"cargo test"}', "test ünïcode ... ok\n" * 300),
                     (3, "{}", None)]
        for step, arguments, output in self.rows:
            self.conn.execute("INSERT INTO step_calls(id,turn,call_id,name,arguments,output) VALUES (?,7,?,'shell',?,?)",
                              (step, f"script-0/{step}", arguments, output))

    def pack(self, step, column):
        pack = packer()
        [(text,)] = self.conn.execute(f"SELECT {column} FROM step_calls WHERE id=?", (step,))
        plain = text.encode()
        self.conn.execute(f"UPDATE step_calls SET {column}=?,{column}_packed=? WHERE id=?",
                          (pack(plain), len(plain), step))

    @unittest.skipUnless(packer(), "needs Python 3.14, or the zstandard module")
    def test_packed_steps_come_back_as_the_text_they_were(self):
        self.pack(1, "arguments")
        self.pack(2, "output")
        store_down.back_135(self.conn)
        self.assertEqual(self.conn.execute(
            "SELECT id,arguments,output FROM step_calls ORDER BY id").fetchall(), self.rows)
        self.assertEqual(self.conn.execute(
            "SELECT count(*) FROM step_calls WHERE typeof(arguments)='text'"
            " AND typeof(output) IN ('text','null')").fetchone(), (3,))
        self.assertFalse({"arguments_packed", "output_packed"}
                         & {row[1] for row in self.conn.execute("PRAGMA table_info(step_calls)")})
        self.assertFalse({"packed_turn", "packed_step"}
                         & {row[1] for row in self.conn.execute("PRAGMA table_info(bots)")})

    def test_packed_steps_need_a_way_to_unpack(self):
        if not packer():
            self.skipTest("nothing here packs")
        self.pack(2, "output")
        real = store_down.unpacker
        store_down.unpacker = lambda: None
        try:
            with self.assertRaises(SystemExit) as refused:
                store_down.back_135(self.conn)
        finally:
            store_down.unpacker = real
        self.assertIn("packed steps need Python 3.14", str(refused.exception))

    def test_with_nothing_packed_only_the_columns_go(self):
        store_down.back_135(self.conn)
        self.assertEqual(self.conn.execute(
            "SELECT id,arguments,output FROM step_calls ORDER BY id").fetchall(), self.rows)


if __name__ == "__main__":
    unittest.main()
