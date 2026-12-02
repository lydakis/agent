"""What the lookout's connections are sent, against what it follows.

One socket daemon on the lookout_scale synthetic model, P projects of T
tasks (each lead subscribed to its tasks, as Sonny does) and U bots no one
subscribes to, as most of a big fleet is. Every turn makes one shell call
whose arguments are about a kilobyte, as a real tool call's are. One task's
turn waits the whole run, as a turn every message joins does, so a restart
starts its replay before all of the history.

Phases:
- history: R1 rounds with the lookout live;
- backlog: the lookout is stopped and R2 rounds run, news it has to catch up;
- restart: the lookout is started again; every lookout connection's
  deliveries, as the daemon's `stats` counts them, until it has caught up;
- live: R3 rounds with the lookout live; what its stream connection was
  sent then, against the events of its kinds the daemon wrote then, and
  how many of those it acts on (calls of the four tools it reads);
- binds: what a `sonny acp` thread binding a bot replays, from the bot's
  first event and from the start of its oldest work still open.

Run from the repo root after `cargo build --release --workspace --bins`:
    python3 -m bench.lookout_traffic --out /tmp/x
With `--fleet N`, only what a bind costs, at N idle bots, for one bot with
`--turns` finished turns; with `--standing-loop`, that bot left a detached
command running in its first turn, as a lead's standing loop, and the bind
is measured both counting that command's turn as open work (as #1499 did)
and not (only lifted calls that still wait count).
"""
import argparse
import json
import os
import signal
import socket
import threading
import time

from bench.lookout_scale import Bench, model_main

KINDS = ['created', 'forked', 'deleted', 'closed', 'accepted', 'queued', 'steered',
         'message_ended', 'turn_finished', 'tool_started', 'tool_completed',
         'approval_requested', 'approval_asked']
# The calls the lookout reads: margin, ask, follows and commons.
READS = {'margin', 'ask', 'follows', 'commons'}


class Tally:
    """A follow of every bot's events of the lookout's kinds, counted."""

    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(str(path))
        self.reader = self.sock.makefile('rb')
        self.lock = threading.Lock()
        self.events = self.bytes = 0
        self.by_kind = {}
        self.read_calls = 0
        self.live = threading.Event()
        self.sock.sendall((json.dumps({'id': 1, 'op': 'follow', 'bot': '*', 'kinds': KINDS,
                                       'since_ms': int(time.time() * 1000)}) + '\n').encode())
        threading.Thread(target=self.run, daemon=True).start()
        self.live.wait(30)

    def run(self):
        for line in self.reader:
            message = json.loads(line)
            if 'id' in message:
                continue
            kind = message.get('event')
            if kind == 'follow_live':
                self.live.set()
                continue
            if kind not in KINDS:
                continue
            with self.lock:
                self.events += 1
                self.bytes += len(line)
                count, size = self.by_kind.get(kind, (0, 0))
                self.by_kind[kind] = (count + 1, size + len(line))
                if kind in ('tool_started', 'tool_completed') and \
                        (message.get('data') or {}).get('name') in READS:
                    self.read_calls += 1

    def snapshot(self):
        with self.lock:
            return {'events': self.events, 'bytes': self.bytes, 'read_calls': self.read_calls,
                    'by_kind': dict(self.by_kind)}


