"""Opening a busy lead's conversation (George, 12-13: "a lead's
conversation loads slowly"): a window opened on p0.lead of bench/ui_loads.py's
fleet, whose turns are code-mode scripts, each call running daemon steps, with
asks among them, as a busy lead's are.

Timed from the window's start, as its bytes arrive:

  first     the lead's newest reply shows: a short one, at the bottom, read
            on a row of the reply's own (the prompt that asked for it holds
            the same words after `md:0`)
  filled    on one frame, the newest reply, the reply before it (a known
            row that fits beside it, so both builds have the same rows to
            draw) and the conversation reaching the screen's top rows
  composer  the composer's own row shows

each looked at only on whole frames (once a synchronized update ends), so
a frame half written never counts,
and what the window asked in the first --window seconds from its start,
through a proxy that stamps each request and its reply: how many (`reads`,
and by op), the most bytes one reply took, and how long the daemon took to
answer (`daemon_ms`, from the request reaching the proxy to its reply coming
back, before --delay-ms holds it). Each lap opens a fresh window process, as
a new terminal does. Each round's first two windows set up the fresh HOME
(the second tells the lead Sonny was upgraded) and are not counted; the next
is reported apart as `cold`: a window after setup
whose binaries and store were advised out of the page cache (best effort,
not verified; the daemon's own caches and SQLite's stay warm); the rest
are warm. With --switches, a window
on p1.lead then switches to p0.lead that many times (`/switch`), timed from
the keys, as moving between leads in one window is; reported apart.

--seed heavy adds what a window draws more of: the newest script calls run
steps a window draws (Sonny's `plan`), more than one page of them, and the
newest replies carry more reactions than an entry brings along. The final
screen of each lap is kept, so the builds' rows can be compared.

With --busy, that many sessions read history without pause, as agents' own
`history` reads do (bots' priority); with --busy-people, that many more at a
person's priority, as other windows do, contending for the seat kept for a
person. Their requests, failures and latency are reported per round. With
--delay-ms every reply to the window waits that long. Builds alternate on
one seed.

Everything runs inside the benchmark's own folder (/tmp/ui-loads, refused
while occupied), with a scratch HOME whose settings keep away scheduling,
start at boot and automations off, and an empty runtime folder, so no
scheduler on the host is reached; a window that tries is a failed run.

    python3 -m bench.conversation_open --build main=DIR --build new=DIR --out .local/open
"""
import argparse
import asyncio
import difflib
import json
import random
import re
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
from bench.events import nearest_rank  # noqa: E402
from bench.lookout_scale import Conn  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.slow_socket import SlowSocket  # noqa: E402
from bench.ui_loads import WORK, Fleet, evict, has, quiet  # noqa: E402
from bench.targets import SONNY_HOMES, sonny_settings  # noqa: E402

EXEC = {'name': 'exec', 'description': 'Run a script.',
        'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': True},
        'answered_by': 'bench', 'steps': True}
NEWEST = 'newest reply of p0.lead'
OLDER = 'older reply of p0.lead'
# A step a window draws, of a call's steps (sonny/src/needs.rs DRAWN_STEPS):
# Sonny's plan, as its tool host answers it.
DRAWN = {'name': 'plan', 'description': 'Set the plan.', 'answered_by': 'bench',
         'parameters': {'type': 'object', 'properties': {'steps': {'type': 'array'}}}}
# How many relations an entry brings along before a window reads the rest
# (src/store/db/relations.rs PER_ENTRY).
PER_ENTRY = 64


