"""Time `sonny ask list` over a store of many agents, main against a branch,
on one store: `--all` (every agent, as a shell job counting every
project's questions lists them) one page, every page down the week and
`--open`; and as the lead `p0.lead` (`AGENT_BOT`), its tree's `--open`,
which reads the whole week as the `ask` tool called with no question does.

The store is `bench.asks_at_once`'s: AGENTS agents, the lead and ASKERS of
its tasks asking through a tool host that relates each question `opened`,
every third task's answered; RELATIONS more settled ask relations on the
other agents' newest entries, here written a month before the rest (a
store's months of questions; with --busy-week, this week's), and FORKS. The
lead's questions and those of its first AGED tasks are made 40 days old:
still open, of no week. Each side runs its own daemon on its own
copy of the store; each list runs once cold (the first after the daemon
starts) and RUNS times warm. The lists both sides print must match.

    python3 -m bench.ask_list_scale --main-agent MA --main-sonny MS \\
        --agent A --sonny S --agents 5000 --askers 300 --relations 100000 \\
        --forks 1000 --seed .local/ask-list-5k.sqlite --out x.json
"""
import argparse
import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.asks_at_once import seed, serve, stop  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402

RUNS = 3
MONTH_MS = 30 * 24 * 3_600_000
# Each list: who asks (`AGENT_BOT`, or none for every agent) and its flags.
LISTS = {'all_page': (None, ['--all']), 'all_open': (None, ['--all', '--open']),
         'lead_open': ('p0.lead', ['--open'])}


def listing(sonny, env, bot, flags):
    env = {**env, **({'AGENT_BOT': bot} if bot else {})}
    began = time.monotonic()
    done = subprocess.run([sonny, 'ask', 'list', '--json', *flags], env=env, capture_output=True, text=True,
                          timeout=1800)
    assert done.returncode == 0, done.stderr
    return (time.monotonic() - began) * 1000, json.loads(done.stdout)


def every_page(sonny, env):
    """Every page of `--all` down the week: its time and every question."""
    total, asks, before = 0, [], []
    while True:
        ms, page = listing(sonny, env, None, ['--all', *before])
        total += ms
        asks += page['asks']
        if page['next_before'] is None:
            return total, asks
        before = ['--before', str(page['next_before'])]


def run(side, agent, sonny, seeded, work, env):
    run_dir = work / side
    shutil.rmtree(run_dir, ignore_errors=True)
    (run_dir / 'home/.agent').mkdir(parents=True)
    store = run_dir / 'state.sqlite'
    for suffix in ('', '-wal', '-shm'):
        if Path(str(seeded) + suffix).exists():
            shutil.copy(str(seeded) + suffix, str(store) + suffix)
    env = {**env, 'HOME': str(run_dir / 'home')}
    server, sock, daemon, control = serve(agent, store, run_dir, env, 'd')
    env = {**env, 'AGENT_SOCKET': str(sock), 'AGENT_STORE': str(store)}
    result, listed = {'side': side}, {}
    try:
        for name, (bot, flags) in LISTS.items():
            times, cpu = [], []
            for _ in range(1 + RUNS):
                cpu0 = cpu_seconds(daemon.pid)
                ms, said = listing(sonny, env, bot, flags)
                times.append(ms)
                cpu.append(cpu_seconds(daemon.pid) - cpu0)
            listed[name] = said['asks']
            result[name] = {'cold_ms': round(times[0], 1), 'warm_ms': round(statistics.median(times[1:]), 1),
                            'daemon_cpu_s': round(statistics.median(cpu[1:]), 3), 'listed': len(said['asks'])}
        ms, asks = every_page(sonny, env)
        listed['all_pages'] = asks
        result['all_pages'] = {'ms': round(ms, 1), 'listed': len(asks)}
        print(side, json.dumps(result), file=sys.stderr)
    finally:
        stop(server, daemon, control)
    return result, listed


def same(main, branch):
    """Whether both sides listed the same questions, whole and in order."""
    return {name: main[name] == branch[name] for name in main}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--main-agent', required=True)
    parser.add_argument('--main-sonny', required=True)
    parser.add_argument('--agent', required=True)
    parser.add_argument('--sonny', required=True)
    parser.add_argument('--agents', type=int, default=5000)
    parser.add_argument('--askers', type=int, default=300)
    parser.add_argument('--deep', type=int, default=150)
    parser.add_argument('--relations', type=int, default=100000)
    parser.add_argument('--forks', type=int, default=1000)
    parser.add_argument('--aged', type=int, default=0)
    parser.add_argument('--busy-week', action='store_true')
    parser.add_argument('--seed')
    parser.add_argument('--out', required=True)
    args = parser.parse_args()
    resolve = lambda p: str(Path(p).resolve())  # noqa: E731
    env = {'PATH': os.environ['PATH'], 'LANG': 'en_US.UTF-8'}
    with project_workspace(args.seed, args.out, Path('/tmp/ask-list-scale')) as work:
        projects = max(1, (args.agents - args.askers - 1) // 100)
        for n in range(projects + 1):
            (work / f'p{n}/.agents').mkdir(parents=True, exist_ok=True)
            (work / f'p{n}/.agents/project.toml').write_text(f'name = "p{n}"\n')
        seeded = Path(args.seed) if args.seed else work / 'seed.sqlite'
        if not seeded.exists():
            home = work / 'seed-home'
            (home / '.agent').mkdir(parents=True)
            made = time.monotonic()
            seed(resolve(args.agent), seeded, work, {**env, 'HOME': str(home)}, args.agents, args.askers,
                 args.deep, args.relations, args.forks)
            db = sqlite3.connect(seeded)
            # Written a month before the questions of the week, as ids grow
            # with time.
            if not args.busy_week:
                db.execute("UPDATE relations SET id = id - ?, written_ms = written_ms - ? WHERE call_id GLOB 'old-*'",
                           (10 * args.relations, MONTH_MS))
            if args.aged:
                aged = ['p0.lead', *(f'p0.a{n}' for n in range(args.aged))]
                marks = ','.join('?' * len(aged))
                db.execute(f"UPDATE nodes SET written_ms = written_ms - ? WHERE turn IN "
                           f"(SELECT id FROM messages WHERE bot IN ({marks}))", (40 * 86_400_000, *aged))
                db.execute(f"UPDATE relations SET written_ms = written_ms - ? WHERE bot_id IN "
                           f"(SELECT id FROM bots WHERE name IN ({marks}))", (40 * 86_400_000, *aged))
            db.commit()
            db.close()
            print(f'seeded {args.agents} agents in {time.monotonic() - made:.0f} s', file=sys.stderr)
        sides = {}
        for side, agent, sonny in [('main', args.main_agent, args.main_sonny), ('branch', args.agent, args.sonny)]:
            sides[side] = run(side, resolve(agent), resolve(sonny), seeded, work, env)
        out = {'agents': args.agents, 'askers': args.askers, 'relations': args.relations, 'forks': args.forks,
               'aged': args.aged, 'busy_week': args.busy_week,
               'main': sides['main'][0], 'branch': sides['branch'][0],
               'same_lists': same(sides['main'][1], sides['branch'][1])}
        Path(args.out).write_text(json.dumps(out, indent=1) + '\n')
        print(json.dumps(out, indent=1))


if __name__ == '__main__':
    main()
