"""What a lookout's restart costs over a long replay.

A lookout started again follows from before the oldest turn still under
way, which can lie hundreds of thousands of events back. This seeds that:
P projects of T tasks (as `bench.lookout_scale` makes them) run a few
rounds of turns, the daemon stops, and EVENTS durable events of the kinds a
lookout follows are copied from those rounds into the store (with every
ASK_EVERY-th a cut `ask` call's start, whose whole arguments the lookout
reads from the task's history). The lookout's cursor file then says the
news ends past them and the replay starts before them, as George's did
("7080849 6612868"). One turn more runs after them, news to the lookout.

The daemon starts again, the lookout starts, and this reports how long it
took to reach that turn (its cursor file names it, read once a second), how
many times it fell behind and connected again, and its CPU and peak RSS.

    python3 -m bench.lookout_replay --events 500000 --out /tmp/replay \
        --sonny .local/target/release/sonny
"""
import argparse
import json
import os
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.lookout_scale import Bench, Conn, Sampler, cpu_seconds  # noqa: E402

KINDS = ('accepted', 'queued', 'steered', 'message_ended', 'turn_finished',
         'tool_started', 'tool_completed')


def start_daemon(bench):
    bench.daemon = subprocess.Popen(
        [str(bench.agent), 'serve', '--store', str(bench.store), '--provider',
         f'openai=responses,{bench.url}', '--socket', str(bench.socket)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=open(bench.out / 'daemon.err', 'a'), env=bench.env, start_new_session=True)
    deadline = time.monotonic() + 60
    while True:
        try:
            bench.control = Conn(bench.socket)
            bench.control.request('stats')
            return
        except (FileNotFoundError, ConnectionRefusedError, TimeoutError):
            if time.monotonic() > deadline:
                raise
            time.sleep(.1)


def seed(store, events, ask_every):
    db = sqlite3.connect(store)
    marks = ','.join('?' * len(KINDS))
    template = db.execute(
        f"SELECT bot,turn,kind,data,written_ms,message FROM events WHERE kind IN ({marks}) "
        "AND bot GLOB 'p*.t*' ORDER BY id", KINDS).fetchall()
    assert template, 'no turns to copy'
    # Each turn's calls, as a task's would be: an echo started and done.
    rows, n = [], 0
    for bot, turn, kind, data, written, message in template:
        if kind == 'accepted':
            rows.append((bot, turn, 'tool_started', json.dumps(
                {'call_id': f'e{n}', 'name': 'echo', 'arguments': json.dumps({'text': 'x' * 200})}),
                written, None))
            rows.append((bot, turn, 'tool_completed', json.dumps(
                {'call_id': f'e{n}', 'name': 'echo', 'output': 'x' * 200}), written, None))
        rows.append((bot, turn, kind, data, written, message))
    first = db.execute('SELECT coalesce(max(id),0) FROM events').fetchone()[0] + 1
    batch, made = [], 0
    while made < events:
        for bot, turn, kind, data, written, message in rows:
            if made >= events:
                break
            made += 1
            if ask_every and made % ask_every == 0:
                kind, data = 'tool_started', json.dumps(
                    {'call_id': f'a{made}', 'name': 'ask', 'arguments': '{"questions":[{"q',
                     'arguments_truncated': True})
            batch.append((bot, turn, kind, data, written, message))
            if len(batch) >= 50000:
                db.executemany('INSERT INTO events(bot,turn,kind,data,written_ms,message) '
                               'VALUES (?,?,?,?,?,?)', batch)
                batch.clear()
    if batch:
        db.executemany('INSERT INTO events(bot,turn,kind,data,written_ms,message) '
                       'VALUES (?,?,?,?,?,?)', batch)
    db.commit()
    last = db.execute('SELECT max(id) FROM events').fetchone()[0]
    db.close()
    return first, last


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--projects', type=int, default=10)
    parser.add_argument('--tasks', type=int, default=10)
    parser.add_argument('--rounds', type=int, default=3)
    parser.add_argument('--events', type=int, default=500000)
    parser.add_argument('--ask-every', type=int, default=0,
                        help="every Nth seeded event is a cut ask call's start (0: none)")
    parser.add_argument('--timeout', type=float, default=1800)
    parser.add_argument('--out', required=True)
    parser.add_argument('--agent')
    parser.add_argument('--sonny')
    parser.add_argument('--seeded', help='a store this bench seeded before, copied rather than made again')
    args = parser.parse_args()
    args.judge_ms, args.deltas, args.delta_ms, args.settle = 0, 4, 10, 1
    bench = Bench(args)
    results = {'projects': args.projects, 'tasks': args.tasks, 'events': args.events,
               'ask_every': args.ask_every, 'sonny': str(bench.sonny)}
    try:
        seeded = Path(args.seeded) if args.seeded else None
        if seeded and seeded.exists():
            bench.control.request('shutdown')
            bench.daemon.wait(30)
            for suffix in ('', '-wal', '-shm'):
                Path(str(bench.store) + suffix).unlink(missing_ok=True)
            subprocess.run(['cp', '-a', str(seeded) + '/.', str(bench.out)], check=True)
            meta = json.loads((bench.out / 'seed.json').read_text())
            bench.from_turn = meta['from_turn']
        else:
            bench.setup()
            bench.start_lookout('seed')
            bench.load(0, rounds=args.rounds)
            bench.stop_lookout()
            bench.control.request('shutdown')
            bench.daemon.wait(30)
            first, last = seed(bench.store, args.events, args.ask_every)
            meta = {'first': first, 'last': last, 'from_turn': bench.from_turn}
            # A lookout started again finds the news ends past what was
            # seeded, and the replay starts before it.
            Path(str(bench.store) + '.lookout.cursor').write_text(f'{last} {first - 1}\n')
            (bench.out / 'seed.json').write_text(json.dumps(meta))
            if seeded:
                seeded.mkdir(parents=True, exist_ok=True)
                subprocess.run(['cp', '-a', str(bench.out) + '/.', str(seeded)], check=True)
        results['seeded'] = meta['last'] - meta['first'] + 1
        start_daemon(bench)
        # The turn past the seeded events: news, so the lookout's cursor
        # names it once the replay reaches it.
        task = bench.tasks()[0]
        lead = task.split('.')[0] + '.lead'
        bench.control.request('submit', bot=task, request_id='marker', prompt='stream:1:0',
                              delivery='reject', **{'from': {'bot': lead, 'turn': bench.from_turn[lead]}})
        while bench.busy_tasks():
            time.sleep(.1)
        db = sqlite3.connect(bench.store)
        marker = db.execute('SELECT max(id) FROM events').fetchone()[0]
        db.close()
        log = open(bench.out / 'lookout-replay.out', 'w')
        started = time.monotonic()
        bench.lookout = subprocess.Popen(
            [str(bench.sonny), 'lookout', '--store', str(bench.store), '--socket', str(bench.socket)],
            stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=bench.env, start_new_session=True)
        sampler = Sampler(bench.lookout.pid)
        daemon_cpu = cpu_seconds(bench.daemon.pid)
        cursor_file = Path(str(bench.store) + '.lookout.cursor')
        reached = None
        while time.monotonic() - started < args.timeout:
            try:
                cursor = int(cursor_file.read_text().split()[0])
            except (OSError, ValueError, IndexError):
                cursor = 0
            if cursor >= marker:
                reached = time.monotonic() - started
                break
            if bench.lookout.poll() is not None:
                break
            time.sleep(.1)
        stats = sampler.done()
        lines = [json.loads(line) for line in (bench.out / 'lookout-replay.out').read_text().splitlines()
                 if line.startswith('{')]
        results.update({
            'live_s': round(reached, 1) if reached is not None else None,
            'lagged': sum(1 for line in lines if line.get('event') == 'lagged'),
            'disconnected': sum(1 for line in lines if line.get('event') == 'disconnected'),
            'lookout_cpu_s': stats['cpu_s'],
            'lookout_peak_rss_mib': stats['peak_rss_mib'],
            'daemon_cpu_s': round(cpu_seconds(bench.daemon.pid) - daemon_cpu, 2),
        })
        print(json.dumps(results, indent=1))
        (bench.out / 'results.json').write_text(json.dumps(results, indent=1))
    finally:
        bench.close()


if __name__ == '__main__':
    main()
