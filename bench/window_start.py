"""A window's start (George, 13 Dec: "when you open the window, there's a
reading screen. This must go away."): `sonny` opened in a lead's folder,
from launch to what shows, on bench/lead_switch.py's store (its first
leads with long conversations and asks, p1.lead 130 open), at 50 and
10,000 agents, as ui_loads lays them out and with its tasks at work.

Each moment is stamped as the bytes that showed it arrive:

  painted   the composer row shows: up to 0.12.12 its opening's likeness,
            from this change the window's own first frame
  window    the window's own footer names the folder (its first frame
            through its own drawing code)
  newest    the lead's newest reply shows

Several builds alternate on the same seed, made by the first build given,
so give the oldest first: a newer daemon takes an older store forward.

    python3 -m bench.window_start --build v0.12.9=DIR --build head=.local/target/release --sizes 50,10000
"""
import argparse
import json
import shutil
import statistics
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.lead_switch import newest, seeded  # noqa: E402
from bench.ui_loads import WORK, Fleet, Term, evict, has, quiet  # noqa: E402

MOMENTS = ('painted', 'window', 'newest')


def footer(word):
    """The window's bottom row, its footer, holds `word`."""
    return lambda lines: word in lines[-1]


def run(build, size, args):
    rich = seeded(build['agent'], size, args)
    fleet = Fleet(build['agent'], size, rich, WORK / f'{size}')
    fleet.sonny = build['sonny']
    result = {'build': build['name'], 'size': size, 'starts': []}
    try:
        fleet.hold(args.own, args.spread)
        for start in range(args.starts):
            # The first start reads the program from disk, as after an
            # upgrade; the rest find it in the page cache.
            if start == 0:
                evict(build['sonny'])
            began = time.monotonic()
            window = Term([fleet.sonny, '--store', str(fleet.store), '--socket', str(fleet.sock),
                           '--no-sound', '--no-layout'], fleet.env, str(fleet.folders[0]))
            try:
                watch = window.expect(painted=has('Message'), window=footer('p0'),
                                      newest=has(newest('p0.lead')))
                watch.began = began
                got = watch.wait(120)
            finally:
                window.close()
            quiet([fleet.daemon.pid])
            result['starts'].append(got)
            print(f'{build["name"]} {size} start {start}: {got}', file=sys.stderr)
            time.sleep(.5)
    finally:
        fleet.close()
    return result


def summary(results, out):
    rows = {}
    for result in results:
        for start in result['starts'][1:]:
            for moment in MOMENTS:
                rows.setdefault((result['size'], result['build'], moment), []).append(start[moment])
    lines = ['| agents | build | ' + ' | '.join(f'{m} ms (median, p90)' for m in MOMENTS) + ' |',
             '|---|---|' + '---|' * len(MOMENTS)]
    for size, build in sorted({(s, b) for s, b, _ in rows}, key=lambda k: (k[0], [r['build'] for r in results].index(k[1]))):
        cells = []
        for moment in MOMENTS:
            got = sorted(v for v in rows[(size, build, moment)] if v is not None)
            cells.append(f'{statistics.median(got):.0f}, {got[int(.9 * (len(got) - 1))]:.0f}' if got else '-')
        lines.append(f'| {size:,} | {build} | ' + ' | '.join(cells) + ' |')
    text = '\n'.join(lines) + '\n\nWarm starts only (the first of each round, the program read from disk, left out).\n'
    (out / 'summary.md').write_text(text)
    print(text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--build', action='append', required=True, help='NAME=DIR holding agent and sonny')
    parser.add_argument('--sizes', default='50,10000')
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--starts', type=int, default=8, help='window starts a round')
    parser.add_argument('--own', type=int, default=3)
    parser.add_argument('--spread', type=int, default=27)
    # The store, as bench/lead_switch.py seeds it.
    parser.add_argument('--leads', type=int, default=4)
    parser.add_argument('--turns', type=int, default=60)
    parser.add_argument('--sections', type=int, default=3)
    parser.add_argument('--steps', type=int, default=0)
    parser.add_argument('--asks', type=int, default=1705)
    parser.add_argument('--open', type=int, default=130)
    parser.add_argument('--seeds', default='.local/ui-seeds')
    parser.add_argument('--out', default='.local/window-start')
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
            # The seed is made by the first build given, the oldest.
            if round_ == 0:
                order = builds
            for build in order:
                result = run(build, size, args)
                results.append(result)
                (out / f'{size}-{build["name"]}-{round_}.json').write_text(json.dumps(result, indent=1))
    summary(results, out)


if __name__ == '__main__':
    main()
