"""Does any read the window makes grow with the store? (Dec 11: each of
0.12.7, 0.12.9, 0.12.10 and 0.12.11 added one whose cost grew with the
store or the fleet, seen only on a large store.)

For each axis a store at N and at K times N is made (bench.store_gen:
grown by the daemon, then copied in SQL), the leads' histories, the agents
in each project, or the whole store grown and the others left as at N. A
real Sonny window on each, served by the counted daemon (src/counted.rs),
takes the same steps:

  start     the window on p0.lead: its conversation and status bar
  projects  ← : Projects, its first rows
  lead      ↓ Enter in Projects: p1.lead, not shown before
  status    /status: its card
  scroll    PageUp three times through the conversation
  type      a few words typed into the composer
  idle      IDLE seconds at rest

Each step is counted, not timed: the SQLite virtual machine steps of every
statement the daemon ran in it (most in one run), and through a counting
socket (bench.sonny_screen.Tap) the window's requests by op and the bytes
it was sent. Count through startup readiness, not a CPU lull alone.
For that step, also report the original boundary and the kinds of bot
listing requests. Never subtract a probe or a slow listing from the gate.

Report the first window and any transition to a migrated store separately.
The measured startup is the next window, not a cold start.

It fails when, from N to K times N, a step's requests of an op, its bytes
per request, or a statement's steps, per request or the most in one run,
grow past GROWS, unless KNOWN names it; when N grown by the daemon alone counts
unlike the generated N, as growth would (the generator no longer makes
what the daemon does); or when the window asks the daemon for an op
DECLARED does not hold, so a new read is looked at before it ships. Prints
a Markdown table; with GITHUB_STEP_SUMMARY set, also writes it there.

    .local/venv/bin/python -m bench.store_growth --counted TEST_BINARY --agent AGENT --sonny SONNY \\
        [--k 4] [--axes lead,agents,store] [--out .local/growth]
"""
import argparse
from collections import Counter
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench import store_gen  # noqa: E402
from bench.ends import connect, need  # noqa: E402
from bench.sonny_screen import Tap  # noqa: E402
from bench.startup_trace import Trace  # noqa: E402
from bench.synthetic_model import start  # noqa: E402
from bench.ui_loads import ENTER, ESC, LEFT, DOWN, Term, bar, composer_reads, has, lacks, quiet  # noqa: E402
from bench.targets import sonny_settings  # noqa: E402

PAGE_UP = b'\x1b[5~'
IDLE = 20
# The store at N: projects of a lead and tasks, the leads' histories this
# many turns (stacked from the seed's, so a power of two of it).
N = {'projects': 4, 'agents': 128, 'lead_turns': 96}
# Growth past this from N to K times N, in proportion and at least the
# absolute amount, is the store's or the fleet's: a read bounded by an
# index and a page does the same work at every size. Each statement is held
# to it alone, never a step's statements added up: known growth is most of
# what a start runs, so in a sum it hides new growth, and the sum sits close
# enough to a limit that one more reconnect (45 to 53 requests) crosses it.
GROWS = (1.5, 200)
REQUESTS_GROW = (1.5, 4)
BYTES_GROW = (1.5, 16 * 1024)
# A known growth under this has been fixed.
BOUNDED = 1.2

