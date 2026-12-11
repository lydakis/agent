"""What naming tools on a follow saves at 5,000 agents.

Two follows watch every agent in Sonny: the lookout's (`sonny lookout`, a
real process here) and the follow of every agent a window keeps for what
needs the person (`elsewhere`, a Python reader here). Each reads only a few
tools' calls starting, yet without `tools` it is sent every call's start,
arguments and all. One socket daemon on the lookout_scale synthetic model
holds AGENTS agents (projects of 100); ACTIVE of them run turns back to back,
each one shell call with about ARG_BYTES of arguments and a reply, as each
ends the next submitted (a closed loop). Over a spell of SECONDS, after a
warm-up: turns finished, daemon and lookout CPU, what the daemon delivered
to the lookout's stream (its `stats`), and the events, bytes and parse CPU
of the needs reader. With `--tools`, both follows name their tools, as
Sonny does from protocol 125; without, they follow as before.

    python3 -m bench.follow_tools --agent A --sonny S --out DIR [--tools]
"""
import argparse
import json
import socket
import threading
import time

from bench.lookout_scale import Bench, Conn, cpu_seconds

# As sonny/src/elsewhere.rs: WIDE, and its one tool, ASKED.
WIDE = ['approval_requested', 'approval_asked', 'tool_started', 'call_lifted', 'lifted_ended',
        'forked', 'created', 'closed', 'deleted', 'related']
ASKED = ['ask']


class Reader:
    """A follow of every agent, every line parsed, on a thread of its own."""

    def __init__(self, path, follow):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(str(path))
        self.reader = self.sock.makefile('rb')
        self.lock = threading.Lock()
        self.events = self.bytes = 0
        self.cpu = 0.0
        self.live = threading.Event()
        self.sock.sendall((json.dumps({'id': 1, 'op': 'follow', **follow}) + '\n').encode())
        threading.Thread(target=self.run, daemon=True).start()
        assert self.live.wait(60), 'follow never went live'

    def run(self):
        for line in self.reader:
            message = json.loads(line)
            if message.get('event') == 'follow_live':
                self.live.set()
            with self.lock:
                self.events += 'cursor' in message
                self.bytes += len(line)
                self.cpu = time.thread_time()

    def snapshot(self):
        with self.lock:
            return {'events': self.events, 'bytes': self.bytes, 'cpu_s': self.cpu}


class Loop:
    """ACTIVE agents, each submitted again as its turn finishes."""

    def __init__(self, bench, bots, padding):
        self.bench, self.bots, self.padding = bench, bots, padding
        self.done = 0
        self.sent = {bot: 0 for bot in bots}
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.ends = socket.socket(socket.AF_UNIX)
        self.ends.connect(str(bench.socket))
        self.ends.sendall((json.dumps({'id': 1, 'op': 'follow', 'bot': 'p*.t*', 'kinds': ['turn_finished'],
                                       'since_ms': int(time.time() * 1000)}) + '\n').encode())
        self.driver = Conn(bench.socket)
        threading.Thread(target=self.run, daemon=True).start()

    def submit(self, bots):
        batch = []
        for bot in bots:
            self.sent[bot] += 1
            batch.append(('submit', {'bot': bot, 'request_id': f'{bot}-{self.sent[bot]}',
                                     'delivery': 'reject', 'prompt': f'shell:true {self.padding}'}))
        bad = [r for r in self.driver.many(batch) if 'error' in r]
        assert not bad, bad[:2]

    def run(self):
        reader = self.ends.makefile('rb')
        for line in reader:
            message = json.loads(line)
            if message.get('event') == 'follow_live':
                self.submit(self.bots)
                continue
            if message.get('event') != 'turn_finished' or self.stop.is_set():
                continue
            with self.lock:
                self.done += 1
            self.submit([message['bot']])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--agent')
    parser.add_argument('--sonny')
    parser.add_argument('--out', required=True)
    parser.add_argument('--agents', type=int, default=5000)
    parser.add_argument('--active', type=int, default=30)
    parser.add_argument('--arg-bytes', type=int, default=1000)
    parser.add_argument('--warm', type=float, default=10)
    parser.add_argument('--seconds', type=float, default=30)
    parser.add_argument('--tools', action='store_true',
                        help='name the tools each follow reads, as Sonny does from protocol 125')
    args = parser.parse_args()
    args.projects, args.tasks, args.judge_ms = args.agents // 100, 99, 0
    bench = Bench(args)
    try:
        # Each project a lead and 99 tasks, every lead subscribed to its
        # tasks, as lookout_scale makes them; every bot may call shell.
        create = bench.create
        bench.create = lambda names, tools=('echo', 'shell'), **extra: create(names, tools, **extra)
        started = time.monotonic()
        bench.setup()
        made_s = time.monotonic() - started
        bench.start_lookout('load')
        wide = {'bot': '*.*', 'kinds': WIDE, 'since_ms': int(time.time() * 1000),
                **({'tools': ASKED} if args.tools else {})}
        needs = Reader(bench.socket, wide)
        active = [f'p{p}.t{t}' for t in range(args.tasks) for p in range(args.projects)][:args.active]
        loop = Loop(bench, active, 'x' * args.arg_bytes)
        time.sleep(args.warm)

        def lookout_delivered():
            stats = bench.control.request('stats')['result']
            return sum(row['delivered'] for row in stats['connections'] if row.get('program') == 'lookout')

        before = (loop.done, cpu_seconds(bench.daemon.pid), cpu_seconds(bench.lookout.pid),
                  lookout_delivered(), needs.snapshot(), time.monotonic())
        time.sleep(args.seconds)
        after = (loop.done, cpu_seconds(bench.daemon.pid), cpu_seconds(bench.lookout.pid),
                 lookout_delivered(), needs.snapshot(), time.monotonic())
        loop.stop.set()
        turns = after[0] - before[0]
        wall = after[5] - before[5]
        result = {
            'tools': args.tools, 'agents': args.projects * (args.tasks + 1), 'active': args.active,
            'create_s': round(made_s, 1), 'seconds': round(wall, 1), 'turns': turns,
            'turns_per_s': round(turns / wall, 1),
            'daemon_cpu_s': round(after[1] - before[1], 2),
            'daemon_cpu_ms_per_turn': round((after[1] - before[1]) * 1000 / max(turns, 1), 3),
            'lookout_cpu_s': round(after[2] - before[2], 2),
            'lookout_cpu_ms_per_turn': round((after[2] - before[2]) * 1000 / max(turns, 1), 3),
            'lookout_delivered_per_turn': round((after[3] - before[3]) / max(turns, 1), 2),
            'needs_events_per_turn': round((after[4]['events'] - before[4]['events']) / max(turns, 1), 2),
            'needs_bytes_per_turn': round((after[4]['bytes'] - before[4]['bytes']) / max(turns, 1)),
            'needs_parse_cpu_s': round(after[4]['cpu_s'] - before[4]['cpu_s'], 2),
        }
        (bench.out / 'result.json').write_text(json.dumps(result, indent=1))
        print(json.dumps(result))
    finally:
        bench.close()


if __name__ == '__main__':
    main()
