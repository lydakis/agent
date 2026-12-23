#!/usr/bin/env python3
"""Take a stopped daemon's store back to an older release's schema.

    store_down.py STORE SCHEMA [--dry-run]
    store_down.py STORE --restore COPY [--dry-run]

The daemon brings a store forward by itself when it starts, one schema at a
time. Each of those steps has its way back here, newest first, so a release
that knows only SCHEMA opens the store with nothing lost that it can hold:

    139 -> 138  the audit trail's index by agent goes; its rows stay
    138 -> 137  turns no longer keep the permissions block their bot had as
                they started, and the `include_permissions_instructions`
                setting goes: an older release tells the model none
    137 -> 136  the hosts each sandboxed call's proxy let through or
                refused go from the audit trail; its calls stay
    136 -> 135  the digests the summarizer wrote of tool results too
                large for a summary request go: the daemon writes them
                again when a summary needs them
    135 -> 134  the packed arguments and outputs of steps scripts ran
                unpacked, byte for byte (needs Python 3.14+, or the
                zstandard module, when any is packed)
    134 -> 133  bots no longer keep metadata: each bot's keys and values,
                and every change of them, are written to
                STORE.metadata.jsonl beside the store and leave it; the
                daemon reads them back when it brings the store forward
                again
    133 -> 132  bots no longer have the interrupt_agent tool
    132 -> 131  the index of ready messages not held goes, and
                `events_kind_cursor` takes `events_kind_bot_cursor`'s place
    131 -> 130  messages no longer say a client sent them in the
                person's place: those still waiting for a turn are
                anyone's, so a running script runs on past them
    130 -> 129  spoken messages no longer carry the voice conversation
                they came out of: the model has read it already with
                those it took in, and the rest go as their words alone
    129 -> 128  the two partial indexes for open bots go
    128 -> 127  the history index beside the store (STORE-index) goes:
                an older release keeps none, and the daemon builds it
                again, in the background, when it brings the store forward
    127 -> 126  agents no longer keep how full their context is: a
                client reads it from their newest rounds again
    126 -> 125  relations no longer raise or lower flags: which flag each
                raised or lowered is written to STORE.flags.jsonl beside
                the store, which the daemon reads back when it brings the
                store forward again; each bot's flags raised now go, and
                Sonny raises its own again from its relations
    125 -> 124  messages no longer say their words were spoken: the
                model has read it already, and a client draws them as
                typed
    124 -> 123  relations between history entries, and what each fork
                read them of, are written to STORE.relations.jsonl beside
                the store and leave it; the daemon reads them back when it
                brings the store forward again
    123 -> 122  a round whose every result carries the end mark no
                longer ends its turn: a turn cut off there goes on with
                another model call, as before
    122 -> 121  each turn's spend by model and speed sums its tiers again:
                the long-context calls lose their row of their own; the
                `long_context` setting goes
    121 -> 120  tool sets go: each agent keeps the tools it has now as
                its own list, not what it chose of them; a gate that
                names sets names their tools instead, and a tool's
                sandboxed description is the description of an agent
                in a sandbox (see back_121)
    120 -> 119  replies the model's output limit cut stay in history as
                written, no longer marked as cut; what was kept beside
                them (arguments as written, unsigned thinking) and each
                turn's count of them go
    119 -> 118  companions no longer name the daemon's variables they
                keep; each gets the daemon's whole environment again
    118 -> 117  the steps scripts ran, kept with their calls, go; the
                model's history and the audit trail stay as they are
    117 -> 116  calls sandboxed commands made of their agents' tools go,
                answered or not; their audit rows stay
    116 -> 115  messages and turns no longer name the speed they asked for;
                each runs at its agent's own
    115 -> 114  the notes stopped turns left stay in history, no longer
                marked as such
    114 -> 113  packed messages unpacked; instructions, and the texts the
                events of kept configures hold, back in place of their
                digests (needs Python 3.14+, or the zstandard module, when
                any message was packed)
    113 -> 112  prompts no longer hold the effort their turn asked for
    112 -> 111  turns no longer count the daemon's process ending under them
    111 -> 110  switches between model families go; each agent stays on
                the model and history it has now (see back_111)
    110 -> 109  no `profile` on each bot
    109 -> 108  nothing: 0.10.2 (108) reads `yields`
    108 -> 107  the `namespace`, `speeds` and `context_windows` settings go
    107 -> 106  instructions back in each bot's row; `yields` is `lift` again
                (0.10.1)

Stop the daemon first (`agent shutdown`): a store a daemon holds is refused.
The store is copied beside itself to STORE.schema-FROM.TIME.backup, with
the store's own permissions, then taken back in one transaction, so a
failure leaves it as it was. Every schema change adds its way back here,
with its step in src/store/db.rs.

--restore puts one of the daemon's own copies in the store's place instead,
losing what changed since it was taken. Before the daemon migrates a store
it keeps a copy of it beside it, STORE.schema-N.backup.zst (packed with
zstd; an older release's is STORE.schema-N.backup, not packed). The
copy is unpacked beside the store and checked (it opens, passes SQLite's
integrity check, and is a versioned store with its agents), the store as
it is now is copied to STORE.schema-AT.TIME.backup as above, and only then
does the copy take the store's place, with the store's permissions; the
history index beside the store goes, built again by the daemon. A packed copy needs Python
3.14+, or the zstandard module. A release that knows schema N opens it.

Every release installs this script with its helper, store_lift_yields.py:
PREFIX/opt/sonny/libexec/ from the Linux tarball, $(brew --prefix
agent)/libexec/ from Homebrew. Run the one of the release being left, since
only it knows that release's steps.
"""