# Every op the window may ask the daemon for, and what bounds it.
DECLARED = {
    'hello': 'names the session',
    'submit': 'one message in, as the upgrade note at a first window',
    'inspect': 'one bot by name',
    'bots': 'a page of bots by name or pattern',
    'follow': 'events after a cursor, live after',
    'history_nodes': 'a page of a history from a node',
    'history_items': 'the items of the nodes asked for',
    'turns': 'a page of turns',
    'messages': 'waiting messages by bot or pattern, read by index',
    'prompts': 'a page of a turn\'s prompts',
    'relations': 'a page of relations',
    'usage': 'usage over a range, by day',
    'stats': 'the daemon\'s counters',
    'approvals': 'open approvals',
    'processes': 'a page of processes',
    'companions': 'the daemon\'s companions',
    'provider_models': 'the providers\' model lists',
    'tools': 'declared tool sets',
    'flagged': 'flags of one bot',
    'held': 'a page of held turns',
    'configure': 'a write the window makes as it opens',
    'declare_set': 'a write the window makes as it opens',
    'serve_approvals': 'the window serving its approvals',
}
# Growth main already has, measured from N to 4 times N (the most of
# the runs measured): key -> (ratio, why). A key here warns while it holds; it
# fails past its ratio by a quarter, or once under BOUNDED (fixed: take it
# out), so the list stays true.
FLEET = 'the window pages every agent (bots `*.*`) for Projects and the status bar'
PROJECT = "the window pages every agent of the lead's project (bots `p0.*`)"
FIRST_OPEN = ("a lead opened the first time since this build reads each of its project's agents' latest "
              'items (sonny/src/main.rs read_agent), closed ones too')
WINDOW = ("the window read walks the lead's whole context, which grows with its history until "
          'compaction (bench/store_gen.py keeps the daemon\'s window start, as grown)')
LEADS = ('Projects matches the `.lead` name end across all agents, including closed ones; '
         'no index on that suffix')
PROJECTS = 'Projects lists every project, and this axis has 4 times as many'
RAN = ('Projects reads the agents with a turn in the last week (bots `turn_since_ms`), closed ones '
       'too, and bench/store_gen.py dates every copied agent\'s turns now, so this whole axis ran '
       'this week: on a real store the read is bounded by a week\'s turns, not by history')
KIN = ('a lead attached with a changed `env` rewrites it on every agent it made, and theirs '
       '(daemon configure, INHERITED keys)')
KNOWN = {
    'lead start one run 050a38c6': (3.99, WINDOW),
    'lead start steps per request 050a38c6': (4.41, WINDOW),
    'lead start steps per request cfd6925e': (4.42, WINDOW),
    'agents lead one run 4dd443db': (4.02, KIN),
    'agents start requests bots': (2.14, FLEET),
    'agents start bytes per request': (2.75, FLEET),
    'agents start steps per request bf3186c8': (3.78, FLEET),
    'agents projects steps per request 68199937': (2.0, RAN),
    'agents projects steps per request bf3186c8': (1.92, LEADS),
    'agents projects one run bf3186c8': (3.84, LEADS),
    'agents projects requests bots': (2.5, RAN),
    'agents projects bytes per request': (1.93, RAN),
    'agents lead requests bots': (2.33, PROJECT),
    'agents lead requests history_nodes': (3.98, FIRST_OPEN),
    'agents lead requests history_items': (3.95, FIRST_OPEN),
    'store start requests bots': (1.86, FLEET),
    'store start bytes per request': (2.27, FLEET),
    'store start steps per request bf3186c8': (2.94, FLEET),
    'store projects bytes per request': (3.75, PROJECTS),
    'store projects steps per request 68199937': (2.0, RAN),
    'store projects steps per request bf3186c8': (1.99, LEADS),
    'store projects one run 31fcc8f2': (3.99, PROJECTS),
    'store projects one run bf3186c8': (3.98, LEADS),
    'store projects requests bots': (2.5, RAN),
    'store lead requests bots': (2.0, FLEET),
    'store lead bytes per request': (2.2, FLEET),
    'store lead steps per request bf3186c8': (2.94, FLEET),
}


def counted_daemon(binary, store, sock, counts, url, log):
    env = {**os.environ, 'AGENT_COUNTED_COUNTS': str(counts), 'AGENT_COUNTED_SERVE': json.dumps(
        ['--store', str(store), '--socket', str(sock), '--provider', f'openai=responses,{url}'])}
    return subprocess.Popen([str(binary), '--ignored', '--exact', 'counted::serve', '--nocapture'],
                            stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=env, start_new_session=True)


def statements(path):
    """The daemon's counts since the last read, cleared as read."""
    with socket.socket(socket.AF_UNIX) as conn:
        conn.connect(str(path))
        data = b''
        while chunk := conn.recv(1 << 20):
            data += chunk
    return {re.sub(r'\s+', ' ', sql).strip(): runs for sql, runs in json.loads(data).items()}


