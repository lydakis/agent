"""What packing the steps of idle agents' scripts saves, and what it costs.

    python -m bench.step_packing fill STORE [--steps 3] [--seed 1]
    python -m bench.step_packing run BINARY STORE OUT [--reads 400]
    python -m bench.step_packing read BINARY STORE FIXTURE [--reads 2000] [--passes 3]

`fill` gives the turns of a store (bench.store_gen makes one at 40,000
agents) the steps their scripts ran, shaped as the load profile's box
keeps them (bench/load_profile.json: step_calls rows average 12 KB, about
as many bytes as the history itself): a geometric number of steps a turn
(mean --steps), each output from 100 bytes to 1 MiB, lognormal around 2 KB
with a mean near 12 KB. Outputs are what a coding agent's shell steps
print: build and test logs, files and searches, diffs and commit logs,
API JSON and listings, cut from this repository's own sources and history
at random places, with random hashes, ids and times among them. One step
in eight is a patch, its arguments as long as its diff.

`run` copies STORE to OUT, moves every agent's last turn back eight days,
and starts BINARY on it with no turn running, so its own pass packs every
agent. It reports, as one JSON line: how long the daemon took to be ready
(a store at the schema before migrates as it opens); how long its pass
took, until a shrink's plan finds no bot due; the store file and the
payload of `step_calls` and `nodes` before, after the pass, and after a
`VACUUM` (`store_shrink`); and the time to read one call's steps
(`step_calls`), for --reads calls with outputs of 4 to 500 KB, before and after.

`read` times those reads alone, --passes times over the same --reads calls
of FIXTURE, on the store a `run` left in OUT, with nothing else running.
"""
import argparse
import json
import math
import random
import shutil
import sqlite3
import statistics
import subprocess
import time
from pathlib import Path

from .events import nearest_rank
from .runtime_client import Client
from . import coding_model

ROOT = Path(__file__).resolve().parent.parent
DAY_MS = 24 * 60 * 60 * 1000
# Lognormal output sizes: median 2 KB, mean exp(sigma^2 / 2) times that.
MEDIAN, SIGMA = 2_000, 1.89
SMALLEST, LARGEST = 100, 1 << 20


def corpus():
    """Text a coding agent's shell steps print, by kind, from this
    repository: its history with diffs, its sources, its packages."""
    def git(*args):
        return subprocess.run(['git', '-C', str(ROOT), *args], capture_output=True, text=True).stdout
    history = git('log', '-p', '--no-color', '-n', '1500')
    sources = sorted([*ROOT.glob('src/**/*.rs'), *ROOT.glob('sonny/src/**/*.rs'), *ROOT.glob('bench/*.py'),
                      *ROOT.glob('tests/*.py')])
    lines = []
    for path in sources:
        for number, line in enumerate(path.read_text(errors='replace').splitlines(), 1):
            lines.append((str(path.relative_to(ROOT)), number, line))
    lock = (ROOT / 'Cargo.lock').read_text().split('[[package]]')[1:]
    packages = [tuple(line.split('"')[1] for line in block.splitlines()[1:3]) for block in lock]
    tests = [line.strip()[3:].split('(')[0] for _, _, line in lines if line.strip().startswith('fn ')]
    subjects = [line for line in git('log', '--format=%s', '-n', '3000').splitlines() if line]
    return {'history': history, 'lines': lines, 'packages': packages, 'tests': tests,
            'subjects': subjects, 'paths': sorted({path for path, _, _ in lines})}


def hexes(rng, n):
    return ''.join(rng.choice('0123456789abcdef') for _ in range(n))