import hashlib
import json
import os
import shutil
import sqlite3
import stat
import sys
import tempfile
import time
from pathlib import Path

# Its helper is beside it wherever it is installed, which it leaves as it was.
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))

import store_lift_yields  # noqa: E402

NEWEST = 139
OLDEST = 106


def run(conn, script):
    """Each statement of `script` in the open transaction, which
    executescript would commit first."""
    for statement in script.split(";"):
        if statement.strip():
            conn.execute(statement)


def on_lineage(conn, head, node):
    """Whether `node` is `head` or one of its ancestors."""
    return conn.execute(
        "WITH RECURSIVE up(id,parent) AS (SELECT id,parent FROM nodes WHERE id=?1"
        " UNION ALL SELECT n.id,n.parent FROM nodes n JOIN up ON n.id=up.parent)"
        " SELECT EXISTS(SELECT 1 FROM up WHERE id=?2)",
        (head, node),
    ).fetchone()[0] == 1


def unpacker():
    """What unpacks a packed item, with its length: Python's own zstd from
    3.14, else the zstandard module; None with neither."""
    try:
        from compression import zstd
    except ImportError:
        pass
    else:
        return lambda packed, size: zstd.decompress(packed)
    try:
        import zstandard
    except ImportError:
        return None
    unpack = zstandard.ZstdDecompressor()
    return lambda packed, size: unpack.decompress(packed, max_output_size=size)


def unpacked_file():
    """What opens a packed copy to read it unpacked as a stream, its
    frame's checksum checked as it ends: Python's own zstd from 3.14, else
    the zstandard module; None with neither."""
    try:
        from compression import zstd
    except ImportError:
        pass
    else:
        return lambda path: zstd.open(path, "rb")
    try:
        import zstandard
    except ImportError:
        return None
    return lambda path: zstandard.open(path, "rb")


def back_139(conn):
    """The index of the audit trail's rows by their agent's name goes."""
    run(conn, "DROP INDEX audit_bot")


def back_138(conn):
    """Turns no longer keep their bot's permissions block, and the setting
    that turns it off goes."""
    run(
        conn,
        "DROP INDEX nodes_permissions;"
        "ALTER TABLE nodes DROP COLUMN permissions;"
        "DROP TABLE permissions;"
        "UPDATE bots SET settings=json_remove(settings,'$.include_permissions_instructions')"
        " WHERE json_type(settings,'$.include_permissions_instructions') IS NOT NULL;"
        "UPDATE bots SET configure_pending=json_remove(configure_pending,"
        "    '$.settings.include_permissions_instructions')"
        " WHERE json_type(configure_pending,'$.settings.include_permissions_instructions') IS NOT NULL;"
        "UPDATE bots SET creation=json_remove(creation,'$.request.settings.include_permissions_instructions')"
        " WHERE json_type(creation,'$.request.settings.include_permissions_instructions') IS NOT NULL"
    )


def back_137(conn):
    """The hosts each sandboxed call's proxy let through or refused go, with
    the index that finds a step's row of the trail; the rows stay."""
    run(conn, "DROP TABLE audit_hosts")
    run(conn, "DROP INDEX audit_steps")


def back_136(conn):
    """The digests the summarizer wrote of tool results go: a summary that
    needs one again has it written again."""
    run(conn, "DROP TABLE digests")


def back_135(conn):
    """Every packed argument and output of a step unpacked, byte for byte,
    one at a time, back to the text it was; how far packing went through
    each bot's steps goes."""
    unpack = None
    for column in ("arguments", "output"):
        ids = [row[0] for row in conn.execute(
            f"SELECT id FROM step_calls WHERE {column}_packed IS NOT NULL ORDER BY id")]
        if ids and unpack is None:
            unpack = unpacker()
            if unpack is None:
                raise SystemExit(f"{len(ids)} packed steps need Python 3.14 or later, or the zstandard module")
        for step in ids:
            packed, size = conn.execute(
                f"SELECT {column},{column}_packed FROM step_calls WHERE id=?", (step,)).fetchone()
            text = unpack(packed, size)
            if len(text) != size:
                raise SystemExit(f"step {step}'s {column} unpacks to {len(text)} bytes, not {size}")
            conn.execute(f"UPDATE step_calls SET {column}=? WHERE id=?", (text.decode(), step))
    run(
        conn,
        "ALTER TABLE step_calls DROP COLUMN arguments_packed;"
        "ALTER TABLE step_calls DROP COLUMN output_packed;"
        "ALTER TABLE bots DROP COLUMN packed_turn;"
        "ALTER TABLE bots DROP COLUMN packed_step;"
    )


