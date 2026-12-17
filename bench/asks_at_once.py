"""Open questions read from the store's relations, main against a branch,
on one store (George, 12-08: old asks "take some time to load", the
footer "will show one, and then you'll wait... then you'll get the two").

AGENTS stored agents on a synthetic model, spread over projects of a
hundred, one in a hundred with 120 turns and the rest about 6 each. The lead `p0.lead` asked a question
long ago, worked DEEP turns past it, and asked another: two open. ASKERS
of its tasks, `p0.aN`, each asked one, every third answered. RELATIONS
more relations of the ask kinds, settled (an `opened` and an `answer`
each), are written on the other agents' newest entries, and FORKS of
those agents made after, each seeing its source's.

For each side, from one copy of the seeded store and a fresh home:

- start: a Sonny window on `p0.lead`, from its launch until it and the
  daemon go quiet: when its footer first counts a question, when it
  counts every one, every count it showed on the way, the CPU both spent
  and the requests by op (through `bench.sonny_screen.Tap`).
- warm: a second window in the same home after the first closed, nothing
  having run since, the same.
- projects: `←` on that window's empty composer: until the page counts
  who needs you, and until quiet.

    python3 -m bench.asks_at_once --main-agent MA --main-sonny MS \\
        --agent A --sonny S --agents 5000 --relations 100000 --forks 1000 \\
        --seed .local/asks-5k.sqlite --out x.json
"""
import argparse
import json
import os
import random
import re
import shutil
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.answers_in_line import ASK_TOOL, memory, quiet, wait_all  # noqa: E402
from bench.ends import connect, need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.sonny_screen import Screen, Tap  # noqa: E402
from bench.synthetic_model import start  # noqa: E402

COUNT = re.compile(r'(?<!← )\? (\d+)')
# The flag Sonny raises on a question it takes and lowers on its answer.
FLAG = 'sonny.ask'
LEFT, ESC = b'\x1b[D', b'\x1b'


