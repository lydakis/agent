"""Fixed historical ask-switch control. No release decision or large-store generator."""
import hashlib
import json
import math
import os
import shutil
import sqlite3
import statistics
import sys
import tempfile
import time
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path

from .ends import need
from .lead_switch import asking, enrich, newest, settle
from .lookout_scale import cpu_seconds, rss_mib
from .pty_frames import Window, clock
from .ui_loads import DOWN, ENTER, LEFT, UP, Fleet, bar, quiet, sky_counted, title

BUILDS = {
    'good': 'bdf6c19a88b4f8fa3dbd78e49f21156ab683bd63',
    'bad': '2ef6c5b90ebef10e55a0296f29a1fb2c17fbd771',
    'fixed': '6850d93b7d9ae683e580341fec982329fc46da55',
}
ROUNDS = [list(BUILDS), list(reversed(BUILDS))]
LEADS = [f'p{n}.lead' for n in range(4)]


def witness(n):
    return f'RECEIPT{n}FINISHED'


def destination(n):
    """The assistant's last line on the left, not the picker, a prompt or the margin."""
    def painted(frame):
        body = [line for line in frame.lines if 'RECEIPT' in line]
        return (len(body) == 1 and body[0].find(witness(n)) in range(75)
                and body[0].split('│', 1)[0].strip() == witness(n)
                and body[0].count('RECEIPT') == 1
                and not any('every project' in line for line in frame.lines))
    return painted


def project(n):
    def picked(frame):
        picks = [p for p in range(5) if any(title(p) in row for row in frame.reversed)]
        return picks == [n] and any('every project' in row for row in frame.lines)
    return picked


def entering(n):
    paint = destination(n)

    def confirmed(frame):
        if paint(frame):
            return True
        if any('RECEIPT' in row for row in frame.lines):
            raise ValueError('wrong, partial or stale destination')
        return False
    return confirmed


def plan():
    for round_, builds in enumerate(ROUNDS):
        for build in builds:
            for phase in ('plain', 'busy'):
                for lap in range(6):
                    n = lap % 3 + 1
                    for src, dst in ((0, n), (n, 0)):
                        yield round_, build, phase, lap, src, dst


def expected():
    return ['/'.join(map(str, step)) for step in plan()]


def summary(rows):
    if [row['id'] for row in rows] != expected():
        raise ValueError('missing, extra, reordered or misattributed switch')
    groups = {}
    for (_, build, phase, lap, _, dst), row in zip(plan(), rows, strict=True):
        ms = row['reply']['ms']
        if not isinstance(ms, (int, float)) or not math.isfinite(ms) or ms <= 0:
            raise ValueError('invalid reply time')
        if dst == 1:
            label = ('busy_' if phase == 'busy' else '') + ('asks_new' if lap == 0 else 'asks_again')
            groups.setdefault((build, label), []).append(ms)
    return [dict(build=build, label=label, samples_ms=times, median_ms=statistics.median(times))
            for (build, label), times in groups.items()]


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def stop(fleet):
    need(fleet.control.request('shutdown', grace_ms=0), 'shutdown')
    if fleet.daemon.wait(60):
        raise RuntimeError('daemon shutdown failed')
    fleet.control.close()


class PrivateFleet(Fleet):
    def serve(self):
        # Before the first process, including seed creation. Historical
        # Sonny finds systemctl by absolute path, then checks the runtime
        # directory for a user manager. Never let it default to /run/user.
        if sys.platform != 'linux' or self.url != f'http://127.0.0.1:{self.server.server_port}/v1':
            raise ValueError('requires the Linux loopback fixture')
        runtime, tools = self.work / 'runtime', self.work / 'tools'
        if not runtime.exists():
            runtime.mkdir(mode=0o700)
            tools.mkdir(mode=0o700)
            for program in ('sh', 'bash', 'git', 'env', 'echo', 'ps'):
                (tools / program).symlink_to('/usr/bin/' + program)
            with (self.home / '.agent/config.toml').open('a') as settings:
                settings.write('auto_update = false\n')
        self.env = dict(HOME=str(self.home), PATH=str(tools), XDG_RUNTIME_DIR=str(runtime),
                        TERM='xterm-256color', LANG='en_US.UTF-8', GIT_CONFIG_NOSYSTEM='1')
        super().serve()