# A counted start includes the status bar and the store-wide seed of
# Elsewhere. Count the calls the window itself makes; never add a probe.
def idle_footer(lines):
    # The fixture leaves open, idle tasks in p0. Require a count, not
    # just a hollow circle in the conversation. No running lead at rest.
    return any(bar(0, idle=n, exact=True)(lines) for line in lines
               for n in re.findall(r'○ ([1-9][0-9]*)\b', line))


def shape(request):
    """Fixed labels only. No project names, cursors or payloads in the report."""
    if (request.get('op') == 'flagged' and request.get('bot') == '*.*'
            and request.get('flag') == 'sonny.ask'):
        return 'questions'
    if request.get('op') != 'bots':
        return None
    name = request.get('name')
    if 'names' in request:
        return 'names'
    if name == '*.*':
        if request.get('open') or 'turn_since_ms' in request:
            return 'filtered'
        return 'active' if request.get('active') else 'fleet'
    if name and name.endswith('.*'):
        return 'project'
    return 'single' if name else 'all'


class Startup:
    """One measured window, never the warm-up's connections."""
    def __init__(self):
        self.bots = Counter()
        self.trace = Trace()
        self.ready = threading.Event()
        self.finished = threading.Event()
        self.invalid = None
        self.walks = []

    def fail(self, why):
        self.invalid = why
        self.finished.set()

    def connection(self):
        walk = Walks(self)
        self.walks.append(walk)
        return walk

    def report(self, count):
        report = {'bots': dict(self.bots), 'walks': [sorted(w.done) for w in self.walks if w.started]}
        if self.invalid:
            raise RuntimeError(f'invalid startup evidence: {self.invalid}; {report}')
        if count != sum(self.bots.values()):
            raise RuntimeError(f'startup count mismatch: {count}; {report}')
        if not self.ready.is_set() or any(w.started != w.done for w in self.walks):
            raise RuntimeError(f'incomplete startup evidence: {report}')
        return report


class Walks:
    """Match terminal results on one connection. The independent walks
    may interleave in any order, and a page can end at any number of rows.
    The deterministic seed has open bots with heads, so all three run.
    """
    required = {'fleet', 'active', 'questions'}

    def __init__(self, start):
        self.start = start
        self.started, self.done = set(), set()
        self.pending, self.next = {}, {}
        self.previous = {}

    def request(self, request):
        kind = shape(request)
        trace = self.start.trace
        trace.timed(trace.request, self, request, kind)
        after = request.get('after')
        if request.get('op') == 'bots':
            self.start.bots[kind + ('_more' if after is not None else '')] += 1
        ident = request.get('id')
        if ident in self.pending:
            self.start.fail('duplicate in-flight id')
        if kind not in self.required:
            return
        if (not isinstance(ident, int) or kind in self.pending.values()
                or after != self.next.pop(kind, None)):
            self.start.fail('missing id or broken page chain')
            return
        self.previous[kind] = after
        self.pending[ident] = kind
        self.started.add(kind)
        self.done.discard(kind)

    def reply(self, line):
        trace = self.start.trace
        trace.timed(trace.reply, self, line)
        if not self.pending:
            return
        try:
            message = json.loads(line)
        except ValueError:
            self.start.fail('malformed response')
            return
        kind = self.pending.pop(message.get('id'), None)
        if kind is None:
            return  # An event or an unrelated response.
        page = message.get('result')
        rows = 'flagged' if kind == 'questions' else 'bots'
        if (message.get('error') or not isinstance(page, dict)
                or not isinstance(page.get(rows), list) or 'next_after' not in page):
            self.start.fail('unsuccessful page')
        elif page['next_after'] is not None:
            if page['next_after'] == self.previous[kind]:
                self.start.fail('repeated cursor')
            self.next[kind] = page['next_after']
        else:
            self.done.add(kind)
            if self.done == self.required:
                self.start.ready.set()
                self.start.finished.set()


