"""Stores shaped like a real heavy one, at any size, for the store growth
check (bench.store_growth) and the full-size run (bench.large_store).

A seed is grown through the daemon itself, so every row in it is one the
daemon wrote: projects `pN` in folders ROOT/w/pN, each a lead `pN.lead` and
its tasks `pN.tK`, the leads taking turns of replies and shell rounds and
the tasks one, every third task closed; then asks settled on the leads, as
`relations` rows the way the daemon keeps them. SQL then makes it bigger
on three axes, each by copying rows the daemon wrote with their ids moved
past the store's own, so what a read meets is what the daemon would have
written:

  lead_turns   each lead's history stacked: its turns repeated onto its own
               end until it holds this many
  agents       agents per project: tasks copied under new names
  times        the whole store: every project copied as a new one

Shapes, not bytes: bodies are the synthetic model's. The load profile
(bench/load_profile.json, shapes and numbers of a heavy box) gives the
full-size run its counts.

    .local/venv/bin/python -m bench.store_gen AGENT OUT.sqlite --root /tmp/sg \\
        [--projects 2 --tasks 8 --seed-turns 12] [--lead-turns 400] [--agents 64] [--times 3]
"""
import argparse
import json
import shutil
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import connect, need  # noqa: E402
from bench.synthetic_model import start  # noqa: E402

# Each column that holds an id, by what it names: a node, a message (and
# the turn it started, which shares its id), an event, a bot's number or
# its name. A copy moves each by that kind's offset, or renames it, and
# moves the nodes and bots an event's data names; a bot not copied keeps
# its number. Columns not named here
# are copied as they are. A table the seed fills that is missing here fails
# the copy, so a new table is never left out.
IDS = {
    'bots': {'name': 'name', 'head': 'node', 'id': 'bot', 'running_turn': 'message',
             'context_start': 'node', 'created_by': 'name', 'created_by_id': 'bot', 'compaction': 'node',
             'elision': 'node', 'last_turn': 'message', 'family_start': 'node', 'packed_node': 'node',
             'cache_bot': 'bot', 'thinking_prefix': 'node'},
    'bot_instructions': {'id': 'bot'},
    'nodes': {'id': 'node', 'parent': 'node', 'turn': 'message', 'message': 'message'},
    'lineage': {'node': 'node', 'parent': 'node', 'skip': 'node', 'start': 'node'},
    'openings': {'node': 'node'},
    'senders': {'node': 'node', 'bot': 'name', 'bot_id': 'bot', 'turn': 'message'},
    'messages': {'id': 'message', 'bot': 'name', 'turn': 'message', 'node': 'node', 'request_id': 'request',
                 'from_bot': 'name', 'from_turn': 'message', 'from_id': 'bot', 'expected_turn': 'message'},
    'turns': {'id': 'message', 'bot': 'name', 'reply_node': 'node', 'restart_head': 'node'},
    'retained_turns': {'turn': 'message', 'bot': 'name'},
    'turn_models': {'turn': 'message'},
    'tools': {'turn': 'message'},
    # A step call's id is its audit row's.
    'step_calls': {'id': 'audit', 'turn': 'message'},
    'events': {'id': 'event', 'bot': 'name', 'turn': 'message', 'message': 'message', 'data': 'data'},
    'checkpoints': {'bot': 'name', 'head': 'node'},
    'audit': {'id': 'audit', 'bot_id': 'bot', 'bot': 'name', 'turn': 'message'},
    'relations': {'id': 'relation', 'bot_id': 'bot', 'node': 'node', 'at': 'node', 'message': 'message'},
}
# Kept once for the whole store, never copied: counters, shared lists, and
# what no bot owns.
SHARED = {'store', 'node_sequence', 'message_sequence', 'bot_sequence', 'sqlite_sequence', 'tool_lists',
          'tool_sets', 'texts', 'event_retention'}