def script(control, n, steps, drawn=0):
    """One turn of p0.lead: a script call running `steps` echo steps and
    `drawn` plan steps, each with a long answer."""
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
    for step in range(1, drawn + 1):
        asked = dict(bot='p0.lead', turn=turn, call_id=call['call_id'], step=f'm{step}')
        steps = [f'[x] step {k} of turn {n}' for k in range(1, step)] + [f'[>] step {step} of turn {n}']
        need(control.request('approve_step', **asked, name=DRAWN['name'], arguments={'steps': steps}),
             'approve_step')
        said = f'plan {step} of turn {n} set: ' + 'the window reads this. ' * 1800
        need(control.request('step_result', **asked, failed=False, output=said), 'step_result')
    need(control.request('tool_result', bot='p0.lead', turn=turn, call_id=call['call_id'], output='done'),
         'tool_result')
    wait_all(control, [f'p0.lead/{turn}'])


def said(control, request_id, words):
    turn = need(control.request('submit', bot='p0.lead', request_id=request_id, prompt=f'md:0 {words}'),
                'submit')['message']
    wait_all(control, [f'p0.lead/{turn}'])


def scripted(control, args):
    """p0.lead's turns: script calls, every `asks`th turn an ask; then a
    short reply OLDER and a short reply NEWEST. With the heavy seed, the
    newest calls run drawn steps past a page, and the newest replies carry
    more reactions than an entry brings along."""
    need(control.request('configure', bot='p0.lead', declare=[EXEC, ASK_TOOL, DRAWN]), 'configure')
    heavy = args.seed == 'heavy'
    for n in range(args.turns):
        if args.asks and n % args.asks == 0:
            ask(control, 'p0.lead', f'question {n}?')
            continue
        script(control, n, args.steps, drawn=24 if heavy and n >= args.turns - 4 else 0)
    replies = []
    if heavy:
        for k in range(3):
            said(control, f'reply-{k}', f'reply {k} of p0.lead')
    said(control, 'older', OLDER)
    said(control, 'newest', NEWEST)
    if heavy:
        nodes = need(control.request('history_nodes', bot='p0.lead', limit=64), 'history_nodes')['nodes']
        items = need(control.request('history_items', bot='p0.lead', nodes=[n['node'] for n in nodes]),
                     'history_items')['items']
        replies = [e['node'] for e in items if e['item'].get('role') == 'assistant'][:4]
        for node in replies:
            for k in range(PER_ENTRY + 16):
                need(control.request('relate', bot='p0.lead', at=node, kind='reaction', target={'node': node},
                                     request_id=f'react-{node}-{k}', body={'key': f'r{k}'}), 'relate')


def seeded(agent, args):
    rich = Path(args.seeds) / f'open-{args.seed}-{args.turns}-{args.steps}-{args.asks}'
    if not (rich / '50.sqlite').exists():
        fleet = Fleet(agent, 50, args.seeds, WORK / '50')
        try:
            scripted(fleet.control, args)
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            rich.mkdir(parents=True, exist_ok=True)
            shutil.copy(fleet.store, rich / '50.sqlite')
        finally:
            fleet.close()
    return rich


