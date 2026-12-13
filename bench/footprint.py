"""Measure what the daemon holds: idle, per idle bot, and after a turn each.

Synthetic provider, no spend. One stdio daemon starts with no bots; RSS is
read a second after each phase settles. Bots are created in pipelined
batches of 64, then each takes one text turn; that phase also reports daemon
CPU and store work per turn. RSS after the turns is the allocator's
high-water mark from running them, not the live state of finished bots.
"""
import argparse
from contextlib import closing
from datetime import datetime, timezone
import json
import platform
import sqlite3
import time
from pathlib import Path

import psutil

from .admission_burst import cpu_ms
from .runtime_client import Client
from .synthetic_model import start
from .targets import file_hash

BATCH = 64


def pipelined(client, requests):
    """Write the requests together; return their replies in request order."""
    ids = []
    for op, params in requests:
        if op == 'create':
            params.setdefault('model', client.model)
            params.setdefault('instructions', client.instructions)
            params.setdefault('tools', client.tools)
        client.next_id += 1
        ids.append(client.next_id)
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': op, **params}) + '\n')
    client.process.stdin.flush()
    wanted, replies = set(ids), {}
    while wanted:
        reply = client.receive(lambda m: m.get('id') in wanted, timeout=60)
        wanted.discard(reply['id'])
        replies[reply['id']] = reply
    return [replies[i] for i in ids]


def store_bytes(out):
    return sum(f.stat().st_size for f in out.glob('state.sqlite*'))


def written_bytes(process):
    """Bytes the process sent toward the disk (Linux's /proc io), or None
    where the system does not count them."""
    try:
        return process.io_counters().write_bytes
    except (AttributeError, psutil.AccessDenied):
        return None


def rss_checkpoint(process):
    """Linux status counters in KiB, plus cumulative daemon write_bytes.
    No daemon request, memory-map walk or extra sleep between batches.
    """
    try:
        fields = {}
        for line in Path(f'/proc/{process.pid}/status').read_bytes().splitlines():
            key, _, value = line.partition(b':')
            if key in (b'VmRSS', b'RssAnon', b'RssFile', b'RssShmem'):
                amount, unit = value.split()
                if unit != b'kB':
                    return None
                fields[key.decode()] = int(amount)
        if len(fields) == 4:
            return dict(fields, write_bytes=written_bytes(process))
    except (OSError, ValueError, psutil.Error):
        return None


def owner_index(path):
    """Only after shutdown. These turns never change a binding. Allocated
    pages are not resident pages. Zero means no such index, not no sample.
    """
    try:
        with closing(sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True)) as db:
            bindings, paths, size = db.execute(
                'SELECT count(workspace),count(DISTINCT workspace),sum(length(CAST(workspace AS BLOB))) FROM bots'
            ).fetchone()
            allocated, = db.execute("SELECT sum(pgsize) FROM dbstat WHERE name='workspace_owners'").fetchone()
            return dict(bindings=bindings, paths=paths, path_bytes=size, owner_pages_bytes=allocated or 0)
    except (OSError, sqlite3.Error):
        return None


def run(binary, out, bots, observation=None):
    model, url = start()
    client = None
    try:
        workspace = (out / 'workspace').resolve()
        workspace.mkdir()
        client = Client(binary, out / 'state.sqlite', url, 'echo,shell,wait', extra=['--max-active', '0'])
        process = psutil.Process(client.process.pid)

        def rss_mib():
            time.sleep(1)
            return process.memory_info().rss / 2**20

        idle = rss_mib()
        if observation is not None:
            observation['empty'] = rss_checkpoint(process)
        for first in range(0, bots, BATCH):
            for reply in pipelined(client, [('create', dict(bot=f'b{n}', workspace=str(workspace)))
                                            for n in range(first, min(bots, first + BATCH))]):
                assert 'result' in reply, reply
            if observation is not None and first == 0 and bots >= BATCH:
                observation['first_batch'] = rss_checkpoint(process)
        created = rss_mib()
        if observation is not None:
            observation['created'] = rss_checkpoint(process)
        before = client.request('stats')['result']['store']['operations']
        stored, written = store_bytes(out), written_bytes(process)
        began, cpu = time.monotonic(), cpu_ms(process)
        turns = []
        for first in range(0, bots, BATCH):
            for reply in pipelined(client, [('submit', dict(bot=f'b{n}', request_id='one', prompt='hi', delivery='reject'))
                                            for n in range(first, min(bots, first + BATCH))]):
                assert 'result' in reply, reply
                turns.append(reply['result']['turn'])
        for turn in turns:
            event = client.finished(turn, timeout=60)
            assert event['data']['status'] == 'completed', event
        elapsed, cpu = time.monotonic() - began, cpu_ms(process) - cpu
        written = None if written is None else written_bytes(process) - written
        stored = store_bytes(out) - stored
        after = client.request('stats')['result']['store']['operations']
        operations = {name: {key: value[key] - before.get(name, {}).get(key, 0) for key in ('count', 'ran_ms')}
                      for name, value in after.items()}
        turned = rss_mib()
        if observation is not None:
            observation['turn_write_bytes'] = written
        jobs = sum(op['count'] for name, op in operations.items() if name != 'commit')
        return dict(idle_rss_mib=idle, bots_rss_mib=created, per_idle_bot_kib=(created - idle) * 1024 / bots,
                    turns_rss_mib=turned, turns_s=elapsed, cpu_ms_per_turn=cpu / bots,
                    store_jobs_per_turn=jobs / bots,
                    commits_per_turn=operations.get('commit', {}).get('count', 0) / bots,
                    store_bytes=store_bytes(out),
                    # What the turns wrote to the disk against what the store
                    # grew by: WAL frames, checkpoints and sidecars count in
                    # the first, so it says what a turn costs the drive.
                    written_kib_per_turn=None if written is None else written / 1024 / bots,
                    store_growth_kib_per_turn=stored / 1024 / bots,
                    operations=operations)
    finally:
        if client:
            client.close()
        model.shutdown()
        model.server_close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=Path('.local/target/release/agent'))
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--bots', type=int, default=1000)
    parser.add_argument('--repeat', type=int, default=3)
    parser.add_argument('--workspace-rss', action='store_true',
                        help='observe Linux creation RSS and owner index allocation on the same measured runs')
    args = parser.parse_args()
    if not 1 <= args.bots <= 10000 or args.repeat < 1:
        parser.error('use 1–10,000 bots and at least one measured repetition')
    args.out.mkdir(parents=True, exist_ok=False)
    binary = args.binary.resolve()
    result = dict(schema='footprint_v1', binary_sha256=file_hash(binary),
                  observed_at=datetime.now(timezone.utc).isoformat(),
                  observer_sha256=file_hash(Path(__file__)),
                  fixture_sha256=file_hash(Path(__file__).with_name('synthetic_model.py')),
                  host=dict(system=platform.system(), architecture=platform.machine(),
                            python=platform.python_version()),
                  bots=args.bots, runs=[])
    for n in range(args.repeat + 1):
        directory = args.out / str(n)
        directory.mkdir()
        observation = {} if args.workspace_rss and n else None
        row = dict(warmup=n == 0, **run(binary, directory, args.bots, observation))
        if observation is not None:
            observation['after_close'] = owner_index(directory / 'state.sqlite')
            row['workspace_rss'] = dict(sample=n, batch=BATCH, bots=args.bots, **observation)
        result['runs'].append(row)
        (args.out / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
        print(json.dumps({k: v for k, v in row.items() if k != 'operations'}), flush=True)


if __name__ == '__main__':
    main()