# Which of a table's rows a copy takes: those of the bots copied, found
# through the column that names the bot, or through the turns and nodes
# those bots own.
PICK = {'bots': 'name IN (SELECT old FROM renamed)', 'bot_instructions': 'id IN (SELECT id FROM renamed)',
        'nodes': 'id IN (SELECT id FROM own_nodes)', 'lineage': 'node IN (SELECT id FROM own_nodes)',
        'openings': 'node IN (SELECT id FROM own_nodes)', 'senders': 'node IN (SELECT id FROM own_nodes)',
        'messages': 'bot IN (SELECT old FROM renamed)', 'turns': 'bot IN (SELECT old FROM renamed)',
        'retained_turns': 'bot IN (SELECT old FROM renamed)', 'turn_models': 'turn IN (SELECT id FROM own_turns)',
        'tools': 'turn IN (SELECT id FROM own_turns)', 'step_calls': 'turn IN (SELECT id FROM own_turns)',
        'events': 'bot IN (SELECT old FROM renamed)', 'checkpoints': 'bot IN (SELECT old FROM renamed)',
        'audit': 'bot IN (SELECT old FROM renamed)', 'relations': 'bot_id IN (SELECT id FROM renamed)'}


def folders(root, projects):
    """Each project's folder, made as Sonny finds a project: a git
    repository naming the project."""
    made = []
    for n in range(projects):
        folder = Path(root) / 'w' / f'p{n}'
        if not (folder / '.agents/project.toml').exists():
            (folder / '.agents').mkdir(parents=True, exist_ok=True)
            (folder / '.agents/project.toml').write_text(f'name = "p{n}"\ntitle = "Proj {n:03}"\n')
            subprocess.run(['git', 'init', '-q', '-b', 'main', str(folder)], check=True)
        made.append(folder)
    return made


def seed(agent, store, root, projects=2, tasks=8, turns=12):
    """A store grown by the daemon: see the module's notes."""
    root = Path(root)
    work = folders(root, projects)
    sock = root / 'seed.sock'
    server, url = start()
    daemon = subprocess.Popen([str(agent), 'serve', '--store', str(store), '--provider', f'openai=responses,{url}',
                               '--socket', str(sock)], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, start_new_session=True)
    try:
        control = connect(sock, daemon)
        handles = []

        def submit(bot, n, prompt):
            sent = need(control.request('submit', bot=bot, request_id=f'{bot}-{n}', prompt=prompt), 'submit')
            handles.append(f'{bot}/{sent["message"]}')

        for p, folder in enumerate(work):
            lead = f'p{p}.lead'
            made = need(control.request('create', bot=lead, workspace=str(folder)), 'create')
            for t in range(tasks):
                need(control.request('create', bot=f'p{p}.t{t}', workspace=str(folder), created_by=lead,
                                     created_by_id=made['bot_id']), 'create')
                submit(f'p{p}.t{t}', 0, f'hello from p{p}.t{t}')
        # A lead's turns one after another, as its history is a chain.
        for n in range(turns):
            for p in range(projects):
                kind = n % 4
                submit(f'p{p}.lead', n, f'hello from p{p}.lead' if n == turns - 1 else
                       f'shell:echo {n}' if kind == 1 else f'steps:3' if kind == 3 else f'md:3 turn {n} of p{p}.lead')
            settle(control, handles)
        settle(control, handles)
        for p in range(projects):
            for t in range(0, tasks, 3):
                need(control.request('close', bot=f'p{p}.t{t}'), 'close')
        control.request('shutdown', grace_ms=0)
        daemon.wait(120)
    finally:
        if daemon.poll() is None:
            daemon.kill()
        server.shutdown()
    with closing(sqlite3.connect(store)) as db:
        with db:
            asks(db)
        db.execute('PRAGMA wal_checkpoint(TRUNCATE)')


def settle(control, handles):
    while handles:
        batch = handles[:64]
        found = need(control.request('wait', handles=batch, timeout_ms=5_000), 'wait')['results']
        for handle in batch:
            if not found[handle].get('pending'):
                if found[handle].get('status') != 'completed':
                    raise RuntimeError(f'turn {handle}: {found[handle]}')
                handles.remove(handle)


def asks(db):
    """Asks long settled on each lead, as the daemon keeps them: an
    `opened` relation at a node of its history and an answer, or every third
    a close, at the same node; one for every few of its nodes, as on the
    profile's leads (relations per lead p50 109 of 30,610 nodes)."""
    now = int(time.time() * 1000)
    rows = []
    for bot_id, head in db.execute("SELECT id, head FROM bots WHERE name GLOB '*.lead'").fetchall():
        chain = [n for (n,) in db.execute(
            'WITH RECURSIVE up(id) AS (SELECT ? UNION ALL SELECT parent FROM nodes JOIN up USING(id) '
            'WHERE parent IS NOT NULL) SELECT id FROM up', (head,))]
        for k, node in enumerate(chain[::7]):
            call = f'seed-{node}'
            rows.append((bot_id, 'opened', node, call, node, None, now))
            rows.append((bot_id, 'answer', node, call, node, '{"words":"Yes"}', now) if k % 3 else
                        (bot_id, 'closed', node, call, node, '{"outcome":"withdrawn","note":""}', now))
    db.executemany('INSERT INTO relations(bot_id,kind,node,call_id,at,body,written_ms) VALUES (?,?,?,?,?,?,?)', rows)


