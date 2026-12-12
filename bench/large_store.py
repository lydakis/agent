"""The window's steps timed on a store the size of the load profile's, and
on one K times it. By hand, on a box with the disk for it: it holds no
release and runs in no workflow (the per-PR gate is bench.store_growth,
which counts instead of timing).

From bench/load_profile.json: its projects with an open lead, its agents
spread over them, each lead's history its median length; K times that
multiplies the projects, and so the agents and every row, keeping each
agent's and each turn's shape (the profile's `scaling`). --deep also makes
each lead's history at least K times as long (histories double as they
grow; the table says how long each got). --scale makes all of it smaller, to
try the script out.

The steps are bench.store_growth's, on the release daemon, each timed from
its key to the window settling. Prints a Markdown table and a warning for
each step K times slower or more by half; exits 0 either way.

    .local/venv/bin/python -m bench.large_store --agent AGENT --sonny SONNY [--k 3] [--deep] [--scale 1]
"""
import argparse
import json
import shutil
import sqlite3
import sys
import tempfile
from contextlib import closing
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench import store_gen, store_growth  # noqa: E402

PROFILE = Path(__file__).with_name('load_profile.json')
SLOWER = 1.5


def sizes(scale):
    profile = json.loads(PROFILE.read_text())
    projects = profile['interactive']['projects_with_open_lead']
    return {'projects': max(2, round(projects * scale)),
            'per': max(9, round(profile['fleet']['bots_total'] / projects * scale)),
            'lead': max(12, round(profile['interactive']['lead_turns']['p50'] * scale))}


def main():
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--agent', required=True)
    p.add_argument('--sonny', required=True)
    p.add_argument('--k', type=int, default=3)
    p.add_argument('--deep', action='store_true', help='each lead\'s history at least K times as long too')
    p.add_argument('--scale', type=float, default=1.0)
    p.add_argument('--idle', type=int, default=store_growth.IDLE)
    p.add_argument('--out', default='.local/large-store')
    p.add_argument('--root', help='the projects\' folders, which stores name: made for this run and refused '
                   'if already there (a new temporary folder by default)')
    args = p.parse_args()
    args.agent, args.sonny, args.counted = Path(args.agent).resolve(), Path(args.sonny).resolve(), None
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    # The stores, their seeds and each step's folder go in a folder of
    # this run's own, removed with its root once it ends.
    args.scratch = Path(tempfile.mkdtemp(prefix='run-', dir=out))
    root = store_gen.folder(args.root, 'large-store-')
    size = sizes(args.scale)
    results, stores, turns = {}, {}, {}
    lead = size['lead']
    for name, k in (('1x', 1), (f'{args.k}x', args.k)):
        # A lead's history doubles as it grows, so K times is of what 1x got.
        store = store_gen.make(args.agent, args.scratch / f'{name}.sqlite', root, projects=size['projects'],
                               seeds=args.scratch, lead=lead * (k if args.deep else 1), per=size['per'], k=k)
        stores[name] = store.stat().st_size
        with closing(sqlite3.connect(store)) as db:
            turns[name] = db.execute("SELECT MIN(n) FROM (SELECT COUNT(*) n FROM turns WHERE bot GLOB '*.lead' "
                                     'GROUP BY bot)').fetchone()[0]
        lead = turns['1x']
        results[name] = store_growth.run(args, store, root, name)
    (out / 'times.json').write_text(json.dumps(results, indent=1))
    shutil.rmtree(args.scratch)
    shutil.rmtree(root)
    small, big = results.values()
    one, many = results
    lines = [f'## Large store: {size["projects"]} projects of {size["per"]} agents', '',
             f'Stores: {one} {stores[one] >> 20} MiB, leads {turns[one]} turns; '
             f'{many} {stores[many] >> 20} MiB, leads {turns[many]} turns.', '',
             f'| Step | {one} seconds | {many} seconds | {one} requests | {many} requests |',
             '| --- | ---: | ---: | ---: | ---: |']
    slower = []
    for step in small:
        a, b = small[step], big[step]
        lines.append(f'| {step} | {a["seconds"]} | {b["seconds"]} | {sum(a["requests"].values())} | '
                     f'{sum(b["requests"].values())} |')
        if b['seconds'] > a['seconds'] * SLOWER and b['seconds'] - a['seconds'] > 0.05:
            slower.append(f'{step}: {a["seconds"]} s at {one}, {b["seconds"]} s at {many}')
    print('\n'.join(lines))
    for line in slower:
        print(f'::warning title=Large store::{line}')


if __name__ == '__main__':
    main()
