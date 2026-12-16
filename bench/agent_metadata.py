"""Time what metadata touches, at a few agents and at tens of thousands.

Synthetic provider, no spend. For each size one stdio daemon starts on a new
store and takes that many bots, then closes all but `--open` of them and
parks `--busy` of the open ones on a held turn, as a big fleet runs. With
`--metadata` each bot is made with a title, the team it works in (eight to a
team) and, for every other team, its board, as Sonny keeps them; without it
the same bots hold none, which is also how a daemon before metadata runs.

Then, each `--repeat` times: every page of the open bots (a window's
listing), the first page of all bots, and with `--metadata` the page of one
team's bots, found by its key; a new bot made and given a message, one at a
time (start_task with a new agent); a message to an idle bot, one at a time,
with its title as metadata when `--metadata` (start_task with an existing
agent); and a burst of messages to every idle open bot, pipelined. Last, the
daemon's PSS.

    .local/venv/bin/python -m bench.agent_metadata --binary .local/target/release/agent \\
        --bots 1 5 50 40000 --metadata --out .local/bench/metadata
"""
import argparse
import json
import platform
import random
import shutil
import sqlite3
import time
from datetime import datetime, timezone
from pathlib import Path

from .ends import pss
from .events import nearest_rank
from .footprint import pipelined
from .runtime_client import Client
from .synthetic_model import start

BATCH = 256
TEAM = 8
THINGS = ('store', 'lookout', 'board', 'sidebar', 'approvals', 'follows', 'commons', 'packing', 'window')


def held(n):
    """The metadata Sonny would keep on bot `n`."""
    team = n // TEAM
    kept = {'sonny.title': f'Fix the {THINGS[n % len(THINGS)]} when it reads task {n}',
            'sonny.task': f't{team:05d}'}
    if team % 2 == 0:
        kept['sonny.board'] = f'board-{team:05d}'
    return kept


def name(n):
    return f'b{n:05d}'


def all_of(client, requests):
    for first in range(0, len(requests), BATCH):
        for reply in pipelined(client, requests[first:first + BATCH]):
            assert 'result' in reply, reply


def pages(client, **params):
    """Every page `bots` gives for `params`; how many bots."""
    after, listed = None, 0
    while True:
        page = client.request('bots', limit=256, **params, **({'after': after} if after else {}))['result']
        listed += len(page['bots'])
        after = page['next_after']
        if after is None:
            return listed


def timed(repeat, step):
    times = []
    for i in range(repeat):
        began = time.perf_counter()
        step(i)
        times.append((time.perf_counter() - began) * 1000)
    times.sort()
    return {'p50_ms': round(nearest_rank(times, 50), 3), 'p95_ms': round(nearest_rank(times, 95), 3)}