def warm_sample(sql, elapsed):
    """Daemon-wide counters. A statement shape is not a caller identity."""
    def counts(prefix):
        rows = [row for statement, row in sql.items() if statement.startswith(prefix)]
        return [sum(r[0] for r in rows), sum(r[1] for r in rows), max((r[2] for r in rows), default=0)]

    return dict(seconds=round(elapsed, 3), steps=sum(row[1] for row in sql.values()),
                items=counts('SELECT CASE WHEN length(n.item)<=?2 THEN n.item END'),
                lineage=counts('SELECT parent,depth,skip,start FROM lineage WHERE node=?'))


class Warmup:
    """One fresh store and one host generation. Its initial config pass
    and its migrations run concurrently, so require both independently."""
    def __init__(self, store, bots, home):
        self.bots = bots
        self.record = Path(str(store) + '.sonny-migrated')
        self.log = Path(str(store) + '.companions') / 'sonny-tool-host.log'
        if self.record.exists() or self.log.exists():
            raise RuntimeError('warmup needs a fresh store and companion log')
        self.required = {'ask-relations', 'ask-flags-2', 'margin-relations', 'tool-sets', 'question-reads-gone'}
        if home:  # tool_host::follow_config imports reactions only with HOME.
            self.required.add('reaction-relations')
        self.missing = self.required
        self.passes = []
        self.owner = None

    def ready(self):
        try:
            self.missing = self.required.difference(self.record.read_text().splitlines())
        except FileNotFoundError:
            self.missing = self.required
        # The fresh fixture's host logs only startup and configuration.
        # Re-read bounded diagnostics, ignoring an unfinished last line.
        try:
            with self.log.open('rb') as stream:
                raw = stream.read(1 << 20)
                inode = os.fstat(stream.fileno()).st_ino
        except FileNotFoundError:
            return False
        if len(raw) == 1 << 20:
            raise RuntimeError('warmup host evidence reached 1 MiB')
        serving = None
        self.passes = []
        for line in raw.split(b'\n')[:-1]:
            try:
                entry = json.loads(line)
            except ValueError:
                raise RuntimeError('invalid warmup host log') from None
            if not isinstance(entry, dict):
                raise RuntimeError('invalid warmup host log')
            event = entry.get('event')
            if event == 'serving':
                if serving or type(entry.get('pid')) is not int or entry['pid'] <= 0:
                    raise RuntimeError('warmup host restart or missing identity')
                serving = (inode, entry['pid'])
                if self.owner and self.owner != serving:
                    raise RuntimeError('warmup host restart')
                self.owner = serving
            elif event in ('disconnected', 'follow_refused', 'daemon_gone', 'already_serving'):
                raise RuntimeError('warmup host disconnected')
            elif event in ('config_unread', 'pass_incomplete'):
                raise RuntimeError('incomplete warmup config pass')
            elif event == 'pass' and entry.get('config') is True:
                # The fixture's turns have all finished. A busy agent would
                # leave work on the next config tick; a no-op is fine.
                counts = {key: entry.get(key) for key in ('read', 'bots', 'busy', 'failed', 'configured')}
                if (not serving or any(type(n) is not int for n in counts.values())
                        or counts['read'] != self.bots or counts['bots'] != self.bots
                        or counts['busy'] or counts['failed'] or not 0 <= counts['configured'] <= self.bots):
                    raise RuntimeError('incomplete warmup config pass')
                self.passes.append(counts)
        return raw.endswith(b'\n') and bool(self.passes) and not self.missing

    def finish(self, name, counted, began, original, limit=120):
        # The count socket drains at each read. Retain both disjoint
        # intervals, including any late work after the old boundary.
        edge = time.monotonic()
        cold = warm_sample(counted(), edge - began)
        cold.update(requests=original[0], bytes=original[2])
        print(f'{name} first window: {json.dumps(cold, sort_keys=True)}', flush=True)
        complete = False
        try:
            while not self.ready():
                if time.monotonic() >= edge + limit:
                    raise RuntimeError('incomplete warmup: no measured start')
                time.sleep(.1)
            complete = True
        finally:
            transition = warm_sample(counted(), time.monotonic() - edge)
            transition.update(complete=complete, passes=self.passes, missing=sorted(self.missing))
            print(f'{name} warmup transition: {json.dumps(transition, sort_keys=True)}', flush=True)
        return dict(first=cold, transition=transition)


