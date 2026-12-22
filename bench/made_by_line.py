"""Judged rounds on a helper two below a lead whose `answers` questions (16
by default, each covering an action) the person answered, then `plain`
answered questions that cover none, then `filler` plain turns, in a store
of `agents` agents, judged by `sonny reviewer`.

Arms, by who opened the helper's turn:
- `task`: its maker's turn, which the lead's opened: every build reads the
  same agents above it.
- `sibling`: a sibling's note: only a build that reads the made-by line
  reads the lead's answers.
- `lead`: the rounds are the lead's own, its own answers read.

With `--script`, a script puts each question as its step, one script a
question, rather than the model.

Reported per round: the reviewer's own review time, its CPU, and submit to
turn finished. Usage: python -m bench.made_by_line --binary .local/target/release/agent
"""
import argparse
import json
import queue
import subprocess
import tempfile
import threading
import time
from pathlib import Path

import psutil

from .events import percentiles
from .approval_overhead import start
from .runtime_client import serve_args
from .socket_client import Connection
from .targets import clean_env

ASK = {'name': 'ask', 'description': 'Ask the person.', 'parameters': {'type': 'object'},
       'answered_by': 'sonny'}
EXEC = {'name': 'exec', 'description': 'Run a script.', 'parameters': {'type': 'object'},
        'answered_by': 'sonny', 'steps': True}


