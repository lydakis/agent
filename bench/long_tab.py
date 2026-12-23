"""Typing on a long tab (George, 12-17: keys cost more on a window holding
thousands of messages, and an idle window burst on a ten-second beat).
One window on p0.lead of bench/ui_loads.py's fleet, whose conversation
holds TURNS turns (a message and a reply each, every fifth reply Markdown
with a table), in a real pseudo-terminal, on a daemon of its own, a
synthetic model and a scratch HOME holding AUTOMATIONS automations of the
window's project, one of them firing (its row written again) every few
seconds, as a busy machine's do. No scheduler is reached: the automations
are only their files.

  typing  key to character with the composer empty: each letter until the
          composer's line reads what was typed so far
  draft   the same, typed at the end of a DRAFT-line draft (pasted)
  width   the window made narrower, then wide again: from the resize to the
          window's last frame for it (the conversation laid again at the
          new width), each way
  idle    the window at rest for IDLE seconds: its CPU, and the seconds in
          which it spent over a fifth of a core

With each, the window's CPU: per key for typing, per resize for width.
Keys are typed while nothing else moves, so a key that waits behind the
window's own work (the beat) shows as a slow key.

A store is seeded once under --seeds and copied for every run. Builds
(--build NAME=DIR, DIR holding `agent` and `sonny`) alternate on the same
seed, their binaries copied fresh together each round.

    python3 -m bench.long_tab --build main=.local/main --build head=.local/head --rounds 3 --out .local/long
    python3 -m bench.long_tab --report .local/long
"""
import argparse
import fcntl
import json
import os
import re
import shutil
import signal
import statistics
import struct
import sys
import termios
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import need  # noqa: E402
from bench.events import nearest_rank  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.targets import sonny_homes, sonny_settings  # noqa: E402
from bench.ui_loads import (COLUMNS, ROWS, WORK, Fleet, Term, builds, composer_reads, evict,  # noqa: E402
                            has, input_latencies, quiet)

LETTERS = 'abcdefghijklmnopqrst'
# The draft's last line, which the typed letters follow.
END = 'END:'


def wait_all(control, handles):
    while handles:
        found = need(control.request('wait', handles=handles, timeout_ms=3_000), 'wait')
        handles = [h for h, r in found['results'].items() if r.get('pending')]


def seeded(agent, args, size):
    """The size's store with p0.lead's long conversation, seeded once."""
    long = Path(args.seeds) / f'long-{args.turns}'
    if not (long / f'{size}.sqlite').exists():
        fleet = Fleet(agent, size, args.seeds, WORK / f'{size}')
        try:
            made = time.monotonic()
            for n in range(args.turns):
                prompt = f'md:1 reply {n}' if n % 5 == 0 else f'note {n}: ' + 'the window keeps this. ' * 4
                sent = need(fleet.control.request('submit', bot='p0.lead', request_id=f'long-{n}', prompt=prompt),
                            'submit')
                wait_all(fleet.control, [f'p0.lead/{sent["message"]}'])
            print(f'seeded {args.turns} turns in {time.monotonic() - made:.0f} s', file=sys.stderr)
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            long.mkdir(parents=True, exist_ok=True)
            shutil.copy(fleet.store, long / f'{size}.sqlite')
        finally:
            fleet.close()
    return long


def automations(fleet, sonny, count):
    """COUNT automations of p0's agents, as their files are: a definition
    each and the row its last fire left, in each home a build may read
    them from. The scheduler never sees them."""
    places = [fleet.home / home / 'automations' for home in sonny_homes(sonny)]
    for place in places:
        (place / 'jobs').mkdir(parents=True)
    store_id = fleet.control.ready['store']['lineage']
    names = []
    for k in range(count):
        name, bot = f'check-{k}', ('p0.lead' if k % 4 == 0 else f'p0.t{k % (fleet.per - 1)}')
        program = [sonny, '--trigger-fire', '--name', name, '--generation', f'g{k}', '--bot', bot,
                   '--bot-id', str(k + 1), '--when', 'every 5m', '--store', str(fleet.store), '--socket',
                   str(fleet.sock), '--store-id', store_id, '--',
                   f'look at what changed, round {k}']
        job = {'program': program, 'environment': {}, 'calendar': [{'minute': m} for m in range(k % 5, 60, 5)]}
        for place in places:
            (place / 'jobs' / f'{name}.json').write_text(json.dumps(job) + '\n')
        names.append(name)
        fire(places, name, k, store_id)
    return places, names, store_id