def output(rng, text, size):
    """About `size` bytes of one kind of shell output."""
    kind = rng.choices(['build', 'source', 'search', 'history', 'json', 'listing'], [20, 20, 10, 20, 20, 10])[0]
    out, length = [], 0

    def add(line):
        nonlocal length
        out.append(line)
        length += len(line) + 1
    if kind == 'history':
        start = rng.randrange(max(1, len(text['history']) - size))
        return text['history'][start:start + size]
    if kind == 'source':
        start = rng.randrange(len(text['lines']))
        for path, number, line in text['lines'][start:]:
            add(f'{number:>6}\t{line}')
            if length >= size:
                break
        return '\n'.join(out)
    while length < size:
        if kind == 'build':
            pick = rng.random()
            if pick < .5:
                name, version = rng.choice(text['packages'])
                add(f'   Compiling {name} v{version}')
            elif pick < .9:
                ms = rng.choice(['0.00s', f'{rng.random():.2f}s'])
                add(f'test {rng.choice(text["tests"])} ... ' + ('ok' if rng.random() < .97 else 'FAILED') +
                    (f' ({ms})' if rng.random() < .2 else ''))
            else:
                path, number, line = rng.choice(text['lines'])
                add(f'warning: unused variable\n  --> {path}:{number}:{rng.randrange(1, 40)}\n   |\n'
                    f'{number:>3} | {line}\n   |')
        elif kind == 'search':
            path, number, line = rng.choice(text['lines'])
            add(f'{path}:{number}:{line}')
        elif kind == 'json':
            add(json.dumps({
                'id': rng.randrange(10**9), 'number': rng.randrange(2000), 'sha': hexes(rng, 40),
                'title': rng.choice(text['subjects']), 'state': rng.choice(['open', 'closed']),
                'created_at': f'2026-{rng.randrange(1, 13):02}-{rng.randrange(1, 29):02}T'
                              f'{rng.randrange(24):02}:{rng.randrange(60):02}:{rng.randrange(60):02}Z',
                'user': {'login': rng.choice(['dev', 'bot', 'ci']), 'id': rng.randrange(10**7)},
                'labels': rng.sample(['perf', 'daemon', 'sonny', 'store', 'flaky'], rng.randrange(3)),
                'head': {'ref': f'claude/{rng.choice(text["paths"]).split("/")[-1]}', 'sha': hexes(rng, 40)},
            }, indent=2))
        else:
            add(f'-rw-r--r--  1 agent agent {rng.randrange(10**6):>8} Dec {rng.randrange(1, 31):>2} '
                f'{rng.randrange(24):02}:{rng.randrange(60):02} {rng.choice(text["paths"])}')
    return '\n'.join(out)[:size]


def size(rng):
    return int(min(LARGEST, max(SMALLEST, rng.lognormvariate(math.log(MEDIAN), SIGMA))))


def fill(store, mean, seed):
    rng, text = random.Random(seed), corpus()
    db = sqlite3.connect(store)
    turns = [row[0] for row in db.execute('SELECT id FROM turns ORDER BY id')]
    step = max(db.execute('SELECT COALESCE(MAX(id),0) FROM audit').fetchone()[0],
               db.execute('SELECT COALESCE(MAX(id),0) FROM step_calls').fetchone()[0])
    rows = 0
    for turn in turns:
        # Geometric, mean `mean`, none at all about a quarter of the time.
        count = int(math.log(1 - rng.random()) / math.log(1 - 1 / (mean + 1)))
        for n in range(count):
            step += 1
            if rng.random() < .125:
                length = size(rng)
                start = rng.randrange(max(1, len(text['history']) - length))
                patch = f'*** Begin Patch\n*** Update File: {rng.choice(text["paths"])}\n' + \
                    text['history'][start:start + length] + '\n*** End Patch'
                name, arguments, out = 'apply_patch', json.dumps({'patch': patch}), 'Success. Updated the files.'
            else:
                name = 'shell'
                arguments = json.dumps({'command': rng.choice(['cargo test', 'cargo build --release', 'rg -n',
                                                               'git log -p', 'gh api', 'ls -la', 'cat']),
                                        'workdir': f'/w/p{rng.randrange(20)}', 'timeout_ms': 600000})
                out = output(rng, text, size(rng))
            db.execute('INSERT INTO step_calls(id,turn,call_id,name,arguments,output,failed) VALUES (?,?,?,?,?,?,?)',
                       (step, turn, f'script-0/{n}', name, arguments, out, int(rng.random() < .05)))
            rows += 1
    db.commit()
    payload = db.execute('SELECT SUM(length(arguments)+COALESCE(length(output),0)) FROM step_calls').fetchone()[0]
    db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    db.close()
    return {'turns': len(turns), 'steps': rows, 'payload_bytes': payload}


def sizes(store):
    """The store file with its WAL, and the payload `step_calls` and
    `nodes` hold as kept."""
    db = sqlite3.connect(f'file:{store}?mode=ro', uri=True)
    try:
        steps = db.execute('SELECT SUM(length(arguments)+COALESCE(length(output),0)) FROM step_calls').fetchone()[0]
        nodes = db.execute('SELECT SUM(length(item)) FROM nodes').fetchone()[0]
    finally:
        db.close()
    file = sum(Path(f'{store}{suffix}').stat().st_size for suffix in ('', '-wal')
               if Path(f'{store}{suffix}').exists())
    return {'file': file, 'steps_payload': steps, 'nodes_payload': nodes}