def back_134(conn):
    """Bots no longer keep metadata: what each holds, and every change of
    it, leave the store for STORE.metadata.jsonl beside it, one row a
    line, with the store's permissions, and the daemon puts them back
    when it takes the store to 134 again (src/store/db.rs,
    migrate_metadata). Written beside it as STORE.metadata.jsonl.partial,
    which `down` puts in place before the store commits."""
    store = next(row[2] for row in conn.execute("PRAGMA database_list") if row[1] == "main")
    partial = f"{store}.metadata.jsonl.partial"
    if os.path.lexists(partial):
        os.unlink(partial)
    with private(partial, store) as out:
        for (bot_id, key, value) in conn.execute("SELECT bot_id,key,value FROM metadata ORDER BY bot_id,key"):
            out.write((json.dumps({"bot_id": bot_id, "key": key, "value": value}) + "\n").encode())
        for (id, bot_id, message, changes, written_ms) in conn.execute(
            "SELECT id,bot_id,message,changes,written_ms FROM metadata_changes ORDER BY id"
        ):
            line = {"id": id, "bot_id": bot_id, "message": message, "changes": changes,
                    "written_ms": written_ms}
            out.write((json.dumps(line) + "\n").encode())
        out.flush()
        os.fsync(out.fileno())
    run(conn, "DROP TABLE metadata; DROP TABLE metadata_changes; ALTER TABLE bots DROP COLUMN metadata")


def back_133(conn):
    """Bots no longer have the interrupt_agent tool, which an older
    daemon does not know."""
    conn.execute(
        "UPDATE bots SET tools=trim(replace(','||tools||',',',interrupt_agent,',','),',')"
        " WHERE ','||tools||',' LIKE '%,interrupt_agent,%'"
    )


def back_132(conn):
    """The ready messages not held lose their index, and a kind's events
    go back to `events_kind_cursor`, without the bot."""
    conn.execute("DROP INDEX messages_unheld_ready")
    conn.execute("DROP INDEX events_kind_bot_cursor")
    conn.execute("CREATE INDEX events_kind_cursor ON events(kind,id)")


def back_131(conn):
    """Messages no longer say a client sent them in the person's place."""
    run(conn, "ALTER TABLE messages DROP COLUMN as_person")


def back_130(conn):
    """Spoken messages no longer carry the voice conversation they came
    out of. Those a turn took in keep it in their node, as their words."""
    run(conn, "ALTER TABLE messages DROP COLUMN transcript")


def back_129(conn):
    """Remove only the indexes of open bots, leaving the history index."""
    conn.execute("DROP INDEX bots_open_maker")
    conn.execute("DROP INDEX bots_open")


def back_128(conn):
    """Nothing in the store: the history index beside it goes
    (`drop_index`), since an older release does not keep it up to date."""


def drop_index(store):
    """The history index beside `store` and its log go. It is derived from
    the store alone, so nothing is lost: the daemon builds it again."""
    for suffix in ("", "-wal", "-shm"):
        try:
            os.unlink(f"{store}-index{suffix}")
        except FileNotFoundError:
            pass


def back_127(conn):
    """Agents no longer keep how full their context is; the daemon reads
    it again from each one's newest round when it takes the store to 127
    again."""
    for column in ("context_tokens", "context_window"):
        run(conn, f"ALTER TABLE bots DROP COLUMN {column}")


def back_126(conn):
    """Relations no longer raise or lower flags: which flag each one
    raised or lowered leaves the store for STORE.flags.jsonl beside it,
    one relation a line, with the store's permissions, and the daemon
    puts them back when it takes the store to 126 again (src/store/db.rs,
    migrate_flags). Written beside it as STORE.flags.jsonl.partial, which
    `down` puts in place before the store commits. The flags each bot
    holds raised now go: the daemon raises them again from those
    relations."""
    store = next(row[2] for row in conn.execute("PRAGMA database_list") if row[1] == "main")
    partial = f"{store}.flags.jsonl.partial"
    if os.path.lexists(partial):
        os.unlink(partial)
    with private(partial, store) as out:
        for (id, flag, raised, applied) in conn.execute(
            "SELECT id,flag,raised,applied FROM relations WHERE flag IS NOT NULL ORDER BY id"
        ):
            line = {"id": id, "flag": flag, "raised": raised, "applied": applied}
            out.write((json.dumps(line) + "\n").encode())
        out.flush()
        os.fsync(out.fileno())
    run(conn, "DROP TABLE flags; DROP INDEX relations_flag; DROP INDEX relations_applied")
    for column in ("flag", "raised", "applied"):
        run(conn, f"ALTER TABLE relations DROP COLUMN {column}")


def back_125(conn):
    """Messages, and the nodes they became, no longer say their words
    were spoken. A node's sender row kept for that alone goes."""
    run(conn, "ALTER TABLE messages DROP COLUMN spoken")
    run(
        conn,
        "DELETE FROM senders WHERE spoken IS NOT NULL AND bot IS NULL AND origin IS NULL"
        " AND person IS NULL AND quotes IS NULL AND attached IS NULL",
    )
    run(conn, "ALTER TABLE senders DROP COLUMN spoken")


def back_124(conn):
    """Relations, and the bots each fork reads them of, leave the store
    for STORE.relations.jsonl beside it, one row a line, with the store's
    permissions; the daemon reads them back when it takes the store to
    124 again (src/store/db.rs, migrate_relations). Written beside it as
    STORE.relations.jsonl.partial, which `down` puts in place before the
    store commits. Sonny's mark that an agent's margin is all written as
    relations (`sonny.margin.ready`) stays behind: notes changed back
    there have none, so forward again Sonny writes them from the history
    before it marks the agent so again."""
    store = next(row[2] for row in conn.execute("PRAGMA database_list") if row[1] == "main")
    partial = f"{store}.relations.jsonl.partial"
    if os.path.lexists(partial):
        os.unlink(partial)
    with private(partial, store) as out:
        conn.row_factory = sqlite3.Row
        try:
            for row in conn.execute(
                "SELECT * FROM relations WHERE kind != 'sonny.margin.ready' ORDER BY id"
            ):
                out.write((json.dumps(dict(row)) + "\n").encode())
            for row in conn.execute("SELECT bot_id,source,node,upto FROM forks"):
                out.write((json.dumps(dict(row, fork=True)) + "\n").encode())
        finally:
            conn.row_factory = None
        out.flush()
        os.fsync(out.fileno())
    run(conn, "DROP TABLE relations; DROP TABLE forks")


