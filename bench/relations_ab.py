"""Relations A/B: what relations cost history reads and writes, main against
the branch, on a store `bench.grow_store` grew.

    python3 -m bench.relations_ab MAIN BRANCH STORE WORK [--rounds 3]

Both sides start from one copy of STORE, prepared by MAIN: ten leads
switched to the other family (each read goes through `translated`), five
leads forked twenty times with a turn on each fork, and `asker-N` bots that
declare a client-answered `ask`. The branch's copy then gets ten relations
on every bot's newest page, at its newest node, and each fork relates to
one node its lead's page holds (many forks, one shared node).

Each round starts both sides' daemons, reads every measured page once on
each to warm, then reads each five times, the two sides request by request
(the order alternating), while four turns run on each side's other bots
(the branch's sent with `relates_to`). Then each side times `submit` and
`tool_result` one at a time, the branch's half with `relates_to` and half
without. Prints p50/p90/p99 per side and group, and each daemon's CPU over
the reads. `--reuse` measures the stores an earlier run prepared.
"""
import argparse
import json
import os
import random
import shutil
import sqlite3
import statistics
import subprocess
import threading
import time
from pathlib import Path

from . import coding_model
from .targets import clean_env

ASK = {'name': 'ask', 'description': 'Ask the person.',
       'parameters': {'type': 'object', 'properties': {'question': {'type': 'string'}},
                      'required': ['question'], 'additionalProperties': False},
       'answered_by': 'bench'}