@contextmanager
def isolated(root, agent, seeds, name):
    # Seeds embed this exact absolute path. Recreate it inside one private
    # temporary directory. No glob, process-name matching or shared seed.
    work = root / 'run'
    fleet = PrivateFleet(agent, 50, seeds, work)
    try:
        yield fleet
    finally:
        fleet.server.release.set()
        try:
            if fleet.daemon.poll() is None:
                stop(fleet)
        finally:
            if fleet.daemon.poll() is None:
                fleet.daemon.kill()
                fleet.daemon.wait()
            fleet.server.shutdown()
            fleet.server.server_close()
        work.rename(root / name)


def check_reply(control, n):
    bot = LEADS[n]
    nodes = need(control.request('history_nodes', bot=bot, limit=4), 'history_nodes')['nodes']
    ids = [entry['node'] for entry in nodes]
    items = need(control.request('history_items', bot=bot, nodes=ids), 'history_items')['items']
    by_id = {entry['node']: entry['item'] for entry in items}
    last = by_id.pop(ids[0])
    if (last.get('role') != 'assistant' or not last['content'][-1]['text'].endswith(witness(n))
            or 'RECEIPT' in json.dumps(by_id) or newest(bot) not in json.dumps(by_id)):
        raise ValueError(f'wrong assistant-only witness on {bot}')
    return ids[0]


def seed(root, agent, rich):
    with isolated(root, agent, root / 'plain', 'seed') as fleet:
        fleet.server.receipts = {newest(bot): witness(n) for n, bot in enumerate(LEADS)}
        asking(fleet, LEADS, 130)
        enrich(fleet, LEADS, 60, 3)
        markers = [check_reply(fleet.control, n) for n in range(4)]
        stop(fleet)
        askers = settle(fleet.store, 1705, len(LEADS))
        fleet.serve()
        for bot in askers:
            need(fleet.control.request('fork', source=bot, bot=bot + 'f'), 'fork')
        stop(fleet)
        with closing(sqlite3.connect(fleet.store)) as db:
            if db.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchone()[0]:
                raise RuntimeError('incomplete checkpoint')
            stored = db.execute('SELECT count(*) FROM bots').fetchone()[0]
            rows = db.execute("""SELECT sum(r.kind='opened'), sum(r.kind IN ('answer','closed'))
                FROM relations r JOIN bots b ON b.id=r.bot_id WHERE b.name='p1.lead'
                GROUP BY r.node,r.call_id""").fetchall()
        if (len(askers), stored, rows.count((1, 1)), rows.count((1, 0)), len(rows)) != (9, 59, 1705, 130, 1835):
            raise ValueError('wrong fork, stored, settled or open counts')
        rich.mkdir()
        saved = rich / '50.sqlite'
        shutil.copyfile(fleet.store, saved)
        return dict(sha256=digest(saved), stored=stored, forks=len(askers), settled=1705, open=130,
                    assistant_nodes=markers, bytes=saved.stat().st_size)


def transition(window, fleet, src, dst):
    opened = window.press(LEFT, project(src))
    time.sleep(.3)  # preserve historical picker pacing, not a readiness assertion
    moves = []
    direction = 1 if dst > src else -1
    for n in range(src + direction, dst + direction, direction):
        moves.append(window.press(DOWN if direction == 1 else UP, project(n)))
        time.sleep(.1)
    time.sleep(.3)
    if not project(dst)(window.current()):
        raise ValueError('wrong selected destination')
    pids = [window.pid, fleet.daemon.pid]
    cpu = [cpu_seconds(p) for p in pids]
    paint = destination(dst)
    reply = window.press(ENTER, entering(dst))
    counts = bar(sum(bot.startswith(f'p{dst}.') for bot in fleet.held))
    window.wait_for(lambda f: paint(f) and counts(f.lines), after=reply['frame'] - 1)
    quiet(pids)
    if not paint(window.current()):
        raise ValueError('destination did not persist')
    return dict(projects=opened, arrows=moves, reply=reply,
                window_daemon_cpu_ms=[round((cpu_seconds(p) - initial) * 1000, 2)
                                      for p, initial in zip(pids, cpu)],
                window_daemon_rss_mib=[rss_mib(p) for p in pids])