class Traffic(Bench):
    def unheard(self):
        return [f'u{n}' for n in range(self.args.unheard)]

    def create(self, names, tools=('echo', 'shell'), **extra):
        # Every bot here calls shell.
        super().create(names, tools=tools, **extra)

    def setup(self):
        super().setup()
        self.create(self.unheard())
        # The turn every message joins: it waits the whole run.
        self.control.request('submit', bot='p0.t0', request_id='long', delivery='reject',
                             prompt='stream:3600:1000')
        time.sleep(1)

    def rounds(self, count, tag):
        """`count` rounds: every task and unheard bot makes one shell call
        of about a kilobyte of arguments, then answers."""
        padding = 'x' * self.args.arg_bytes
        workers = [t for t in self.tasks() if t != 'p0.t0'] + self.unheard()
        for n in range(count):
            batch = [('submit', {'bot': bot, 'request_id': f'{tag}{n}-{bot}', 'delivery': 'reject',
                                 'prompt': f'shell:true {padding}'}) for bot in workers]
            replies = self.control.many(batch)
            bad = [r for r in replies if 'error' in r]
            assert not bad, bad[:2]
            deadline = time.monotonic() + 600
            while self.busy(workers) and time.monotonic() < deadline:
                time.sleep(.1)

    def busy(self, names):
        names, busy, after = set(names), 0, None
        while True:
            page = self.control.request('bots', limit=256, after=after)['result']
            busy += sum(1 for b in page['bots'] if b['name'] in names
                        and (b.get('running_turn') is not None or b.get('status') in ('running', 'queued')))
            after = page.get('next_after')
            if after is None:
                return busy

    def lookout_connections(self):
        stats = self.control.request('stats')['result']
        return {row['session']: row['delivered'] for row in stats['connections']
                if row.get('program') == 'lookout'}

    def stop_lookout(self):
        if self.lookout and self.lookout.poll() is None:
            # As a daemon restart leaves it: no chance to say goodbye.
            os.killpg(self.lookout.pid, signal.SIGKILL)
            self.lookout.wait(10)

    def restart(self, phase):
        """Start the lookout; every lookout connection's deliveries until it
        has caught up: nothing more delivered to any of them, and no
        connection opened, for `settle` seconds."""
        log = self.out / f'lookout-{phase}.out'
        seen, started = {}, time.monotonic()
        before = set(self.lookout_connections())
        self.start_lookout(phase)
        last, changed = None, time.monotonic()
        while time.monotonic() - started < 900:
            for session, delivered in self.lookout_connections().items():
                if session not in before:
                    seen[session] = max(seen.get(session, 0), delivered)
            now = (len(seen), sum(seen.values()))
            if now != last:
                last, changed = now, time.monotonic()
            elif time.monotonic() - changed >= self.args.settle:
                break
            time.sleep(.1)
        lines = log.read_text().splitlines()
        lagged = sum('"lagged"' in line for line in lines)
        followers = {s: n for s, n in seen.items() if n > 0}
        return {'caught_up_s': round(changed - started, 1), 'lagged': lagged,
                'lookout_connections': len(seen),
                'stream_connections': len(followers),
                'delivered_all': sum(seen.values()),
                'delivered_last_stream': max(followers.items())[1] if followers else 0}

    def live_window(self, rounds):
        """Rounds with the lookout live: its stream connection's deliveries
        against what the daemon wrote of its kinds meanwhile."""
        tally = Tally(self.socket)
        before = self.lookout_connections()
        self.rounds(rounds, 'live')
        time.sleep(self.args.settle)
        after = self.lookout_connections()
        got = tally.snapshot()
        stream = max(after, key=lambda s: after[s] - before.get(s, 0))
        tool = sum(got['by_kind'].get(k, (0, 0))[0] for k in ('tool_started', 'tool_completed'))
        tool_bytes = sum(got['by_kind'].get(k, (0, 0))[1] for k in ('tool_started', 'tool_completed'))
        return {'written_of_kinds': got['events'], 'written_bytes': got['bytes'],
                'delivered_stream': after[stream] - before.get(stream, 0),
                'tool_events': tool, 'tool_bytes': tool_bytes,
                'tool_events_read': got['read_calls'],
                'by_kind': got['by_kind']}


def replay(path, bot, start):
    """Follow `bot` from `start` (a follow's `after` or `since_ms`) until it
    is live: the events replayed, their bytes, and the seconds it took."""
    sock = socket.socket(socket.AF_UNIX)
    sock.connect(str(path))
    reader = sock.makefile('rb')
    began = time.monotonic()
    sock.sendall((json.dumps({'id': 1, 'op': 'follow', 'bot': bot, **start}) + '\n').encode())
    events = size = 0
    for line in reader:
        message = json.loads(line)
        if message.get('event') == 'follow_live':
            break
        if 'id' in message or message.get('event') == 'ready':
            continue
        events += 1
        size += len(line)
    seconds = time.monotonic() - began
    sock.close()
    return {'events': events, 'bytes': size, 'seconds': round(seconds, 3)}


def bind_start(control, bot, every_process=False):
    """Where `sonny acp` now starts a bind's replay: the oldest start of
    the running turn and of the turns of lifted calls that still wait, or
    now. With `every_process`, of every running command's turn too, as
    #1499 did."""
    since = int(time.time() * 1000)
    record = control.request('inspect', bot=bot)['result']
    open_turns = {record['running_turn']} if record.get('running_turn') else set()
    page = control.request('processes', bot=bot)['result']
    open_turns |= {p['turn'] for p in page['processes']
                   if every_process or p.get('kind', 'call') == 'call'}
    for turn in open_turns:
        listed = control.request('turns', bot=bot, after=turn - 1, limit=1)['result']['turns']
        started = next((t['started_ms'] for t in listed if t['message'] == turn), None)
        since = min(since, started or 0)
    return since


