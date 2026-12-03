"""Time the pre-window lookup in a real `sonny sky --replay 1h` over a Unix socket.

python3 -m bench.sky_prior --base BASE_BIN_DIR --new NEW_BIN_DIR --out results.json
"""
import argparse
import asyncio
import contextlib
import fcntl
import json
import os
import pty
import sqlite3
import statistics
import struct
import subprocess
import tempfile
import termios
import time
from pathlib import Path

from .runtime_client import serve_args
from .socket_client import SocketClient
from .targets import clean_env

URL = 'http://127.0.0.1:9/v1'
PAIRS = 768


def copy_store(source, target):
    # The schema or the last batch of events can still be in the WAL.
    with contextlib.closing(sqlite3.connect(source)) as db, contextlib.closing(sqlite3.connect(target)) as copy:
        db.backup(copy)


def seed(store, count, sparse):
    """Every fourth event is a peer send. Only the distribution of pairs changes."""
    names = [f'agent{i:04d}' for i in range(1010)]
    newest = {}
    checks = []
    cutoff = int(time.time() * 1000) - 3_600_000
    with contextlib.closing(sqlite3.connect(store)) as db, db:
        db.execute('PRAGMA foreign_keys=ON')
        db.executemany("""INSERT INTO bots(name,id,status,provider,family,model)
                          VALUES (?,?,'idle','openai','responses','synthetic')""",
                       [(name, i + 1) for i, name in enumerate(names)])
        for i in range(1, count + 1):
            # The measured replay starts after this whole trace. Also verify a
            # cutoff inside it, including a send exactly on the boundary.
            stamp = cutoff - 3_600_000 - (count - i) * 10
            if i == max(4, (count // 8) * 4):
                checks.append((stamp, sorted(newest.values(), reverse=True)[:PAIRS]))
            to = i % len(names)
            data = {'message': i, 'node': i}
            author = None
            kind = 'steered' if i % 20 == 0 else 'accepted'
            if i % 4 == 0:
                if sparse:
                    to = (i // 4) % 8
                sender = (to + 1 + (0 if sparse else i // len(names) % 10)) % len(names)
                author = names[sender]
                data['from'] = {'bot': author, 'bot_id': sender + 1, 'turn': max(1, i - 1)}
                newest[names[to], author] = i
            db.execute("""INSERT INTO messages(id,bot,request_id,delivery,status,turn,text,from_bot)
                          VALUES (?,?,?,'reject','taken',?,'synthetic',?)""",
                       (i, names[to], str(i), i, author))
            db.execute("""INSERT INTO turns(id,bot,status,started_ms,finished_ms)
                          VALUES (?,?,'completed',?,?)""", (i, names[to], stamp, stamp))
            db.execute("""INSERT INTO events(id,bot,turn,kind,data,written_ms,message)
                          VALUES (?,?,?,?,?,?,?)""", (i, names[to], i, kind, json.dumps(data), stamp, i))
    checks.append((cutoff, sorted(newest.values(), reverse=True)[:PAIRS]))
    return checks


def check_pairs(daemon, cutoff, expected):
    pairs = {}
    before = None
    while len(pairs) < PAIRS:
        reply = daemon.request('message_pairs', before_ms=cutoff, before=before, limit=PAIRS)
        assert 'result' in reply, reply
        page = reply['result']
        for event in page['events']:
            pairs.setdefault((event['bot'], event['data']['from']['bot']), event['cursor'])
        previous, before = before, page['next_before']
        if before is None:
            break
        assert previous is None or before < previous
    assert list(pairs.values())[:PAIRS] == expected


async def timed(sonny, store, real, tap, env):
    """Relay unmodified bytes. Time from the first prior request to the first cast read."""
    loop = asyncio.get_running_loop()
    measured = loop.create_future()
    started = None
    requests = received = 0
    connections = set()

    async def relay(reader, writer):
        nonlocal requests, received, started
        task = asyncio.current_task()
        connections.add(task)
        remote = None
        try:
            upstream, remote = await asyncio.open_unix_connection(real)
            prior = False

            async def replies():
                nonlocal received
                while chunk := await upstream.read(128 * 1024):
                    if prior:
                        received += len(chunk)
                    writer.write(chunk)
                    await writer.drain()

            async def commands():
                nonlocal requests, started, prior
                while line := await reader.readline():
                    q = json.loads(line)
                    op = q.get('op')
                    if op == 'message_pairs' or (op == 'follow' and q.get('kinds') == ['accepted', 'steered']):
                        if started is None:
                            started = time.perf_counter()
                        requests += 1
                        prior = True
                    elif op == 'bots' and started is not None and not measured.done():
                        measured.set_result(dict(ms=(time.perf_counter() - started) * 1000,
                                                 bytes=received, requests=requests))
                    remote.write(line)
                    await remote.drain()

            jobs = [asyncio.create_task(f()) for f in (commands, replies)]
            try:
                await asyncio.wait(jobs, return_when=asyncio.FIRST_COMPLETED)
            finally:
                for job in jobs:
                    job.cancel()
                await asyncio.gather(*jobs, return_exceptions=True)
        finally:
            writer.close()
            if remote:
                remote.close()
            connections.discard(task)

    async with await asyncio.start_unix_server(relay, tap):
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 48, 120, 0, 0))

        def terminal():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        def drain():
            try:
                if b'\x1b[6n' in os.read(master, 65536):
                    os.write(master, b'\x1b[1;1R')
            except OSError:
                pass

        child = subprocess.Popen([sonny, 'sky', '--replay', '1h', '--store', store, '--socket', tap],
                                 env=env, stdin=slave, stdout=slave, stderr=slave, preexec_fn=terminal)
        os.close(slave)
        loop.add_reader(master, drain)
        try:
            return await asyncio.wait_for(measured, 60)
        finally:
            loop.remove_reader(master)
            os.close(master)
            child.kill()
            child.wait(timeout=5)
            for task in list(connections):
                task.cancel()
            await asyncio.gather(*list(connections), return_exceptions=True)


async def run(args, folder):
    env = {**clean_env(), 'HOME': str(folder), 'TERM': 'xterm-256color'}
    empty = folder / 'empty.db'
    subprocess.run([args.base / 'agent', *serve_args(empty, URL)], env=env,
                   input=b'{"op":"shutdown","id":1}\n', stdout=subprocess.DEVNULL, check=True)
    report = {}
    for size in args.turns:
        for shape in ('dense', 'sparse'):
            store = folder / 'seed.db'
            copy_store(empty, store)
            checks = seed(store, size, shape == 'sparse')
            runs = {'base': [], 'new': []}
            clients = {}
            with contextlib.ExitStack() as cleanup:
                for name, binary in [('base', args.base), ('new', args.new)]:
                    copy = folder / f'{name}.db'
                    copy_store(store, copy)
                    daemon = SocketClient(binary / 'agent', copy, URL, '', env=env)
                    cleanup.callback(daemon.close)
                    clients[name] = (binary / 'sonny', copy, daemon)
                for i in range(args.runs + 1):
                    for name in (('base', 'new') if i % 2 == 0 else ('new', 'base')):
                        tap = folder / 'tap.sock'
                        sonny, copy, daemon = clients[name]
                        sample = await timed(sonny, copy, daemon.socket_path, tap, env)
                        tap.unlink(missing_ok=True)
                        if i:
                            runs[name].append(sample)
                for cutoff, expected in checks:
                    check_pairs(clients['new'][2], cutoff, expected)
            key = f'{size}-{shape}'
            report[key] = dict(pairs=len(checks[-1][1]), runs=runs)
            print(key, {k: round(statistics.median(v['ms'] for v in samples), 2)
                        for k, samples in runs.items()}, flush=True)
    return report


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', type=Path, required=True)
    parser.add_argument('--new', type=Path, required=True)
    parser.add_argument('--turns', nargs='+', type=int, default=[10000, 40000, 80000])
    parser.add_argument('--runs', type=int, default=7)
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    if args.runs < 1 or min(args.turns) < 1:
        parser.error('--runs and --turns must be positive')
    with tempfile.TemporaryDirectory(prefix='sky-prior-', dir='/tmp') as tmp:
        result = asyncio.run(run(args, Path(tmp)))
    args.out.write_text(json.dumps(result, indent=2) + '\n')