def skip_depth(depth):
    """src/store/db.rs `skip_depth`: where a node's skip pointer reaches."""
    height = depth - 1
    if height < 2:
        return 1

    def clear_lowest(n):
        return n & (n - 1)
    return 1 + (clear_lowest(clear_lowest(height - 1)) + 1 if height & 1 else clear_lowest(height))


def moved_data(off):
    """An event's data with the node, checkpoint and bot it names moved."""
    data = 'data'
    for key, kind in (('node', 'node'), ('checkpoint', 'node'), ('bot_id', 'bot')):
        data = (f"CASE WHEN json_type({data},'$.{key}')='integer' "
                f"THEN json_set({data},'$.{key}',json_extract({data},'$.{key}')+{off[kind]}) ELSE {data} END")
    return data


class Copier:
    """Copies of chosen bots' rows, every id moved past the store's own."""

    def __init__(self, db):
        self.db = db
        db.create_function('skip_depth', 1, skip_depth, deterministic=True)
        filled = {name for (name,) in db.execute("SELECT name FROM sqlite_master WHERE type='table'")
                  if db.execute(f'SELECT 1 FROM "{name}" LIMIT 1').fetchone()}
        unknown = filled - set(IDS) - SHARED
        if unknown:
            raise SystemExit(f'the seed fills tables this generator does not copy: {sorted(unknown)}; '
                             'name their id columns in bench/store_gen.py IDS')
        self.columns = {table: [c for (_, c, *_) in db.execute(f'PRAGMA table_info("{table}")')] for table in IDS}

    def copy(self, renames, into_self=False):
        """Copy the bots `renames` maps (old name to new) with every row
        each owns, ids moved past the store's. `into_self`: the rows of
        one bot copied into that same bot (its name and number kept, its
        own row not copied), for a longer history."""
        db = self.db
        one = lambda sql: db.execute(sql).fetchone()[0] or 0  # noqa: E731
        off = {'node': max(one('SELECT MAX(id) FROM nodes'), one('SELECT last_id FROM node_sequence')),
               'message': max(one('SELECT MAX(id) FROM messages'), one('SELECT last_id FROM message_sequence')),
               'event': one('SELECT MAX(id) FROM events'), 'audit': one('SELECT MAX(id) FROM audit'),
               'relation': one('SELECT MAX(id) FROM relations'),
               'bot': 0 if into_self else max(one('SELECT MAX(id) FROM bots'), one('SELECT last_id FROM bot_sequence'))}
        for table in ('renamed', 'own_turns', 'own_nodes'):
            db.execute(f'DROP TABLE IF EXISTS temp.{table}')
        db.execute('CREATE TEMP TABLE renamed(old TEXT PRIMARY KEY, new TEXT, id INTEGER UNIQUE)')
        db.executemany('INSERT INTO renamed(old,new,id) SELECT ?,?,id FROM bots WHERE name=?',
                       [(old, new, old) for old, new in renames.items()])
        db.execute('CREATE TEMP TABLE own_turns AS SELECT t.id FROM turns t JOIN renamed r ON r.old=t.bot')
        # A bot's nodes: its chain, from its head to its root.
        db.execute('CREATE TEMP TABLE own_nodes(id INTEGER PRIMARY KEY)')
        db.execute('WITH RECURSIVE up(id) AS (SELECT b.head FROM bots b JOIN renamed r ON r.old=b.name '
                   'WHERE b.head IS NOT NULL UNION SELECT n.parent FROM nodes n JOIN up ON n.id=up.id '
                   'WHERE n.parent IS NOT NULL) INSERT INTO own_nodes SELECT id FROM up')
        for table, ids in IDS.items():
            if into_self and table in ('bots', 'bot_instructions'):
                continue
            cols = self.columns[table]
            values = []
            for c in cols:
                kind = ids.get(c)
                values.append(
                    f'"{c}"' if kind is None
                    else f'COALESCE((SELECT new FROM renamed WHERE old=src."{c}"),"{c}")' if kind == 'name'
                    else f'"{c}"||\'+{off["message"]}\'' if kind == 'request'
                    else moved_data(off) if kind == 'data'
                    # A bot not copied (a copied task's lead) keeps its own.
                    else f'COALESCE((SELECT id FROM renamed WHERE id=src."{c}")+{off["bot"]},"{c}")' if kind == 'bot'
                    else f'"{c}"+{off[kind]}')
            db.execute(f'INSERT INTO "{table}"({",".join(chr(34) + c + chr(34) for c in cols)}) '
                       f'SELECT {",".join(values)} FROM "{table}" src WHERE {PICK[table]}')
        for table, top in (('node_sequence', 'SELECT MAX(id) FROM nodes'),
                           ('message_sequence', 'SELECT MAX(id) FROM messages'),
                           ('bot_sequence', 'SELECT MAX(id) FROM bots')):
            db.execute(f'UPDATE {table} SET last_id=MAX(last_id,({top}))')
        return off