def fire(places, name, k, store_id, ticks=1):
    """The row a fire of automation `name` leaves, in each of `places`,
    written as a fire writes it: beside, then renamed into place."""
    row = {'name': name, 'generation': f'g{k}', 'store_id': store_id, 'ticks': ticks, 'sent': ticks,
           'last': {'outcome': 'busy', 'fired_ms': int(time.time() * 1000)}}
    for place in places:
        beside = place / f'.{name}.json.tmp'
        beside.write_text(json.dumps(row) + '\n')
        os.replace(beside, place / f'{name}.json')


class Firing:
    """One automation fired every EVERY seconds while the run goes on."""

    def __init__(self, places, names, store_id, every):
        self.stop, self.fires = threading.Event(), 0

        def run():
            while not self.stop.wait(every):
                self.fires += 1
                k = self.fires % len(names)
                fire(places, names[k], k, store_id, ticks=self.fires + 1)
        if names and every:
            threading.Thread(target=run, daemon=True).start()


def type_keys(window, keys, typed_after=''):
    """Key to character for KEYS letters at the composer's end; the letters
    taken out again, untimed, after each run of twenty."""
    took = []
    cpu = cpu_seconds(window.pid)
    for k in range(keys):
        at = k % len(LETTERS)
        if at == 0 and k:
            os.write(window.fd, b'\x7f' * len(LETTERS))
            window.expect(back=shows(typed_after, '')).wait(10, need_all=False)
            time.sleep(.05)
        typed = LETTERS[:at + 1]
        watch = window.press(typed[-1].encode(), shown=shows(typed_after, typed))
        got = watch.wait(5, need_all=False)['shown']
        # A key that never showed counts as the five seconds waited.
        took.append(got if got is not None else 5000)
        time.sleep(.05)
    spent = cpu_seconds(window.pid) - cpu
    os.write(window.fd, b'\x7f' * (keys % len(LETTERS) or len(LETTERS)))
    return {**input_latencies(took), 'window_cpu_ms_per_key': round(spent * 1000 / keys, 2)}


def shows(after, typed):
    """The composer reads `typed` (after the draft's END, when there is a
    draft), and no more letters."""
    if not after:
        return composer_reads(typed)
    pattern = re.compile(re.escape(after + typed) + r'(?![a-t])')
    return lambda lines: any(pattern.search(line) for line in lines)


def resize(window, columns, rows=ROWS):
    """The terminal made COLUMNS wide: what it shows, then the program told."""
    with window.lock:
        window.screen.resize(rows, columns)
    fcntl.ioctl(window.fd, termios.TIOCSWINSZ, struct.pack('HHHH', rows, columns, 0, 0))
    os.kill(window.pid, signal.SIGWINCH)


def width(window, columns):
    """From a resize to the window's last frame for it, and its CPU."""
    cpu = cpu_seconds(window.pid)
    began = time.monotonic()
    resize(window, columns)
    drawn, last_at = window.drawn, began
    # The last frame is the last bytes before a second with none.
    while time.monotonic() - last_at < 1 and time.monotonic() - began < 60:
        time.sleep(.005)
        if window.drawn != drawn:
            drawn, last_at = window.drawn, time.monotonic()
    return {'settled_ms': round((last_at - began) * 1000, 1),
            'window_cpu_ms': round((cpu_seconds(window.pid) - cpu) * 1000, 1)}


def idle(window, seconds):
    """The window at rest: its CPU, and the seconds over a fifth of a core."""
    samples, last = [], cpu_seconds(window.pid)
    began = time.monotonic()
    for _ in range(int(seconds)):
        time.sleep(1)
        now = cpu_seconds(window.pid)
        samples.append(now - last)
        last = now
    spent = time.monotonic() - began
    return {'window_cpu_pct': round(sum(samples) / spent * 100, 2),
            'busiest_s_pct': round(max(samples) * 100, 1),
            'seconds_over_20pct': sum(s > .2 for s in samples)}


def opened(fleet):
    """A window on p0.lead whose own error lines (it finds no scheduler
    for the automations as it starts) go to a file, not over its screen."""
    argv = [fleet.sonny, '--store', str(fleet.store), '--socket', str(fleet.sock), '--agent', 'p0.lead',
            '--no-sound', '--no-layout']
    shell = ['/bin/sh', '-c', f'exec "$@" 2>>{fleet.work}/window.err', 'sh', *argv]
    return Term(shell, fleet.env, str(fleet.folders[0]))


