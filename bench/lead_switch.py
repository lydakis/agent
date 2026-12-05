"""Switching leads from Projects when the leads have real conversations
(George, 11-29: "switching between leads in the project view takes two
seconds"): bench/ui_loads.py's fleet at 50, 5,000 and 10,000 agents, with
the first leads given long conversations as a lead's are: turns of shell
calls and Markdown replies (headings, lists, code, tables).

From Enter on a lead in Projects, each moment stamped as its bytes arrive:

  left          Projects is off the screen (the opening, or the window)
  sign          `reading…` showed (None: it never did)
  conversation  the lead's newest reply shows
  bar           its status bar under the composer is filled

to a lead the window has not shown yet (`lead_new`), again
(`lead_again`), and back to p0 (`lead_back`); with --steps, the last rich
lead's turn before its last calls the shell that many times, so its newest
two turns hold thousands of events (`heavy_new`, `heavy_again`). With
--delay-ms every reply to the window waits that long, as behind a busy
daemon, so what the window reads one after another shows; with --probe a
build that stamps its awaits (SONNY_PROBE) gives each one's time. Several
builds alternate on the same seed, as ui_loads.

    python3 -m bench.lead_switch --build main=target/release --sizes 50,5000,10000 --out .local/lead
"""
import argparse
import json
import os
import shutil
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.ui_loads import DOWN, ENTER, LEFT, UP, WORK, Fleet, bar, evict, has, lacks, quiet, title  # noqa: E402


def step(window, daemon, keys, needed, limit=600, **tests):
    """Press keys; the ms to each test, waiting only on `needed` (a test
    that never held, as a sign on a fast switch, is None), and the CPU both
    spent until quiet."""
    cpu = (cpu_seconds(window.pid), cpu_seconds(daemon.pid))
    window.pressed_at = time.time()
    watch = window.press(keys, **tests)
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline and not all(name in watch.seen for name in needed):
        time.sleep(.01)
    with window.stamp_lock:
        window.watches.remove(watch)
    times = {name: round((watch.seen[name] - watch.began) * 1000, 1) if name in watch.seen else None
             for name in tests}
    quiet([window.pid, daemon.pid])
    times['window_cpu_ms'] = round((cpu_seconds(window.pid) - cpu[0]) * 1000)
    times['daemon_cpu_ms'] = round((cpu_seconds(daemon.pid) - cpu[1]) * 1000)
    return times


def newest(lead):
    return f'newest reply of {lead}'


def enrich(fleet, leads, turns, sections, steps=0):
    """Give `leads` long conversations: each turn a shell call, then a
    Markdown reply; the last reply ends with the lead's newest words. With
    `steps`, the last lead's turn before its last calls the shell that many
    times, so its newest two turns hold thousands of events."""
    for turn in range(turns):
        handles = []
        for lead in leads:
            last = newest(lead) if turn == turns - 1 else f'turn {turn} of {lead}'
            prompt = f'shell:echo {turn}' if turn % 2 else f'md:{sections} {last}'
            if turn == turns - 2 and steps and lead == leads[-1]:
                prompt = f'steps:{steps}'
            if turn == turns - 1:
                prompt = f'md:{sections} {last}'
            sent = need(fleet.control.request('submit', bot=lead, request_id=f'{lead}-rich-{turn}',
                                              prompt=prompt), 'submit')
            handles.append(f'{lead}/{sent["message"]}')
        while handles:
            found = need(fleet.control.request('wait', handles=handles, timeout_ms=3_000), 'wait')
            handles = [h for h, r in found['results'].items() if r.get('pending')]


def seeded(agent, size, args):
    """The rich seed for `size`: the plain one, its first leads given
    long conversations, kept under --seeds/rich."""
    rich = Path(args.seeds) / f'rich-{args.steps}'
    if not (rich / f'{size}.sqlite').exists():
        fleet = Fleet(agent, size, args.seeds, WORK / f'seed-{size}')
        try:
            leads = [f'p{n}.lead' for n in range(min(args.leads, fleet.projects))]
            made = time.monotonic()
            enrich(fleet, leads, args.turns, args.sections, args.steps)
            print(f'{size}: {len(leads)} leads given {args.turns} turns in {time.monotonic() - made:.0f} s',
                  file=sys.stderr)
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            rich.mkdir(parents=True, exist_ok=True)
            shutil.copy(fleet.store, rich / f'{size}.sqlite')
        finally:
            fleet.close()
    return rich