def back_123(conn):
    """Bots no longer count the results of their open round still to
    carry the end mark: a turn cut off after such a round goes on with
    another model call, as every turn did."""
    run(conn, "ALTER TABLE bots DROP COLUMN ending")


def resolved(sets, choice, own):
    """The tools an agent with `choice` and its own list `own` has, as the
    daemon resolves them (src/tools.rs, Choice::resolve): each set it
    follows in order, then its own, a later tool of the same name taking
    an earlier one's place, then its selection."""
    tools = []
    for tool in [t for name in choice.get("sets", []) for t in sets.get(name, [])] + own:
        at = next((i for i, held in enumerate(tools) if held["name"] == tool["name"]), None)
        if at is None:
            tools.append(tool)
        else:
            tools[at] = tool
    select = choice.get("select")
    if isinstance(select, list):
        tools = [t for t in tools if t["name"] in select]
    elif isinstance(select, dict):
        tools = [t for t in tools if t["name"] not in select["remove"]]
    return tools


def keep_list(conn, tools):
    """`tools` kept once by the digest of its bytes, as the daemon keeps a
    list (src/tools.rs, ToolList); the digest, or None for no tools."""
    if not tools:
        return None
    text = json.dumps(tools, separators=(",", ":"), ensure_ascii=False)
    digest = hashlib.sha256(text.encode()).hexdigest()
    conn.execute("INSERT OR IGNORE INTO tool_lists(digest,tools) VALUES (?,?)", (digest, text))
    return digest


def plain(tools, sandboxed):
    """`tools` as the older daemon reads a list: no `description_sandboxed`,
    which its `Declared` refuses, and an agent whose commands run in a
    sandbox shown the text it was shown, in place of `description`."""
    kept = []
    for tool in tools:
        if "description_sandboxed" in tool:
            tool = dict(tool)
            text = tool.pop("description_sandboxed")
            if sandboxed:
                tool["description"] = text
        kept.append(tool)
    return kept


def named_tools(names, choice, sets, has):
    """The tools an agent has, of those `has` names, from the sets `names`
    names that it follows: what a gate naming those sets holds."""
    followed = [name for name in names if name in choice.get("sets", [])]
    return sorted({tool["name"] for name in followed for tool in sets.get(name, [])} & has)


def plain_gates(gates, choice, sets, has):
    """Gates as the older daemon keeps them: a gate that names sets names
    those sets' tools the agent has instead, and goes if it then names
    none."""
    kept = []
    for gate in gates:
        names = gate.pop("sets", [])
        gate["tools"] = gate["tools"] + [t for t in named_tools(names, choice, sets, has)
                                         if t not in gate["tools"]]
        if gate["tools"]:
            kept.append(gate)
    return kept