def binds(bench, bots):
    """What a thread binding each of `bots` replays: from the bot's first
    event, as `sonny acp` did, and from the oldest work still open."""
    found = {}
    for bot in bots:
        whole = replay(bench.socket, bot, {'after': 0})
        bounded = replay(bench.socket, bot, {'since_ms': bind_start(bench.control, bot)})
        found[bot] = {'from_first_event': whole, 'from_oldest_open': bounded}
    return found


def bind_scale(args):
    """What a bind costs at a fleet of `args.fleet` idle bots, for one bot
    with `args.turns` finished turns: from its first event, as before, and
    from its oldest open work, counting the reads that find it."""
    bench = Bench(args)
    try:
        names = [f'f{n}' for n in range(args.fleet)]
        for at in range(0, len(names), 1000):
            bench.create(names[at:at + 1000])
        bench.create(['big.lead'], tools=('echo', 'shell'))
        padding = 'x' * args.arg_bytes
        if args.standing_loop:
            bench.control.request('submit', bot='big.lead', request_id='loop', delivery='queue',
                                  prompt='detach:exec sleep 86400 #')
        for n in range(args.turns):
            bench.control.request('submit', bot='big.lead', request_id=f't{n}', delivery='queue',
                                  prompt=f'shell:true {padding}')
        while bench.control.request('inspect', bot='big.lead')['result'].get('running_turn') or \
                bench.control.request('messages', bot='big.lead', waiting=True, limit=1)['result']['messages']:
            time.sleep(.2)
        running = bench.control.request('processes', bot='big.lead')['result']['processes']
        assert len(running) == (1 if args.standing_loop else 0), running
        runs = {'from_first_event': [], 'from_oldest_open': []}
        if args.standing_loop:
            runs['from_oldest_open_every_process'] = []
        for _ in range(args.repeat):
            runs['from_first_event'].append(replay(bench.socket, 'big.lead', {'after': 0}))
            for way in runs:
                if way == 'from_first_event':
                    continue
                began = time.monotonic()
                since = bind_start(bench.control, 'big.lead',
                                   every_process=way == 'from_oldest_open_every_process')
                found = time.monotonic() - began
                bounded = replay(bench.socket, 'big.lead', {'since_ms': since})
                bounded['seconds'] = round(bounded['seconds'] + found, 4)
                runs[way].append(bounded)
        median = lambda rows: sorted(rows, key=lambda r: r['seconds'])[len(rows) // 2]
        return {'fleet': args.fleet, 'turns': args.turns, 'standing_loop': args.standing_loop,
                **{way: median(rows) for way, rows in runs.items()}}
    finally:
        # A detached command outlives the daemon: the standing loop is
        # stopped first, however the run ended.
        try:
            for process in bench.control.request('processes', bot='big.lead')['result']['processes']:
                bench.control.request('stop_process', bot='big.lead', handle=process['handle'])
        except Exception:
            pass
        bench.close()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--model')
    parser.add_argument('--judge-ms', type=int, default=0)
    parser.add_argument('--projects', type=int, default=10)
    parser.add_argument('--tasks', type=int, default=10)
    parser.add_argument('--unheard', type=int, default=200)
    parser.add_argument('--arg-bytes', type=int, default=1000)
    parser.add_argument('--history', type=int, default=20)
    parser.add_argument('--backlog', type=int, default=20)
    parser.add_argument('--live', type=int, default=5)
    parser.add_argument('--settle', type=float, default=5)
    parser.add_argument('--out', required=False)
    parser.add_argument('--fleet', type=int,
                        help='measure only what a bind costs, at this many idle bots')
    parser.add_argument('--turns', type=int, default=200)
    parser.add_argument('--standing-loop', action='store_true',
                        help='with --fleet: the bot left a detached command running in its first turn')
    parser.add_argument('--repeat', type=int, default=5)
    parser.add_argument('--agent')
    parser.add_argument('--sonny')
    args = parser.parse_args()
    if args.model:
        return model_main(args.model, args.judge_ms)
    if args.fleet is not None:
        print(json.dumps(bind_scale(args)))
        return
    bench = Traffic(args)
    try:
        bench.setup()
        results = bench.results
        results['unheard'] = args.unheard
        bench.start_lookout('start')
        bench.rounds(args.history, 'h')
        # Its marks kept, as a lookout that ran a while has them.
        time.sleep(3)
        bench.stop_lookout()
        bench.rounds(args.backlog, 'b')
        results['restart'] = bench.restart('restart')
        results['live'] = bench.live_window(args.live)
        # A lead, a task in a turn that waits, and a task at rest.
        results['binds'] = binds(bench, ['p0.lead', 'p0.t0', 'p1.t1'])
        print(json.dumps(results, indent=1))
        (bench.out / 'results.json').write_text(json.dumps(results, indent=1))
    finally:
        bench.close()


if __name__ == '__main__':
    main()
