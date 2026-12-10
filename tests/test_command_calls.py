"""A sandboxed command's own calls of its bot's declared tools (`call`):
bound to the call that launched the command by the connection its broker
hands it, decided as the model's call, recorded under that call, answered
by the tool's client with lines streamed to the command first, and ended
once the command leaves the foreground or goes."""
import json
import os
import queue
import shutil
import sys
import time
import unittest
from pathlib import Path

from bench.runtime_client import PROTECTING
from bench.socket_client import SocketClient
from tests.test_runtime import ModelFixture
from tests.test_steps import EXEC

HELPER = Path(__file__).resolve().parent / 'command_call.py'
SANDBOX = {'sandbox': 'workspace-write'}


def asking(out, arguments=None, stall=None, timeout_ms=None):
    """A model's shell call whose command calls `exec` through its broker,
    its stdout piped to `out` in the turn's folder."""
    arguments = json.dumps(arguments or {'code': 'run()'})
    command = f"{sys.executable} {HELPER} exec '{arguments}'"
    if stall:
        command += f' --stall {stall}'
    shell = {'command': f'{command} 2>{out}.err | cat > {out}; echo "exit=${{PIPESTATUS[0]}}" >> {out}.err'}
    if timeout_ms:
        shell['timeout_ms'] = timeout_ms
    return ('shell', shell)


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
@unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
class CommandCallTests(ModelFixture):
    def daemon(self, extra=()):
        """A daemon on a socket, as only one has commands' connections to
        hand: its control connection, and what follows the bot `Lead`."""
        client = SocketClient(self.binary, self.path / 'state.sqlite', self.url, 'echo,shell',
                              extra=(*PROTECTING, *extra), settings=SANDBOX)
        self.addCleanup(client.close)
        return client

    def start(self, rounds, extra=(), **create):
        client = self.daemon(extra)
        created = client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC],
                                 tools=['echo', 'shell'], **create)
        self.assertIn('result', created, created)
        self.model.call_script = rounds
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        return client, turn

    def events(self, client):
        return client.followers['Lead']

    def made(self, client, count, timeout=10):
        """The calls commands made, once `count` wait for the client."""
        deadline = time.monotonic() + timeout
        while True:
            calls = [c for c in client.request('tool_calls', tag='sonny')['result']['calls'] if 'parent' in c]
            if len(calls) >= count:
                return sorted(calls, key=lambda c: c['parent'])
            self.assertLess(time.monotonic(), deadline, f'{len(calls)} of {count} calls made')
            time.sleep(.02)

    def send(self, client, op, **params):
        """A request sent without waiting for its reply: its id."""
        control = client.control
        control.next_id += 1
        control.socket.sendall((json.dumps({'id': control.next_id, 'op': op, **params}) + '\n').encode())
        return control.next_id

    def reply(self, client, request, timeout=5):
        return client.control.receive(lambda m: m.get('id') == request, timeout)

    def read(self, name, timeout=10, until=None):
        path = self.path / name
        deadline = time.monotonic() + timeout
        while not (path.exists() and (until is None or until in path.read_text())):
            self.assertLess(time.monotonic(), deadline, f'{name} never said {until!r}')
            time.sleep(.02)
        return path.read_text()

    def key(self, call):
        return {k: call[k] for k in ('bot', 'turn', 'call_id')}

    def rows(self, client):
        return [r for r in client.request('audit', bot='Lead')['result']['rows'] if r['tool'] == 'exec']

    def test_a_command_outside_a_call_s_foreground_has_no_call_to_make(self):
        client = self.daemon()
        self.assertEqual(client.request('call', tool='exec', arguments={'code': 'x'})['error'], 'no_call')

    def test_two_commands_of_one_bot_each_get_their_own_lines_and_parent(self):
        client, turn = self.start([[asking('one.txt'), asking('two.txt')]])
        calls = self.made(client, 2)
        self.assertEqual([c['parent'] for c in calls], ['script-0', 'script-0.1'])
        for call in calls:
            self.assertTrue(call['call_id'].startswith(call['parent'] + '/c'), call)
            self.assertIn('result', client.request('take_call', **self.key(call)))
        # Each line goes to the command waiting on its call, whichever
        # answers first.
        for call in reversed(calls):
            sent = client.request('call_output', **self.key(call), text=f"for {call['parent']}")
            self.assertEqual(sent, {'id': sent['id'], 'result': {}})
            client.request('tool_result', **self.key(call), output='Script completed')
        self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')
        self.assertEqual(self.read('one.txt'), 'for script-0\n')
        self.assertEqual(self.read('two.txt'), 'for script-0.1\n')
        self.assertIn('exit=0', self.read('one.txt.err'))
        rows = {r['call_id']: r for r in self.rows(client)}
        for call in calls:
            row = rows[call['parent']]
            self.assertEqual((row['step'], row['outcome']), (call['call_id'][len(call['parent']) + 1:], 'completed'))

    def test_a_line_reaches_the_command_s_pipe_before_its_call_ends(self):
        client, turn = self.start([asking('out.txt')])
        [call] = self.made(client, 1)
        started = self.events(client).receive(lambda m: m.get('event') == 'tool_started'
                                              and 'parent' in m.get('data', {}))
        self.assertEqual((started['data']['parent'], started['data']['answered_by']), ('script-0', 'sonny'))
        client.request('take_call', **self.key(call))
        client.request('call_output', **self.key(call), text='early')
        # On the pipe while the call still runs.
        self.assertEqual(self.read('out.txt', until='early'), 'early\n')
        self.assertEqual(client.request('yield_call', **self.key(call), output='x')['error'], 'call_not_yieldable')
        client.request('tool_result', **self.key(call), error={'code': 'exec_refused', 'detail': 'it failed'})
        self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')
        self.assertIn('exit=1', self.read('out.txt.err'))
        [row] = self.rows(client)
        self.assertEqual((row['call_id'], row['outcome']), ('script-0', 'failed'))
        # The model never reads it: only its own call's result is in the turn.
        completed = [m for m in self.events(client).durable
                     if m.get('event') == 'tool_completed' and m.get('turn') == turn]
        self.assertEqual({m['data']['call_id'] for m in completed if 'parent' not in m['data']}, {'script-0'})

    def test_leaving_the_foreground_withdraws_what_its_call_waits_on(self):
        client, turn = self.start([asking('out.txt', timeout_ms=1500)], approve=['exec'], approver='manual')
        [call] = self.made(client, 1)
        client.request('take_call', **self.key(call))
        asked = self.send(client, 'approve_step', **self.key(call), step='1', name='mcp__srv__write',
                          arguments={})
        self.events(client).receive(lambda m: m.get('event') == 'approval_requested')
        # Past its timeout the command moves to the background: what its
        # call waits on is withdrawn, and the client is told to stop.
        decided = self.reply(client, asked, timeout=10)
        self.assertEqual(decided['result']['decision'], 'deny', decided)
        self.assertEqual(decided['result']['reason'], 'its command left the foreground')
        ended = self.events(client).receive(lambda m: m.get('event') == 'tool_completed'
                               and m['data'].get('call_id') == call['call_id'])
        self.assertEqual((ended['data']['error'], ended['data']['parent']), ('command_left_foreground', 'script-0'))
        self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')
        self.assertIn('command_left_foreground', self.read('out.txt.err', until='exit='))
        rows = {(r['call_id'], r.get('step')): r['outcome'] for r in self.rows(client)}
        self.assertEqual(rows[('script-0', call['call_id'][len('script-0/'):])], 'interrupted')
        steps = [r for r in client.request('audit', bot='Lead')['result']['rows'] if r['call_id'] == call['call_id']]
        self.assertEqual([(r['step'], r['outcome']) for r in steps], [('1', 'denied')])
        # Answered late, it is answered already, its turn over.
        late = client.request('tool_result', **self.key(call), output='late')
        self.assertEqual(late['error'], 'stale_turn')

    def test_a_call_its_client_never_answers_ends_when_its_time_runs_out(self):
        client = self.daemon()
        created = client.request('create', bot='Lead', workspace=str(self.path),
                                 declare=[dict(EXEC, expire_ms=1000)], tools=['echo', 'shell'])
        self.assertIn('result', created, created)
        self.model.call_script = [asking('out.txt')]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        [call] = self.made(client, 1)
        # Never taken: past its time, the command is told, as the model
        # is of a call of its own.
        ended = self.events(client).receive(lambda m: m.get('event') == 'tool_completed'
                                            and m['data'].get('call_id') == call['call_id'], timeout=10)
        self.assertEqual(ended['data']['error'], 'tool_unserved')
        self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')
        err = self.read('out.txt.err', until='exit=')
        self.assertIn('tool_unserved', err)
        self.assertIn('exit=2', err)
        [row] = self.rows(client)
        self.assertEqual(row['outcome'], 'denied')
        self.assertEqual(client.request('take_call', **self.key(call))['error'], 'stale_turn')

    def test_a_step_waiting_on_its_gate_stops_its_call_s_clock_until_decided(self):
        client = self.daemon()
        created = client.request('create', bot='Lead', workspace=str(self.path),
                                 declare=[dict(EXEC, expire_ms=1000)], tools=['echo', 'shell'],
                                 approve=['exec'], approver='manual')
        self.assertIn('result', created, created)
        self.model.call_script = [asking('out.txt')]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        [call] = self.made(client, 1)
        client.request('take_call', **self.key(call))
        asked = self.send(client, 'approve_step', **self.key(call), step='1', name='mcp__srv__write',
                          arguments={})
        self.events(client).receive(lambda m: m.get('event') == 'approval_requested')
        # Twice its time passes while its step waits on its gate: the clock
        # is stopped, so the step is decided as asked, not withdrawn.
        time.sleep(2)
        client.request('answer', bot='Lead', turn=call['turn'], call_id=f"{call['call_id']}/1",
                       request=1, decision='allow', by='test')
        decided_at = time.monotonic()
        decided = self.reply(client, asked, timeout=5)
        self.assertEqual(decided['result']['decision'], 'allow', decided)
        # Its clock runs again from where it stopped: unanswered, it ends.
        ended = self.events(client).receive(lambda m: m.get('event') == 'tool_completed'
                                            and m['data'].get('call_id') == call['call_id'], timeout=10)
        self.assertEqual(ended['data']['error'], 'tool_unserved')
        self.assertGreater(time.monotonic() - decided_at, .5)
        self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')

    def test_a_reader_that_stops_draining_holds_its_call_back_until_a_cancel_frees_it(self):
        client, turn = self.start([asking('out.txt', stall=60)])
        [call] = self.made(client, 1)
        client.request('take_call', **self.key(call))
        # A step already run stays in the trail.
        recorded = client.request('approve_step', **self.key(call), step='1', name='mcp__srv__read',
                                  arguments={}, record=True)
        self.assertEqual(recorded['result']['decision'], 'allow', recorded)
        client.request('step_result', **self.key(call), step='1')
        line = 'x' * (256 << 10)
        # Lines one at a time, each once the one before was answered, until
        # one waits for the reader: past what its session holds.
        held = None
        for _ in range(48):
            request = self.send(client, 'call_output', **self.key(call), text=line)
            try:
                self.reply(client, request, timeout=1)
            except queue.Empty:
                held = request
                break
        self.assertIsNotNone(held, 'every line went, with no reader')
        # While it waits, the next is refused at once: one line of a call
        # on its way, however many its client sends.
        pending = client.request('call_output', **self.key(call), text='more')
        self.assertEqual(pending['error'], 'call_output_pending', pending)
        started = time.monotonic()
        client.request('interrupt', bot='Lead', turn=turn)
        self.reply(client, held, timeout=10)
        self.assertLess(time.monotonic() - started, 10)
        client.finished(turn, timeout=20)
        steps = [r for r in client.request('audit', bot='Lead')['result']['rows'] if r['call_id'] == call['call_id']]
        self.assertEqual([(r['step'], r['outcome']) for r in steps], [('1', 'completed')])

    def test_two_slots_held_by_waiting_parents_never_hold_their_calls_back(self):
        # Every process slot held by a command waiting on its call: one bot
        # runs one command at a time under a budget of two, so two bots.
        client = self.daemon(('--max-processes', '2'))
        self.model.call_script = [asking('out.txt')]
        turns = {}
        for bot in ('Lead', 'Other'):
            (self.path / bot).mkdir()
            created = client.request('create', bot=bot, workspace=str(self.path / bot), declare=[EXEC],
                                     tools=['echo', 'shell'])
            self.assertIn('result', created, created)
            turns[bot] = client.request('submit', bot=bot, request_id='t', prompt='script')['result']['message']
        calls = sorted(self.made(client, 2), key=lambda c: c['bot'])
        self.assertEqual([c['bot'] for c in calls], ['Lead', 'Other'])
        self.assertEqual(client.request('stats')['result']['steps']['commands'], 0)
        for call in calls:
            client.request('take_call', **self.key(call))
            began = time.monotonic()
            # A step of its client's own runs at once.
            step = client.request('approve_step', **self.key(call), step='1', name='mcp__srv__read',
                                  arguments={}, record=True)
            self.assertEqual(step['result']['decision'], 'allow', step)
            client.request('step_result', **self.key(call), step='1')
            # One of the bot's own tools is refused at once, never put in
            # line for a slot its command holds.
            ran = client.request('run_step', **self.key(call), step='2', name='shell',
                                 arguments={'command': 'echo no'})
            self.assertEqual(ran['error'], 'invalid_step', ran)
            asked = client.request('approve_step', **self.key(call), step='3', name='shell',
                                   arguments={'command': 'echo no'})
            self.assertEqual(asked['error'], 'invalid_step', asked)
            self.assertLess(time.monotonic() - began, 2)
            client.request('call_output', **self.key(call), text=f"ok {call['bot']}")
            client.request('tool_result', **self.key(call), output='Script completed')
        for bot, turn in turns.items():
            self.assertEqual(client.finished(turn, timeout=20)['data']['status'], 'completed')
            self.assertEqual(self.read(f'{bot}/out.txt'), f'ok {bot}\n')


if __name__ == '__main__':
    unittest.main()