def run(args, store, root, name):
    """The steps on one store; each step's counts."""
    # Absolute: the window runs in a project's folder.
    work = Path(args.scratch) / name
    work.mkdir()
    home = work / 'home'
    sonny_settings(home, '[sonny]\nchime = false\nsuggest = false\n', args.sonny)
    env = {'PATH': os.environ['PATH'], 'HOME': str(home), 'TERM': 'xterm-256color', 'LANG': 'en_US.UTF-8'}
    sock, counts, tapped = work / 'd.sock', work / 'counts.sock', work / 't.sock'
    server, url = start()
    log = open(work / 'daemon.log', 'w')
    counted = (lambda: statements(counts)) if args.counted else dict
    if args.counted:
        daemon = counted_daemon(args.counted, store, sock, counts, url, log)
    else:
        daemon = subprocess.Popen([str(args.agent), 'serve', '--store', str(store), '--socket', str(sock),
                                   '--provider', f'openai=responses,{url}'], stdin=subprocess.DEVNULL,
                                  stdout=log, stderr=log, start_new_session=True)
    window = None
    steps = {}
    try:
        connect(sock, daemon, timeout=120).close()
        tap = Tap(sock, tapped)
        counted()

        def measure(step, act, limit=120, **tests):
            startup = Startup() if step == 'start' and args.counted else None
            ops, _, read = tap.observe(startup) if startup else tap.counts()
            began = time.monotonic()
            watch = window.press(act, **tests) if isinstance(act, bytes) else act()
            footer = window.expect(idle=idle_footer) if startup else None
            if watch is not None:
                watch.wait(limit)
            # Until it showed (bench.large_store times it), then settled.
            shown = round(time.monotonic() - began, 3)
            quiet([window.pid, daemon.pid])

            def delta(counts):
                now, _, sent = counts
                return {'requests': {op: n - ops.get(op, 0) for op, n in now.items() if n > ops.get(op, 0)},
                        'bytes': sent - read}

            if startup:
                original = delta(tap.observe(startup, startup.trace.original))
                # The terminal and tap have different reader threads. These
                # flags are observations *after* the counter snapshot.
                after_original = dict(idle_bar='idle' in footer.seen, seed=startup.ready.is_set())
                deadline = began + limit
                try:
                    footer.wait(max(0, deadline - time.monotonic()))
                    if not all(after_original.values()):
                        if startup.finished.wait(max(0, deadline - time.monotonic())) and not startup.invalid:
                            quiet([window.pid, daemon.pid])
                finally:
                    row = delta(tap.observe(None))
                    sql = counted()
                    print(f'{name} original start: {json.dumps(original, sort_keys=True)}', flush=True)
                report = startup.report(row['requests'].get('bots', 0))
                report['trace'] = startup.trace.report(footer.seen['idle'])
                row['startup'] = dict(original=original, observed_after_original=after_original,
                                      idle_bar=True, **report)
                print(f'{name} startup: {json.dumps(row, sort_keys=True)}', flush=True)
            else:
                row = delta(tap.counts())
                sql = counted()
            steps[step] = dict(row, statements=sql, seconds=shown)

        def open_window():
            nonlocal window
            window = Term([str(args.sonny), '--store', str(store), '--socket', str(tapped), '--agent', 'p0.lead',
                           '--no-sound', '--no-layout'], env, str(root / 'w' / 'p0'))
            return window.expect(composer=has('Message'), conversation=has('hello from p0.lead'))

        warmup = None
        if args.counted:
            bots = N['projects'] * N['agents'] * (args.k if name in ('agents', 'store') else 1)
            warmup = Warmup(store, bots, home='HOME' in os.environ)
        began = time.monotonic()
        open_window().wait(300)
        quiet([window.pid, daemon.pid], limit=600)
        window.close()
        window = None
        if warmup:
            first = warmup.finish(name, counted, began, tap.observe(None))
        measure('start', open_window, limit=300)
        if warmup:
            steps['start']['warmup'] = first
        measure('projects', LEFT, page=has('every project'))
        os.write(window.fd, DOWN)
        time.sleep(.5)
        measure('lead', ENTER, conversation=has('hello from p1.lead'))
        measure('status', b'/status\r', card=has('idle'))
        os.write(window.fd, ESC)
        window.expect(composer=has('Message')).wait(30)
        def scroll():
            for _ in range(3):
                before = window.shown()
                window.press(PAGE_UP, moved=lambda lines, before=before: lines != before).wait(30)

        measure('scroll', scroll)
        measure('type', b'growth check', typed=composer_reads('growth check'))
        measure('idle', lambda: time.sleep(args.idle))
        if warmup:
            if not warmup.ready():
                raise RuntimeError('warmup evidence lost during measurement')
            lead = steps['lead']
            report = warm_sample(lead['statements'], lead['seconds'])
            report.update(requests=lead['requests'], bytes=lead['bytes'], shown_seconds=report.pop('seconds'))
            print(f'{name} lead: {json.dumps(report, sort_keys=True)}', flush=True)
    finally:
        if window:
            window.close()
        try:
            need(connect(sock, daemon, timeout=5).request('shutdown', grace_ms=0), 'shutdown')
            daemon.wait(30)
        except Exception:  # noqa: BLE001 - it may be gone already
            daemon.kill()
        server.shutdown()
        log.close()
    return steps