def agents(db, per):
    """Every project to `per` agents: its tasks copied under new names,
    in turn, closed, as nearly every agent on a heavy box is (605 of
    22,764 open in the profile)."""
    copier = Copier(db)
    now = int(time.time() * 1000)
    for (lead,) in db.execute("SELECT name FROM bots WHERE name GLOB '*.lead'").fetchall():
        project = lead.split('.')[0]
        tasks = [n for (n,) in db.execute('SELECT name FROM bots WHERE name GLOB ? AND name!=? ORDER BY id',
                                          (f'{project}.*', lead))]
        made = len(tasks) + 1
        while made < per:
            copies = {task: f'{project}.t{made - 1 + k}' for k, task in enumerate(tasks[:per - made])}
            copier.copy(copies)
            db.executemany('UPDATE bots SET closed_ms=COALESCE(closed_ms,?) WHERE name=?',
                           [(now, name) for name in copies.values()])
            made += len(copies)


def times(db, k, root):
    """The store copied k-1 more times, as projects past its own, each in
    a folder of its own."""
    copier = Copier(db)
    projects = sorted({n.split('.')[0] for (n,) in db.execute('SELECT name FROM bots')}, key=lambda p: int(p[1:]))
    count = len(projects)
    made = folders(root, count * k)
    for j in range(1, k):
        renames = {}
        for p in projects:
            new = f'p{int(p[1:]) + j * count}'
            for (name,) in db.execute('SELECT name FROM bots WHERE name GLOB ?', (f'{p}.*',)).fetchall():
                renames[name] = new + name[len(p):]
        copier.copy(renames)
        for p in projects:
            new = int(p[1:]) + j * count
            db.execute('UPDATE bots SET workspace=? WHERE name GLOB ?', (str(made[new]), f'p{new}.*'))


def lead_turns(db, want):
    """Each lead's history stacked onto its own end until it holds `want`
    turns: its turns copied into it, ids moved, the copy's root put under
    the head, depths and running totals carried on, and skip pointers set
    again for the longer chain. Every lead in one copy a round, so ids
    grow as the rows do."""
    copier = Copier(db)
    leads = [n for (n,) in db.execute("SELECT name FROM bots WHERE name GLOB '*.lead'")]
    while short := [n for n in leads if db.execute('SELECT COUNT(*) FROM turns WHERE bot=?', (n,)).fetchone()[0] < want]:
        stack(db, copier, short)