def back_121(conn):
    """Tool sets go, and what each agent chose of them: the older store
    keeps only a list on each agent. Each agent that followed a set or
    selected gets the tools it has now as its own list, so it keeps its
    tools; what it followed and selected is not kept, so a set's later
    change no longer reaches it. A configure kept for a running turn's end
    that chose, or that declares for an agent that chose, is taken into
    what the agent has, as the turn's end would have taken it. The sets a
    running turn was kept to when one changed under it go too; it goes on
    with the list its agent now has. A tool's `description_sandboxed` goes,
    an agent in a sandbox keeping that text as its description; a gate that
    names sets names their tools the agent has instead. A list no agent
    holds then goes."""
    lists = dict(conn.execute("SELECT digest,tools FROM tool_lists"))
    sets = {name: json.loads(lists[digest]) for name, digest in conn.execute("SELECT name,digest FROM tool_sets")}
    held = {digest for (digest,) in conn.execute("SELECT digest FROM tool_sets")}
    for (kept,) in conn.execute("SELECT sets FROM turn_sets"):
        held.update(digest for digest, _ in json.loads(kept).values() if digest)
    texts = {digest for digest, tools in lists.items() if '"description_sandboxed"' in tools}
    rows = conn.execute("SELECT id,declared,tool_choice,configure_pending,gates,settings FROM bots "
                        "WHERE tool_choice IS NOT NULL OR configure_pending LIKE '%\"sets\"%' "
                        "OR configure_pending LIKE '%\"select\"%' "
                        "OR configure_pending LIKE '%\"approve_sets\"%' "
                        "OR gates LIKE '%\"sets\"%' OR declared IN (SELECT value FROM json_each(?)) "
                        "OR configure_pending LIKE '%\"description_sandboxed\"%' "
                        "OR json_extract(configure_pending,'$.declare') IN (SELECT value FROM json_each(?))",
                        (json.dumps(sorted(texts)), json.dumps(sorted(texts)))).fetchall()
    for bot, declared, choice, raw, gates, settings in rows:
        choice = json.loads(choice) if choice else {}
        pending = json.loads(raw) if raw else None
        own = json.loads(lists[declared]) if declared else []
        chose = pending is not None and ("sets" in pending or "select" in pending)
        # A kept configure that chose, or gives an agent that chose its own
        # list, is taken in: its own list changes under the choice it had.
        took = chose or (pending is not None and bool(choice) and "declare" in pending)
        if took:
            for field in ("sets", "select"):
                if field in pending:
                    value = pending.pop(field)
                    if value is None:
                        choice.pop(field, None)
                    else:
                        choice[field] = value
            # Its own list as that configure would leave it.
            if isinstance(pending.get("declare"), list):
                own = pending.pop("declare")
            elif isinstance(pending.get("declare"), str):
                own = json.loads(lists[pending.pop("declare")])
        settings = json.loads(settings) if settings else {}
        sandbox = ((pending or {}).get("settings") or {}).get("sandbox", settings.get("sandbox"))
        boxed = sandbox in ("read-only", "workspace-write")
        # A kept configure's own list, not taken in, the older daemon reads
        # as it reads any list.
        shown = False
        if pending is not None and "declare" in pending:
            given = pending["declare"]
            if isinstance(given, str) and given in texts:
                pending["declare"] = keep_list(conn, plain(json.loads(lists[given]), boxed))
                shown = True
            elif isinstance(given, list) and any("description_sandboxed" in tool for tool in given):
                pending["declare"] = plain(given, boxed)
                shown = True
        tools = resolved(sets, choice, own)
        has = {tool["name"] for tool in tools}
        gated = pending is not None and "approve_sets" in pending
        if gated:
            names = named_tools(pending.pop("approve_sets") or [], choice, sets, has)
            approve = pending.get("approve") or []
            approve = approve + [t for t in names if t not in approve]
            pending["approve"] = approve
            if not approve:
                # A gate that would hold nothing is none.
                pending.pop("approver", None)
                pending.pop("approve_expire_ms", None)
        if took or gated or shown:
            pending = json.dumps(pending, separators=(",", ":"), ensure_ascii=False) if pending else None
        else:
            pending = raw
        if gates and '"sets"' in gates:
            gates = plain_gates(json.loads(gates), choice, sets, has)
            gates = json.dumps(gates, separators=(",", ":"), ensure_ascii=False) if gates else None
        if choice or chose or declared in texts:
            if declared:
                held.add(declared)
            digest = keep_list(conn, plain(tools, boxed))
        else:
            digest = declared
        conn.execute("UPDATE bots SET declared=?,configure_pending=?,gates=? WHERE id=?",
                     (digest, pending, gates, bot))
    for digest in held | texts:
        conn.execute("DELETE FROM tool_lists WHERE digest=? AND NOT EXISTS(SELECT 1 FROM bots WHERE declared=?)",
                     (digest, digest))
    run(conn, "DROP TABLE tool_sets; DROP TABLE turn_sets; ALTER TABLE bots DROP COLUMN tool_choice")


def back_122(conn):
    """Each turn's spend by model and speed is one row again, its
    long-context calls summed in with the rest, as 121 keys it; the
    `long_context` setting, which 121 refuses, goes."""
    columns = ("input_tokens,cached_input_tokens,cache_write_tokens,cache_write_1h_tokens,"
               "output_tokens,timed_rounds,timed_output_tokens,model_ms,first_token_ms")
    sums = ",".join(f"SUM({column})" for column in columns.split(","))
    run(conn,
        "CREATE TABLE turn_models_speed(turn INTEGER NOT NULL REFERENCES turns(id) ON DELETE CASCADE,"
        " model TEXT NOT NULL, speed TEXT NOT NULL DEFAULT 'standard', input_tokens INTEGER NOT NULL DEFAULT 0,"
        " cached_input_tokens INTEGER NOT NULL DEFAULT 0, cache_write_tokens INTEGER NOT NULL DEFAULT 0,"
        " cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,"
        " timed_rounds INTEGER NOT NULL DEFAULT 0, timed_output_tokens INTEGER NOT NULL DEFAULT 0,"
        " model_ms INTEGER NOT NULL DEFAULT 0, first_token_ms INTEGER NOT NULL DEFAULT 0,"
        " PRIMARY KEY(turn,model,speed)) WITHOUT ROWID;"
        f" INSERT INTO turn_models_speed(turn,model,speed,{columns})"
        f" SELECT turn,model,speed,{sums} FROM turn_models GROUP BY turn,model,speed ORDER BY turn,model,speed;"
        " DROP TABLE turn_models;"
        " ALTER TABLE turn_models_speed RENAME TO turn_models;"
        "UPDATE bots SET settings=json_remove(settings,'$.long_context')"
        " WHERE json_type(settings,'$.long_context') IS NOT NULL;"
        "UPDATE bots SET configure_pending=json_remove(configure_pending,'$.settings.long_context')"
        " WHERE json_type(configure_pending,'$.settings.long_context') IS NOT NULL;"
        "UPDATE bots SET creation=json_remove(creation,'$.request.settings.long_context')"
        " WHERE json_type(creation,'$.request.settings.long_context') IS NOT NULL")


def back_120(conn):
    """Replies the model's output limit cut stay in history as the model
    reads them; their marks go, with what was kept beside them (the
    arguments as written and thinking left unsigned), and each turn's
    count of them."""
    run(conn, "DROP TABLE IF EXISTS cut_replies; ALTER TABLE turns DROP COLUMN cut")


def back_119(conn):
    """Companions no longer name the daemon's variables they keep, which
    118 refuses: each gets the daemon's whole environment, as every
    companion did."""
    run(conn, "UPDATE companions SET spec=json_remove(spec,'$.env_vars')"
              " WHERE json_type(spec,'$.env_vars') IS NOT NULL")


