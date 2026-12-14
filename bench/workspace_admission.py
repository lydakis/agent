"""Workspace reservations, on the two binaries built by the existing Perf screen.

Run only against an immediate predecessor (129) and the hold implementation
(130). No real checkout, processes or provider. Logical DML counts include
trigger work, not index writes; dbstat counts allocated bytes, not I/O.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import tempfile
import threading
import time

from .events import percentiles
from .runtime_client import Client
from .socket_client import Connection, SocketClient
from .synthetic_model import start

SAMPLES = 128
BACKLOG = 320


def request(client, op, **params):
    response = client.request(op, **params)
    if 'result' not in response:
        raise AssertionError((op, response.get('error')))
    return response['result']


def timed(call, *args, **kwargs):
    began = time.monotonic_ns()
    result = call(*args, **kwargs)
    return result, (time.monotonic_ns() - began) / 1e6


def seed(base, root, url):
    """A real finished turn and three idle bindings. No open handles."""
    path = root / 'seed.sqlite'
    with closing(SocketClient(base, path, url, 'echo')) as client:
        for bot in ('owner', 'line', 'peer'):
            (root / bot).mkdir()
            request(client, 'create', bot=bot, workspace=str(root / bot), settings={'hold_ms': 0})
        entry = request(client, 'submit', bot='line', request_id='start', prompt='seed')
        assert client.finished(entry['message'])['data']['status'] == 'completed'
    return path


def opened(seed_path, path, binary, url, version, backlog):
    """Clone before the timer. Popen to stdio ready includes all open work."""
    with closing(sqlite3.connect(seed_path)) as original, closing(sqlite3.connect(path)) as copy:
        original.backup(copy)
        assert copy.execute('PRAGMA user_version').fetchone() == (129,)
        # The same non-running, explicit attachment rows on both sides.
        # These never lapse, and the benchmark never starts this bot again.
        folder, = copy.execute("SELECT workspace FROM bots WHERE name='line'").fetchone()
        copy.executemany(
            "INSERT INTO messages(bot,request_id,delivery,status,text,workspace,sent_ms)"
            " VALUES ('line',?,'attach','attached','note',?,1)",
            [(f'a{i}', folder) for i in range(backlog)])
        copy.execute("UPDATE message_sequence SET last_id=(SELECT MAX(id) FROM messages)")
        copy.commit()
    client, ms = timed(Client, binary, path, url)
    client.close()
    with closing(sqlite3.connect(path)) as conn:
        assert conn.execute('PRAGMA user_version').fetchone() == (version,)
        assert conn.execute("SELECT COUNT(*) FROM messages WHERE status='attached'").fetchone() == (backlog,)
        sizes = dict(conn.execute("SELECT name,SUM(pgsize) FROM dbstat WHERE name GLOB 'workspace_*' GROUP BY name"))
        turn, = conn.execute("SELECT id FROM turns WHERE bot='line'").fetchone()
        # Offline only. Model process registrations and ends in a rolled-back
        # transaction, never opening a daemon on the fabricated handles.
        conn.execute("PRAGMA foreign_keys=ON")
        conn.execute("BEGIN")
        conn.executemany(
            "INSERT INTO processes(turn,bot,call_id,status) VALUES (?,'line',?,'running')",
            [(turn, f'command{i}') for i in range(BACKLOG)])
        writes = conn.total_changes
        if version == 130:
            assert conn.execute("SELECT COUNT(*) FROM workspace_processes WHERE workspace=?", (folder,)).fetchone() == (BACKLOG,)
        conn.execute("UPDATE processes SET status='finished' WHERE status='running'")
        ended = conn.total_changes - writes
        if version == 130:
            assert conn.execute("SELECT COUNT(*) FROM workspace_processes").fetchone() == (0,)
        assert writes == ended == BACKLOG * (2 if version == 130 else 1)
        conn.rollback()
    return ms, dict(workspace_bytes=sizes, process_rows=BACKLOG,
                registration_changes=writes, end_changes=ended)


def exercise(binary, path, url, model, version):
    """Time a second socket's durable submissions behind a blocked synthetic
    turn. Only the head has checks: measure that incremental cost separately."""
    client = SocketClient(binary, path, url, 'echo')
    try:
        owner = request(client, 'inspect', bot='owner')
        claim = dict(bot='owner', bot_id=owner['bot_id'], workspace=owner['workspace'],
                     root=owner['workspace'], request_id='hold')
        out = {}
        if version == 130:
            estimates = []
            for _ in range(SAMPLES):
                check, ms = timed(request, client, 'workspace_check', **claim)
                assert check['generation'] is None
                estimates.append(ms)
            out['idle_check_ms'] = percentiles(estimates)
            before = model.requests
            held, out['hold_ms'] = timed(request, client, 'workspace_hold', **claim)
            entry = request(client, 'submit', bot='owner', request_id='first', delivery='queue', prompt='ready')
            assert entry['status'] == 'queued'
            assert request(client, 'stats')['active_turns'] == 0 and model.requests == before
            _, out['release_ms'] = timed(request, client, 'workspace_ready', generation=held['generation'], **claim)
            assert client.finished(entry['message'])['data']['status'] == 'completed'
            assert model.requests == before + 1
            out['gated_requests'] = model.requests - before

        before = model.requests
        request(client.control, 'submit', bot='peer', request_id='block', prompt='hold:line')
        deadline = time.monotonic() + 5
        while model.requests == before and time.monotonic() < deadline:
            time.sleep(.001)
        assert model.requests == before + 1
        with closing(Connection(client.socket_path)) as peer, ThreadPoolExecutor(1) as pool:
            for mode in (('alone', 'paired') if version == 130 else ('alone',)):
                submits, checks = [], []
                gate = threading.Barrier(2, timeout=5)

                def concurrent_check():
                    gate.wait()
                    return timed(request, client, 'workspace_check', **claim)

                for n in range(SAMPLES):
                    future = pool.submit(concurrent_check) if mode == 'paired' else None
                    if future:
                        gate.wait()
                    reply, elapsed = timed(request, peer, 'submit', bot='peer', delivery='queue',
                                           prompt='pending', request_id=f'{mode}{n}')
                    assert reply['status'] == 'queued'
                    submits.append(elapsed)
                    if future:
                        check, elapsed = future.result()
                        assert check['generation'] is None
                        checks.append(elapsed)
                out[f'{mode}_submit_ms'] = percentiles(submits)
                if checks:
                    out['paired_check_ms'] = percentiles(checks)
        assert model.requests == before + 1
        ops = request(client, 'stats')['store']['operations']
        out['store_jobs'] = {k: v['count'] for k, v in ops.items()
                             if k in ('begin', 'workspace_check', 'workspace_ready', 'workspace_hold')}
        return out
    finally:
        # A synthetic request still held at the provider, its queue intact.
        client.close(kill=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', type=Path, required=True)
    parser.add_argument('--head', type=Path, required=True)
    args = parser.parse_args()
    model, url = start()
    try:
        with tempfile.TemporaryDirectory(prefix='workspace-screen-') as directory:
            root = Path(directory).resolve()
            source = seed(args.base, root, url)
            for backlog, versions in [(0, (129, 130)), (BACKLOG, (130, 129))]:
                for version in versions:
                    binary = args.head if version == 130 else args.base
                    path = root / f'{version}-{backlog}.sqlite'
                    open_ms, schema = opened(source, path, binary, url, version, backlog)
                    measured = exercise(binary, path, url, model, version)
                    print(json.dumps(dict(schema=version, attachments=backlog, samples=SAMPLES,
                                          structural=schema, open_to_ready_ms=open_ms,
                                          socket=measured), sort_keys=True), flush=True)
    finally:
        model.release.set()
        model.shutdown()
        model.server_close()


if __name__ == '__main__':
    main()
