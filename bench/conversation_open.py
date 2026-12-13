"""Opening a busy lead's conversation (George, 12-13: "a lead's
conversation loads slowly"): a window opened on p0.lead of bench/ui_loads.py's
fleet, whose turns are code-mode scripts, each call running daemon steps, with
asks among them, as a busy lead's are.

From the window's start, stamped as its bytes arrive:

  first     the lead's newest reply shows (a short one, at the bottom)
  filled    the screen is filled: the conversation reaches its top rows
  composer  the composer shows

and the requests the window sent in the first --window seconds from its
start (`reads`, and by op), through a proxy that stamps each. Each lap
opens a fresh window, as a switch to a lead does. Each round's first
window sets up the fresh HOME and is not counted; the next is cold (the
binaries and the store dropped from the page cache) and reported apart;
the rest are warm. With --busy, that many sessions read
history without pause as agents' own `history` reads do (the tool host's
priority), so the window's reads wait for seats; with --delay-ms every
reply to the window waits that long, as behind a busy daemon. Builds
alternate on one seed.

    python3 -m bench.conversation_open --build main=DIR --build new=DIR --out .local/open
"""
import argparse
import json
import random
import shutil
import statistics
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from bench.answers_in_line import ASK_TOOL, wait_all  # noqa: E402
from bench.asks_at_once import ask  # noqa: E402
from bench.ends import need  # noqa: E402
from bench.lookout_scale import Conn  # noqa: E402
from bench.slow_socket import SlowSocket  # noqa: E402
from bench.ui_loads import WORK, Fleet, evict, has, quiet  # noqa: E402

EXEC = {'name': 'exec', 'description': 'Run a script.',
        'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': True},
        'answered_by': 'bench', 'steps': True}
NEWEST = 'newest reply of p0.lead'


def scripted(control, turns, steps, asks):
    """p0.lead's turns: each a script call running `steps` echo steps,
    every `asks`th one an ask; then a Markdown reply ending in NEWEST."""
    need(control.request('configure', bot='p0.lead', declare=[EXEC, ASK_TOOL]), 'configure')
    for n in range(turns):
        if asks and n % asks == 0:
            ask(control, 'p0.lead', f'question {n}?')
            continue
        turn = need(control.request('submit', bot='p0.lead', request_id=f'script-{n}', prompt='call:exec'),
                    'submit')['message']
        while True:
            listed = need(control.request('tool_calls', tag='bench', limit=256), 'tool_calls')
            call = next((c for c in listed.get('calls', []) if c['turn'] == turn), None)
            if call:
                break
            time.sleep(.005)
        for step in range(1, steps + 1):
            need(control.request('run_step', bot='p0.lead', turn=turn, call_id=call['call_id'], step=str(step),
                                 name='echo', arguments={'text': f'step {step} of turn {n} ' + 'x' * 160}),
                 'run_step')
        need(control.request('tool_result', bot='p0.lead', turn=turn, call_id=call['call_id'], output='done'),
             'tool_result')
        wait_all(control, [f'p0.lead/{turn}'])
    turn = need(control.request('submit', bot='p0.lead', request_id='newest', prompt=f'md:0 {NEWEST}'),
                'submit')['message']
    wait_all(control, [f'p0.lead/{turn}'])


def seeded(agent, args):
    rich = Path(args.seeds) / f'open-short-{args.turns}-{args.steps}-{args.asks}'
    if not (rich / '50.sqlite').exists():
        fleet = Fleet(agent, 50, args.seeds, WORK / '50')
        try:
            scripted(fleet.control, args.turns, args.steps, args.asks)
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            rich.mkdir(parents=True, exist_ok=True)
            shutil.copy(fleet.store, rich / '50.sqlite')
        finally:
            fleet.close()
    return rich


def readers(sock, leads, stop):
    """A session reading history without pause, as a turn's `history`
    tool does: a lead's newest 400 nodes, then 100 items."""
    conn = Conn(sock)
    conn.many([('hello', {'program': 'tool_host', 'priority': 'bots'})])
    rnd = random.Random()
    while not stop.is_set():
        lead = rnd.choice(leads)
        nodes = conn.request('history_nodes', bot=lead, limit=400)['result']['nodes']
        conn.request('history_items', bot=lead, nodes=[n['node'] for n in nodes][:100])