def back_118(conn):
    """The steps scripts ran, kept with the calls they were steps of, go:
    the model never read them, and each still has its row in the audit
    trail."""
    run(conn, "DROP INDEX IF EXISTS step_calls_call; DROP TABLE IF EXISTS step_calls; "
              "DROP INDEX IF EXISTS stepped_calls_turn; DROP TABLE IF EXISTS stepped_calls")


def back_117(conn):
    """A command's own calls of its agent's declared tools go, answered or
    not: a call waiting on one ends unanswered, as a call whose turn
    ended does. Their rows in the audit trail stay."""
    run(conn, "DELETE FROM answers WHERE parent IS NOT NULL; "
              "ALTER TABLE answers DROP COLUMN parent; ALTER TABLE answers DROP COLUMN audit")


def back_116(conn):
    """A message waiting in line runs at its agent's own speed, as every
    turn before did; the speed each turn asked for goes."""
    run(conn, "ALTER TABLE messages DROP COLUMN speed; ALTER TABLE turns DROP COLUMN speed")


def back_115(conn):
    """The notes a turn an interrupt stopped left stay where they are, as
    the model reads them; only the mark that says what they are goes."""
    run(conn, "DROP TABLE stop_notes")


def back_114(conn):
    """Every packed item unpacked, byte for byte, one at a time; each bot's
    instructions whole in its row again; each event of a kept configure
    with its texts back where they were, in the JSON the daemon writes;
    `texts` goes. The store keeps giving freed pages back to the disk."""
    ids = [row[0] for row in conn.execute("SELECT id FROM nodes WHERE packed IS NOT NULL ORDER BY id")]
    unpack = unpacker() if ids else None
    if ids and unpack is None:
        raise SystemExit(f"{len(ids)} packed messages need Python 3.14 or later, or the zstandard module")
    for node in ids:
        packed, size = conn.execute("SELECT item,packed FROM nodes WHERE id=?", (node,)).fetchone()
        item = unpack(packed, size)
        if len(item) != size:
            raise SystemExit(f"node {node} unpacks to {len(item)} bytes, not {size}")
        conn.execute("UPDATE nodes SET item=? WHERE id=?", (item, node))
    events = [row[0] for row in conn.execute(
        "SELECT id FROM events WHERE kind IN ('configure_pending','configure_failed')"
        " AND json_type(data,'$.texts') IS NOT NULL ORDER BY id")]
    for event in events:
        data = json.loads(conn.execute("SELECT data FROM events WHERE id=?", (event,)).fetchone()[0])
        for field, text_id in data.pop("texts").items():
            text = conn.execute("SELECT text FROM texts WHERE id=?", (text_id,)).fetchone()[0]
            data["configure_pending"][field] = json.loads(text) if field == "declare" else text
        conn.execute("UPDATE events SET data=? WHERE id=?", (
            json.dumps(data, separators=(",", ":"), ensure_ascii=False, sort_keys=True), event))
    run(
        conn,
        "CREATE TABLE plain_instructions(id INTEGER PRIMARY KEY REFERENCES bots(id),"
        "    instructions TEXT NOT NULL, compaction_instructions TEXT);"
        "INSERT INTO plain_instructions(id,instructions,compaction_instructions)"
        "    SELECT i.id,t.text,c.text FROM bot_instructions i JOIN texts t ON t.id=i.instructions"
        "    LEFT JOIN texts c ON c.id=i.compaction_instructions;"
        "DROP TABLE bot_instructions;"
        "ALTER TABLE plain_instructions RENAME TO bot_instructions;"
        "DROP TABLE texts;"
        "ALTER TABLE nodes DROP COLUMN packed;"
        "ALTER TABLE bots DROP COLUMN packed_node;"
    )


def back_113(conn):
    run(conn, "ALTER TABLE nodes DROP COLUMN effort")


def back_112(conn):
    run(conn, "ALTER TABLE turns DROP COLUMN restarts; ALTER TABLE turns DROP COLUMN restart_head")


def back_111(conn):
    """A switched agent's history was written again in the other family's
    items, each prompt node holding its turn beside the original's. A turn
    keeps one node again: the one its agent's history reaches, else the
    newest. Each agent stays on the model and branch it has; the branches
    it left, and any a switch was still writing, stay as history no agent
    reaches."""
    shared = conn.execute(
        "SELECT n.turn,b.head FROM nodes n LEFT JOIN turns t ON t.id=n.turn"
        " LEFT JOIN bots b ON b.name=t.bot"
        " WHERE n.turn IS NOT NULL GROUP BY n.turn HAVING count(*)>1"
    ).fetchall()
    for turn, head in shared:
        nodes = [row[0] for row in conn.execute("SELECT id FROM nodes WHERE turn=? ORDER BY id DESC", (turn,))]
        keep = next((node for node in nodes if head is not None and on_lineage(conn, head, node)), nodes[0])
        conn.execute("UPDATE nodes SET turn=NULL WHERE turn=? AND id!=?", (turn, keep))
    run(
        conn,
        "DROP INDEX nodes_turn;"
        "CREATE UNIQUE INDEX nodes_turn ON nodes(turn) WHERE turn IS NOT NULL;"
        "DROP TABLE switches;"
        "DROP TABLE translated;"
        "DROP TABLE translating;"
        "DROP TABLE worded;"
        "DROP INDEX bots_family_start;"
        "ALTER TABLE bots DROP COLUMN family_start;"
    )