def run(binary, out, bots, open_, busy, metadata, repeat, server, url, seeds):
    store = out / f'state-{bots}.sqlite'
    workspace = (out / 'workspace').resolve()
    workspace.mkdir(exist_ok=True)
    open_ = min(open_, bots)
    busy = min(busy, open_ // 2)
    # The open ones spread over the store, as a fleet's are.
    step = bots / open_
    opened = sorted({int(i * step) for i in range(open_)})
    # A store made once for a size and kind, copied for each run, so each
    # daemon starts on the same rows whatever binary made them.
    seeded = seeds / f'{"metadata" if metadata else "plain"}-{bots}.sqlite' if seeds else None
    made_s = None
    if seeded and seeded.exists():
        shutil.copyfile(seeded, store)
    else:
        client = Client(binary, store, url, 'echo,wait', extra=['--max-active', '0'])
        try:
            began = time.monotonic()
            all_of(client, [('create', dict(bot=name(n), workspace=str(workspace),
                                            **({'metadata': held(n)} if metadata else {})))
                            for n in range(bots)])
            kept = set(opened)
            all_of(client, [('close', dict(bot=name(n))) for n in range(bots) if n not in kept])
            made_s = round(time.monotonic() - began, 1)
        finally:
            client.close()
        if seeded:
            with sqlite3.connect(store) as db:
                db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
            shutil.copyfile(store, seeded)
    client = Client(binary, store, url, 'echo,wait', extra=['--max-active', '0'])
    server.release.clear()
    try:
        parked = opened[:busy]
        idle = opened[busy:]
        all_of(client, [('submit', dict(bot=name(n), request_id='hold', prompt='hold: busy', delivery='queue')) for n in parked])
        row = {'bots': bots, 'open': len(opened), 'busy': len(parked), 'metadata': metadata, 'made_s': made_s}
        row['open_listing'] = timed(repeat, lambda _: pages(client, open=True))
        row['first_page'] = timed(repeat, lambda _: client.request('bots', limit=256))
        rng = random.Random(7)
        if metadata:
            teams = [f't{rng.randrange(max(1, bots // TEAM)):05d}' for _ in range(repeat)]
            row['team_page'] = timed(repeat, lambda i: pages(client, metadata={'sonny.task': teams[i]}))
            row['none_page'] = timed(repeat, lambda _: pages(client, metadata={'sonny.task': 'none'}))

        def made(i):
            bot = f'new{i:04d}'
            reply = client.request('create', bot=bot, workspace=str(workspace), model=client.model,
                                   instructions=client.instructions, tools=client.tools,
                                   **({'metadata': held(bots + i)} if metadata else {}))
            assert 'result' in reply, reply
            reply = client.request('submit', bot=bot, request_id='start', prompt='start', delivery='queue')
            assert 'result' in reply, reply
        row['new_agent'] = timed(min(repeat, 50), made)
        # Idle ones, each taking one message and finishing it before the next.
        targets = [idle[i % len(idle)] for i in range(min(repeat, 50))] if idle else []

        def given(i):
            n = targets[i]
            extra = {'metadata': {'sonny.title': f'Retitled {i}'}} if metadata else {}
            reply = client.request('submit', bot=name(n), request_id=f'next{i}', prompt='next', delivery='queue', **extra)
            assert 'result' in reply, reply
            client.finished(reply['result']['turn'], timeout=60)
        if targets:
            row['existing_agent'] = timed(len(targets), given)
        # Every idle open bot a message at once, as a burst between agents.
        burst = [('submit', dict(bot=name(n), request_id='note', prompt='note', delivery='queue',
                                 **({'metadata': {'sonny.title': f'Burst {n}'}} if metadata else {})))
                 for n in idle]
        if burst:
            began = time.perf_counter()
            replies = pipelined(client, burst)
            accepted = time.perf_counter() - began
            for reply in replies:
                client.finished(reply['result']['turn'], timeout=120)
            done = time.perf_counter() - began
            row['burst'] = {'messages': len(burst), 'accepted_per_s': round(len(burst) / accepted),
                            'finished_per_s': round(len(burst) / done)}
        row['pss_mib'] = round(pss([client.process.pid]), 1)
        row['store_mib'] = round(store.stat().st_size / 2**20, 1)
    finally:
        server.release.set()
        client.close(kill=True)
    for suffix in ('', '-wal', '-shm'):
        store.with_name(store.name + suffix).unlink(missing_ok=True)
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--bots', type=int, nargs='+', default=[1, 5, 50, 40000])
    parser.add_argument('--open', type=int, default=1000)
    parser.add_argument('--busy', type=int, default=170)
    parser.add_argument('--metadata', action='store_true')
    parser.add_argument('--repeat', type=int, default=20)
    parser.add_argument('--seeds', type=Path, help='keep each store made here, and start from it when there')
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    server, url = start()
    rows = []
    for n in args.bots:
        rows.append(run(args.binary.resolve(), args.out, n, args.open, args.busy, args.metadata, args.repeat,
                        server, url, args.seeds))
        print(json.dumps(rows[-1]), flush=True)
    result = {'when': datetime.now(timezone.utc).isoformat(), 'machine': platform.platform(), 'rows': rows}
    (args.out / 'agent_metadata.json').write_text(json.dumps(result, indent=2) + '\n')


if __name__ == '__main__':
    main()