class Counted(SlowSocket):
    """The proxy, stamping each request with its op and when it came."""

    async def session(self, reader, writer):
        sent = self.sent

        class Reader:
            async def readline(self):
                line = await reader.readline()
                try:
                    op = json.loads(line).get('op')
                except (ValueError, AttributeError):
                    op = None
                if op:
                    sent.append((time.monotonic(), op))
                return line
        await super().session(Reader(), writer)


def filled(lines):
    """The conversation reaches the screen's top rows: bottom-anchored,
    it leaves them blank until enough of it is read. Its rows are
    indented; what else a program prints there is not."""
    return any(line.startswith('  ') and line.strip() for line in lines[:3])


def run(build, args, rich):
    fleet = Fleet(build['agent'], 50, rich, WORK / '50')
    fleet.sonny = build['sonny']
    stop, threads = threading.Event(), []
    result = {'build': build['name'], 'cold': [], 'laps': []}
    proxy = None
    try:
        leads = [f'p{n}.lead' for n in range(fleet.projects)]
        for _ in range(args.busy):
            thread = threading.Thread(target=readers, args=(fleet.sock, leads, stop), daemon=True)
            thread.start()
            threads.append(thread)
        sock = WORK / 'counted.sock'
        sock.unlink(missing_ok=True)
        proxy = Counted(fleet.sock, sock, args.delay_ms / 1000)
        # A fresh HOME's first window sets the lead up; then one cold lap.
        for lap in range(-1, args.laps + 1):
            if lap == 0:
                for path in (build['agent'], build['sonny'], fleet.store):
                    evict(path)
            proxy.sent = []
            began = time.monotonic()
            window = fleet.window(sock=sock)
            watch = window.expect(first=has(NEWEST), filled=filled, composer=has('Message'))
            watch.began = began
            times = watch.wait(300)
            time.sleep(max(0, began + args.window - time.monotonic()))
            asked = [op for at, op in list(proxy.sent) if at - began <= args.window]
            times['reads'] = len(asked)
            times['ops'] = {op: asked.count(op) for op in sorted(set(asked))}
            window.close()
            if not args.busy:
                quiet([fleet.daemon.pid])
            if lap >= 0:
                result['cold' if lap == 0 else 'laps'].append(times)
    finally:
        stop.set()
        if proxy is not None:
            proxy.close()
        fleet.close()
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--build', action='append', required=True, help='NAME=DIR holding agent and sonny')
    parser.add_argument('--turns', type=int, default=120, help="p0.lead's script turns")
    parser.add_argument('--steps', type=int, default=6, help='steps each script runs')
    parser.add_argument('--asks', type=int, default=8, help='every Nth turn an ask instead')
    parser.add_argument('--laps', type=int, default=5)
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--busy', type=int, default=0, help='sessions reading history without pause')
    parser.add_argument('--delay-ms', type=float, default=0, help='every reply to the window held this long')
    parser.add_argument('--window', type=float, default=3, help='seconds from the start whose requests are counted')
    parser.add_argument('--seeds', default='.local/ui-seeds')
    parser.add_argument('--out', default='.local/conversation-open')
    args = parser.parse_args()
    builds = []
    for given in args.build:
        name, _, folder = given.partition('=')
        builds.append({'name': name, 'agent': str(Path(folder).resolve() / 'agent'),
                       'sonny': str(Path(folder).resolve() / 'sonny')})
    rich = seeded(builds[0]['agent'], args)
    results = [run(build, args, rich) for _ in range(args.rounds) for build in builds]
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / 'results.json').write_text(json.dumps(results, indent=1))
    for build in builds:
        for kind in ('laps', 'cold'):
            laps = [lap for r in results if r['build'] == build['name'] for lap in r[kind]]
            line = {key: statistics.median(lap[key] for lap in laps)
                    for key in ('first', 'filled', 'composer', 'reads')}
            ops = sorted({op for lap in laps for op in lap['ops']})
            line['ops'] = {op: statistics.median(lap['ops'].get(op, 0) for lap in laps) for op in ops}
            print(build['name'], 'warm' if kind == 'laps' else 'cold', len(laps), json.dumps(line))

if __name__ == '__main__':
    main()
