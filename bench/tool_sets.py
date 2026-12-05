"""Time tool sets at a fleet's size: what a client's tools cost when every
agent follows sets by name, against the same tools as each agent's own list.

Synthetic provider, no spend. For each size one stdio daemon starts on a new
store and takes that many bots, each with Sonny's shape of client tools:
sixteen tools of about 3 KB in three sets (`--mode sets`, the default), or
the same sixteen as each bot's own list (`--mode own`, which a daemon before
tool sets runs too, so this screen compares a build with sets against main).
`--active` of them then take turns, and the screen reports:

- `turn`: p50 and p95 of a text turn of each active bot, from submit to its
  end, and the store jobs and store time per turn.
- `remove` and `exact` (sets only): the same with every active bot choosing
  `{"remove": [...]}`, then an exact list.
- `choices` (sets only): 300 distinct choices, past the 256 encodings the
  daemon keeps, a turn each.
- `declare_set` (sets only): one set declared again unchanged and changed,
  and the first turn of each active bot after the change.
- `open`: the daemon's start on the store, to its first answer.

    .local/venv/bin/python -m bench.tool_sets --binary .local/target/release/agent \
        --bots 50 5000 10000 --out .local/bench/tool-sets
"""
import argparse
import json
import platform
import shutil
import statistics
import time
from datetime import datetime, timezone
from pathlib import Path

from .footprint import pipelined
from .runtime_client import Client
from .synthetic_model import start

BATCH = 64
TOOLS = 16
SETS = {'client': range(0, 2), 'client.agent': range(2, 12), 'client.tasks': range(12, 16)}


def tool(n, version=0):
    """A tool of about 3 KB, as Sonny's are, described by `version`."""
    text = f'Tool {n} at version {version}. ' + 'It does one job and says what it did. ' * 75
    return {'name': f'tool_{n:02d}', 'description': text,
            'parameters': {'type': 'object', 'properties': {'text': {'type': 'string'}},
                           'additionalProperties': False},
            'answered_by': 'bench'}


def summary(times):
    times = sorted(times)
    return {'p50_ms': round(statistics.median(times), 2),
            'p95_ms': round(times[min(len(times) - 1, int(round(.95 * (len(times) - 1))))], 2)}


def operations(client):
    return client.request('stats')['result']['store']['operations']


def spent(before, after):
    count = sum(after.get(n, {}).get('count', 0) - before.get(n, {}).get('count', 0) for n in after)
    ran = sum(after.get(n, {}).get('ran_ms', 0) - before.get(n, {}).get('ran_ms', 0) for n in after)
    return count, ran


def turns(client, bots, key):
    """One text turn of each of `bots`, submitted together: each turn's
    time from submit to its end, and the store jobs and time per turn."""
    before = operations(client)
    # From the moment the batch is sent to the moment each end was read
    # off the socket, so admission and a choice's first resolution count.
    sent = time.monotonic()
    began = []
    for reply in pipelined(client, [('submit', dict(bot=bot, request_id=key, prompt='hi', delivery='reject'))
                                    for bot in bots]):
        assert 'result' in reply, reply
        began.append(reply['result']['message'])
    times = []
    for turn in began:
        event = client.finished(turn, timeout=120)
        assert event['data']['status'] == 'completed', event
        times.append((event['_received_at'] - sent) * 1000)
    jobs, ran = spent(before, operations(client))
    return {**summary(times), 'store_jobs': round(jobs / len(bots), 2), 'store_ms': round(ran / len(bots), 3)}


def declare_sets(client, version=0):
    for name, numbers in SETS.items():
        reply = client.request('declare_set', set=name, tools=[tool(n, version) for n in numbers])
        assert 'result' in reply, reply


def run(binary, out, bots, active, mode, url):
    store = out / f'state-{mode}-{bots}.sqlite'
    workspace = (out / 'workspace').resolve()
    workspace.mkdir(exist_ok=True)
    client = Client(binary, store, url, 'echo,wait', extra=['--max-active', '0'])
    row = {'bots': bots, 'active': active, 'mode': mode}
    try:
        if mode == 'sets':
            declare_sets(client)
            choice = {'sets': list(SETS)}
        else:
            choice = {'declare': [tool(n) for n in range(TOOLS)]}
        began = time.monotonic()
        for first in range(0, bots, BATCH):
            requests = [('create', dict(bot=f'b{n:05d}', workspace=str(workspace), **choice))
                        for n in range(first, min(bots, first + BATCH))]
            for reply in pipelined(client, requests):
                assert 'result' in reply, reply
        row['created_s'] = round(time.monotonic() - began, 1)
        working = [f'b{n:05d}' for n in range(0, bots, max(1, bots // active))][:active]
        turns(client, working, 'warm')
        row['turn'] = turns(client, working, 'turn')
        if mode == 'sets':
            for name, select in (('remove', {'remove': ['tool_03']}), ('exact', ['tool_00', 'tool_05'])):
                for reply in pipelined(client, [('configure', dict(bot=bot, select=select)) for bot in working]):
                    assert 'result' in reply, reply
                turns(client, working, f'{name}-warm')
                row[name] = turns(client, working, name)
            for reply in pipelined(client, [('configure', dict(bot=bot, select=None)) for bot in working]):
                assert 'result' in reply, reply
            # Distinct choices past the kept encodings: each bot a list of
            # its own, made of the sets' tools.
            many = [f'b{n:05d}' for n in range(min(bots, 300))]
            selects = [[f'tool_{a:02d}', f'tool_{b:02d}', f'tool_{c:02d}']
                       for a in range(TOOLS) for b in range(a + 1, TOOLS) for c in range(b + 1, TOOLS)]
            for reply in pipelined(client, [('configure', dict(bot=bot, select=selects[i]))
                                            for i, bot in enumerate(many)]):
                assert 'result' in reply, reply
            row['choices'] = {'distinct': len(many), **turns(client, many, 'choices')}
            for reply in pipelined(client, [('configure', dict(bot=bot, select=None)) for bot in many]):
                assert 'result' in reply, reply
            declared = []
            for version in (0, 1):
                began = time.perf_counter()
                declare_sets(client, version)
                declared.append((time.perf_counter() - began) * 1000 / len(SETS))
            row['declare_set'] = {'unchanged_ms': round(declared[0], 3), 'changed_ms': round(declared[1], 3),
                                  'first_turn_after': turns(client, working, 'after')}
    finally:
        client.close()
    began = time.perf_counter()
    client = Client(binary, store, url, 'echo,wait', extra=['--max-active', '0'])
    try:
        client.request('stats')
        row['open_ms'] = round((time.perf_counter() - began) * 1000, 1)
        row['store_mib'] = round(store.stat().st_size / 2**20, 1)
    finally:
        client.close()
    store.unlink()
    for suffix in ('-wal', '-shm'):
        store.with_name(store.name + suffix).unlink(missing_ok=True)
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--bots', type=int, nargs='+', default=[50, 5000, 10000])
    parser.add_argument('--active', type=int, default=30)
    parser.add_argument('--mode', choices=('sets', 'own'), default='sets')
    args = parser.parse_args()
    if args.out.exists():
        shutil.rmtree(args.out)
    args.out.mkdir(parents=True)
    _, url = start()
    rows = [run(args.binary.resolve(), args.out, n, min(args.active, n), args.mode, url) for n in args.bots]
    result = {'when': datetime.now(timezone.utc).isoformat(), 'machine': platform.platform(), 'rows': rows}
    (args.out / 'tool_sets.json').write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
