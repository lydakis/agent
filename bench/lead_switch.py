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

The leads ask as a long-lived store's do: p1.lead, the first switched to
(`asks_new`, `asks_again`), holds --asks settled asks (answered, or
closed by the agent; George's 0.12.9 store had 1,705 on one lead and
3,068 over 73 agents) and --open open ones; 4 in 5 as many settled asks
again are spread over 72 agents of the other projects, and tasks holding
some are forked. The other rich leads have two open and one answered.
0.12.9 read every ask's relations, and each open one whole, before a
switch drew (#1676), which a seed without asks never showed. Then the laps
run again (`busy_…`) while --busy other windows sit on /sky, which reads
the asks of the whole store.

With --long SECONDS, a long session last: p0.lead and p1.lead work as busy
leads do (--work: rounds of streamed words and calls, each call's
arguments a patch's length) beside --long-others busy tasks, and the
window switches between them from Projects for that long, the store
dropped from the page cache before each Enter (--cold) as one too large
for memory is. `long_first` is the first lap's switches, `long_last`
those of the session's last fifth: 0.12.10 waited before its first frame
on a replay of the lead's newest two turns, which grew the whole session.

    python3 -m bench.lead_switch --build main=.local/target/release --sizes 50,5000,10000 --out .local/lead
"""
import argparse
import json
import os
import random
import shutil
import sqlite3
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.answers_in_line import ASK_TOOL, wait_all  # noqa: E402
from bench.asks_at_once import ask  # noqa: E402
from bench.ends import need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.ui_loads import (DOWN, ENTER, LEFT, UP, WORK, Fleet, bar, both, evict, has, lacks, quiet,  # noqa: E402
                            sky_counted, title)

# Of the feedback's store: for every ask settled on its heaviest lead, 4
# in 5 more over the others, 72 of them; tasks with asks forked after.
SPREAD, ASKERS, FORKS = .8, 72, 20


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


def asking(fleet, leads, open_):
    """The rich leads put questions with Sonny's `ask`, as the person
    leaves them: p1.lead `open_` open, the others two open and one
    answered."""
    for lead in leads:
        need(fleet.control.request('configure', bot=lead, declare=[ASK_TOOL]), 'configure')
        for k in range(open_ if lead == 'p1.lead' else 2):
            ask(fleet.control, lead, f'{lead} question {k}?')
        if lead != 'p1.lead':
            node, call, turn = ask(fleet.control, lead, f'{lead} answered?')
            answered = need(fleet.control.request(
                'submit', bot=lead, request_id=f'{lead}-answer', prompt=f'You asked (ask:{turn}/{call}): q\n\nNow',
                relates_to={'kind': 'answer', 'target': {'node': node, 'call_id': call}, 'body': {'words': 'Now'}}),
                'submit')['message']
            wait_all(fleet.control, [f'{lead}/{answered}'])


def settle(store, asks, leads):
    """Asks long settled, written as the daemon keeps them: an `opened`
    relation at the call's node and an answer, or every third a close, at
    the same node; `asks` on p1.lead, SPREAD as many over ASKERS others
    across the projects past the rich `leads`' (whose counts the bench
    reads), each on nodes of its own history. The tasks among them."""
    db = sqlite3.connect(store)
    lead = db.execute("SELECT id FROM bots WHERE name = 'p1.lead'").fetchone()[0]
    others = {}
    for bot, name in db.execute('SELECT id, name FROM bots WHERE head IS NOT NULL ORDER BY id'):
        project = int(name[1:name.index('.')])
        if project >= leads:
            others.setdefault(project, []).append((bot, name))
    # Two from each project in turn (its lead and a task, then two more),
    # so tasks ask, and are forked, at every size.
    askers = [bot for *_, bot in sorted((n // 2, project, n, bot) for project, bots in others.items()
                                         for n, bot in enumerate(bots))][:ASKERS]
    # None when every project has a rich lead (--leads as many as projects).
    owners = [lead] * asks + [askers[k % len(askers)][0] for k in range(int(asks * SPREAD) if askers else 0)]
    rng, now, rows, nodes = random.Random(9), int(time.time() * 1000), [], {}
    for k, bot in enumerate(owners):
        if bot not in nodes:
            nodes[bot] = [row[0] for row in db.execute(
                'WITH RECURSIVE up(id) AS (SELECT head FROM bots WHERE id = ? UNION ALL '
                'SELECT parent FROM nodes JOIN up ON nodes.id = up.id WHERE parent IS NOT NULL) SELECT id FROM up',
                (bot,))]
        node, call = rng.choice(nodes[bot]), f'old-{k}'
        rows.append((bot, 'opened', node, call, node, None, now))
        rows.append((bot, 'answer', node, call, node, '{"words":"Yes"}', now) if k % 3 else
                    (bot, 'closed', node, call, node, '{"outcome":"withdrawn","note":""}', now))
    db.executemany('INSERT INTO relations(bot_id,kind,node,call_id,at,body,written_ms) VALUES (?,?,?,?,?,?,?)',
                   rows)
    db.commit()
    db.close()
    return [name for _, name in askers if '.t' in name]


def seeded(agent, size, args):
    """The rich seed for `size`: the plain one, its first leads asking
    and given long conversations, asks settled over the store and forks
    of tasks holding some, kept under --seeds/rich."""
    rich = Path(args.seeds) / f'rich-{args.steps}-asks-{args.asks}-{args.open}'
    if not (rich / f'{size}.sqlite').exists():
        fleet = Fleet(agent, size, args.seeds, WORK / f'{size}')
        try:
            leads = [f'p{n}.lead' for n in range(min(args.leads, fleet.projects))]
            made = time.monotonic()
            asking(fleet, leads, args.open)
            enrich(fleet, leads, args.turns, args.sections, args.steps)
            print(f'{size}: {len(leads)} leads given {args.turns} turns in {time.monotonic() - made:.0f} s',
                  file=sys.stderr)
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            askers = settle(fleet.store, args.asks, len(leads))
            fleet.serve()
            for name in askers[:FORKS]:
                need(fleet.control.request('fork', source=name, bot=f'{name}f'), 'fork')
            fleet.control.request('shutdown', grace_ms=0)
            fleet.daemon.wait(120)
            # The forks may still be in the log beside the store.
            sqlite3.connect(fleet.store).execute('PRAGMA wal_checkpoint(TRUNCATE)').close()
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
    window, others, slow = None, [], None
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
            slow = SlowSocket(fleet.sock, sock, args.delay_ms / 1000)
        window = fleet.window(sock=sock)
        own = sum(1 for bot in held if bot.startswith('p0.'))
        window.expect(conversation=has(newest('p0.lead')), bar=bar(own)).wait(300)
        quiet([window.pid, fleet.daemon.pid])
        laps(window, fleet, held, probe, result, '', args)
        # The others, from the last projects (p0's own once there are no others).
        for k in range(args.busy):
            n = max(fleet.projects - 1 - k, 0)
            other = fleet.window(lead=f'p{n}.lead', project=n, sock=sock)
            others.append(other)
            words = newest(f'p{n}.lead') if n < args.leads else f'hello from p{n}.lead'
            other.expect(conversation=has(words)).wait(300)
            other.press(b'/sky\r', sky=both(sky_counted, lacks('Catching up'))).wait(300)
        if others:
            laps(window, fleet, held, probe, result, 'busy_', args)
        for other in others:
            other.close()
        others = []
        if args.long:
            long_session(window, fleet, held, probe, result, args)
    finally:
        for term in [window, *others]:
            if term:
                term.close()
        if slow is not None:
            slow.close()
        fleet.close()
    return result


def laps(window, fleet, held, probe, result, prefix, args):
    """--laps switches from Projects to a rich lead and back to p0, each
    step's times under its name, `prefix` before it."""
    # Projects takes Enter once its list is read.
    head = both(has('every project'), has(title(1)))
    leads = min(args.leads, fleet.projects) - 1
    for lap in range(args.laps):
        k = 1 + lap % leads
        kind = 'heavy_' if args.steps and k == leads else 'asks_' if k == 1 else 'lead_'
        for lead, keys, name in ((f'p{k}.lead', DOWN * k, kind + ('new' if lap < leads else 'again')),
                                 ('p0.lead', UP * k, 'lead_back')):
            window.press(LEFT, page=head).wait(120)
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
            result.setdefault(prefix + name, []).append(got)
            print(f'{result["build"]} {result["size"]} {prefix}{name} {lead}: {got}', file=sys.stderr)


def long_session(window, fleet, held, probe, result, args):
    """p0.lead and p1.lead busy with --work, and --long-others tasks
    beside them: switches between the two for --long seconds, each timed
    from Enter until Projects leaves the screen and the lead's status bar
    shows, and the CPU of the half second after (the fleet is never quiet)."""
    tasks = [f'p{n}.t{t}' for n in range(fleet.projects) for t in range(fleet.per - 1)
             if t % 3 and f'p{n}.t{t}' not in held][:args.long_others]
    for bot in ['p0.lead', 'p1.lead', *tasks]:
        need(fleet.control.request('submit', bot=bot, request_id=f'{bot}-long', prompt=args.work), 'submit')
    head = both(has('every project'), has(title(1)))
    began, at, switched = time.monotonic(), 0, 0
    while time.monotonic() - began < args.long:
        lap_at = time.monotonic() - began
        to = 1 - at
        lead = f'p{to}.lead'
        window.press(LEFT, page=head).wait(120)
        time.sleep(.3)
        os.write(window.fd, DOWN if to else UP)
        time.sleep(.4)
        if args.cold:
            evict(fleet.store)
            evict(str(fleet.store) + '-wal')
        cpu = (cpu_seconds(window.pid), cpu_seconds(fleet.daemon.pid))
        got = window.press(ENTER, left=lacks('every project'),
                           bar=has(f'/w/p{to} on ')).wait(120)
        time.sleep(.5)
        got['window_cpu_ms'] = round((cpu_seconds(window.pid) - cpu[0]) * 1000)
        got['daemon_cpu_ms'] = round((cpu_seconds(fleet.daemon.pid) - cpu[1]) * 1000)
        if args.probe:
            got['awaits'] = awaits(probe, window.pressed_at)
        names = ['long_first'] if switched < 2 else []
        switched += 1
        if lap_at >= args.long * .8:
            names.append('long_last')
        for name in names:
            result.setdefault(name, []).append(got)
        print(f'{result["build"]} {result["size"]} long {lap_at:.0f} s {lead}: {got}', file=sys.stderr)
        at = to
        time.sleep(args.long_gap)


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
        for name in (prefix + kind for prefix in ('', 'busy_')
                     for kind in ('asks_new', 'asks_again', 'lead_new', 'lead_again', 'heavy_new', 'heavy_again',
                                  'lead_back', 'long_first', 'long_last')):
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
    parser.add_argument('--asks', type=int, default=1705, help='asks settled on p1.lead (SPREAD as many over others)')
    parser.add_argument('--open', type=int, default=130, help='asks open on p1.lead')
    parser.add_argument('--busy', type=int, default=3, help='other windows on /sky for the busy_ laps')
    parser.add_argument('--delay-ms', type=float, default=0,
                        help='hold every reply to the window this long, as a busy daemon does')
    parser.add_argument('--probe', action='store_true', help='read each await from a build with the probe')
    parser.add_argument('--long', type=float, default=0,
                        help='seconds of a long session last: two busy leads switched between')
    parser.add_argument('--work', default='work:100000,300,1500', help='what the long session\'s agents work on')
    parser.add_argument('--long-others', type=int, default=4, help='busy tasks beside the long session\'s leads')
    parser.add_argument('--long-gap', type=float, default=2, help='seconds between the long session\'s switches')
    parser.add_argument('--cold', action='store_true', help='drop the store from the page cache before each long switch')
    parser.add_argument('--seeds', default='.local/ui-seeds')
    parser.add_argument('--out', default='.local/lead-switch')
    args = parser.parse_args()
    with project_workspace(Path(args.seeds), args.out, WORK):
        rounds(args)


def rounds(args):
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
