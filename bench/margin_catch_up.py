"""Opening a lead no window has shown for days (Dec 7 feedback item 8):
bench/ui_loads.py's fleet at 50, 5,000 and 10,000 agents, with p1.lead shown
once, then given `--gap` history items (turns of `fan:N` shell calls, 200
a round) before the window opens it again. A window keeps where it last brought the
lead's margin up to; opening the lead again brings it up from there.

From the window's start, each moment stamped as its bytes arrive:

  conversation  the lead's newest reply shows
  older         the reply before the newest turn of calls shows, read as
                an older page: PageUp is pressed from `conversation` on,
                so this is how long the older page took once asked
  settled       the window and the daemon went quiet: the margin is
                brought up (half a second under 30 ms of CPU, less that
                half second)
  margin        (`notes`) the note as the gap last changed it, past the
                page drawn, shows in the margin
  answer_first_ms  after the opens, a turn of one `margin` call, the
                tool host answering it from the margin as the first visit
                left it
  answer_ms     the median of `--answers` such turns after it

`quiet` has nothing change the margin in the gap; in `notes` the lead put
a note up before it, changes it after each 4,000 calls but the last, and puts another
up before the newest reply. Every open starts from the margin as the
first visit left it, after one unmeasured open that starts this build's
companions (whose first-open time is kept as `first_open_s`). Several
builds alternate on the same seed.

    python3 -m bench.margin_catch_up --build main=DIR --build head=DIR --sizes 50,5000,10000 --gap 27000
"""
import argparse
import json
import os
import shutil
import sqlite3
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.ui_loads import WORK, Fleet, has, quiet  # noqa: E402
from bench.targets import sonny_file, sonny_files, sonny_settings  # noqa: E402

PAGE_UP = b'\x1b[5~'
LEAD = 'p1.lead'
NEWEST, OLDER = 'newest reply after the gap', 'older reply before the last calls'
NOTE = 'newest note after the gap'
SETS = ['sonny', 'sonny.exec', 'sonny.acts', 'sonny.agent', 'sonny.tasks', 'sonny.lead']


def turn(fleet, request_id, prompt, origin=None):
    asked = {'bot': LEAD, 'request_id': request_id, 'prompt': prompt}
    if origin:
        asked['origin'] = origin
    sent = need(fleet.control.request('submit', **asked), 'submit')
    handle = f'{LEAD}/{sent["message"]}'
    while need(fleet.control.request('wait', handles=[handle], timeout_ms=3_000), 'wait')['results'][handle].get('pending'):
        pass


def beside(fleet):
    """A conversation narrow enough for the margin to show beside it in
    the harness's 150 columns."""
    sonny_settings(fleet.home, 'text_width = 80\n', fleet.sonny)