def grew(was, now, limits):
    proportion, least = limits
    return now > was * proportion and now - was > least


def digest(sql):
    return hashlib.sha1(sql.encode()).hexdigest()[:8]


def growth(axis, small, big):
    """Each measure from N to K times N, by key: whether it grew, the
    ratio, and words that say what. The measures: the window's requests by
    op; the bytes sent back per request; and each statement's steps, per
    request (it runs more often, as once for each agent) and the most in one
    run (it reads more)."""
    found = {}

    def measure(key, was, now, limits, words):
        found[f'{axis} {key}'] = (grew(was, now, limits), now / max(was, 1), f'{words} {was:.0f} -> {now:.0f}')

    for step in small:
        a, b = small[step], big[step]
        for op in b['requests']:
            measure(f'{step} requests {op}', a['requests'].get(op, 0), b['requests'][op], REQUESTS_GROW,
                    f'{op} requests')
        ra, rb = max(sum(a['requests'].values()), 1), max(sum(b['requests'].values()), 1)
        measure(f'{step} bytes per request', a['bytes'] / ra, b['bytes'] / rb, (GROWS[0], BYTES_GROW[1] / ra),
                'bytes per request')
        for sql, (_, steps, most) in b['statements'].items():
            _, was, was_most = a['statements'].get(sql, (0, 0, 0))
            measure(f'{step} steps per request {digest(sql)}', was / ra, steps / rb, GROWS,
                    f'{sql[:300]}: steps per request')
            measure(f'{step} one run {digest(sql)}', was_most, most, GROWS, f'{sql[:300]}: most steps in one run')
    return found


def judged(found, known=None):
    """Failures: growth not known, or past what is known by a quarter;
    known growth gone (under BOUNDED), so KNOWN is kept true. Warnings:
    known growth still there."""
    known = KNOWN if known is None else known
    failed, warned = [], []
    for key, (grows, ratio, what) in found.items():
        if key in known:
            if ratio > known[key][0] * 1.25:
                failed.append(f'{key}: grew {ratio:.1f}x, past the {known[key][0]}x known: {what}')
            elif ratio < BOUNDED:
                failed.append(f'{key}: no longer grows ({what}); take it out of KNOWN in bench/store_growth.py')
            else:
                warned.append(f'{key}, known ({known[key][1]}): {what}')
        elif grows:
            failed.append(f'{key}: {what}')
    failed += [f'{key}: not measured; take it out of KNOWN in bench/store_growth.py' for key in known
               if key not in found]
    return failed, warned