def back_110(conn):
    run(conn, "ALTER TABLE bots DROP COLUMN profile")


def back_109(conn):
    pass


def back_108(conn):
    run(
        conn,
        "UPDATE bots SET settings=json_remove(settings,'$.namespace','$.speeds','$.context_windows')"
        " WHERE json_type(settings,'$.namespace') IS NOT NULL"
        "    OR json_type(settings,'$.speeds') IS NOT NULL"
        "    OR json_type(settings,'$.context_windows') IS NOT NULL;"
        "UPDATE bots SET configure_pending=json_remove(configure_pending,"
        "    '$.settings.namespace','$.settings.speeds','$.settings.context_windows')"
        " WHERE json_type(configure_pending,'$.settings') IS NOT NULL;"
        # A keyed creation's record, so a resend from the older release,
        # which cannot carry them, still matches it.
        "UPDATE bots SET creation=json_remove(creation,'$.request.settings.namespace',"
        "    '$.request.settings.speeds','$.request.settings.context_windows')"
        " WHERE json_type(creation,'$.request.settings') IS NOT NULL;"
    )


def back_107(conn):
    store_lift_yields.migrate(conn, "yields", "lift")
    run(
        conn,
        "ALTER TABLE bots ADD COLUMN instructions TEXT NOT NULL DEFAULT '';"
        "ALTER TABLE bots ADD COLUMN compaction_instructions TEXT;"
        "UPDATE bots SET (instructions,compaction_instructions)="
        "    (SELECT instructions,compaction_instructions FROM bot_instructions i WHERE i.id=bots.id);"
        "DROP TABLE bot_instructions;"
    )


# Each schema's way back to the one before it.
BACK = {139: back_139, 138: back_138, 137: back_137, 136: back_136, 135: back_135, 134: back_134, 133: back_133, 132: back_132, 131: back_131, 130: back_130, 129: back_129, 128: back_128, 127: back_127, 126: back_126, 125: back_125, 124: back_124, 123: back_123, 122: back_122, 121: back_121, 120: back_120, 119: back_119, 118: back_118, 117: back_117, 116: back_116, 115: back_115, 114: back_114, 113: back_113, 112: back_112, 111: back_111, 110: back_110, 109: back_109, 108: back_108, 107: back_107}


