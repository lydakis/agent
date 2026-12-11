"""The messages still in line for a pattern of bots, main against a branch,
on one store (Dec 10 feedback: the Projects page's `messages` read with
`waiting` and a pattern took 9 to 28 s on a large cold store).

AGENTS stored agents in projects of a hundred (`pK.tN`), each with one
turn done, and the store grown to MESSAGES messages taken in long ago, as
a store of many months holds. WAITING of them, spread over the projects,
hold a turn running with two messages queued behind it.

For each side, from one copy of the seeded store: a daemon on it, then the
read Sonny makes (`bot` a pattern, `waiting`, `limit` 256) for every
project (`*`) and for one (`p1.*`), timed warm (the store in the page
cache) and cold (the store dropped from it before each read), with the
daemon's CPU for them.

    python3 -m bench.waiting_by_pattern --main-agent MA --agent A \\
        --agents 5000 --messages 1000000 --seed .local/waiting-5k.sqlite --out x.json
"""
import argparse
import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import connect, ended, need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.synthetic_model import start  # noqa: E402

PATTERNS = ('*', 'p1.*')


def serve(agent, store, work, name):
    server, url = start()
    sock = work / f'{name}.sock'
    daemon = subprocess.Popen(
        [agent, 'serve', '--store', str(store), '--provider', f'openai=responses,{url}', '--socket', str(sock)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(work / f'{name}.err', 'a'),
        env={**os.environ, 'HOME': str(work)}, start_new_session=True)
    return server, daemon, connect(sock, daemon)


def stop(server, daemon, control):
    control.request('shutdown', grace_ms=0)
    daemon.wait(120)
    server.shutdown()


def evict(path):
    """Drop a file from the page cache."""
    fd = os.open(path, os.O_RDONLY)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    os.close(fd)


def names(agents):
    projects = max(1, agents // 100)
    return [f'p{1 + k % projects}.t{k // projects}' for k in range(agents)]


def seed(agent, store, work, agents, messages, waiting):
    server, daemon, control = serve(agent, store, work, 'seed')
    try:
        handles = []
        for name in names(agents):
            folder = work / name.split('.')[0]
            folder.mkdir(exist_ok=True)
            need(control.request('create', bot=name, workspace=str(folder)), 'create')
            sent = need(control.request('submit', bot=name, request_id=f'{name}-0', prompt='hi'), 'submit')
            handles.append(f'{name}/{sent["message"]}')
        for handle in handles:
            ended(control, handle)
    finally:
        stop(server, daemon, control)
    # Messages taken in long ago, spread over every bot, about the size of
    # a person's note.
    db = sqlite3.connect(store)
    bots = [row[0] for row in db.execute('SELECT name FROM bots ORDER BY id')]
    have = db.execute('SELECT COUNT(*) FROM messages').fetchone()[0]
    words = 'check the deploy notes and the failing test before the release ' * 5
    rows = ((bots[k % len(bots)], f'old-{k}', 'queue', 'taken', words, 1_700_000_000_000 + k)
            for k in range(max(0, messages - have)))
    db.executemany('INSERT INTO messages(bot,request_id,delivery,status,text,sent_ms) VALUES (?,?,?,?,?,?)', rows)
    db.execute('UPDATE message_sequence SET last_id=(SELECT MAX(id) FROM messages)')
    db.commit()
    db.close()
    # The newest few: turns held running with two queued behind each.
    server, daemon, control = serve(agent, store, work, 'seed')
    try:
        # The first of each project, one project after another.
        for name in names(agents)[:waiting]:
            need(control.request('submit', bot=name, request_id=f'{name}-hold', prompt='hold:'), 'submit')
            for n in range(2):
                need(control.request('submit', bot=name, request_id=f'{name}-line-{n}', prompt='next',
                                     delivery='queue'), 'submit')
    finally:
        stop(server, daemon, control)


def read(control, pattern):
    began = time.perf_counter()
    page = need(control.request('messages', bot=pattern, waiting=True, after=0, limit=256), 'messages')
    return (time.perf_counter() - began) * 1000, len(page['messages'])


def run(agent, seeded, work, side, rounds):
    store = work / f'{side}.sqlite'
    shutil.copy(seeded, store)
    server, daemon, control = serve(agent, store, work, side)
    try:
        time.sleep(2)
        found = {}
        for pattern in PATTERNS:
            for cold in (False, True):
                read(control, pattern)
                times, cpu = [], cpu_seconds(daemon.pid)
                for _ in range(rounds):
                    if cold:
                        evict(store)
                    ms, rows = read(control, pattern)
                    times.append(ms)
                found[f'{pattern} {"cold" if cold else "warm"}'] = {
                    'rows': rows, 'median_ms': round(statistics.median(times), 2),
                    'max_ms': round(max(times), 2),
                    'daemon_cpu_ms_each': round((cpu_seconds(daemon.pid) - cpu) * 1000 / rounds, 2)}
        return found
    finally:
        stop(server, daemon, control)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--main-agent', required=True)
    parser.add_argument('--agent', required=True)
    parser.add_argument('--agents', type=int, default=5000)
    parser.add_argument('--messages', type=int, default=1_000_000)
    parser.add_argument('--waiting', type=int, default=20)
    parser.add_argument('--rounds', type=int, default=20)
    parser.add_argument('--seed', required=True)
    parser.add_argument('--work', default='.local/waiting-by-pattern')
    parser.add_argument('--out')
    args = parser.parse_args()
    work = Path(args.work).resolve()
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir(parents=True)
    seeded = Path(args.seed)
    if not seeded.exists():
        seed(args.main_agent, seeded, work, args.agents, args.messages, args.waiting)
    db = sqlite3.connect(seeded)
    shape = {'agents': db.execute('SELECT COUNT(*) FROM bots').fetchone()[0],
             'messages': db.execute('SELECT COUNT(*) FROM messages').fetchone()[0],
             'store_mb': round(seeded.stat().st_size / 2**20)}
    db.close()
    result = {'store': shape}
    for side, agent in (('main', args.main_agent), ('branch', args.agent)):
        result[side] = run(agent, seeded, work, side, args.rounds)
    print(json.dumps(result, indent=1))
    if args.out:
        Path(args.out).write_text(json.dumps(result, indent=1))


if __name__ == '__main__':
    main()