def serve(agent, store, work, env, name):
    server, url = start()
    sock = work / f'{name}.sock'
    daemon = subprocess.Popen(
        [agent, 'serve', '--store', str(store), '--provider', f'openai=responses,{url}', '--socket', str(sock)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(work / f'{name}.err', 'a'), env=env,
        start_new_session=True)
    return server, sock, daemon, connect(sock, daemon)


def stop(server, daemon, control):
    control.request('shutdown', grace_ms=0)
    daemon.wait(120)
    server.shutdown()


def ask(control, bot, question):
    """`bot` puts `question` and the tool host takes it, as Sonny's does:
    the result relates the call `opened`. Its call's node."""
    turn = need(control.request('submit', bot=bot, request_id=f'{bot}-ask-{time.time_ns()}',
                                prompt=f'ask:{question}'), 'submit')['message']
    while True:
        listed = need(control.request('tool_calls', tag='bench', limit=256), 'tool_calls')
        call = next((c for c in listed.get('calls', []) if c['bot'] == bot and c['turn'] == turn), None)
        if call:
            break
        time.sleep(.01)
    need(control.request('tool_result', bot=bot, turn=turn, call_id=call['call_id'], output='{"asked":true}',
                         relates_to={'kind': 'opened', 'raise': FLAG}), 'tool_result')
    wait_all(control, [f'{bot}/{turn}'])
    nodes = need(control.request('history_nodes', bot=bot, limit=8), 'history_nodes')['nodes']
    items = need(control.request('history_items', bot=bot, nodes=[x['node'] for x in nodes]),
                 'history_items')['items']
    return next(e['node'] for e in items if e['item'].get('type') == 'function_call'), call['call_id'], turn


def seed(agent, store, work, env, agents, askers, deep, relations, forks):
    server, _, daemon, control = serve(agent, store, work, env, 'seed')
    open_ = 0
    try:
        folder = work / 'p0'
        made = need(control.request('create', bot='p0.lead', workspace=str(folder), declare=[ASK_TOOL]), 'create')
        lead_id = made.get('bot_id') or made.get('bot', {}).get('bot_id')
        # Asked long ago, worked past, asked again.
        ask(control, 'p0.lead', 'Tag the release?')
        turns = [need(control.request('submit', bot='p0.lead', request_id=f'lead-{n}', prompt='hi',
                                      delivery='queue'), 'submit')['message'] for n in range(deep)]
        wait_all(control, [f'p0.lead/{turn}' for turn in turns])
        ask(control, 'p0.lead', 'Ship it?')
        open_ += 2
        for n in range(askers):
            name = f'p0.a{n}'
            need(control.request('create', bot=name, workspace=str(folder), created_by='p0.lead',
                                 created_by_id=lead_id, declare=[ASK_TOOL]), 'create')
            node, call, turn = ask(control, name, f'Ship {n}?')
            if n % 3:
                open_ += 1
                continue
            answered = need(control.request(
                'submit', bot=name, request_id=f'answer-{n}', prompt=f'You asked (ask:{turn}/{call}): Ship {n}?\n\nNow',
                relates_to={'kind': 'answer', 'target': {'node': node, 'call_id': call}, 'body': {'words': 'Now'},
                            'lower': FLAG}),
                'submit')['message']
            wait_all(control, [f'{name}/{answered}'])
        rest = agents - askers - 1
        projects = max(1, rest // 100)
        handles = []
        rng = random.Random(5)
        for k in range(rest):
            name = f'p{1 + k % projects}.t{k // projects}'
            folder = work / f'p{1 + k % projects}'
            folder.mkdir(exist_ok=True)
            need(control.request('create', bot=name, workspace=str(folder)), 'create')
            # As the store-growth screens' agents: one in a hundred a lead
            # with 120 turns, the rest about 6 each.
            turns = 120 if k % 100 == 0 else min(40, 1 + int(rng.expovariate(1 / 5)))
            for n in range(turns):
                sent = need(control.request('submit', bot=name, request_id=f'{name}-{n}', prompt='hi',
                                            delivery='queue'), 'submit')
            handles.append(f'{name}/{sent["message"]}')
            if len(handles) >= 256:
                wait_all(control, handles)
                handles = []
        wait_all(control, handles)
    finally:
        stop(server, daemon, control)
    # Settled asks on the others' newest entries, as many as asked.
    db = sqlite3.connect(store)
    heads = db.execute("SELECT id, head FROM bots WHERE name GLOB 'p[1-9]*' AND head IS NOT NULL ORDER BY id").fetchall()
    now = int(time.time() * 1000)
    rows = []
    for k in range(relations // 2):
        bot, head = heads[k % len(heads)]
        call = f'old-{k}'
        rows.append((bot, 'opened', head, call, head, None, now))
        rows.append((bot, 'answer', head, call, head, '{"words":"Yes"}', now))
    db.executemany('INSERT INTO relations(bot_id,kind,node,call_id,at,body,written_ms) VALUES (?,?,?,?,?,?,?)',
                   rows)
    db.commit()
    db.close()
    server, _, daemon, control = serve(agent, store, work, env, 'seed')
    try:
        for k in range(forks):
            name = f'p{1 + k % projects}.t{k // projects}'
            need(control.request('fork', source=name, bot=f'{name}f'), 'fork')
    finally:
        stop(server, daemon, control)
    return open_


def counting(window):
    for line in reversed(window.shown()):
        found = COUNT.search(line)
        if found:
            return int(found.group(1))
    return 0


def opened(sonny, store, tapped, env, cwd, want, limit=300):
    """A window on p0.lead, and what its footer counted until `want`."""
    began = time.monotonic()
    window = Screen([sonny, '--store', str(store), '--socket', str(tapped), '--agent', 'p0.lead',
                     '--no-sound', '--no-layout'], env, cwd, columns=150, rows=40)
    window.wait('composer', lambda line: 'Message' in line or 'Answer “' in line, 120)
    composer = round(time.monotonic() - began, 2)
    shown, first, every = [], None, None
    while time.monotonic() - began < limit:
        count = counting(window)
        if not shown or shown[-1] != count:
            shown.append(count)
        if count and first is None:
            first = round(time.monotonic() - began, 2)
        if count == want:
            every = round(time.monotonic() - began, 2)
            break
        window.check('counting')
        time.sleep(.01)
    return window, began, {'composer_s': composer, 'first_count_s': first, 'every_count_s': every,
                           'counts_shown': shown}


def run(side, agent, sonny, seeded, work, env, want):
    run_dir = work / side
    shutil.rmtree(run_dir, ignore_errors=True)
    run_dir.mkdir()
    home = run_dir / 'home'
    (home / '.agent').mkdir(parents=True)
    (home / '.agent/config.toml').write_text('[sonny]\nchime = false\nsuggest = false\n')
    env = {**env, 'HOME': str(home)}
    store, tapped = run_dir / 'state.sqlite', run_dir / 't.sock'
    for suffix in ('', '-wal', '-shm'):
        if Path(str(seeded) + suffix).exists():
            shutil.copy(str(seeded) + suffix, str(store) + suffix)
    server, sock, daemon, control = serve(agent, store, run_dir, env, 'd')
    window = None
    result = {'side': side}
    try:
        tap = Tap(sock, tapped)
        for name in ('start', 'warm'):
            before, _, read0 = tap.counts()
            cpu0 = cpu_seconds(daemon.pid)
            window, began, shown = opened(sonny, store, tapped, env, str(work / 'p0'), want)
            quiet([window.pid, daemon.pid])
            after, _, read1 = tap.counts()
            ops = {op: after.get(op, 0) - before.get(op, 0) for op in after if after.get(op, 0) != before.get(op, 0)}
            result[name] = {**shown, 'settled_s': round(time.monotonic() - began, 2),
                            'counted': counting(window),
                            'window_cpu_s': round(cpu_seconds(window.pid), 3),
                            'daemon_cpu_s': round(cpu_seconds(daemon.pid) - cpu0, 3),
                            'requests': sum(ops.values()), 'bytes_read': read1 - read0, 'ops': ops,
                            **memory(window.pid)}
            print(side, name, result[name], file=sys.stderr)
            if name == 'start':
                window.close()
                window = None
                time.sleep(1)
        cpu = (cpu_seconds(window.pid), cpu_seconds(daemon.pid))
        before, _, _ = tap.counts()
        began = time.monotonic()
        os.write(window.fd, LEFT)
        listed = window.wait('projects', lambda line: 'every project' in line and 'need you' in line, 300)
        quiet([window.pid, daemon.pid])
        after, _, _ = tap.counts()
        result['projects'] = {'listed_s': listed, 'settled_s': round(time.monotonic() - began, 2),
                              'window_cpu_s': round(cpu_seconds(window.pid) - cpu[0], 3),
                              'daemon_cpu_s': round(cpu_seconds(daemon.pid) - cpu[1], 3),
                              'requests': sum(after.values()) - sum(before.values())}
        print(side, 'projects', result['projects'], file=sys.stderr)
    finally:
        if window:
            window.close()
        try:
            stop(server, daemon, control)
        except Exception:  # noqa: BLE001
            pass
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--main-agent', required=True)
    parser.add_argument('--main-sonny', required=True)
    parser.add_argument('--agent', required=True)
    parser.add_argument('--sonny', required=True)
    parser.add_argument('--agents', type=int, default=50)
    parser.add_argument('--askers', type=int, default=30)
    parser.add_argument('--deep', type=int, default=150)
    parser.add_argument('--relations', type=int, default=0)
    parser.add_argument('--forks', type=int, default=0)
    parser.add_argument('--rounds', type=int, default=1)
    parser.add_argument('--seed')
    parser.add_argument('--out', required=True)
    args = parser.parse_args()
    with project_workspace(args.seed, args.out, Path('/tmp/asks-at-once')) as work:
        rounds(args, work)


def rounds(args, work):
    resolve = lambda p: str(Path(p).resolve())  # noqa: E731
    sides = {'main': (resolve(args.main_agent), resolve(args.main_sonny)),
             'branch': (resolve(args.agent), resolve(args.sonny))}
    env = {'PATH': os.environ['PATH'], 'TERM': 'xterm-256color', 'LANG': 'en_US.UTF-8',
           **{k: v for k, v in os.environ.items() if k.startswith('MALLOC_')}}
    projects = max(1, (args.agents - args.askers - 1) // 100)
    for n in range(projects + 1):
        (work / f'p{n}/.agents').mkdir(parents=True, exist_ok=True)
        (work / f'p{n}/.agents/project.toml').write_text(f'name = "p{n}"\n')
    subprocess.run(['git', 'init', '-q', '-b', 'main', str(work / 'p0')], check=True)
    seeded = Path(args.seed) if args.seed else work / 'seed.sqlite'
    want_file = Path(str(seeded) + '.open')
    if not seeded.exists():
        home = work / 'seed-home'
        (home / '.agent').mkdir(parents=True)
        made = time.monotonic()
        # Seeded by the branch's daemon, whose `opened` relations main's
        # reads too (same schema).
        want = seed(sides['branch'][0], seeded, work, {**env, 'HOME': str(home)}, args.agents, args.askers,
                    args.deep, args.relations, args.forks)
        want_file.write_text(str(want))
        print(f'seeded {args.agents} agents in {time.monotonic() - made:.0f} s, {want} open', file=sys.stderr)
    want = int(want_file.read_text())
    results = []
    for round_ in range(args.rounds):
        order = ['main', 'branch'] if round_ % 2 == 0 else ['branch', 'main']
        for side in order:
            agent, sonny = sides[side]
            results.append(run(side, agent, sonny, seeded, work, env, want))
    out = {'agents': args.agents, 'askers': args.askers, 'deep': args.deep, 'relations': args.relations,
           'forks': args.forks, 'open': want, 'runs': results}
    Path(args.out).write_text(json.dumps(out, indent=1))
    print(json.dumps(out, indent=1))


if __name__ == '__main__':
    main()