def changes(gap):
    """How many times `notes` changes its plan note in a gap of `gap`."""
    return -(-max(1, (gap - 600) // 2) // 4000) - 1


def seeded(agent, size, args, case):
    """The seed for `size` and `case`: the store, and the window's HOME
    with the margin as the first visit left it, under --seeds."""
    kept = Path(args.seeds) / f'{case}-{args.gap}-{size}'
    if (kept / 'state.sqlite').exists():
        return kept
    # The store where the runs open it: a window keeps its margin by the
    # store's path, so the first visit's is theirs.
    fleet = Fleet(agent, size, args.seeds, WORK / f'{size}')
    beside(fleet)
    fleet.sonny = args.seed_sonny
    try:
        turn(fleet, 'first', 'md:1 first visit')
        # Its window starts Sonny's tool host, which declares Sonny's tools
        # and answers its margin; the lead follows them as Sonny's leads do.
        window = fleet.window(LEAD, 1)
        window.expect(conversation=has('first visit')).wait(300)
        deadline = time.monotonic() + 60
        while 'sonny.agent' not in json.dumps(need(fleet.control.request('sets'), 'sets')):
            if time.monotonic() > deadline:
                raise RuntimeError("Sonny's tool sets were never declared")
            time.sleep(.2)
        need(fleet.control.request('configure', bot=LEAD, sets=SETS), 'configure')
        if case == 'notes':
            turn(fleet, 'note-0', 'margin:plan first plan')
            window.expect(margin=has('first plan')).wait(60)
            nodes = need(fleet.control.request('history_nodes', bot=LEAD, limit=4), 'history_nodes')
            read = need(fleet.control.request('history_items', bot=LEAD,
                                              nodes=[n['node'] for n in nodes['nodes']]), 'history_items')
            if 'In the margin' not in json.dumps(read):
                raise RuntimeError(f'the margin call was not answered: {read}')
        time.sleep(1)
        window.close()
        made, n, calls = time.monotonic(), 0, max(1, (args.gap - 600) // 2)
        while calls > 0:
            run = min(calls, 4000)
            turn(fleet, f'gap-{n}', f'fan:{run}')
            # The last change has the last turn of calls after it, more
            # than a page.
            if case == 'notes' and calls > run:
                turn(fleet, f'note-{n + 1}', f'margin:plan plan after {n + 1} turns')
            calls, n = calls - run, n + 1
        turn(fleet, 'older', f'md:1 {OLDER}')
        turn(fleet, 'last-calls', 'steps:150')
        if case == 'notes':
            turn(fleet, 'note-last', f'margin:status {NOTE}')
        turn(fleet, 'newest', f'md:1 {NEWEST}')
        print(f'{case} {size}: gap made in {time.monotonic() - made:.0f} s', file=sys.stderr)
        fleet.control.request('shutdown', grace_ms=0)
        fleet.daemon.wait(120)
        kept.mkdir(parents=True, exist_ok=True)
        for extra in ('', '-wal'):
            if Path(str(fleet.store) + extra).exists():
                shutil.copy(str(fleet.store) + extra, kept / f'state.sqlite{extra}')
        shutil.copytree(sonny_file(fleet.home, 'margin'), kept / 'margin')
    finally:
        fleet.close()
    return kept


def run(build, size, case, args):
    kept = seeded(args.seed_agent, size, args, case)
    fleet = Fleet(build['agent'], size, args.seeds, WORK / f'{size}')
    beside(fleet)
    # Fleet copies `{size}.sqlite` from the seeds folder: start again on
    # this case's store and margin.
    fleet.control.request('shutdown', grace_ms=0)
    fleet.daemon.wait(120)
    # The tool host this build's window starts, not the seed's.
    for extra in ('-wal', '-shm'):
        Path(str(fleet.store) + extra).unlink(missing_ok=True)
    for extra in ('', '-wal'):
        if (kept / f'state.sqlite{extra}').exists():
            shutil.copy(kept / f'state.sqlite{extra}', str(fleet.store) + extra)
    with sqlite3.connect(fleet.store) as db:
        db.execute('DELETE FROM companions')
    fleet.serve()
    fleet.sonny = build['sonny']
    result = {'build': build['name'], 'size': size, 'case': case, 'opens': []}
    try:
        # Once unmeasured: the window starts this build's companions,
        # which do their one-time work on the store (a build that keeps
        # the margin as relations writes the history's first).
        # In each place a build may read it: which is this build's shows
        # only once it runs.
        for margin in sonny_files(fleet.home, 'margin'):
            shutil.copytree(kept / 'margin', margin, dirs_exist_ok=True)
        began = time.monotonic()
        window = fleet.window(LEAD, 1)
        window.expect(conversation=has(NEWEST)).wait(300)
        quiet([window.pid, fleet.daemon.pid], limit=600)
        result['first_open_s'] = round(time.monotonic() - began, 1)
        window.close()
        for lap in range(args.laps):
            for margin in sonny_files(fleet.home, 'margin'):
                shutil.rmtree(margin, ignore_errors=True)
                shutil.copytree(kept / 'margin', margin)
            quiet([fleet.daemon.pid])
            cpu = cpu_seconds(fleet.daemon.pid)
            began = time.monotonic()
            window = fleet.window(LEAD, 1)
            try:
                tests = {'conversation': has(NEWEST), 'older': has(OLDER)}
                if case == 'notes':
                    # Changed past the page drawn: only a margin brought up
                    # shows it.
                    tests['margin'] = has(f'plan after {changes(args.gap)} turns')
                watch = window.expect(**tests)
                deadline = time.monotonic() + 300
                while 'conversation' not in watch.seen and time.monotonic() < deadline:
                    time.sleep(.005)
                while 'older' not in watch.seen and time.monotonic() < deadline:
                    os.write(window.fd, PAGE_UP)
                    time.sleep(.02)
                # The margin, however long it takes to come up.
                while 'margin' in tests and 'margin' not in watch.seen and time.monotonic() < deadline:
                    time.sleep(.005)
                got = {name: round((watch.seen[name] - began) * 1000, 1) if name in watch.seen else None
                       for name in tests}
                if got['older'] is not None and got['conversation'] is not None:
                    got['older_after'] = round(got['older'] - got['conversation'], 1)
                quiet([window.pid, fleet.daemon.pid])
                got['settled'] = round((time.monotonic() - began) * 1000 - 500, 1)
                got['window_cpu_ms'] = round(cpu_seconds(window.pid) * 1000)
                got['daemon_cpu_ms'] = round((cpu_seconds(fleet.daemon.pid) - cpu) * 1000)
            finally:
                window.close()
            result['opens'].append(got)
            print(f'{build["name"]} {size} {case}: {got}', file=sys.stderr)
        # The lead's next margin call, answered by the tool host from the
        # margin as the first visit left it: a turn of one call.
        shutil.rmtree(margin, ignore_errors=True)
        shutil.copytree(kept / 'margin', margin)
        quiet([fleet.daemon.pid])
        answers = []
        for n in range(1 + args.answers):
            began = time.monotonic()
            turn(fleet, f'answer-{n}', f'margin:answer answer {n}')
            answers.append(round((time.monotonic() - began) * 1000, 1))
        result['answer_first_ms'], result['answer_ms'] = answers[0], statistics.median(answers[1:])
        print(f'{build["name"]} {size} {case}: answers {answers} ms', file=sys.stderr)
    finally:
        fleet.close()
    return result


def summary(results, out):
    rows = {}
    for result in results:
        for metric in ('first_open_s', 'answer_first_ms', 'answer_ms'):
            rows.setdefault((result['size'], result['case'], metric), {}).setdefault(
                result['build'], []).append(result.get(metric))
        for got in result['opens']:
            for metric, value in got.items():
                rows.setdefault((result['size'], result['case'], metric), {}).setdefault(
                    result['build'], []).append(value)
    builds = list(dict.fromkeys(r['build'] for r in results))
    lines = ['| size | case | metric (ms) | ' + ' | '.join(builds) + ' |', '|' + ' --- |' * (3 + len(builds))]
    for (size, case, metric), by in sorted(rows.items()):
        cells = []
        for build in builds:
            got = [v for v in by.get(build, []) if v is not None]
            cells.append(f'{statistics.median(got):.1f}' if got else 'never')
        lines.append(f'| {size} | {case} | {metric} | ' + ' | '.join(cells) + ' |')
    text = '\n'.join(lines)
    (out / 'summary.md').write_text(text + '\n')
    print(text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--build', action='append', required=True, help='NAME=DIR holding agent and sonny')
    parser.add_argument('--sizes', default='50,5000,10000')
    parser.add_argument('--cases', default='quiet,notes')
    parser.add_argument('--gap', type=int, default=27000, help='history items the lead makes unseen')
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--laps', type=int, default=3)
    parser.add_argument('--answers', type=int, default=20, help='margin calls timed after the first')
    parser.add_argument('--seeds', default='.local/margin-seeds')
    parser.add_argument('--out', default='.local/margin-catch-up')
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
    # Seeds are made by the first build, so every build opens the same.
    args.seed_agent, args.seed_sonny = builds[0]['agent'], builds[0]['sonny']
    results = []
    for size in (int(s) for s in args.sizes.split(',')):
        for case in args.cases.split(','):
            for round_ in range(args.rounds):
                for build in (builds if round_ % 2 == 0 else builds[::-1]):
                    result = run(build, size, case, args)
                    results.append(result)
                    (out / f'{size}-{case}-{build["name"]}-{round_}.json').write_text(json.dumps(result, indent=1))
    summary(results, out)


if __name__ == '__main__':
    main()
