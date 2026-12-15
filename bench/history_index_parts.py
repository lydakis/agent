"""How many parts the history index keeps while new nodes keep coming.

Replays the indexer's loop (src/store/history_index.rs keep/step) in plain
SQLite: FTS5 trigram, content='', detail=none; each step indexes up to
4 MiB of new views in one write; with --mode neg, once caught up and not
merged, it runs ('merge', -4000) and sets merged once a merge writes
nothing, as layout 1 did. A writer
thread adds WRITE_ROWS new views every WRITE_GAP seconds, as agents do.
Counts merge steps and bytes the index file wrote.

    python3 -m bench.history_index_parts DIR [--mode neg|none] [--base-mb 60 --write-gap 0.05 --secs 600]

--mode neg replays layout 1 (merge every part into one once caught up),
--mode none layout 2. --merge-pages shrinks the merge's steps, as for a
larger index.
"""
import argparse
import os
import random
import sqlite3
import string
import threading
import time
from pathlib import Path

ap = argparse.ArgumentParser()
ap.add_argument('dir')
ap.add_argument('--base-mb', type=float, default=150)
ap.add_argument('--write-gap', type=float, default=0.2, help='0 = no writes after the base')
ap.add_argument('--write-rows', type=int, default=3)
ap.add_argument('--secs', type=float, default=120)
ap.add_argument('--merge-pages', type=int, default=4000)
ap.add_argument('--mode', choices=('neg', 'none'), default='neg')
a = ap.parse_args()
d = Path(a.dir)
d.mkdir(parents=True, exist_ok=True)
if any(d.iterdir()):
    raise FileExistsError(f'output directory must be empty: {d}')
rnd = random.Random(1)
WORDS = [''.join(rnd.choice(string.ascii_lowercase) for _ in range(rnd.randint(3, 10))) for _ in range(20000)]


def view():
    return ' '.join(rnd.choice(WORDS) for _ in range(rnd.randint(20, 400)))


store = sqlite3.connect(d / 'store.db', isolation_level=None, check_same_thread=False)
store.execute('PRAGMA journal_mode=WAL')
store.execute('CREATE TABLE nodes(id INTEGER PRIMARY KEY, v TEXT)')
lock = threading.Lock()
size, nid = 0, 0
store.execute('BEGIN')
while size < a.base_mb * 2**20:
    v = view()
    nid += 1
    store.execute('INSERT INTO nodes VALUES(?,?)', (nid, v))
    size += len(v)
store.execute('COMMIT')
print('base rows', nid, 'MB', round(size / 2**20))

idx = sqlite3.connect(d / 'store.db', isolation_level=None, check_same_thread=False)
idx.execute(f"ATTACH '{d / 'index.db'}' AS hi")
idx.execute('PRAGMA hi.journal_mode=WAL')
idx.execute("CREATE VIRTUAL TABLE hi.trigrams USING fts5(view, content='', tokenize='trigram', detail=none)")
idx.execute('CREATE TABLE hi.progress(indexed_to INTEGER, merged INTEGER)')
idx.execute('INSERT INTO hi.progress VALUES(0,0)')

stop = threading.Event()


def writer():
    global nid
    while not stop.is_set():
        with lock:
            store.execute('BEGIN')
            for _ in range(a.write_rows):
                nid += 1
                store.execute('INSERT INTO nodes VALUES(?,?)', (nid, view()))
            store.execute('COMMIT')
        time.sleep(a.write_gap)


def step():
    frm, merged = idx.execute('SELECT indexed_to, merged FROM hi.progress').fetchone()
    rows, sz = [], 0
    for i, v in idx.execute('SELECT id, v FROM nodes WHERE id>? ORDER BY id LIMIT 4096', (frm,)):
        rows.append((i, v))
        sz += len(v)
        if sz >= 4 << 20:
            break
    idx.execute('BEGIN')
    kind = None
    if rows:
        idx.executemany('INSERT INTO hi.trigrams(rowid, view) VALUES(?,?)', rows)
        idx.execute('UPDATE hi.progress SET indexed_to=?', (rows[-1][0],))
        kind = 'insert'
    elif not merged and a.mode == 'none':
        idx.execute('UPDATE hi.progress SET merged=1')
        kind = 'merged'
    elif not merged:
        before = idx.total_changes
        idx.execute("INSERT INTO hi.trigrams(trigrams, rank) VALUES('merge', ?)", (-a.merge_pages,))
        if idx.total_changes - before < 2:
            idx.execute('UPDATE hi.progress SET merged=1')
            kind = 'merged'
        else:
            kind = 'merge'
    idx.execute('COMMIT')
    return kind


def varint(b, i):
    v = 0
    for k in range(9):
        c = b[i]; i += 1
        if k == 8:
            return (v << 8) | c, i
        v = (v << 7) | (c & 0x7f)
        if not c & 0x80:
            return v, i
    return v, i


def structure():
    row = idx.execute('SELECT block FROM hi.trigrams_data WHERE id=10').fetchone()
    b = row[0]
    i = 4
    nlevel, i = varint(b, i)
    nseg, i = varint(b, i)
    return nlevel, nseg


def written():
    return sum(os.path.getsize(p) for p in d.glob('index.db*'))


io0 = int(open(f'/proc/{os.getpid()}/io').read().split('write_bytes: ')[1].split()[0])
t0 = time.monotonic()
counts = {'insert': 0, 'merge': 0}
built_at = merged_at = None
writing = None
while time.monotonic() - t0 < a.secs:
    try:
        kind = step()
    except sqlite3.Error as e:
        try:
            idx.execute('ROLLBACK')
        except sqlite3.Error:
            pass
        counts['error'] = counts.get('error', 0) + 1
        if counts['error'] in (1, 10, 100):
            print(f'{time.monotonic() - t0:.0f}s step failed: {e}; structure {structure()}', flush=True)
        time.sleep(.2)
        continue
    if sum(counts.values()) % 100 == 0:
        print(f'{time.monotonic() - t0:.0f}s {counts} levels/segments {structure()} index MB {written() / 2**20:.0f}', flush=True)
    if kind is None:
        if merged_at is None:
            merged_at = time.monotonic() - t0
        time.sleep(1)  # IDLE: rest until the next wake
        continue
    if kind == 'merged':
        merged_at = time.monotonic() - t0
        print(f'merged=1 at {merged_at:.1f}s after {counts} structure {structure()}')
        if writing is None and a.write_gap > 0:
            print('agents start writing')
            writing = threading.Thread(target=writer, daemon=True)
            writing.start()
        continue
    counts[kind] += 1
    if kind == 'merge' and built_at is None:
        built_at = time.monotonic() - t0
        print(f'caught up at {built_at:.1f}s, index MB {written() / 2**20:.0f}; agents start writing')
        if a.write_gap > 0:
            writing = threading.Thread(target=writer, daemon=True)
            writing.start()
stop.set()
io1 = int(open(f'/proc/{os.getpid()}/io').read().split('write_bytes: ')[1].split()[0])
print({'secs': round(time.monotonic() - t0), 'steps': counts, 'caught_up_s': built_at,
       'merged_s': merged_at, 'index_mb': round(written() / 2**20),
       'disk_written_mb': round((io1 - io0) / 2**20)})
