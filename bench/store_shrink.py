"""Shrink a copy of a store by hand (`store_shrink`), quiet or beside busy agents.

    python3 -m bench.store_shrink BINARY FIXTURE OUT [--active 30] [--before 20] [--after 20] [--keep]

Copies FIXTURE (a store the daemon has closed) to OUT/store.sqlite (or,
with `--in-place`, uses FIXTURE itself), moves
every agent's last turn back eight days so packing finds all of them due,
starts BINARY on it, asks what a shrink would do and need (`dry_run`), then
shrinks it. With `--active N`, N agents run turns against the synthetic
coding model from `--before` seconds ahead of the shrink to `--after`
seconds past it (`--control S` runs the same with no shrink, S seconds in
its place); each turn's time from its submit to its end, and how
many ended, are reported for the stretch before, the pack, the VACUUM and
after. Prints one JSON line.
"""
import argparse
import json
import shutil
import sqlite3
import time
from pathlib import Path

from . import coding_model
from .runtime_client import Client

DAY_MS = 24 * 60 * 60 * 1000


def prepare(fixture, out, in_place=False):
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    store = Path(fixture) if in_place else out / 'store.sqlite'
    if not in_place:
        shutil.copyfile(fixture, store)
    conn = sqlite3.connect(store)
    conn.execute('UPDATE bots SET last_finished_ms=last_finished_ms-?', (8 * DAY_MS,))
    conn.commit()
    conn.close()
    return store


def summary(rows):
    xs = sorted(rows)
    if not xs:
        return {'turns': 0}
    q = lambda f: round(xs[min(len(xs) - 1, int(len(xs) * f))], 1)
    return {'turns': len(xs), 'p50': q(.5), 'p99': q(.99), 'max': round(xs[-1], 1)}


def stretch(finishes, lo, hi):
    found = summary([ms for at, ms in finishes if lo <= at < hi])
    found['per_s'] = round(found['turns'] / max(hi - lo, .001), 1)
    return found


def main():
    p = argparse.ArgumentParser()
    p.add_argument('binary')
    p.add_argument('fixture')
    p.add_argument('out')
    p.add_argument('--active', type=int, default=0)
    p.add_argument('--before', type=float, default=20)
    p.add_argument('--after', type=float, default=20)
    p.add_argument('--keep', action='store_true')
    p.add_argument('--in-place', action='store_true',
                   help='shrink FIXTURE itself, for a store too large to copy')
    p.add_argument('--control', type=float, default=0,
                   help='keep the agents working this many seconds in place of the shrink')
    a = p.parse_args()
    out = Path(a.out)
    store = prepare(a.fixture, out, a.in_place)
    server, url = coding_model.start(str(Path(__file__).resolve().parent.parent / 'src'))
    work = out / 'ws'
    work.mkdir()
    client = Client(a.binary, store, url, 'shell,echo')
    finishes, inflight, seq = [], {}, 0

    def submit(bot):
        nonlocal seq
        seq += 1
        rounds = seq % 4
        prompt = f'run:{seq}:{rounds}: ' + 'the agent checks the store before it changes it ' * 20
        sent = time.monotonic()
        client.next_id += 1
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'submit', 'bot': bot,
                                               'request_id': f'busy{seq}', 'prompt': prompt,
                                               'delivery': 'reject'}) + '\n')
        client.process.stdin.flush()
        reply = client.receive(lambda m: m.get('id') == client.next_id, timeout=600)
        inflight[reply['result']['message']] = (bot, sent)

    def turns_until(deadline=None, done=None):
        """Keep the busy agents working until `deadline`, or until a reply
        `done` matches arrives; that reply."""
        while True:
            if deadline is not None and time.monotonic() >= deadline:
                return None
            wait = 600 if deadline is None else max(.05, deadline - time.monotonic())
            try:
                message = client.receive(lambda m: m.get('event') == 'turn_finished' or (done and done(m)),
                                         timeout=wait)
            except Exception:
                continue
            if done and done(message):
                return message
            # Drop the events no one waits for; keep every turn's end and
            # the shrink's reply, which a submit's wait may have set aside.
            client.saved[:] = [m for m in client.saved
                               if m.get('event') == 'turn_finished' or (done and done(m))]
            entry = inflight.pop(message['turn'], None)
            if entry is None:
                continue
            bot, sent = entry
            finishes.append((message['_received_at'], (message['_received_at'] - sent) * 1000))
            submit(bot)

    try:
        names = [f'busy-{n:03d}' for n in range(a.active)]
        for name in names:
            assert 'result' in client.request('create', bot=name, workspace=str(work))
        for name in names:
            submit(name)
        began = time.monotonic()
        turns_until(began + (a.before if a.active else 0))
        plan = client.request('store_shrink', dry_run=True)['result']
        client.next_id += 1
        shrink_id = client.next_id
        asked = time.monotonic()
        if a.control:
            # The same stretches with no shrink, to tell its cost from the
            # rest of the run's.
            turns_until(asked + a.control)
            reply = {'result': {'pack_ms': a.control * 1000, 'vacuum_ms': 0}}
        else:
            client.process.stdin.write(json.dumps({'id': shrink_id, 'op': 'store_shrink'}) + '\n')
            client.process.stdin.flush()
        if a.control:
            pass
        elif a.active:
            reply = turns_until(done=lambda m: m.get('id') == shrink_id)
        else:
            reply = client.receive(lambda m: m.get('id') == shrink_id, timeout=7200)
        answered = time.monotonic()
        shrunk = reply.get('result') or reply
        if a.active:
            turns_until(answered + a.after)
        client.request('shutdown')
    finally:
        client.close()
        server.shutdown()
    result = {'plan': plan, 'shrunk': shrunk, 'seconds': round(answered - asked, 1)}
    if a.active and 'pack_ms' in shrunk:
        vacuum_at = answered - shrunk['vacuum_ms'] / 1000
        result['turns_ms'] = {
            'before': stretch(finishes, began, asked),
            'packing': stretch(finishes, asked, vacuum_at),
            # A turn that waited on the VACUUM finishes once it is done.
            'vacuum_and_next_second': stretch(finishes, vacuum_at, answered + 1),
            'after': stretch(finishes, answered + 1, answered + a.after),
        }
    print(json.dumps(result), flush=True)
    if not a.keep:
        shutil.rmtree(out, ignore_errors=True)


if __name__ == '__main__':
    main()