class Peers:
    """Sessions reading history without pause, as turns' `history` reads
    do: a lead's newest 400 nodes, then 100 items. Each kind's requests,
    failures and latency."""

    def __init__(self, sock, leads, bots, people):
        self.stop, self.lock, self.threads = threading.Event(), threading.Lock(), []
        self.done = {'bots': [], 'people': []}
        self.failed = {'bots': 0, 'people': 0}
        self.alive = {}
        for kind, count in (('bots', bots), ('people', people)):
            for n in range(count):
                thread = threading.Thread(target=self.read, args=(sock, leads, kind, n), daemon=True)
                thread.start()
                self.threads.append(thread)

    def read(self, sock, leads, kind, n):
        conn = Conn(sock)
        # A person's session says nothing: its reads are a person's.
        if kind == 'bots':
            conn.many([('hello', {'program': 'tool_host', 'priority': 'bots'})])
        rnd = random.Random(n)
        while not self.stop.is_set():
            lead = rnd.choice(leads)
            nodes = self.timed(conn, kind, n, 'history_nodes', bot=lead, limit=400)
            if nodes is not None:
                listed = [x['node'] for x in nodes['nodes']][:100]
                self.timed(conn, kind, n, 'history_items', bot=lead, nodes=listed)

    def timed(self, conn, kind, n, op, **params):
        began = time.monotonic()
        got = conn.request(op, **params)
        with self.lock:
            if 'result' not in got:
                self.failed[kind] += 1
                return None
            self.done[kind].append((time.monotonic(), time.monotonic() - began))
            self.alive[(kind, n)] = time.monotonic()
        return got['result']

    def mark(self):
        with self.lock:
            return {kind: len(done) for kind, done in self.done.items()}, time.monotonic()

    def since(self, mark):
        """Each kind's requests since `mark`: how many a second, the 50th
        and 99th percentile in ms, failures; and that every session read."""
        (counts, at), now = mark, time.monotonic()
        report = {}
        with self.lock:
            for kind, done in self.done.items():
                took = sorted(t for _, t in done[counts[kind]:])
                if not took and not self.failed[kind]:
                    continue
                report[kind] = {'per_s': round(len(took) / (now - at), 1),
                                'p50_ms': round(nearest_rank(took, 50) * 1000, 1) if took else None,
                                'p99_ms': round(nearest_rank(took, 99) * 1000, 1) if took else None,
                                'failed': self.failed[kind]}
            stalled = [f'{kind} {n}' for (kind, n), last in self.alive.items() if last < now - 5]
            missing = len(self.threads) - len(self.alive)
        gone = sum(not thread.is_alive() for thread in self.threads)
        if stalled or missing or gone:
            raise RuntimeError(f'busy sessions stopped reading: {stalled}, {missing} never read, {gone} ended')
        return report

    def close(self):
        self.stop.set()


class Counted(SlowSocket):
    """The proxy, stamping each request with its op and when it came, and
    its reply with when the daemon sent it and its bytes."""

    async def relay(self, reader, writer, up_reader, up_writer):
        asked = {}

        async def upward():
            try:
                while line := await reader.readline():
                    try:
                        request = json.loads(line)
                    except ValueError:
                        request = {}
                    if isinstance(request, dict) and request.get('op'):
                        stamp = {'at': time.monotonic(), 'op': request['op']}
                        asked[json.dumps(request.get('id'))] = stamp
                        self.sent.append(stamp)
                    up_writer.write(line)
                    await up_writer.drain()
            except (ConnectionError, OSError):
                pass
            up_writer.close()

        async def downward():
            def deliver(line):
                if not writer.is_closing():
                    try:
                        writer.write(line)
                    except (ConnectionError, OSError):
                        pass
            try:
                while line := await up_reader.readline():
                    try:
                        message = json.loads(line)
                    except ValueError:
                        message = {}
                    stamp = asked.pop(json.dumps(message.get('id')), None) if 'id' in message else None
                    if stamp is not None:
                        stamp['daemon_ms'] = (time.monotonic() - stamp['at']) * 1000
                        stamp['bytes'] = len(line)
                    if stamp is not None and self.delay_s:
                        self.loop.call_later(self.delay_s, deliver, line)
                    else:
                        writer.write(line)
                        await writer.drain()
            except (ConnectionError, OSError):
                pass
            writer.close()

        async with asyncio.TaskGroup() as group:
            group.create_task(upward())
            group.create_task(downward())


def reply(words):
    """`words` on a row of the reply's own, not the prompt's `md:0 WORDS`."""
    return lambda lines: any(words in line and 'md:0' not in line for line in lines)


def top(lines):
    """The conversation reaches the screen's top rows: bottom-anchored,
    it leaves them blank until enough of it is read."""
    return any(line.strip() for line in lines[:3])


def together(*tests):
    return lambda lines: all(test(lines) for test in tests)


FILLED = together(reply(NEWEST), reply(OLDER), top)


