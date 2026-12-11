"""What a lead's window does when the person's answers to its tasks'
questions wait in their lines, main against a branch, on one store
(George, 12-07: "we should be obsessed with performance there").

AGENTS stored agents, each with one finished turn behind it on a synthetic
model. ASKERS of them, `p0.aN`, made by the lead `p0.lead`, each put a
question with `ask`, were answered by the tool, and then start a turn the
model holds open: busy, as a lead inside a long `wait` is. The rest are
`pN.tK`, spread over projects of a hundred.

For each side, from one copy of the seeded store:

- start: a Sonny window on `p0.lead`, from its launch until it and the
  daemon go quiet: how long until its footer counts every question, the
  CPU both spent, and what the window asked the daemon for, by op
  (through `bench.sonny_screen.Tap`).
- in line: ANSWERED of the questions answered as a window answers one
  (`relates_to` the ask's call, delivery `steer`), while their turns are
  held: how long until the footer stops counting them (never, on main),
  and the requests and CPU it took.
- back: half of those taken back unread (`interrupt`): how long until the
  footer counts them again.
- taken: every held turn let go, so each takes the answer waiting for it:
  the requests and CPU until quiet, and how long until the footer counts
  only the questions nobody answered.

    python3 -m bench.answers_in_line --main-agent MA --main-sonny MS \\
        --agent A --sonny S --agents 5000 --seed .local/answers-5k.sqlite --out x.json
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.ends import connect, need  # noqa: E402
from bench.lookout_scale import cpu_seconds  # noqa: E402
from bench.project_workspace import project_workspace  # noqa: E402
from bench.sonny_screen import Screen, Tap  # noqa: E402
from bench.synthetic_model import start  # noqa: E402

ASK_TOOL = {'name': 'ask', 'description': 'Ask the person.',
            'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': True},
            'answered_by': 'bench'}
COUNT = re.compile(r'(?<!← )\? (\d+)')


def memory(pid):
    """The window's memory now, in KiB: its proportional share (PSS) and
    the anonymous part of it, which leaves out the program's own pages
    (how many of those count depends on the page cache, not the build)."""
    rollup = Path(f'/proc/{pid}/smaps_rollup').read_text()
    field = lambda name: int(rollup.split(f'\n{name}:')[1].split()[0])  # noqa: E731
    return {'pss_kib': field('Pss'), 'anon_kib': field('Pss_Anon')}


def quiet(pids, limit=120, still=.03):
    began = time.monotonic()
    last = sum(cpu_seconds(p) for p in pids)
    while time.monotonic() - began < limit:
        time.sleep(.5)
        now = sum(cpu_seconds(p) for p in pids)
        if now - last < still:
            break
        last = now
    return round(time.monotonic() - began - .5, 2)


def asked(window):
    """The questions the window's footer counts for its project."""
    for line in reversed(window.shown()):
        found = COUNT.search(line)
        if found:
            return int(found.group(1))
    return 0


def until_count(window, want, limit):
    """Seconds until the footer counts `want`, or None past `limit`."""
    began = time.monotonic()
    while time.monotonic() - began < limit:
        if asked(window) == want:
            return round(time.monotonic() - began, 2)
        window.check('counting')
        time.sleep(.02)
    return None


def wait_all(control, handles):
    waiting = list(handles)
    while waiting:
        batch, waiting = waiting[:64], waiting[64:]
        found = need(control.request('wait', handles=batch, timeout_ms=600_000), 'wait')
        for handle, result in found['results'].items():
            if result.get('pending'):
                waiting.append(handle)
            elif result.get('status') != 'completed':
                raise RuntimeError(f'turn {handle}: {result}')