def run(build, args, size, long):
    work = WORK / f'{size}'
    fleet = Fleet(build['agent'], size, long, work)
    fleet.sonny = build['sonny']
    # Nothing in this HOME reaches for a scheduler.
    sonny_settings(fleet.home, 'away_minutes = 0\nstart_at_boot = false\nauto_update = false\n', build['sonny'])
    (fleet.work / 'run').mkdir(mode=0o700)
    fleet.env['XDG_RUNTIME_DIR'] = str(fleet.work / 'run')
    places, names, store_id = automations(fleet, build['sonny'], args.automations)
    firing = Firing(places, names, store_id, args.fire_every)
    result = {'build': build['name'], 'size': size}
    window = None
    try:
        window = opened(fleet)
        window.expect(composer=has('Message'), own=has(f'reply {(args.turns - 1) // 5 * 5}')).wait(300)
        quiet([window.pid, fleet.daemon.pid])
        time.sleep(1)
        result['typing'] = type_keys(window, args.keys)
        quiet([window.pid])
        # A long draft, pasted, its last line END:
        draft = '\n'.join(f'line {k} of the draft, long enough to wrap twice in a narrow window: '
                          + 'words ' * 12 for k in range(args.draft - 1)) + f'\n{END}'
        os.write(window.fd, b'\x1b[200~' + draft.encode() + b'\x1b[201~')
        window.expect(end=shows(END, '')).wait(60)
        quiet([window.pid])
        result['draft'] = type_keys(window, args.keys, typed_after=END)
        # ctrl+c: the draft discarded.
        watch = window.press(b'\x03', empty=composer_reads(''))
        watch.wait(30)
        quiet([window.pid])
        result['width'] = []
        for _ in range(args.repeat):
            for columns in (COLUMNS * 2 // 3, COLUMNS):
                result['width'].append(width(window, columns))
                quiet([window.pid])
        result['idle'] = idle(window, args.idle)
    finally:
        firing.stop.set()
        if window:
            window.close()
        fleet.close()
    return result


def report(out):
    """Each measure's median over rounds (p95 when there are many), per
    build and size."""
    rows = {}
    for file in sorted(Path(out).glob('round-*.json')):
        got = json.loads(file.read_text())
        key = (got['size'], got['build'])
        for part in ('typing', 'draft', 'width', 'idle'):
            entries = got.get(part) or []
            for entry in entries if isinstance(entries, list) else [entries]:
                for measure, value in entry.items():
                    rows.setdefault((part, measure), {}).setdefault(key, []).append(value)
    keys = sorted({k for found in rows.values() for k in found})
    lines = ['| what | ' + ' | '.join(f'{size:,} {build}' for size, build in keys) + ' |',
             '|---|' + '---|' * len(keys)]
    for (part, measure), found in rows.items():
        cells = []
        for key in keys:
            values = sorted(found.get(key, []))
            if not values:
                cells.append('')
            elif len(values) == 1:
                cells.append(f'{values[0]:g}')
            else:
                cells.append(f'{statistics.median(values):g} (p95 {nearest_rank(values, 95):g})')
        lines.append(f'| {part} {measure} | ' + ' | '.join(cells) + ' |')
    table = '\n'.join(lines)
    (Path(out) / 'summary.md').write_text(table + '\n')
    return table


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--build', action='append', default=[], help='NAME=DIR holding agent and sonny')
    parser.add_argument('--sizes', default='50')
    parser.add_argument('--rounds', type=int, default=1)
    parser.add_argument('--turns', type=int, default=2500, help="p0.lead's turns, two messages each")
    parser.add_argument('--draft', type=int, default=200, help="the draft's lines")
    parser.add_argument('--keys', type=int, default=400)
    parser.add_argument('--repeat', type=int, default=3, help='resizes each way')
    parser.add_argument('--automations', type=int, default=1000)
    parser.add_argument('--fire-every', type=float, default=3, help='seconds between fires; 0 for none')
    parser.add_argument('--idle', type=float, default=60)
    parser.add_argument('--seeds', default='.local/ui-seeds')
    parser.add_argument('--report', help='only print the summary of the rounds under this folder')
    parser.add_argument('--out', default='.local/long-tab')
    args = parser.parse_args()
    if args.report:
        print(report(args.report))
        return
    if not args.build:
        parser.error('--build NAME=DIR, at least one')
    with project_workspace(Path(args.seeds), args.out, WORK):
        out = Path(args.out)
        out.mkdir(parents=True, exist_ok=True)
        found = builds(args.build, out)
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
        for size in (int(s) for s in args.sizes.split(',')):
            long = seeded(found[0]['agent'], args, size)
            for round_ in range(args.rounds):
                for build in (found if round_ % 2 == 0 else found[::-1]):
                    for binary in (build['agent'], build['sonny']):
                        evict(binary)
                    got = run(build, args, size, long)
                    (out / f'round-{size}-{build["name"]}-{round_}.json').write_text(json.dumps(got, indent=1))
        print(report(out))


if __name__ == '__main__':
    main()
