"""What an agent's history search costs, every page of it, on a grown store.

    .local/venv/bin/python -m bench.history_search BINARY STORE [--runs 3] [--out FILE]
        [--bot BOT --query TEXT...]

Searches the longest history in STORE (grown by `bench.grow_store`) through
the daemon, as the history tool does: for a turn's own words at the newest
turn and 10%, 50% and 99% back (each prompt's `run:SEQ:` is in that turn
alone) and for text in no turn, every page until the search is done; for a
common word, a phrase and a piece inside words, the first page. Each query is
timed cold (the store and its index dropped from the page cache first, and
the daemon started again) and warm, and reports its pages and matches. A
binary that keeps a history index is timed once the index reaches the
store's newest node. Copy the store first: a newer binary brings it forward.
"""
import argparse
import json
import os
import sqlite3
import statistics
import time
from pathlib import Path

from .runtime_client import Client


def drop_cache(store):
    for path in Path(store).parent.glob(Path(store).name + '*'):
        fd = os.open(path, os.O_RDONLY)
        try:
            os.fsync(fd)
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        finally:
            os.close(fd)


def queries(store):
    """The longest history's bot, and what to search it for."""
    conn = sqlite3.connect(Path(store).resolve().as_uri() + '?mode=ro', uri=True)
    try:
        bot, head = conn.execute(
            'SELECT b.name,b.head FROM bots b JOIN nodes n ON n.id=b.head ORDER BY n.depth DESC LIMIT 1'
        ).fetchone()
        prompts = [row[0] for row in conn.execute(
            "WITH RECURSIVE up(id,parent) AS (SELECT id,parent FROM nodes WHERE id=?1"
            " UNION ALL SELECT n.id,n.parent FROM nodes n JOIN up ON n.id=up.parent)"
            " SELECT json_extract(CAST(n.item AS TEXT),'$.content[0].text') FROM up JOIN nodes n ON n.id=up.id"
            " WHERE n.turn_seq IS NOT NULL ORDER BY n.id DESC", (head,))]
    finally:
        conn.close()
    seqs = [p.split(':')[1] for p in prompts if p and p.startswith('run:')]
    picked = {f'own words, {share}% back': f'run:{seqs[min(len(seqs) - 1, len(seqs) * share // 100)]}:'
              for share in (0, 10, 50, 99)}
    return bot, len(prompts), {
        **picked,
        'in no turn': 'run:99999999:',
        'common word': 'store',
        'common phrase': 'the migration must',
        'inside words': 'igratio',
    }


def search(client, bot, query, pages_most):
    """One search, up to `pages_most` pages: seconds, pages, matches."""
    started, pages, matches, before = time.perf_counter(), 0, 0, None
    while True:
        reply = client.request('history_search', bot=bot, query=query, before=before)
        assert 'result' in reply, reply
        pages += 1
        matches += len(reply['result']['matches'])
        before = reply['result']['next_before']
        if before is None or pages == pages_most:
            return time.perf_counter() - started, pages, matches


def indexed(store):
    """Whether the history index beside the store reaches its newest node,
    or None when there is no index."""
    index = Path(str(store) + '-index')
    if not index.exists():
        return None
    try:
        conn = sqlite3.connect(f'file:{index}?mode=ro', uri=True)
        newest = sqlite3.connect(f'file:{store}?mode=ro', uri=True)
        try:
            to = conn.execute('SELECT indexed_to,merged FROM progress').fetchone()
            top = newest.execute('SELECT max(id) FROM nodes').fetchone()[0]
        finally:
            conn.close()
            newest.close()
    except sqlite3.Error:
        return False
    return to is not None and to[0] >= top and to[1] == 1


def main():
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('store')
    p.add_argument('--runs', type=int, default=3)
    p.add_argument('--out')
    p.add_argument('--bot', help='search this bot for --query instead')
    p.add_argument('--query', action='append', default=[])
    a = p.parse_args()
    store = Path(a.store).resolve()
    bot, turns, asked = queries(store)
    if a.bot:
        bot, asked = a.bot, {query: query for query in a.query}
    start = lambda: Client(a.binary, store, 'http://127.0.0.1:9/v1')  # noqa: E731
    client = start()
    built = time.time()
    while indexed(store) is False:
        time.sleep(1)
    index_s = round(time.time() - built) if indexed(store) else None
    client.request('shutdown')
    client.close()
    results = {'bot': bot, 'turns': turns, 'index_built_s': index_s, 'queries': {}}
    for name, query in asked.items():
        # A word in most turns has more pages than anyone reads: the first.
        most = 1 if name.startswith(('common', 'inside')) else None
        timed = {'cold': [], 'warm': []}
        for _ in range(a.runs):
            drop_cache(store)
            client = start()
            seconds, pages, matches = search(client, bot, query, most)
            timed['cold'].append(seconds)
            seconds, _, _ = search(client, bot, query, most)
            timed['warm'].append(seconds)
            client.request('shutdown')
            client.close()
        results['queries'][name] = {
            'query': query, 'pages': pages, 'matches': matches,
            **{k: round(statistics.median(v) * 1000, 1) for k, v in timed.items()}}
        print(name, results['queries'][name], flush=True)
    print(json.dumps(results))
    if a.out:
        Path(a.out).write_text(json.dumps(results, indent=1))


if __name__ == '__main__':
    main()