def composer(lines):
    """The composer's own row, near the bottom: its prompt mark, then the
    placeholder, nothing of the conversation."""
    return any(re.match(r'^\s*[›>❯]\s+Message', line) for line in lines[-8:])


AGE = re.compile(r'\b\d+\s?(s|m|h|d|sec|min|ms)\b( ago)?')


def settled(window):
    """The screen once the window has gone quiet, its ages blanked."""
    return [AGE.sub('·', line.rstrip()) for line in window.shown()]


def no_scheduler(fleet, screens):
    """Nothing reached for a scheduler: no job or unit in HOME, and no
    window said it tried."""
    made = [p for p in (*(fleet.home / home / 'automations/jobs' for home in SONNY_HOMES),
                        fleet.home / '.config/systemd/user', fleet.home / 'Library/LaunchAgents')
            if p.exists() and any(p.iterdir())]
    said = [line for lines in screens for line in lines if 'automations_unsupported' in line or 'systemd' in line]
    if made or said:
        raise RuntimeError(f'a window reached for a scheduler: {made} {said[:3]}')


def lap(fleet, proxy, args, opening, tests):
    """One timed opening; its times, what it asked, and its final screen."""
    proxy.sent = []
    window, watch, began = opening()
    try:
        times = watch.wait(300)
        rest = began + args.window - time.monotonic()
        if rest < 0:
            raise RuntimeError(f'the window took longer than --window {args.window} s to open')
        time.sleep(rest)
        asked = [s for s in list(proxy.sent) if s['at'] - began <= args.window]
        times['reads'] = len(asked)
        times['ops'] = {op: sum(s['op'] == op for s in asked) for op in sorted({s['op'] for s in asked})}
        answered = [s for s in asked if 'daemon_ms' in s]
        times['daemon_ms'] = round(statistics.median(s['daemon_ms'] for s in answered), 2) if answered else None
        times['daemon_max_ms'] = round(max(s['daemon_ms'] for s in answered), 2) if answered else None
        times['most_bytes'] = {op: max(s.get('bytes', 0) for s in answered if s['op'] == op)
                               for op in sorted({s['op'] for s in answered})}
        if not args.busy and not args.busy_people:
            quiet([fleet.daemon.pid])
        times['screen'] = settled(window)
        no_scheduler(fleet, [times['screen']])
        return window, times
    except BaseException:
        window.close()
        raise


def run(build, args, rich):
    fleet = Fleet(build['agent'], 50, rich, WORK / '50')
    fleet.sonny = build['sonny']
    # Nothing in this HOME reaches for a scheduler: no away scheduling, no
    # start at boot, and no user manager to find.
    sonny_settings(fleet.home, 'away_minutes = 0\nstart_at_boot = false\nauto_update = false\n', fleet.sonny)
    (fleet.work / 'run').mkdir(mode=0o700)
    fleet.env['XDG_RUNTIME_DIR'] = str(fleet.work / 'run')
    result = {'build': build['name'], 'cold': [], 'laps': [], 'switches': []}
    proxy = peers = None
    try:
        leads = [f'p{n}.lead' for n in range(fleet.projects)]
        peers = Peers(fleet.sock, leads, args.busy, args.busy_people)
        proxy = Counted(fleet.sock, fleet.work / 'counted.sock', args.delay_ms / 1000)
        mark = peers.mark()
        tests = dict(first=reply(NEWEST), filled=FILLED, composer=composer)

        def fresh():
            began = time.monotonic()
            window = fleet.window(sock=proxy.path, whole_frames=True)
            watch = window.expect(**tests)
            watch.began = began
            return window, watch, began

        # A fresh HOME's first windows set it up (the second tells the lead
        # Sonny was upgraded); then one cold lap.
        for n in range(-2, args.laps + 1):
            if n == 0:
                for path in (build['agent'], build['sonny'], fleet.store):
                    evict(path)
            window, times = lap(fleet, proxy, args, fresh, tests)
            window.close()
            if n >= 0:
                result['cold' if n == 0 else 'laps'].append(times)
        if args.switches:
            window = fleet.window(lead='p1.lead', project=1, sock=proxy.path, whole_frames=True)
            try:
                window.expect(composer=composer, own=has('hello from p1.lead')).wait(120)
                for _ in range(args.switches):
                    def switch():
                        watch = window.press(b'/switch p0.lead\r', first=reply(NEWEST), filled=FILLED)
                        return window, watch, watch.began
                    _, times = lap(fleet, proxy, args, switch, tests)
                    result['switches'].append(times)
                    window.press(b'/switch p1.lead\r', own=has('hello from p1.lead')).wait(120)
                    time.sleep(.5)
            finally:
                window.close()
        result['peers'] = peers.since(mark)
    finally:
        if peers is not None:
            peers.close()
        if proxy is not None:
            proxy.close()
        fleet.close()
    return result