def reads(client, calls):
    """Milliseconds to read each call's steps, one at a time."""
    took = []
    for bot, turn, call in calls:
        began = time.perf_counter()
        got = client.request('step_calls', bot=bot, turn=turn, call_id=call)
        took.append((time.perf_counter() - began) * 1000)
        assert 'result' in got and got['result']['steps'], got
    took.sort()
    return {'p50': round(statistics.median(took), 3), 'p90': round(nearest_rank(took, 90), 3),
            'p99': round(nearest_rank(took, 99), 3)}


def run(binary, fixture, out, count):
    out.mkdir(parents=True)
    store = out / 'store.sqlite'
    shutil.copyfile(fixture, store)
    db = sqlite3.connect(store)
    db.execute('UPDATE bots SET last_finished_ms=last_finished_ms-?', (8 * DAY_MS,))
    calls = sample(db, count)
    db.commit()
    db.close()
    before = sizes(store)
    server, url = coding_model.start(str(ROOT / 'src'))
    started = time.monotonic()
    client = Client(binary, store, url, 'shell,echo')
    report = {'ready_s': round(time.monotonic() - started, 2), 'schema': client.ready.get('schema')}
    try:
        report['reads_before'] = reads(client, calls)
        while client.request('store_shrink', dry_run=True)['result']['due_bots']:
            time.sleep(.2)
        report['pass_s'] = round(time.monotonic() - started - report['ready_s'], 2)
        packed = sizes(store)
        report['reads_after'] = reads(client, calls)
        client.next_id += 1
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'store_shrink'}) + '\n')
        client.process.stdin.flush()
        shrunk = client.receive(lambda m: m.get('id') == client.next_id, timeout=3600)['result']
        report['shrink'] = {key: shrunk[key] for key in ('pack_ms', 'vacuum_ms', 'packed_items')}
    finally:
        client.close()
        server.shutdown()
    report['bytes'] = {'before': before, 'packed': packed, 'vacuumed': sizes(store)}
    return report


def read(binary, store, fixture, count, passes):
    """Time reading the steps of --reads calls of FIXTURE, --passes times,
    from a store a `run` left, once the daemon finds no bot due."""
    db = sqlite3.connect(fixture)
    calls = sample(db, count)
    db.close()
    server, url = coding_model.start(str(ROOT / 'src'))
    client = Client(binary, store, url, 'shell,echo')
    try:
        while client.request('store_shrink', dry_run=True)['result']['due_bots']:
            time.sleep(.2)
        reads(client, calls[:200])
        return [reads(client, calls) for _ in range(passes)]
    finally:
        client.close()
        server.shutdown()


def sample(db, count):
    """The bot, turn and script of up to COUNT turns whose steps put out 4 to
    500 KB (the daemon answers at most 1 MiB), the same ones every time."""
    return db.execute(
        "SELECT t.bot,s.turn,substr(s.call_id,1,instr(s.call_id,'/')-1) FROM step_calls s JOIN turns t"
        " ON t.id=s.turn WHERE length(s.output) BETWEEN 4096 AND 500000 GROUP BY s.turn"
        " ORDER BY s.turn % 9973, s.turn LIMIT ?", (count,)).fetchall()


def main():
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = p.add_subparsers(dest='command', required=True)
    f = sub.add_parser('fill')
    f.add_argument('store')
    f.add_argument('--steps', type=float, default=3)
    f.add_argument('--seed', type=int, default=1)
    r = sub.add_parser('run')
    r.add_argument('binary')
    r.add_argument('store')
    r.add_argument('out')
    r.add_argument('--reads', type=int, default=400)
    t = sub.add_parser('read')
    t.add_argument('binary')
    t.add_argument('store')
    t.add_argument('fixture')
    t.add_argument('--reads', type=int, default=2000)
    t.add_argument('--passes', type=int, default=3)
    a = p.parse_args()
    if a.command == 'fill':
        print(json.dumps(fill(a.store, a.steps, a.seed)))
    elif a.command == 'read':
        print(json.dumps(read(a.binary, a.store, a.fixture, a.reads, a.passes)))
    else:
        print(json.dumps(run(a.binary, a.store, Path(a.out).resolve(), a.reads)))


if __name__ == '__main__':
    main()
