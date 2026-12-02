"""Grow a store with coding-shaped turns across many agents.

    .local/venv/bin/python -m bench.grow_store BINARY STORE --agents 5000 [--inflight 48]

Agents start..start+agents-1. 1% are leads with ~120 turns; the rest take a
geometric number of turns (mean ~6). Each turn has 0-6 shell rounds against
the synthetic model in `bench.coding_model`. The store-growth screens'
5,000 agents make about 38,000 turns and a 1.4 GB store.
"""
import argparse
import random
import time
from pathlib import Path

from . import coding_model
from .runtime_client import Client

NAMES = ['fix', 'add', 'ship', 'check', 'review', 'triage', 'bench', 'port', 'trace', 'shrink']
THINGS = ['store', 'lookout', 'board', 'sidebar', 'approvals', 'follows', 'commons', 'packing', 'window']


def name(i, rng):
    if i % 100 == 0:
        return f'lead-{i:05d}'
    return f'task-{rng.choice(NAMES)}-{rng.choice(THINGS)}-{i:05d}'


def main():
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('store')
    p.add_argument('--agents', type=int, default=5000)
    p.add_argument('--start', type=int, default=0)
    p.add_argument('--inflight', type=int, default=48)
    p.add_argument('--lead-turns', type=int, default=120)
    p.add_argument('--mean', type=float, default=6)
    a = p.parse_args()
    _, url = coding_model.start(str(Path(__file__).resolve().parent.parent / 'src'))
    work = Path(a.store).parent / 'ws'
    work.mkdir(exist_ok=True)
    client = Client(a.binary, a.store, url, 'shell,echo')
    rng = random.Random(a.start)
    plan = {}
    for i in range(a.start, a.start + a.agents):
        n = name(i, rng)
        turns = a.lead_turns if i % 100 == 0 else max(1, int(rng.expovariate(1 / a.mean)) + 1)
        r = client.request('create', bot=n, workspace=str(work))
        assert 'result' in r, r
        plan[n] = turns
    print('created', len(plan), flush=True)
    queue = list(plan)
    rng.shuffle(queue)
    left = dict(plan)
    inflight = {}  # message -> bot
    seq, done, t0 = 0, 0, time.time()

    def submit(bot):
        nonlocal seq
        seq += 1
        rounds = rng.choice([0, 1, 1, 2, 2, 3, 3, 4, 5, 6])
        prompt = f'run:{seq + a.start * 1000}:{rounds}: ' + coding_model.prose(rng, rng.randint(200, 3000))
        r = client.request('submit', bot=bot, request_id=f'r{a.start}-{seq}', prompt=prompt)
        assert 'result' in r, r
        inflight[r['result']['message']] = bot

    ready = list(queue)
    while ready or inflight:
        while ready and len(inflight) < a.inflight:
            submit(ready.pop())
        ev = client.receive(lambda m: m.get('event') == 'turn_finished', timeout=120)
        bot = inflight.pop(ev['turn'], None)
        client.saved[:] = [m for m in client.saved if m.get('event') == 'turn_finished']
        if bot is None:
            continue
        done += 1
        left[bot] -= 1
        if left[bot] > 0:
            ready.insert(rng.randrange(len(ready) + 1), bot)
        if done % 2000 == 0:
            print(done, 'turns', round(time.time() - t0), 's', flush=True)
    print('total turns', done, round(time.time() - t0), 's', flush=True)
    client.request('shutdown')
    client.close()


if __name__ == '__main__':
    main()