class Daemon:
    """One `serve` over stdio: replies by id, turn ends and started calls
    kept, other events dropped."""

    def __init__(self, binary, store, openai, anthropic):
        env = {**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic'}
        self.process = subprocess.Popen(
            [str(binary), 'serve', '--store', str(store), '--provider', f'openai=responses,{openai}',
             '--provider', f'anthropic=anthropic,{anthropic},ANTHROPIC_TEST_KEY'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env,
            start_new_session=True)
        self.cond = threading.Condition()
        self.replies, self.ended, self.started = {}, set(), {}
        self.next_id, self.ready = 0, False
        threading.Thread(target=self.read, daemon=True).start()
        with self.cond:
            if not self.cond.wait_for(lambda: self.ready, timeout=600):
                raise RuntimeError('daemon not ready')

    def read(self):
        for line in self.process.stdout:
            message = json.loads(line)
            event = message.get('event')
            with self.cond:
                if 'id' in message and event is None:
                    self.replies[message['id']] = message
                elif event == 'ready':
                    self.ready = True
                elif event == 'turn_finished':
                    self.ended.add(message['turn'])
                elif event == 'tool_started':
                    self.started[(message['bot'], message['turn'])] = message['data']['call_id']
                else:
                    continue
                self.cond.notify_all()

    def send(self, op, **params):
        self.next_id += 1
        self.process.stdin.write(json.dumps({'id': self.next_id, 'op': op, **params}) + '\n')
        self.process.stdin.flush()
        return self.next_id

    def wait(self, number):
        with self.cond:
            self.cond.wait_for(lambda: number in self.replies, timeout=120)
            return self.replies.pop(number)

    def request(self, op, **params):
        """The reply and the seconds it took."""
        began = time.perf_counter()
        reply = self.wait(self.send(op, **params))
        return reply, time.perf_counter() - began

    def until(self, predicate, timeout=120):
        with self.cond:
            if not self.cond.wait_for(predicate, timeout=timeout):
                raise RuntimeError('timed out')

    def cpu(self):
        fields = Path(f'/proc/{self.process.pid}/stat').read_text().rsplit(')', 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=120)


def copy(source, target):
    target.unlink(missing_ok=True)
    with sqlite3.connect(source) as a, sqlite3.connect(target) as b:
        a.backup(b)


def ok(reply):
    if 'result' not in reply:
        raise RuntimeError(reply)
    return reply['result']


def nodes(daemon, bot):
    return [n['node'] for n in ok(daemon.request('history_nodes', bot=bot, limit=400)[0])['nodes']]


def prepare(main, store, work, urls, bots):
    """The shared copy: switches, forks with a turn each, askers."""
    base = work / 'base.sqlite'
    copy(store, base)
    daemon = Daemon(main, base, *urls)
    leads = sorted(b for b in bots if b.startswith('lead-'))[:30]
    for lead in leads[:10]:
        ok(daemon.request('configure', bot=lead, model='anthropic/synthetic-claude', effort='low')[0])
    forks = []
    for lead in leads[10:15]:
        for i in range(20):
            fork = f'{lead}-f{i:02d}'
            ok(daemon.request('fork', source=lead, bot=fork, workspace=str(work / 'ws'))[0])
            turn = ok(daemon.request('submit', bot=fork, request_id='f', prompt='run:1:0: fork turn',
                                     delivery='queue')[0])['message']
            daemon.until(lambda t=turn: t in daemon.ended)
            forks.append(fork)
    for i in range(50):
        ok(daemon.request('create', bot=f'asker-{i:02d}', workspace=str(work / 'ws'), model='openai/synthetic-model',
                          instructions='Bench.', tools=['shell'], declare=[ASK])[0])
    daemon.close()
    return base, leads, forks


def relate_all(branch, path, urls, bots, leads, forks):
    """Ten relations on each bot's newest page; each fork's on its lead's
    shared node. Pipelined, fifty requests at a time."""
    daemon = Daemon(branch, path, *urls)
    rng = random.Random(7)
    newest = {}
    pending = []

    def flush():
        for number in pending:
            ok(daemon.wait(number))
        pending.clear()
    for bot in bots:
        page = nodes(daemon, bot)
        if not page:
            continue
        newest[bot] = page
        for k, target in enumerate(rng.sample(page, min(10, len(page)))):
            pending.append(daemon.send('relate', bot=bot, at=max(page), request_id=f'seed-{k}', kind='reaction',
                                       target={'node': target}, body={'key': '+1'}))
            if len(pending) >= 50:
                flush()
    flush()
    for fork in forks:
        lead = fork.rsplit('-f', 1)[0]
        shared = sorted(newest[lead])[len(newest[lead]) // 2]
        page = nodes(daemon, fork)
        ok(daemon.request('relate', bot=fork, at=max(page), request_id='shared', kind='answer',
                          target={'node': shared}, body={'option': 1})[0])
    daemon.close()
    return newest


def percentile(values, p):
    values = sorted(values)
    return values[min(len(values) - 1, int(round(p / 100 * (len(values) - 1))))]


def reads(daemons, groups, writers, rng):
    """Each page read on each side in turn, request by request, while four
    turns run on each side's writers: page latencies by side and group,
    and each daemon's CPU over the reads."""
    pages = {side: {bot: nodes(daemon, bot) for group in groups.values() for bot in group}
             for side, daemon in daemons.items()}
    for side, daemon in daemons.items():
        for bot, page in pages[side].items():
            ok(daemon.request('history_items', bot=bot, nodes=page)[0])
    written = {bot: nodes(daemons['branch'], bot) for bot in writers}
    inflight = {side: set() for side in daemons}
    sent = 0

    def top_up(side, daemon):
        nonlocal sent
        with daemon.cond:
            inflight[side].difference_update(daemon.ended)
        while len(inflight[side]) < 4:
            sent += 1
            bot = writers[sent % len(writers)]
            extra = {}
            if side == 'branch':
                extra['relates_to'] = {'kind': 'reaction', 'target': {'node': rng.choice(written[bot])},
                                       'body': {'key': 'eyes'}}
            reply = daemon.request('submit', bot=bot, request_id=f'w{time.time_ns()}',
                                   prompt=f'run:{sent}:2: write', delivery='queue', **extra)[0]
            inflight[side].add(ok(reply)['message'])
    took = {side: {name: [] for name in groups} for side in daemons}
    cpu = {side: daemon.cpu() for side, daemon in daemons.items()}
    for round_ in range(5):
        for name, group in groups.items():
            for bot in group:
                order = list(daemons) if round_ % 2 == 0 else list(reversed(list(daemons)))
                for side in order:
                    top_up(side, daemons[side])
                    reply, seconds = daemons[side].request('history_items', bot=bot, nodes=pages[side][bot])
                    ok(reply)
                    took[side][name].append(seconds * 1000)
    cpu = {side: daemon.cpu() - cpu[side] for side, daemon in daemons.items()}
    for side, daemon in daemons.items():
        daemon.until(lambda d=daemon, s=side: inflight[s] <= d.ended, timeout=300)
    return took, cpu


def writes(daemon, submitters, askers, branch):
    """`submit` and `tool_result` one at a time, on bots nothing else runs
    on; the branch's every other one with `relates_to`."""
    submits = {'plain': [], 'related': []}
    for i, bot in enumerate(submitters):
        kind = 'related' if branch and i % 2 else 'plain'
        extra = {'relates_to': {'kind': 'reaction', 'target': {'node': max(nodes(daemon, bot))},
                                'body': {'key': 'eyes'}}} if kind == 'related' else {}
        reply, took = daemon.request('submit', bot=bot, request_id=f's{time.time_ns()}', prompt='run:1:0: hi',
                                     delivery='queue', **extra)
        submits[kind].append(took * 1000)
        turn = ok(reply)['message']
        daemon.until(lambda t=turn: t in daemon.ended)
    results = {'plain': [], 'related': []}
    for i, bot in enumerate(askers):
        turn = ok(daemon.request('submit', bot=bot, request_id=f'a{time.time_ns()}', prompt=f'ask:{i}:1: q',
                                 delivery='queue')[0])['message']
        daemon.until(lambda: (bot, turn) in daemon.started)
        call = daemon.started[(bot, turn)]
        kind = 'related' if branch and i % 2 else 'plain'
        extra = {'relates_to': {'kind': 'opened', 'body': {'question': 'q'}}} if kind == 'related' else {}
        reply, took = daemon.request('tool_result', bot=bot, turn=turn, call_id=call, output='asked', **extra)
        ok(reply)
        results[kind].append(took * 1000)
        daemon.until(lambda t=turn: t in daemon.ended)
    return submits, results


def summary(values):
    if not values:
        return '-'
    return (f'p50 {statistics.median(values):.2f} p90 {percentile(values, 90):.2f} '
            f'p99 {percentile(values, 99):.2f} n {len(values)}')


def main():
    p = argparse.ArgumentParser()
    p.add_argument('main')
    p.add_argument('branch')
    p.add_argument('store')
    p.add_argument('work')
    p.add_argument('--rounds', type=int, default=3)
    p.add_argument('--reuse', action='store_true', help='measure the stores an earlier run left in WORK')
    a = p.parse_args()
    work = Path(a.work)
    (work / 'ws').mkdir(parents=True, exist_ok=True)
    model, openai = coding_model.start(str(Path(__file__).resolve().parent.parent / 'src'))
    from tests.test_runtime import AnthropicModel
    import http.server
    import queue
    anthropic = http.server.ThreadingHTTPServer(('127.0.0.1', 0), AnthropicModel)
    anthropic.requests, anthropic.daemon_threads = queue.Queue(), True
    threading.Thread(target=anthropic.serve_forever, daemon=True).start()
    urls = (openai, f'http://127.0.0.1:{anthropic.server_port}/v1')
    with sqlite3.connect(a.store) as conn:
        bots = [row[0] for row in conn.execute('SELECT name FROM bots ORDER BY name')]
    sides = {'main': work / 'main.sqlite', 'branch': work / 'branch.sqlite'}
    leads = sorted(b for b in bots if b.startswith('lead-'))[:30]
    if a.reuse:
        with sqlite3.connect(sides['main']) as conn:
            forks = [row[0] for row in conn.execute("SELECT name FROM bots WHERE name GLOB 'lead-*-f*' ORDER BY name")]
    else:
        began = time.time()
        base, leads, forks = prepare(a.main, a.store, work, urls, bots)
        print(f'prepared in {time.time() - began:.0f} s', flush=True)
        for path in sides.values():
            copy(base, path)
        began = time.time()
        relate_all(a.branch, sides['branch'], urls, bots + forks, leads, forks)
    with sqlite3.connect(sides['branch']) as conn:
        count = conn.execute('SELECT count(*) FROM relations').fetchone()[0]
    print(f'{count} relations', flush=True)
    groups = {'switched': leads[:10], 'forked lead': leads[10:15], 'fork': forks[::5], 'lead': leads[15:]}
    groups = {name: group for name, group in groups.items() if group}
    tasks = [b for b in bots if b.startswith('task-')]
    writers = tasks[:200]
    askers = [f'asker-{i:02d}' for i in range(50)]
    rng = random.Random(1)
    totals = {side: {'reads': {g: [] for g in groups}, 'cpu': [], 'submit': {'plain': [], 'related': []},
                     'result': {'plain': [], 'related': []}} for side in sides}
    binaries = {'main': a.main, 'branch': a.branch}
    for round_ in range(a.rounds):
        daemons = {side: Daemon(binaries[side], sides[side], *urls) for side in sides}
        took, cpu = reads(daemons, groups, writers, rng)
        for side, daemon in daemons.items():
            submits, results = writes(daemon, tasks[200:250], askers, side == 'branch')
            daemon.close()
            for g, values in took[side].items():
                totals[side]['reads'][g] += values
            totals[side]['cpu'].append(cpu[side])
            for k in ('plain', 'related'):
                totals[side]['submit'][k] += submits[k]
                totals[side]['result'][k] += results[k]
            print(f'round {round_ + 1} {side}: ' + '; '.join(
                f'{g} p50 {statistics.median(v):.2f}' for g, v in took[side].items()) + f'; cpu {cpu[side]:.2f} s',
                flush=True)
    for side, total in totals.items():
        print(f'== {side}')
        for g, values in total['reads'].items():
            print(f'  history_items {g}: {summary(values)} ms')
        every = [v for values in total['reads'].values() for v in values]
        print(f'  history_items all: {summary(every)} ms; daemon CPU over reads {statistics.median(total["cpu"]):.2f} s')
        for k in ('plain', 'related'):
            print(f'  submit {k}: {summary(total["submit"][k])} ms')
            print(f'  tool_result {k}: {summary(total["result"][k])} ms')
    model.shutdown()


if __name__ == '__main__':
    main()