def back_up(conn, store, copy):
    """`store` copied to `copy` with `VACUUM INTO`, as the daemon backs up
    before it migrates (src/store/db.rs, back_up): the copy holds everything
    the store does, so it is made empty first, readable by no one else
    whatever the umask, then given the store's own permissions before a
    byte goes in. A copy that fails is removed."""
    fd = os.open(copy, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        try:
            os.fchmod(fd, stat.S_IMODE(os.stat(store).st_mode))
        finally:
            os.close(fd)
        conn.execute("VACUUM INTO ?", (copy,))
    except BaseException:
        os.unlink(copy)
        raise


def publish_relations(store, kept="relations"):
    """The relations' file (or the flags', or the metadata's) put in
    place and kept through a power loss, before the store lets go of
    them: a crash on either side of the commit leaves them in the store
    or in the file."""
    os.replace(f"{store}.{kept}.jsonl.partial", f"{store}.{kept}.jsonl")
    sync_parent(store)


def sync_parent(path):
    directory = os.open(Path(path).parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def down(store, to, dry=False):
    """Take `store` back to schema `to`; gives the schema it was at."""
    store = os.path.realpath(store)
    if not os.path.isfile(store):
        raise SystemExit(f"no store at {store}")
    lock = store_lift_yields.held(store)
    try:
        # Autocommit, so the transaction below is the only one.
        conn = sqlite3.connect(store, isolation_level=None)
        try:
            at = conn.execute("PRAGMA user_version").fetchone()[0]
            if at > NEWEST:
                raise SystemExit(f"store schema {at} is newer than {NEWEST}; use that release's store_down.py")
            if not OLDEST <= to <= at:
                raise SystemExit(f"store schema {at} goes back to {OLDEST} through {at}, not {to}")
            if to == at:
                return at
            if not dry:
                back_up(conn, store, f"{store}.schema-{at}.{time.time_ns()}.backup")
            # A table others point at is dropped; checked before the commit.
            conn.execute("PRAGMA foreign_keys=OFF")
            conn.execute("BEGIN IMMEDIATE")
            try:
                for schema in range(at, to, -1):
                    BACK[schema](conn)
                broken = conn.execute("PRAGMA foreign_key_check").fetchall()
                if broken:
                    raise SystemExit(f"foreign keys broken in {sorted({row[0] for row in broken})}")
                conn.execute(f"PRAGMA user_version={int(to)}")
                markers = []
                if not dry and to < 134 <= at:
                    publish_relations(store, "metadata")
                if not dry and to < 128 <= at:
                    # Before the commit: a store at 127 never has an index
                    # beside it that an older release let fall behind.
                    drop_index(store)
                if not dry and to < 126 <= at:
                    publish_relations(store, "flags")
                    # Sonny's record of raising its flags from what its
                    # relations said: forward again raises them again.
                    markers.extend(("ask-flags", "ask-flags-2"))
                if not dry and to < 124 <= at:
                    publish_relations(store)
                    # Sonny's record of writing what its histories said
                    # of asks and margins, and the reactions its windows
                    # kept in files, as relations: answers, closes, notes
                    # and reactions made back there have none, so forward
                    # again writes them. Forgotten before the commit: a
                    # store that stays at 124 only has them written again,
                    # by the same request IDs.
                    markers.extend(("ask-relations", "reaction-relations", "margin-relations"))
                if not dry and to < 121 <= at:
                    # Returning forward moves the agents onto tool sets again.
                    # Keep the sets if we cannot clear Sonny's marker.
                    markers.append("tool-sets")
                if markers:
                    forget(f"{store}.sonny-migrated", *markers)
                conn.execute("ROLLBACK" if dry else "COMMIT")
            except BaseException:
                if conn.in_transaction:
                    conn.execute("ROLLBACK")
                raise
            finally:
                # A file the store did not let go of the relations for.
                for kept, schema in (("relations", 124), ("flags", 126), ("metadata", 134)):
                    partial = f"{store}.{kept}.jsonl.partial"
                    if to < schema <= at and os.path.exists(partial):
                        os.unlink(partial)
            return at
        finally:
            conn.close()
    finally:
        lock.close()


def forget(record, *markers):
    """Replace the record after all remaining lines have reached disk."""
    try:
        with open(record) as f:
            lines = f.read().splitlines()
    except FileNotFoundError:
        return
    # A tool-sets walk can have saved its original holdings without
    # finishing. Forget that transient line with the step at schema 121.
    kept = [line for line in lines if line not in markers
            and not ("tool-sets" in markers and line.startswith("tool-sets:"))]
    if len(kept) == len(lines):
        return
    with tempfile.TemporaryDirectory(dir=Path(record).parent) as stage:
        updated = Path(stage) / "record"
        with private(updated, record) as f:
            f.write("".join(f"{line}\n" for line in kept).encode())
            f.flush()
            os.fsync(f.fileno())
        os.replace(updated, record)
        sync_parent(record)


def private(path, like):
    """`path` made empty for writing, readable by no one else whatever the
    umask, then given `like`'s permissions before a byte goes in."""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.fchmod(fd, stat.S_IMODE(os.stat(like).st_mode))
    except BaseException:
        os.close(fd)
        raise
    return os.fdopen(fd, "wb")


def restore(store, copy, dry=False):
    """Put the daemon's copy `copy` in `store`'s place: unpacked beside it
    and checked, the store as it is copied aside, then the copy renamed
    over it. Gives the schema the copy is at and where the store was
    copied (None on a dry run, which changes nothing)."""
    store = os.path.realpath(store)
    if not os.path.isfile(store):
        raise SystemExit(f"no store at {store}")
    if not os.path.isfile(copy):
        raise SystemExit(f"no copy at {copy}")
    if copy.endswith(".zst"):
        opener = unpacked_file()
        if opener is None:
            raise SystemExit("a packed copy needs Python 3.14 or later, or the zstandard module")
    else:
        opener = lambda path: open(path, "rb")  # noqa: E731
    with store_lift_yields.held(store), tempfile.TemporaryDirectory(
            dir=os.path.dirname(store), prefix=".agent-restore-") as stage:
        partial = os.path.join(stage, "store.sqlite")
        with private(partial, store) as out:
            with opener(copy) as source:
                shutil.copyfileobj(source, out, 1 << 20)
            out.flush()
            os.fsync(out.fileno())
        conn = sqlite3.connect(Path(partial).as_uri() + "?mode=ro", uri=True)
        try:
            check = conn.execute("PRAGMA integrity_check").fetchone()[0]
            at = conn.execute("PRAGMA user_version").fetchone()[0]
            bots = conn.execute("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='bots'").fetchone()[0]
        finally:
            conn.close()
        if check != "ok":
            raise SystemExit(f"the copy {copy} did not check out: integrity {check}")
        # An empty file opens as a new database, which checks out too.
        if at < 1 or not bots:
            raise SystemExit(f"the copy {copy} is not a store the daemon kept (schema {at})")
        if dry:
            return at, None
        conn = sqlite3.connect(store, isolation_level=None)
        try:
            was = conn.execute("PRAGMA user_version").fetchone()[0]
            aside = f"{store}.schema-{was}.{time.time_ns()}.backup"
            back_up(conn, store, aside)
            # Everything the log holds goes into the file it copies, so no
            # log is left to be read into the copy that replaces it.
            busy = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]
        finally:
            conn.close()
        log = store + "-wal"
        if busy or (os.path.exists(log) and os.path.getsize(log)):
            raise SystemExit(f"the store's log {log} could not be emptied; the store is as it was")
        for sidecar in (log, store + "-shm"):
            if os.path.exists(sidecar):
                os.unlink(sidecar)
        # The history index was built for the store being replaced.
        drop_index(store)
        os.replace(partial, store)
        return at, aside


def main(argv):
    if argv in (["--help"], ["-h"]):
        print(__doc__.strip())
        return
    args = [arg for arg in argv if arg != "--dry-run"]
    dry = len(args) != len(argv)
    if len(args) == 3 and args[1] == "--restore":
        at, aside = restore(args[0], args[2], dry=dry)
        print(json.dumps({"store": os.path.realpath(args[0]), "restored": os.path.realpath(args[2]),
                          "schema": at, "store_copy": aside, "dry_run": dry}))
        return
    if len(args) != 2 or not args[1].isdigit():
        raise SystemExit(__doc__)
    store, to = args[0], int(args[1])
    at = down(store, to, dry=dry)
    print(json.dumps({"store": os.path.realpath(store), "from": at, "schema": to,
                      "dry_run": dry}))


if __name__ == "__main__":
    main(sys.argv[1:])