def trial(root, build, rich, round_, name, emit):
    with isolated(root, build / 'agent', rich, f'{name}-{round_}') as fleet, ExitStack() as stack:
        fleet.sonny = build / 'sonny'
        fleet.server.arrivals = []
        held = fleet.hold(3, 27)
        deadline = time.monotonic() + 30
        while sum(user == 'hold: work' for _, _, user in fleet.server.arrivals) < len(held):
            if time.monotonic() >= deadline:
                raise ValueError('not all synthetic tasks reached the model')
            time.sleep(.02)
        if len(held) != 27:
            raise ValueError('wrong number of held tasks')

        def open_window(n):
            term = Window(fleet, n)
            stack.callback(term.close)
            term.wait_for(destination(n) if n < 4 else lambda f: any('hello from p4.lead' in r for r in f.lines))
            return term

        window = open_window(0)
        window.wait_for(lambda f: destination(0)(f) and bar(3)(f.lines))
        quiet([window.pid, fleet.daemon.pid])
        skies = []
        ready = lambda frame: sky_counted(frame.lines) and not any('Catching up' in r for r in frame.lines)
        for step in plan():
            r, arm, phase, lap, src, dst = step
            if (r, arm) != (round_, name):
                continue
            if phase == 'busy' and not skies:
                for n in (4, 3, 2):
                    other = open_window(n)
                    other.press(b'/sky\r', ready)
                    skies.append(other)
            if not destination(src)(window.current()):
                raise ValueError('wrong source lead')
            timing = transition(window, fleet, src, dst)
            if any(not ready(s.current()) for s in skies):
                raise ValueError('a Sky window left')
            emit(dict(id='/'.join(map(str, step)), held=len(held), sky=len(skies), **timing))
        if any(not need(fleet.control.request('inspect', bot=bot), 'inspect')['running_turn'] for bot in held):
            raise ValueError('a held task ended during the run')


def main(bins, out):
    out.mkdir()
    builds = {}
    for name, sha in BUILDS.items():
        folder = bins / name
        if (folder / 'sha').read_text().strip() != sha:
            raise ValueError(f'wrong revision for {name}')
        builds[name] = dict(revision=sha, **{p: digest(folder / p) for p in ('agent', 'sonny')})
    log = out / 'ordered.jsonl'
    with tempfile.TemporaryDirectory(prefix='pty-replay-', dir='/tmp') as owned, log.open('x') as stream:
        rows = []

        def emit(row):
            print(json.dumps(row), file=stream, flush=True)
            rows.append(row)

        root = Path(owned)
        rich = root / 'rich'
        fixture = seed(root, bins / 'good' / 'agent', rich)
        info = dict(builds=builds, fixture=fixture, harness=os.environ['HARNESS_COMMIT'],
                    run=os.environ['GITHUB_RUN_ID'], attempt=os.environ['GITHUB_RUN_ATTEMPT'],
                    monotonic_start_ns=clock(), order=ROUNDS, columns=150, lines=40,
                    step='Enter in Projects to end of synchronized destination update',
                    cache='fresh process and store copy, OS cache uncontrolled')
        (out / 'manifest.json').write_text(json.dumps(info, indent=2))
        for r, order in enumerate(ROUNDS):
            for name in order:
                if digest(rich / '50.sqlite') != fixture['sha256']:
                    raise ValueError('seed changed')
                print(f'round {r}: {name}', flush=True)
                trial(root, bins / name, rich, r, name, emit)
        verdict = summary(rows)
        for entry in verdict:
            print(entry)
            if entry['median_ms'] > 150:
                print(f"::warning::{entry['build']} {entry['label']} median above provisional 150 ms")
        (out / 'complete.json').write_text(json.dumps(dict(rows=len(rows), sha256=digest(log),
                                                           medians=verdict), indent=2))


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]))