def run(build, size, args):
    rich = seeded(build['agent'], size, args)
    fleet = Fleet(build['agent'], size, rich, WORK / f'{size}')
    fleet.sonny = build['sonny']
    for path in (build['agent'], build['sonny']):
        evict(path)
    result = {'build': build['name'], 'size': size}
    window = None
    try:
        held = fleet.hold(args.own, args.spread)
        probe = WORK / f'probe-{size}-{build["name"]}.txt'
        probe.unlink(missing_ok=True)
        if args.probe:
            fleet.env['SONNY_PROBE'] = str(probe)
        sock = None
        if args.delay_ms:
            # Every reply held as a busy daemon holds it: what grows with
            # the reads one after another between the key and the window.
            from bench.slow_socket import SlowSocket
            sock = WORK / f'slow-{size}.sock'
            sock.unlink(missing_ok=True)
            SlowSocket(fleet.sock, sock, args.delay_ms / 1000)
        window = fleet.window(sock=sock)
        own = sum(1 for bot in held if bot.startswith('p0.'))
        window.expect(conversation=has(newest('p0.lead')), bar=bar(own)).wait(300)
        quiet([window.pid, fleet.daemon.pid])
        head = has('every project')
        leads = min(args.leads, fleet.projects) - 1
        for lap in range(args.laps):
            k = 1 + lap % leads
            heavy = 'heavy_' if args.steps and k == leads else 'lead_'
            for lead, keys, name in ((f'p{k}.lead', DOWN * k, heavy + ('new' if lap < leads else 'again')),
                                     ('p0.lead', UP * k, 'lead_back')):
                # The page and the rows the pick moves over: a key before
                # Projects has read its rows moves nothing, and Enter then
                # stays on the lead it opened from.
                window.press(LEFT, page=head, rows=has(title(max(k, 1)))).wait(120)
                time.sleep(.3)
                for _ in range(k):
                    os.write(window.fd, keys[:len(DOWN)])
                    time.sleep(.1)
                time.sleep(.3)
                own_here = sum(1 for bot in held if bot.startswith(lead.split('.')[0] + '.'))
                got = step(window, fleet.daemon, ENTER, ('conversation', 'bar'), left=lacks('every project'),
                           sign=has('reading…'), conversation=has(newest(lead)), bar=bar(own_here))
                if args.probe:
                    got['awaits'] = awaits(probe, window.pressed_at)
                result.setdefault(name, []).append(got)
                print(f'{build["name"]} {size} {name} {lead}: {got}', file=sys.stderr)
    finally:
        if window:
            window.close()
        fleet.close()
    return result


def awaits(probe, pressed=None):
    """The ms each await took between the switch key and the next
    window's first frame, from the last switch in the window's probe file
    (a build with the probe, run with SONNY_PROBE)."""
    try:
        lines = [line.split(' ', 1) for line in probe.read_text().splitlines()]
    except OSError:
        return {}
    starts = [n for n, (_, label) in enumerate(lines) if label == 'switch_set']
    if not starts:
        return {}
    lines = lines[starts[-1]:]
    got, before = {}, float(lines[0][0])
    if pressed:
        got['key'] = round((before - pressed) * 1000, 1)
    for at, label in lines[1:]:
        got[label] = round((float(at) - before) * 1000, 1)
        before = float(at)
        if label == 'first_frame':
            break
    return got


def summary(results, out):
    rows = {}
    for result in results:
        for name in ('lead_new', 'lead_again', 'heavy_new', 'heavy_again', 'lead_back'):
            for got in result.get(name, []):
                for metric, value in got.items():
                    if isinstance(value, dict):
                        for label, ms in value.items():
                            rows.setdefault((result['size'], name, 'await ' + label), {}).setdefault(
                                result['build'], []).append(ms)
                        continue
                    rows.setdefault((result['size'], name, metric), {}).setdefault(result['build'], []).append(value)
    builds = list(dict.fromkeys(r['build'] for r in results))
    lines = ['| size | step | metric | ' + ' | '.join(builds) + ' |', '|' + ' --- |' * (3 + len(builds))]
    for (size, name, metric), by in sorted(rows.items()):
        cells = []
        for build in builds:
            values = by.get(build, [])
            got = [v for v in values if v is not None]
            if not values:
                cells.append('')
            elif not got:
                cells.append(f'never ({len(values)})')
            else:
                cell = f'{statistics.median(got):.1f}'
                if len(got) != len(values):
                    cell += f' ({len(got)}/{len(values)})'
                cells.append(cell)
        lines.append(f'| {size} | {name} | {metric} | ' + ' | '.join(cells) + ' |')
    text = '\n'.join(lines)
    (out / 'summary.md').write_text(text + '\n')
    print(text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--build', action='append', required=True, help='NAME=DIR holding agent and sonny')
    parser.add_argument('--sizes', default='50,5000,10000')
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--laps', type=int, default=6)
    parser.add_argument('--leads', type=int, default=4, help='leads given long conversations')
    parser.add_argument('--turns', type=int, default=60)
    parser.add_argument('--sections', type=int, default=3)
    parser.add_argument('--own', type=int, default=3)
    parser.add_argument('--spread', type=int, default=27)
    parser.add_argument('--steps', type=int, default=0,
                        help='shell calls in the last rich lead\'s turn before its last (heavy_new)')
    parser.add_argument('--delay-ms', type=float, default=0,
                        help='hold every reply to the window this long, as a busy daemon does')
    parser.add_argument('--probe', action='store_true', help='read each await from a build with the probe')
    parser.add_argument('--seeds', default='.local/ui-seeds')
    parser.add_argument('--out', default='.local/lead-switch')
    args = parser.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    builds = []
    for given in args.build:
        name, _, folder = given.partition('=')
        copy = WORK / 'builds' / name
        copy.mkdir(parents=True, exist_ok=True)
        for program in ('agent', 'sonny'):
            shutil.copy(Path(folder) / program, copy / program)
        builds.append({'name': name, 'agent': str(copy / 'agent'), 'sonny': str(copy / 'sonny')})
    results = []
    for size in (int(s) for s in args.sizes.split(',')):
        for round_ in range(args.rounds):
            order = builds if round_ % 2 == 0 else builds[::-1]
            for build in order:
                result = run(build, size, args)
                results.append(result)
                (out / f'{size}-{build["name"]}-{round_}.json').write_text(json.dumps(result, indent=1))
    summary(results, out)


if __name__ == '__main__':
    main()