def unlike(made, grown):
    """Where the generated N and the daemon-grown one differ as growth
    would, either way: the generator no longer makes what the daemon does."""
    return [f'generated N against grown N, {key[5:]}: {what}; fix bench/store_gen.py'
            for side, other in ((made, grown), (grown, made))
            for key, (grows, _, what) in growth('made', side, other).items() if grows]


def undeclared(results):
    ops = {op for steps in results.values() for step in steps.values() for op in step['requests']}
    return [f'the window asked for `{op}`, which DECLARED in bench/store_growth.py does not hold'
            for op in sorted(ops - set(DECLARED))]


def main():
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--counted', required=True, help='the agent test binary that holds counted::serve')
    p.add_argument('--agent', required=True, help='the agent binary, to grow the seed')
    p.add_argument('--sonny', required=True)
    p.add_argument('--k', type=int, default=4)
    p.add_argument('--axes', default='lead,agents,store')
    p.add_argument('--idle', type=int, default=IDLE)
    p.add_argument('--out', default='.local/growth')
    p.add_argument('--root', help='the projects\' folders, which stores name: made for this run and refused '
                   'if already there (a new temporary folder by default)')
    args = p.parse_args()
    args.sonny, args.counted = Path(args.sonny).resolve(), Path(args.counted).resolve()
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    # The stores, their seeds and each step's folder go in a folder of
    # this run's own, removed with its root once it ends.
    args.scratch = Path(tempfile.mkdtemp(prefix='run-', dir=out))
    root = store_gen.folder(args.root, 'store-growth-')
    stores = seeds = args.scratch
    sizes = {'N': {}, 'lead': {'lead': N['lead_turns'] * args.k}, 'agents': {'per': N['agents'] * args.k},
             'store': {'k': args.k}}
    results = {}
    axes = args.axes.split(',')
    for name in ['N', 'grown'] + axes:
        if name == 'grown':
            # N grown by the daemon alone, which the generated N must match.
            store = store_gen.make(args.agent, stores / 'grown.sqlite', root, projects=N['projects'],
                                   tasks=N['agents'] - 1, seed_turns=N['lead_turns'])
        else:
            given = {'lead': N['lead_turns'], 'per': N['agents'], 'k': 1, **sizes[name]}
            store = store_gen.make(args.agent, stores / f'{name}.sqlite', root, projects=N['projects'], seeds=seeds,
                                   **given)
        results[name] = run(args, store, root, name)
        print(f'{name}: ' + ', '.join(f'{s} {sum(v["requests"].values())} requests' for s, v in results[name].items()),
              file=sys.stderr)
    (out / 'counts.json').write_text(json.dumps(results, indent=1))
    shutil.rmtree(args.scratch)
    shutil.rmtree(root)
    found = {}
    for axis in axes:
        found.update(growth(axis, results['N'], results[axis]))
    failed, warned = judged(found, {key: v for key, v in KNOWN.items() if key.split()[0] in axes})
    failed = undeclared(results) + failed + unlike(results['N'], results['grown'])
    table = [f'## Store growth, N against {args.k} times N', '',
             '| Axis | Step | Requests | | Bytes sent | | SQLite steps | |',
             '| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |']
    for axis in axes:
        for step in results['N']:
            a, b = results['N'][step], results[axis][step]
            table.append(f'| {axis} | {step} | ' + ' | '.join(
                f'{x} | {y}' for x, y in ((sum(a['requests'].values()), sum(b['requests'].values())),
                                         (a['bytes'], b['bytes']),
                                         *[[sum(s[1] for s in side['statements'].values()) for side in (a, b)]])) + ' |')
    text = '\n'.join(table) + '\n'
    if warned:
        text += '\nKnown growth, still there:\n' + ''.join(f'- {line}\n' for line in warned)
    if failed:
        text += '\nGrowth found:\n' + ''.join(f'- {line}\n' for line in failed)
    print(text)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as summary:
            summary.write(text + '\n')
    for line in warned:
        print(f'::warning title=Store growth::{line[:900]}')
    for line in failed:
        print(f'::error title=Store growth::{line[:900]}')
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    main()