def stack(db, copier, leads):
    up = ('WITH RECURSIVE up(id) AS (SELECT ? UNION ALL SELECT parent FROM nodes JOIN up USING(id) '
          'WHERE parent IS NOT NULL) ')
    ends = {}
    for lead in leads:
        ends[lead] = db.execute('SELECT n.id, n.depth, n.total_bytes, n.total_elided, n.total_thinking FROM bots b '
                                'JOIN nodes n ON n.id=b.head WHERE b.name=?', (lead,)).fetchone()
        ends[lead] += db.execute(up + 'SELECT MAX(turn_seq) FROM up JOIN nodes USING(id)', (ends[lead][0],)).fetchone()
    off = copier.copy({lead: lead for lead in leads}, into_self=True)
    for lead, (head, depth, total, elided, thinking, seq) in ends.items():
        # The copy of this lead's chain, its root not yet under the head.
        db.execute('DROP TABLE IF EXISTS temp.copied')
        db.execute('CREATE TEMP TABLE copied(id INTEGER PRIMARY KEY)')
        db.execute(up + 'INSERT INTO copied SELECT id FROM up', (head + off['node'],))
        db.execute('UPDATE nodes SET parent=COALESCE(parent,?), depth=depth+?, total_bytes=total_bytes+?, '
                   'total_elided=total_elided+?, total_thinking=total_thinking+?, turn_seq=turn_seq+? WHERE id IN copied',
                   (head, depth, total, elided, thinking, seq))
        db.execute('UPDATE lineage SET parent=COALESCE(parent,?), depth=depth+? WHERE node IN copied', (head, depth))
        # In one chain the node a depth reaches is the only one at that depth.
        db.execute('DROP TABLE IF EXISTS temp.chain')
        db.execute('CREATE TEMP TABLE chain(depth INTEGER PRIMARY KEY, id INTEGER)')
        db.execute(up + 'INSERT INTO chain SELECT n.depth, n.id FROM up JOIN nodes n USING(id)', (head + off['node'],))
        db.execute('UPDATE lineage SET skip=(SELECT id FROM chain WHERE depth=skip_depth(lineage.depth)) '
                   'WHERE node IN copied AND depth>1')
        db.execute('UPDATE bots SET head=head+?, last_turn=last_turn+? WHERE name=?',
                   (off['node'], off['message'], lead))


# Marks a folder a bench run made, so a later run may empty it.
MARK = '.made-by-bench'


def scratch(path):
    """An empty folder at `path` for this run: made now, or emptied when
    an earlier bench run made it. Anything else already there is refused,
    never removed."""
    path = Path(path)
    if path.exists() or path.is_symlink():
        if path.is_symlink() or not (path / MARK).is_file():
            raise SystemExit(f'{path} already exists and no bench run made it: remove it or name another')
        shutil.rmtree(path)
    path.mkdir(parents=True)
    (path / MARK).write_text('Made by a bench run, which empties it on the next run.\n')
    return path


def clear(out):
    """Room for a store at `out`. In a folder a bench run made, the files
    named after an earlier store there go (its WAL, Sonny's files beside
    it); anywhere else, anything named so already there is refused."""
    out = Path(out)
    there = list(out.parent.glob(out.name + '*'))
    if there and not (out.parent / MARK).is_file():
        raise SystemExit(f'{there[0]} already exists outside a folder a bench run made: remove it or name another')
    for old in there:
        shutil.rmtree(old) if old.is_dir() and not old.is_symlink() else old.unlink()


def make(agent, out, root, projects=2, tasks=8, seed_turns=12, lead=None, per=None, k=1, seeds=None):
    """A store at `out`: the seed (kept under `seeds` once grown), then
    the axes asked for."""
    out = Path(out)
    if not out.parent.exists():
        scratch(out.parent)
    clear(out)
    cached = Path(seeds) / f'seed-{projects}-{tasks}-{seed_turns}.sqlite' if seeds else None
    if cached and cached.exists():
        shutil.copy(cached, out)
        folders(root, projects)
    else:
        seed(agent, out, root, projects, tasks, seed_turns)
        if cached:
            cached.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(out, cached)
    with closing(sqlite3.connect(out)) as db:
        with db:
            if lead:
                lead_turns(db, lead)
            if per:
                agents(db, per)
            if k > 1:
                times(db, k, root)
        db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('agent')
    p.add_argument('out')
    p.add_argument('--root', required=True, help='the projects\' folders go under ROOT/w')
    p.add_argument('--projects', type=int, default=2)
    p.add_argument('--tasks', type=int, default=8)
    p.add_argument('--seed-turns', type=int, default=12)
    p.add_argument('--seeds', help='keep the grown seed here, and use it again')
    p.add_argument('--lead-turns', type=int)
    p.add_argument('--agents', type=int)
    p.add_argument('--times', type=int, default=1)
    a = p.parse_args()
    began = time.monotonic()
    out = make(a.agent, a.out, a.root, a.projects, a.tasks, a.seed_turns, a.lead_turns, a.agents, a.times, a.seeds)
    with closing(sqlite3.connect(out)) as db:
        counts = {t: db.execute(f'SELECT COUNT(*) FROM "{t}"').fetchone()[0]
                  for t in ('bots', 'turns', 'nodes', 'events', 'relations')}
    print(json.dumps({'store': str(out), 'bytes': out.stat().st_size, **counts,
                      'seconds': round(time.monotonic() - began, 1)}))


if __name__ == '__main__':
    main()