def seed(agent, store, work, env, agents, askers):
    """Grows `store`: every agent with a turn, the askers' questions put
    and taken. Their turns are held after, by each side's run."""
    server, url = start()
    sock = work / 'seed.sock'
    daemon = subprocess.Popen(
        [agent, 'serve', '--store', str(store), '--provider', f'openai=responses,{url}', '--socket', str(sock)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(work / 'seed.err', 'a'), env=env,
        start_new_session=True)
    control = connect(sock, daemon)
    try:
        folder = work / 'p0'
        made = need(control.request('create', bot='p0.lead', workspace=str(folder)), 'create')
        lead_id = made.get('bot_id') or made.get('bot', {}).get('bot_id')
        handles = []
        for n in range(askers):
            name = f'p0.a{n}'
            need(control.request('create', bot=name, workspace=str(folder), created_by='p0.lead',
                                 created_by_id=lead_id, declare=[ASK_TOOL]), 'create')
            turn = need(control.request('submit', bot=name, request_id=f'{name}-ask',
                                        prompt=f'ask:Ship {n}?'), 'submit')['message']
            handles.append((name, turn))
        waiting = dict(handles)
        while waiting:
            listed = need(control.request('tool_calls', tag='bench', limit=256), 'tool_calls')
            for call in listed.get('calls', []):
                if waiting.get(call['bot']) == call['turn']:
                    need(control.request('tool_result', bot=call['bot'], turn=call['turn'],
                                         call_id=call['call_id'], output='{"asked":true}'), 'tool_result')
                    del waiting[call['bot']]
            time.sleep(.02)
        wait_all(control, [f'{name}/{turn}' for name, turn in handles])
        rest = agents - askers - 1
        projects = max(1, rest // 100)
        sent = need(control.request('submit', bot='p0.lead', request_id='lead-1', prompt='hi'), 'submit')
        turns = [f'p0.lead/{sent["message"]}']
        for k in range(rest):
            name = f'p{1 + k % projects}.t{k // projects}'
            folder = work / f'p{1 + k % projects}'
            folder.mkdir(exist_ok=True)
            need(control.request('create', bot=name, workspace=str(folder)), 'create')
            sent = need(control.request('submit', bot=name, request_id=f'{name}-1', prompt='hi'), 'submit')
            turns.append(f'{name}/{sent["message"]}')
            if len(turns) >= 256:
                wait_all(control, turns)
                turns = []
        wait_all(control, turns)
    finally:
        control.request('shutdown', grace_ms=0)
        daemon.wait(60)
        server.shutdown()
    for n in range(1, max(1, (agents - askers - 1) // 100) + 1):
        folder = work / f'p{n}'
        (folder / '.agents').mkdir(parents=True, exist_ok=True)
        (folder / '.agents/project.toml').write_text(f'name = "p{n}"\n')


def run(side, agent, sonny, seeded, work, env, askers, answered):
    run_dir = work / side
    shutil.rmtree(run_dir, ignore_errors=True)
    run_dir.mkdir()
    home = run_dir / 'home'
    (home / '.agent').mkdir(parents=True)
    (home / '.agent/config.toml').write_text('[sonny]\nchime = false\nsuggest = false\n')
    env = {**env, 'HOME': str(home)}
    store, sock, tapped = run_dir / 'state.sqlite', run_dir / 'd.sock', run_dir / 't.sock'
    for suffix in ('', '-wal', '-shm'):
        if Path(str(seeded) + suffix).exists():
            shutil.copy(str(seeded) + suffix, str(store) + suffix)
    server, url = start()
    daemon = subprocess.Popen(
        [agent, 'serve', '--store', str(store), '--provider', f'openai=responses,{url}', '--socket', str(sock)],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(run_dir / 'daemon.err', 'a'), env=env,
        start_new_session=True)
    control = connect(sock, daemon)
    window = None
    result = {'side': side}
    try:
        # Each asker busy: a turn the model holds.
        held = []
        for n in range(askers):
            sent = need(control.request('submit', bot=f'p0.a{n}', request_id=f'hold-{n}', prompt='hold:'),
                        'submit')
            held.append(sent['message'])
        tap = Tap(sock, tapped)
        pids = lambda: [window.pid, daemon.pid]  # noqa: E731
        cpu0 = cpu_seconds(daemon.pid)
        began = time.monotonic()
        window = Screen([sonny, '--store', str(store), '--socket', str(tapped), '--agent', 'p0.lead',
                         '--no-sound', '--no-layout'], env, str(work / 'p0'), columns=150, rows=40)
        window.wait('composer', lambda line: 'Message' in line, 120)
        counted = until_count(window, askers, 300)
        counted = counted is not None and round(time.monotonic() - began, 2) or None
        quiet(pids())
        ops, _, read = tap.counts()
        result['start'] = {'counted_s': counted, 'settled_s': round(time.monotonic() - began, 2),
                           'window_cpu_s': round(cpu_seconds(window.pid), 3),
                           'daemon_cpu_s': round(cpu_seconds(daemon.pid) - cpu0, 3),
                           'requests': sum(ops.values()), 'bytes_read': read, 'ops': ops,
                           **memory(window.pid)}
        print(side, 'start', result['start'], file=sys.stderr)
        time.sleep(2)
        quiet(pids())

        def spell(name, act, want, limit=30):
            before, _, read0 = tap.counts()
            cpu = (cpu_seconds(window.pid), cpu_seconds(daemon.pid))
            began = time.monotonic()
            act()
            shown = until_count(window, want, limit)
            quiet(pids())
            after, _, read1 = tap.counts()
            ops = {op: after.get(op, 0) - before.get(op, 0) for op in after
                   if after.get(op, 0) != before.get(op, 0)}
            result[name] = {'shown_s': shown, 'settled_s': round(time.monotonic() - began, 2),
                            'window_cpu_s': round(cpu_seconds(window.pid) - cpu[0], 3),
                            'daemon_cpu_s': round(cpu_seconds(daemon.pid) - cpu[1], 3),
                            'requests': sum(ops.values()), 'bytes_read': read1 - read0, 'ops': ops,
                            **memory(window.pid)}
            print(side, name, result[name], file=sys.stderr)

        # The asks' calls, as a window answers each.
        answers = []
        for n in range(answered):
            bot = f'p0.a{n}'
            nodes = need(control.request('history_nodes', bot=bot, limit=50), 'history_nodes')['nodes']
            items = need(control.request('history_items', bot=bot, nodes=[x['node'] for x in nodes]),
                         'history_items')['items']
            call = next(e for e in items if e['item'].get('type') == 'function_call'
                        and e['item'].get('name') == 'ask')
            turn = next(x['turn'] for x in nodes if x['node'] == call['node'])
            ask = f'ask:{turn}/ask-1'
            answers.append((bot, {'bot': bot, 'request_id': f'answer-{n}', 'delivery': 'steer',
                                  'prompt': f'You asked ({ask}): Ship {n}?\n\nNow',
                                  'relates_to': {'kind': 'answer',
                                                 'target': {'node': call['node'], 'call_id': 'ask-1'},
                                                 'body': {'words': 'Now'}}}))
        sent = {}

        def answer():
            for bot, submitted in answers:
                sent[bot] = need(control.request('submit', **submitted), 'submit')['message']

        spell('in_line', answer, askers - answered)
        back = [bot for bot, _ in answers[:answered // 2]]

        def take_back():
            for bot in back:
                need(control.request('interrupt', bot=bot, turn=sent[bot]), 'interrupt')

        spell('back', take_back, askers - answered + len(back))

        def let_go():
            server.release.set()

        spell('taken', let_go, askers - answered + len(back), limit=120)
    finally:
        if window:
            window.close()
        try:
            control.request('shutdown', grace_ms=0)
        except Exception:  # noqa: BLE001
            pass
        daemon.wait(30)
        server.shutdown()
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--main-agent', required=True)
    parser.add_argument('--main-sonny', required=True)
    parser.add_argument('--agent', required=True)
    parser.add_argument('--sonny', required=True)
    parser.add_argument('--agents', type=int, default=50)
    parser.add_argument('--askers', type=int, default=30)
    parser.add_argument('--answered', type=int, default=10)
    parser.add_argument('--rounds', type=int, default=1)
    parser.add_argument('--seed')
    parser.add_argument('--out', required=True)
    args = parser.parse_args()
    with project_workspace(args.seed, args.out, Path('/tmp/answers-in-line')) as work:
        rounds(args, work)


def rounds(args, work):
    resolve = lambda p: str(Path(p).resolve())  # noqa: E731
    sides = {'main': (resolve(args.main_agent), resolve(args.main_sonny)),
             'branch': (resolve(args.agent), resolve(args.sonny))}
    env = {'PATH': os.environ['PATH'], 'TERM': 'xterm-256color', 'LANG': 'en_US.UTF-8',
           **{k: v for k, v in os.environ.items() if k.startswith('MALLOC_')}}
    (work / 'p0/.agents').mkdir(parents=True)
    (work / 'p0/.agents/project.toml').write_text('name = "p0"\n')
    for folder in [work / 'p0']:
        subprocess.run(['git', 'init', '-q', '-b', 'main', str(folder)], check=True)
    seeded = Path(args.seed) if args.seed else work / 'seed.sqlite'
    if not seeded.exists():
        home = work / 'seed-home'
        (home / '.agent').mkdir(parents=True)
        made = time.monotonic()
        # Seeded by main's daemon: the branch's migrates nothing (same schema).
        seed(sides['main'][0], seeded, work, {**env, 'HOME': str(home)}, args.agents, args.askers)
        print(f'seeded {args.agents} agents in {time.monotonic() - made:.0f} s', file=sys.stderr)
    else:
        for n in range(1, max(1, (args.agents - args.askers - 1) // 100) + 1):
            (work / f'p{n}/.agents').mkdir(parents=True, exist_ok=True)
            (work / f'p{n}/.agents/project.toml').write_text(f'name = "p{n}"\n')
    results = []
    for round_ in range(args.rounds):
        order = ['main', 'branch'] if round_ % 2 == 0 else ['branch', 'main']
        for side in order:
            agent, sonny = sides[side]
            results.append(run(side, agent, sonny, seeded, work, env, args.askers, args.answered))
    out = {'agents': args.agents, 'askers': args.askers, 'answered': args.answered, 'runs': results}
    Path(args.out).write_text(json.dumps(out, indent=1))
    print(json.dumps(out, indent=1))


if __name__ == '__main__':
    main()