def run(binary, agents, rounds, arm, answers=16, plain=0, filler=0, script=False):
    server, url = start()
    with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent.parent / '.local') as temp, \
            tempfile.TemporaryDirectory(prefix='agent-bench-', dir='/tmp') as short:
        path, sock = Path(temp), Path(short) / 'daemon.sock'
        daemon = subprocess.Popen([str(binary), *serve_args(path / 'state.sqlite', url), '--socket', str(sock)],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                  stderr=subprocess.DEVNULL, start_new_session=True, env=clean_env())
        approver, judged, control = None, queue.Queue(), None
        try:
            deadline = time.monotonic() + 5
            while not sock.exists():
                assert daemon.poll() is None and time.monotonic() < deadline, 'daemon startup failed'
                time.sleep(.01)
            time.sleep(.1)
            control = Connection(sock, retain_durable=False)
            control.tools = ['shell']

            def create(name, by=None, **fields):
                if by:
                    fields.update(created_by=by['name'], created_by_id=by['bot_id'])
                result = control.request('create', bot=name, workspace=str(path), **fields)
                assert 'result' in result, result
                return result['result']

            for n in range(agents - 4):
                create(f'f{n}')
            lead = create('lead', declare=[ASK, EXEC], approve=['shell'], approver='auto',
                          settings={'approval_hold_ms': 2000})
            task = create('task', lead)
            create('docs', lead)
            create('helper', task, approve=['shell'], approver='auto', settings={'approval_hold_ms': 2000})
            assert 'result' in control.request('follow', bot='*', after=0)

            ids = iter(range(1 << 30))

            def submit(bot, prompt, **fields):
                result = control.request('submit', bot=bot, prompt=prompt, request_id=f'r{next(ids)}', **fields)
                assert 'result' in result, result
                return result['result']['message']

            for n in range(answers + plain):
                arguments = {'question': f'Publish {n}?', 'why': 'w', 'one_way': True,
                             'options': [{'label': 'Do it'}, {'label': 'Not yet'}]}
                covers = n < answers
                if covers:
                    arguments['covers'] = {'action': 'publish', 'target': f'notes-{n}', 'revision': 'A'}
                turn = submit('lead', 'call:exec' if script else 'ask:' + json.dumps(arguments))
                call, asked = ('c-1', 'c-1/1') if script else ('ask-1', 'ask-1')
                put = dict(bot='lead', turn=turn, call_id=call)
                deadline = time.monotonic() + 5
                while 'error' in (control.request('approve_step', **put, step='1', name='ask', arguments=arguments)
                                  if script else control.request('tool_result', **put, output='asked')):
                    assert time.monotonic() < deadline
                    time.sleep(.01)
                if script:
                    assert 'result' in control.request('step_result', **put, step='1', output='asked')
                    assert 'result' in control.request('tool_result', **put, output='done')
                control.finished(turn)
                nodes = control.request('history_nodes', bot='lead', limit=8)['result']['nodes']
                items = control.request('history_items', bot='lead',
                                        nodes=[x['node'] for x in nodes if x['turn'] == turn])['result']['items']
                node = next(e['node'] for e in items if e['item'].get('type') == 'function_call')
                words = (f'You asked (ask:{turn}/{asked}): Publish {n}?'
                         + (f'\nCovers: publish · notes-{n} · at A' if covers else '') + '\n\nDo it')
                control.finished(submit('lead', words, delivery='queue',
                                        relates_to={'kind': 'answer', 'body': {'words': 'Do it'},
                                                    'target': {'node': node, 'call_id': asked}}))
            for n in range(filler):
                control.finished(submit('lead', f'note {n}'))
            opened = submit('lead', 'hand it down')
            control.finished(opened)
            above = submit('task', 'publish once picked', **{'from': {'bot': 'lead', 'turn': opened}})
            control.finished(above)
            note = submit('docs', 'the notes are ready')
            control.finished(note)
            sender = {'bot': 'task', 'turn': above} if arm == 'task' else {'bot': 'docs', 'turn': note}

            approver = subprocess.Popen(
                [str(binary.parent / 'sonny'), 'reviewer', '--store', str(path / 'state.sqlite'),
                 '--socket', str(sock), '--model', 'openai/synthetic-model'],
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=clean_env())
            threading.Thread(target=lambda: [judged.put(json.loads(line)) for line in approver.stdout],
                             daemon=True).start()
            assert judged.get(timeout=10)['event'] == 'serving'
            process = psutil.Process(approver.pid)
            cpu0 = process.cpu_times()
            latency = []
            for n in range(rounds):
                at = time.monotonic()
                turn = (submit('lead', 'shell:true') if arm == 'lead'
                        else submit('helper', 'shell:true', **{'from': sender}))
                finished = control.finished(turn, timeout=30)
                assert finished['data']['status'] == 'completed', finished
                latency.append((finished['_received_at'] - at) * 1000)
            cpu = process.cpu_times()
            cpu = cpu.user + cpu.system - cpu0.user - cpu0.system
        finally:
            if control:
                control.close()
            if approver:
                approver.kill()
                approver.wait()
                approver.stdout.close()
            daemon.kill()
            daemon.wait()
            server.shutdown()
            server.server_close()
    lines = []
    while not judged.empty():
        lines.append(judged.get())
    reviewed = [line for line in lines if line.get('event') == 'reviewed']
    review_ms = [line['review_ms'] for line in reviewed]
    return {'agents': agents, 'arm': arm, 'script': script, 'answers': answers, 'plain': plain, 'filler': filler, 'rounds': len(reviewed),
            'review_ms': percentiles(review_ms, (50, 95)),
            'latency_ms': {k: round(v, 1) for k, v in percentiles(latency, (50, 95)).items()},
            'approver_cpu_ms_per_round': round(cpu * 1000 / rounds, 2)}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--agents', default='50,5000,10000')
    parser.add_argument('--rounds', type=int, default=30)
    parser.add_argument('--arms', default='task,sibling')
    parser.add_argument('--answers', type=int, default=16)
    parser.add_argument('--plain', type=int, default=0)
    parser.add_argument('--filler', type=int, default=0)
    parser.add_argument('--script', action='store_true')
    args = parser.parse_args()
    for agents in map(int, args.agents.split(',')):
        for arm in args.arms.split(','):
            print(json.dumps(run(args.binary.resolve(), agents, args.rounds, arm, args.answers, args.plain, args.filler,
                                 args.script)), flush=True)


if __name__ == '__main__':
    main()