def summary(results, builds):
    for build in builds:
        for kind in ('laps', 'cold', 'switches'):
            laps = [lap for r in results if r['build'] == build['name'] for lap in r[kind]]
            if not laps:
                continue
            keys = [k for k in ('first', 'filled', 'composer', 'reads', 'daemon_ms', 'daemon_max_ms')
                    if any(lap.get(k) is not None for lap in laps)]
            line = {key: statistics.median(lap[key] for lap in laps if lap.get(key) is not None) for key in keys}
            ops = sorted({op for lap in laps for op in lap['ops']})
            line['ops'] = {op: statistics.median(lap['ops'].get(op, 0) for lap in laps) for op in ops}
            line['most_bytes'] = {op: max(lap['most_bytes'].get(op, 0) for lap in laps) for op in ops}
            name = {'laps': 'warm', 'cold': 'cold (after setup, cache advice)', 'switches': 'switch'}[kind]
            print(build['name'], name, len(laps), json.dumps(line))
        for r in results:
            if r['build'] == build['name'] and r.get('peers'):
                print(build['name'], 'peers', json.dumps(r['peers']))
    # The rows each build drew, once quiet: the same for every build.
    screens = {}
    for r in results:
        for lap in r['laps'] + r['cold']:
            screens.setdefault(r['build'], []).append(lap['screen'])
    first = next(iter(screens.values()))[0] if screens else None
    differ = [name for name, shown in screens.items() if any(s != first for s in shown)]
    print('final screens', 'differ in ' + ', '.join(differ) if differ else 'the same in every lap and build')
    # Which rows, so a difference is read rather than only counted.
    for name in differ:
        other = next(s for s in screens[name] if s != first)
        for row in difflib.unified_diff(first, other, lineterm='', n=0):
            if row[:1] in '+-' and row[:3] not in ('+++', '---'):
                print(' ', name, row)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--build', action='append', required=True, help='NAME=DIR holding agent and sonny')
    parser.add_argument('--seed', choices=('sparse', 'heavy'), default='sparse')
    parser.add_argument('--turns', type=int, default=120, help="p0.lead's script turns")
    parser.add_argument('--steps', type=int, default=6, help='echo steps each script runs')
    parser.add_argument('--asks', type=int, default=8, help='every Nth turn an ask instead')
    parser.add_argument('--laps', type=int, default=5)
    parser.add_argument('--switches', type=int, default=0, help='switches to p0.lead in one window a round')
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--busy', type=int, default=0, help="sessions reading history at bots' priority")
    parser.add_argument('--busy-people', type=int, default=0, help="sessions reading history at a person's")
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
    with project_workspace(Path(args.seeds), args.out, WORK):
        rich = seeded(builds[0]['agent'], args)
        results = [run(build, args, rich) for round_ in range(args.rounds)
                   for build in (builds if round_ % 2 == 0 else builds[::-1])]
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / 'results.json').write_text(json.dumps(results, indent=1))
    summary(results, builds)


if __name__ == '__main__':
    main()
