"""Answered declared tools: a call waits for its client's answer, live or parked."""
import json
import os
import queue
import time
import unittest

from bench.runtime_client import node_item
from bench.socket_client import Connection, SocketClient
from tests.test_images import image
from tests.test_runtime import ModelFixture

START = {'name': 'start_task', 'description': 'Start a task.',
         'parameters': {'type': 'object', 'properties': {'name': {'type': 'string'}},
                        'required': ['name'], 'additionalProperties': False},
         'answered_by': 'sonny'}
# A script whose nested calls its client puts to the bot's gates one by one.
EXEC = {'name': 'exec', 'description': 'Run a script.',
        'parameters': {'type': 'object', 'properties': {'code': {'type': 'string'}},
                       'required': ['code'], 'additionalProperties': False},
        'answered_by': 'sonny', 'steps': True}


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class AnsweredToolTests(ModelFixture):
    def lead(self, settings=None, tool=None, client=None, **create):
        client = client or self.client('echo', settings=settings)
        created = client.request('create', bot='Lead', workspace=str(self.path),
                                 declare=[tool or START], **create)['result']
        self.assertEqual(created['declared'][0]['answered_by'], 'sonny')
        self.model.call_script = [('start_task', {'name': 'fix'})]
        return client

    def submit(self, client):
        return client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']

    def started(self, client, turn):
        return client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)['data']

    def answer(self, client, turn, **answer):
        return client.request('tool_result', bot=answer.pop('bot', 'Lead'), turn=turn,
                              call_id=answer.pop('call_id', 'script-0'), **answer)

    def output(self, client, call_id='script-0'):
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == call_id][-1]
        return node_item(client, 'Lead', done['data']['node'])['result']['output']

    def events(self, client, turn, kind):
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        return [e['data'] for e in events if e.get('turn') == turn and e['event'] == kind]

    def test_a_declared_tool_names_its_answerer_only_as_a_tag_with_a_sane_expiry(self):
        client = self.client('echo')
        for tool, detail in [(dict(START, result='Started.'), 'result'),
                             (dict(START, answered_by='a b'), 'tag'),
                             (dict(START, answered_by=''), 'empty'),
                             (dict(START, expire_ms=0), 'zero'),
                             (dict(START, expire_ms=365 * 86_400_000 + 1), 'long'),
                             ({k: v for k, v in START.items() if k != 'answered_by'} | {'expire_ms': 5}, 'alone'),
                             ({k: v for k, v in START.items() if k != 'answered_by'} | {'yields': True}, 'yields')]:
            refused = client.request('create', bot='Bad', workspace=str(self.path), declare=[tool])
            self.assertEqual(refused['error'], 'invalid_declare', detail)

    def test_a_tool_with_a_grammar_takes_free_text_as_a_function_off_openai(self):
        client = self.client('echo')
        exec_tool = {'name': 'exec', 'description': 'Run a script.', 'grammar': 'start: /[\\s\\S]+/',
                     'parameters': {'type': 'object', 'properties': {'input': {'type': 'string'}},
                                    'required': ['input']},
                     'answered_by': 'sonny'}
        for parameters in ({'type': 'object'}, {'type': 'object', 'properties': {'input': {'type': 'string'}}},
                           {'type': 'object', 'properties': {'input': {'type': 'integer'}}, 'required': ['input']},
                           {'type': 'object', 'properties': {'input': {'type': 'string'}, 'language': {'type': 'string'}},
                            'required': ['input', 'language']}):
            refused = client.request('create', bot='Bad', workspace=str(self.path),
                                     declare=[dict(exec_tool, parameters=parameters)])
            self.assertEqual(refused['error'], 'invalid_declare', parameters)
        refused = client.request('create', bot='Bad', workspace=str(self.path), declare=[dict(exec_tool, grammar='')])
        self.assertEqual(refused['error'], 'invalid_declare')
        client = self.lead(tool=exec_tool, client=client)
        # Off OpenAI's own API it is a function taking the text, so the
        # model calls it with arguments.
        self.model.call_script = [('exec', {'input': 'text("hi")'})]
        turn = self.submit(client)
        self.started(client, turn)
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertEqual((call['name'], call['arguments']), ('exec', {'input': 'text("hi")'}))
        self.answer(client, turn, output='hi')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        [declared] = [t for t in requests[0]['tools'] if t['name'] == 'exec']
        self.assertEqual((declared['type'], declared['parameters']['required']), ('function', ['input']))
        [answered] = [i for i in requests[-1]['input'] if i.get('call_id') == 'script-0' and 'output' in i]
        self.assertEqual((answered['type'], answered['output']), ('function_call_output', 'hi'))

    def test_a_long_answer_reaches_the_model_whole(self):
        # Nothing bounds an answer but its line, and nothing of it is cut:
        # what to keep is the client's to decide.
        client = self.lead()
        turn = self.submit(client)
        self.started(client, turn)
        long = 'a' * 100_000 + 'z' * 100_000
        self.assertIn('result', self.answer(client, turn, output=long))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), long)

    def test_an_answer_within_the_hold_is_the_result_and_the_turn_never_parks(self):
        client = self.lead()
        turn = self.submit(client)
        started = self.started(client, turn)
        self.assertEqual(started['answered_by'], 'sonny')
        self.assertGreater(started['expires_ms'], time.time() * 1000)
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertEqual({k: call[k] for k in ('bot', 'turn', 'call_id', 'name', 'arguments')},
                         {'bot': 'Lead', 'turn': turn, 'call_id': 'script-0', 'name': 'start_task',
                          'arguments': {'name': 'fix'}})
        self.assertEqual(client.request('tool_calls', tag='other')['result'], {'calls': [], 'next_after': None})
        self.assertEqual(self.answer(client, turn, output='a', error={'code': 'x'})['error'], 'invalid_tool_result')
        self.assertEqual(self.answer(client, turn, error={'code': 'Not Ok'})['error'], 'invalid_tool_result')
        self.assertEqual(self.answer(client, turn, call_id='nope', output='a')['error'], 'no_pending_call')
        self.assertEqual(self.answer(client, turn, bot='Other', output='a')['error'], 'turn_not_found')
        self.assertEqual(self.answer(client, turn, output='started fix')['result'],
                         {'bot': 'Lead', 'turn': turn, 'call_id': 'script-0'})
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), 'started fix')
        self.assertEqual(self.events(client, turn, 'turn_waiting'), [])
        self.assertEqual(client.request('tool_calls', tag='sonny')['result']['calls'], [])
        self.assertEqual(self.answer(client, turn, output='again')['error'], 'stale_turn')

    def steered(self, client, turn):
        """The turn's model requests' inputs, from the one after the steer."""
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        return [r['input'] for r in requests
                if any(i.get('role') == 'user' and i['content'][0]['text'].startswith('steer:')
                       for i in r['input'])]

    def test_a_message_waits_for_a_running_call(self):
        # Live for the hold, then parked: a steer lifts neither, and the
        # turn takes it once the answer is in, as Codex takes a message
        # once the running tool returns.
        client = self.lead()
        turn = self.submit(client)
        self.started(client, turn)
        client.request('submit', bot='Lead', request_id='s', prompt='steer:look', delivery='steer')
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        time.sleep(.5)
        self.assertEqual(self.events(client, turn, 'call_lifted'), [])
        self.assertEqual(self.events(client, turn, 'yield_asked'), [])
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertNotIn('handle', call)
        self.assertIn('result', self.answer(client, turn, output='started fix'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), 'started fix')
        # The steer joined the same turn, after the call's answer.
        [*_, last] = self.steered(client, turn)
        answered = next(n for n, i in enumerate(last) if i.get('call_id') == 'script-0' and 'output' in i)
        steer = next(n for n, i in enumerate(last) if i.get('role') == 'user'
                     and i['content'][0]['text'].startswith('steer:'))
        self.assertLess(answered, steer)

    def test_a_message_asks_once_for_a_call_its_client_may_yield(self):
        # A tool whose client may yield its calls has its client asked to
        # yield, once, live or parked, as Codex's exec yields once a message
        # comes; nothing else moves it, and a client that answers instead
        # has the turn take the steer once the call is answered.
        tool = dict(START, yields=True)
        for hold in (60_000, 0):
            with self.subTest(hold=hold):
                self.setUp()
                client = self.client('echo', settings={'approval_hold_ms': hold})
                created = client.request('create', bot='Lead', workspace=str(self.path), declare=[tool])['result']
                self.assertTrue(created['declared'][0]['yields'])
                self.model.call_script = [('start_task', {'name': 'fix'})]
                turn = self.submit(client)
                self.started(client, turn)
                if not hold:
                    client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
                for steer in ('s1', 's2'):
                    client.request('submit', bot='Lead', request_id=steer, prompt='steer:look', delivery='steer')
                client.receive(lambda m: m.get('event') == 'yield_asked' and m.get('turn') == turn)
                time.sleep(1)
                self.assertEqual(self.events(client, turn, 'yield_asked'), [{'call_id': 'script-0'}])
                self.assertEqual(self.events(client, turn, 'call_lifted'), [])
                self.assertIn('result', self.answer(client, turn, output='started fix'))
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                self.assertEqual(self.output(client), 'started fix')
                [*_, last] = self.steered(client, turn)
                answered = next(n for n, i in enumerate(last) if i.get('call_id') == 'script-0' and 'output' in i)
                steer = next(n for n, i in enumerate(last) if i.get('role') == 'user'
                             and i['content'][0]['text'].startswith('steer:'))
                self.assertLess(answered, steer)
                client.close(kill=True)

    def test_a_call_is_taken_once_so_no_client_runs_it_twice(self):
        client = self.lead(settings={'approval_hold_ms': 0})
        turn = self.submit(client)
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertIsNone(call['taken_ms'])
        take = {'bot': 'Lead', 'turn': turn, 'call_id': 'script-0'}
        self.assertEqual(client.request('take_call', **dict(take, call_id='nope'))['error'], 'no_pending_call')
        self.assertEqual(client.request('take_call', **dict(take, bot='Other'))['error'], 'turn_not_found')
        took = client.request('take_call', **take)['result']
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertEqual(call['taken_ms'], took['taken_ms'])
        again = client.request('take_call', **take)
        self.assertEqual((again['error'], again['taken_ms']), ('call_taken', took['taken_ms']))
        self.assertIn('result', self.answer(client, turn, error={'code': 'tool_outcome_unknown'}))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertIn(client.request('take_call', **take)['error'], ('call_already_answered', 'stale_turn'))

    def test_a_slow_answer_parks_the_turn_and_its_error_is_the_result(self):
        client = self.lead(settings={'approval_hold_ms': 0})
        turn = self.submit(client)
        waiting = client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)['data']
        self.assertEqual((waiting['call_id'], waiting['answer']), ('script-0', 'sonny'))
        # turn_waiting commits as the turn parks; its slot is let go as its
        # task ends, just after.
        deadline = time.monotonic() + 5
        while (stats := client.request('stats')['result'])['active_turns']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        self.assertEqual(stats['waiting_turns'], 1)
        [view] = client.request('turns', bot='Lead', newest=True, limit=1)['result']['turns']
        self.assertEqual(view['waiting_on'], {'call_id': 'script-0', 'answer': 'sonny',
                                              'deadline_ms': waiting['deadline_ms']})
        self.assertEqual(len(client.request('tool_calls', tag='sonny')['result']['calls']), 1)
        answered = self.answer(client, turn, error={'code': 'task_exists', 'detail': 'fix exists'})
        self.assertIn('result', answered)
        self.assertEqual(self.answer(client, turn, output='twice')['error'], 'call_already_answered')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(json.loads(self.output(client)), {'error': 'task_exists', 'detail': 'fix exists'})
        self.assertEqual(len(self.events(client, turn, 'turn_resumed')), 1)

    def answered_pictures(self, hold):
        shot = image()
        part = dict(shot, type='image')
        client = self.lead(settings={'approval_hold_ms': hold})
        turn = self.submit(client)
        if hold:
            self.started(client, turn)
        else:
            client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        self.assertEqual(self.answer(client, turn, output=[dict(image(b'nope'), type='image')])['error'],
                         'invalid_image')
        self.assertEqual(self.answer(client, turn, output=[part] * 21)['error'], 'image_limit')
        self.assertEqual(self.answer(client, turn, output=[{'type': 'video'}])['error'], 'invalid_request')
        # Words and pictures reach the model in the order given.
        self.assertIn('result', self.answer(client, turn, output=[
            {'type': 'text', 'text': 'before'}, part, {'type': 'text', 'text': 'after'}, part]))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        [answered] = [i for i in requests[-1]['input'] if i.get('call_id') == 'script-0' and 'output' in i]
        url = f"data:image/png;base64,{shot['data']}"
        self.assertEqual(answered['output'], [
            {'type': 'input_text', 'text': 'before'}, {'type': 'input_image', 'image_url': url},
            {'type': 'input_text', 'text': 'after'}, {'type': 'input_image', 'image_url': url}])

    def test_an_answer_s_pictures_reach_the_model_after_its_output(self):
        self.answered_pictures(hold=250)

    def test_a_parked_call_s_answer_keeps_its_pictures(self):
        self.answered_pictures(hold=0)

    def test_a_call_nobody_answers_in_time_is_unserved_and_the_turn_goes_on(self):
        # Out of time within the hold, and while parked.
        for expire_ms, parks in ((100, False), (600, True)):
            with self.subTest(expire_ms=expire_ms):
                self.setUp()
                client = self.lead(tool=dict(START, expire_ms=expire_ms))
                turn = self.submit(client)
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                output = json.loads(self.output(client))
                self.assertEqual(output['error'], 'tool_unserved')
                self.assertEqual(bool(self.events(client, turn, 'turn_waiting')), parks)
                self.assertEqual(self.answer(client, turn, output='late')['error'], 'stale_turn')

    def test_a_parked_call_survives_restart_and_interrupt_ends_it(self):
        client = self.lead(settings={'approval_hold_ms': 0})
        turn = self.submit(client)
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        client.close(kill=True)
        client = self.client('echo')
        self.assertEqual(len(client.request('tool_calls', tag='sonny')['result']['calls']), 1)
        self.answer(client, turn, output='after restart')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), 'after restart')
        # A second turn parks, and an interrupt ends it with the call.
        self.model.call_script = [None, ('start_task', {'name': 'next'})]
        turn = client.request('submit', bot='Lead', request_id='u', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        self.assertEqual(client.request('interrupt', bot='Lead', turn=turn)['result']['status'], 'interrupted')
        self.assertEqual(client.request('tool_calls', tag='sonny')['result']['calls'], [])
        self.assertEqual(self.answer(client, turn, call_id='script-1', output='late')['error'], 'stale_turn')

    def test_a_gate_holds_back_a_declared_tool_before_its_answer(self):
        client = self.client('echo')
        refused = client.request('create', bot='Bad', workspace=str(self.path), declare=[START],
                                 approve=['react'], approver='manual')
        self.assertEqual(refused['error'], 'approve_not_in_tools')
        client = self.lead(client=client, approve=['start_task'], approver='manual')
        turn = self.submit(client)
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested'
                                and m.get('turn') == turn)['data']['calls']
        self.assertEqual(call['name'], 'start_task')
        # Not waiting for an answer until it is allowed and starts.
        self.assertEqual(client.request('tool_calls', tag='sonny')['result']['calls'], [])
        client.request('answer', bot='Lead', turn=turn, call_id='script-0', request=1, decision='allow', by='test')
        self.assertEqual(self.started(client, turn)['answered_by'], 'sonny')
        self.answer(client, turn, output='allowed and started')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), 'allowed and started')

    def test_a_later_calls_gate_that_lapses_ends_the_wait_for_an_answer(self):
        client = self.client('echo,shell')
        # The gate's lapse has to come after the answered call starts, which
        # a busy runner can take well over 100 ms to do: the test waits for
        # the start, and the lapse leaves it two seconds.
        self.lead(client=client, tool=dict(START, expire_ms=30_000), approve=['shell'],
                  approver='manual', approve_expire_ms=2000)
        self.model.call_script = [[('start_task', {'name': 'fix'}), ('shell', {'command': 'true'})]]
        turn = self.submit(client)
        self.assertEqual(self.started(client, turn)['call_id'], 'script-0')
        # Ended by the lapse, as a turn waiting on a verdict is, long before
        # the answered call's own time runs out.
        finished = client.finished(turn)['data']
        self.assertEqual((finished['status'], finished['error']), ('interrupted', 'approval_expired'))
        self.assertEqual(json.loads(self.output(client)),
                         {'error': 'tool_unserved', 'detail': "a later call's gate lapsed before the answer"})

    def test_configure_may_gate_a_tool_it_declares_at_once(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path))
        configured = client.request('configure', bot='Lead', declare=[START],
                                    approve=['start_task'], approver='manual')['result']
        self.assertEqual(sorted(configured['changed']), ['declared', 'gates'])

    def test_a_call_that_does_not_fit_is_refused_and_waits_for_nothing(self):
        client = self.lead()
        self.model.call_script = [('start_task', {'name': 1})]
        turn = self.submit(client)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(json.loads(self.output(client))['error'], 'invalid_arguments')
        self.assertNotIn('answered_by', self.events(client, turn, 'tool_started')[0])

    def test_arguments_are_checked_before_the_gate_so_a_call_that_cannot_run_asks_no_one(self):
        titled = dict(START, parameters={
            'type': 'object', 'required': ['name'], 'additionalProperties': False,
            'properties': {'name': {'type': 'string', 'minLength': 1, 'format': 'branch'},
                           'title': {'type': 'string', 'maxLength': 30, 'pattern': '^[A-Z]'}}})
        client = self.lead(tool=titled, approve=['start_task'], approver='manual')
        self.model.call_script = [('start_task', {'name': 'fix', 'title': 'x' * 31})]
        turn = self.submit(client)
        # Refused at once: never announced as waiting, nobody asked.
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(json.loads(self.output(client)),
                         {'error': 'invalid_arguments',
                          'detail': 'start_task: title: at most 30 characters, got 31'})
        self.assertEqual(self.events(client, turn, 'approval_requested'), [])
        self.assertNotIn('waiting_on', self.events(client, turn, 'tool_started')[0])
        # Thirty characters fit, and a keyword the check does not know
        # (`pattern`, `format`) refuses nothing: the call is gated as before.
        # The script runs on from the calls the first turn made.
        self.model.call_script = [('start_task', {'name': 'fix', 'title': 'x' * 31}),
                                  ('start_task', {'name': 'fix', 'title': 'é' * 30})]
        turn = client.request('submit', bot='Lead', request_id='t2', prompt='script')['result']['message']
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested'
                                and m.get('turn') == turn)['data']['calls']
        self.assertEqual(call['name'], 'start_task')

    def test_a_daemon_tools_arguments_are_read_before_its_gate(self):
        client = self.client('echo,shell')
        client.request('create', bot='Lead', workspace=str(self.path), approve=['shell'], approver='manual')
        self.model.call_script = [('shell', {'command': 'true', 'timeout_ms': 0})]
        turn = self.submit(client)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(json.loads(self.output(client))['error'], 'invalid_shell_arguments')
        self.assertEqual(self.events(client, turn, 'approval_requested'), [])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class StepTests(ModelFixture):
    """Steps of an answered call, each put to the bot's gates by the call's client."""
    lead, submit, started, answer, output, events = (
        AnsweredToolTests.lead, AnsweredToolTests.submit, AnsweredToolTests.started,
        AnsweredToolTests.answer, AnsweredToolTests.output, AnsweredToolTests.events)

    def script(self, client=None, tool=EXEC, settings=None, **create):
        client = client or self.client('echo', settings=settings)
        client.request('create', bot='Lead', workspace=str(self.path), declare=[tool], **create)
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = self.submit(client)
        return client, turn, self.started(client, turn)

    def ask(self, client, turn, step='1', name='mcp__chat__send', **params):
        """Send an approve_step without waiting for it; its id, to receive the reply by."""
        client.next_id += 1
        request = dict(id=client.next_id, op='approve_step', bot='Lead', turn=turn, call_id='script-0',
                       step=step, name=name, arguments=params.pop('arguments', {'text': 'hi'}), **params)
        client.process.stdin.write(json.dumps(request) + '\n')
        client.process.stdin.flush()
        return client.next_id

    def reply(self, client, request, timeout=5):
        return client.receive(lambda m: m.get('id') == request, timeout)

    def announced(self, client, turn):
        return client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)['data']

    def verdict(self, client, turn, call_id, decision='allow', **extra):
        return client.request('answer', bot='Lead', turn=turn, call_id=call_id, request=1,
                              decision=decision, by='test', **extra)

    def test_a_tool_takes_steps_only_when_a_client_answers_it(self):
        client = self.client('echo')
        alone = {k: v for k, v in EXEC.items() if k != 'answered_by'}
        refused = client.request('create', bot='Bad', workspace=str(self.path), declare=[alone])
        self.assertEqual(refused['error'], 'invalid_declare')
        created = client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC])['result']
        self.assertTrue(created['declared'][0]['steps'])

    def test_a_step_under_no_gate_runs_at_once(self):
        client, turn, _ = self.script()
        step = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                              name='mcp__docs__read', arguments={'path': 'a'})
        self.assertEqual(step['result'], {'call_id': 'script-0/1', 'decision': 'allow', 'approvals': []})
        self.assertEqual(self.events(client, turn, 'approval_requested'), [])
        self.answer(client, turn, output='read a')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_gated_tool_runs_its_call_at_once_and_waits_for_each_step_s_verdict(self):
        client, turn, started = self.script(approve=['exec'], approver='manual')
        # The call itself waits for no verdict.
        self.assertEqual(started['answered_by'], 'sonny')
        self.assertNotIn('approvals', started)
        request = self.ask(client, turn)
        [call] = self.announced(client, turn)['calls']
        self.assertEqual({k: call[k] for k in ('call_id', 'step_of', 'request', 'gates', 'name', 'node')},
                         {'call_id': 'script-0/1', 'step_of': 'script-0', 'request': 1, 'gates': ['manual'],
                          'name': 'mcp__chat__send', 'node': 0})
        [listed] = client.request('approvals', bot='Lead')['result']['approvals']
        self.assertEqual({k: listed[k] for k in ('call_id', 'step_of', 'name', 'arguments')},
                         {'call_id': 'script-0/1', 'step_of': 'script-0', 'name': 'mcp__chat__send',
                          'arguments': {'text': 'hi'}})
        self.assertNotIn('arguments_cut', listed)
        twice = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                               name='mcp__chat__send', arguments={})
        self.assertEqual(twice['error'], 'step_waiting')
        self.assertEqual(self.verdict(client, turn, 'script-0/1')['result']['pending'], [])
        allowed = self.reply(client, request)['result']
        self.assertEqual((allowed['call_id'], allowed['decision']), ('script-0/1', 'allow'))
        self.assertEqual([(a['tag'], a['by'], a['allow']) for a in allowed['approvals']], [('manual', 'test', True)])
        # A denial's reason is the step's.
        request = self.ask(client, turn, step='2', arguments={'text': 'everyone'})
        self.announced(client, turn)
        self.verdict(client, turn, 'script-0/2', decision='deny', reason='not to everyone')
        denied = self.reply(client, request)['result']
        self.assertEqual((denied['decision'], denied['reason']), ('deny', 'not to everyone'))
        self.assertEqual([(d['call_id'], d['decision']) for d in self.events(client, turn, 'step_decided')],
                         [('script-0/1', 'allow'), ('script-0/2', 'deny')])
        self.assertEqual(client.request('approvals', bot='Lead')['result']['approvals'], [])
        self.answer(client, turn, output='sent once')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.output(client), 'sent once')
        self.assertEqual(client.request('stats')['result']['approval_requests'], 0)

    def test_a_step_whose_arguments_do_not_fit_its_schema_is_refused_before_its_gate(self):
        client, turn, _ = self.script(approve=['exec'], approver='manual')
        schema = {'type': 'object', 'required': ['text'], 'additionalProperties': False,
                  'properties': {'text': {'type': 'string', 'maxLength': 5}}}
        refused = self.reply(client, self.ask(client, turn, arguments={'text': 'everyone'}, parameters=schema))
        self.assertEqual((refused['error'], refused['detail']),
                         ('invalid_arguments', 'mcp__chat__send: text: at most 5 characters, got 8'))
        self.assertEqual(client.request('approvals', bot='Lead')['result']['approvals'], [])
        bad = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='2',
                             name='mcp__chat__send', arguments={'text': 'hi'}, parameters='object')
        self.assertEqual(bad['error'], 'invalid_step')
        # Only recorded, a step is not checked; one that fits is asked about.
        recorded = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='3',
                                  name='mcp__chat__send', arguments={'text': 'everyone'}, parameters=schema,
                                  record=True)
        self.assertEqual(recorded['result']['decision'], 'allow')
        request = self.ask(client, turn, step='4', arguments={'text': 'hi'}, parameters=schema)
        [call] = self.announced(client, turn)['calls']
        self.assertEqual(call['call_id'], 'script-0/4')
        self.verdict(client, turn, 'script-0/4')
        self.assertEqual(self.reply(client, request)['result']['decision'], 'allow')
        self.answer(client, turn, output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_step_of_the_bots_own_tool_is_read_before_its_gate(self):
        client, turn, _ = self.script(client=self.client('echo,shell'), approve=['shell'], approver='manual')
        refused = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                                 name='shell', arguments={'command': 'true', 'timeout_ms': 0})
        self.assertEqual(refused['error'], 'invalid_shell_arguments')
        self.assertEqual(client.request('approvals', bot='Lead')['result']['approvals'], [])
        # A client that runs the step elsewhere, under a field of its own,
        # gives the schema it takes it by: checked by that, not refused.
        shell = next(t for t in client.request('tools')['result']['tools'] if t['name'] == 'shell')['parameters']
        there = {**shell, 'properties': {**shell['properties'], 'machine': {'type': 'string'}}}
        misfit = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='2',
                                name='shell', arguments={'machine': 'mac'}, parameters=there)
        self.assertEqual(misfit['error'], 'invalid_arguments')
        request = self.ask(client, turn, step='3', name='shell', arguments={'command': 'touch made', 'machine': 'mac'},
                           parameters=there)
        [call] = self.announced(client, turn)['calls']
        self.assertEqual((call['call_id'], call['name']), ('script-0/3', 'shell'))
        self.verdict(client, turn, 'script-0/3')
        self.assertEqual(self.reply(client, request)['result']['decision'], 'allow')
        self.answer(client, turn, output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_judge_sees_the_steps_a_turn_was_refused(self):
        client, turn, _ = self.script(approve=['exec'], approver='manual')
        for step, text, decision in (('1', 'everyone', 'deny'), ('2', 'a friend', 'deny'), ('3', 'a friend', 'allow')):
            request = self.ask(client, turn, step=step, arguments={'text': text})
            self.announced(client, turn)
            self.verdict(client, turn, f'script-0/{step}', decision=decision)
            self.reply(client, request)
        # Each decided step carries what it was asked with.
        decided = self.events(client, turn, 'step_decided')
        self.assertEqual([(d['arguments'], d.get('denied')) for d in decided],
                         [('{"text":"everyone"}', True), ('{"text":"a friend"}', True), ('{"text":"a friend"}', None)])
        def refused():
            [prompt] = client.request('prompts', bot='Lead', turn=turn)['result']['prompts']
            return [call['arguments'] for call in prompt['refused']]

        # Allowed later as it was refused, a step's go-ahead is used once it ran.
        self.assertEqual(refused(), ['{"text":"everyone"}', '{"text":"a friend"}'])
        ran = dict(bot='Lead', turn=turn, call_id='script-0', step='3')
        self.assertIn('result', client.request('step_result', failed=True, **ran))
        self.assertEqual(refused(), ['{"text":"everyone"}', '{"text":"a friend"}'])
        request = self.ask(client, turn, step='4', arguments={'text': 'a friend'})
        self.announced(client, turn)
        self.verdict(client, turn, 'script-0/4')
        self.reply(client, request)
        self.assertIn('result', client.request('step_result', **dict(ran, step='4')))
        self.assertEqual(refused(), ['{"text":"everyone"}'])
        self.answer(client, turn, output='sent')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_judge_sees_the_steps_a_turn_ran(self):
        client, turn, _ = self.script(approve=['exec'], approver='manual')
        for step, decision in (('1', 'allow'), ('2', 'allow'), ('3', 'deny')):
            request = self.ask(client, turn, step=step, arguments={'text': step})
            self.announced(client, turn)
            self.verdict(client, turn, f'script-0/{step}', decision=decision)
            self.reply(client, request)

        def result(step, **extra):
            return client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step=step, **extra)

        self.assertEqual(result('1')['result'], {'call_id': 'script-0/1'})
        self.assertEqual(result('2', failed=True)['result'], {'call_id': 'script-0/2'})
        # Told twice, the first stands.
        self.assertEqual(result('2')['result'], {'call_id': 'script-0/2'})
        self.assertEqual(result('3')['error'], 'no_allowed_step')
        self.assertEqual(result('4')['error'], 'no_allowed_step')
        calls = client.request('prompts', bot='Lead', turn=turn)['result']['calls']
        steps = [(c['call_id'], c['name'], c['arguments'], c['done'], c.get('failed')) for c in calls
                 if c['call_id'].startswith('script-0/')]
        self.assertEqual(steps, [('script-0/1', 'mcp__chat__send', '{"text":"1"}', True, None),
                                 ('script-0/2', 'mcp__chat__send', '{"text":"2"}', True, True)])
        self.assertEqual([e['call_id'] for e in self.events(client, turn, 'step_completed')],
                         ['script-0/1', 'script-0/2'])
        self.answer(client, turn, output='sent')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(result('1')['error'], 'stale_turn')

    def test_a_step_s_wait_stops_its_call_s_time(self):
        # The call has 600 ms and its turn parks at once; its step waits
        # longer than that, and the call's time runs on only after.
        for answered in (True, False):
            with self.subTest(answered=answered):
                self.setUp()
                client, turn, _ = self.script(tool=dict(EXEC, expire_ms=600), settings={'approval_hold_ms': 0},
                                              approve=['exec'], approver='manual')
                began = time.monotonic()
                request = self.ask(client, turn)
                self.announced(client, turn)
                time.sleep(1.0)
                self.verdict(client, turn, 'script-0/1')
                self.assertEqual(self.reply(client, request)['result']['decision'], 'allow')
                if answered:
                    self.assertIn('result', self.answer(client, turn, output='done'))
                    self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                    self.assertEqual(self.output(client), 'done')
                else:
                    # Unanswered, the call runs out of what was left of its time.
                    self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                    self.assertGreater(time.monotonic() - began, 1.0)
                    self.assertEqual(json.loads(self.output(client))['error'], 'tool_unserved')

    def test_a_message_lifts_a_call_once_a_step_of_it_waits_on_a_gate(self):
        # The tool does not lift; its step's wait for a verdict does, as a
        # gated call's does, whether the message came first or the step.
        for first in ('step', 'message'):
            with self.subTest(first=first):
                self.setUp()
                client, turn, _ = self.script(settings={'approval_hold_ms': 0}, approve=['exec'],
                                              approver='manual')
                client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
                if first == 'message':
                    client.request('submit', bot='Lead', request_id='s', prompt='steer:look', delivery='steer')
                    time.sleep(.3)
                    self.assertEqual(self.events(client, turn, 'call_lifted'), [])
                self.ask(client, turn)
                self.announced(client, turn)
                if first == 'step':
                    client.request('submit', bot='Lead', request_id='s', prompt='steer:look', delivery='steer')
                lifted = client.receive(lambda m: m.get('event') == 'call_lifted' and m.get('turn') == turn)['data']
                self.assertEqual((lifted['call_id'], lifted['waits_for']), ('script-0', 'answer'))
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                client.close(kill=True)

    def test_a_step_whose_gate_lapses_is_denied_and_its_turn_goes_on(self):
        client, turn, _ = self.script(approve=['exec'], approver='manual', approve_expire_ms=300)
        request = self.ask(client, turn)
        denied = self.reply(client, request)['result']
        self.assertEqual((denied['decision'], denied['reason'], denied['expired']),
                         ('deny', 'not reviewed: no verdict', True))
        self.assertEqual(self.verdict(client, turn, 'script-0/1')['error'], 'no_pending_approval')
        self.answer(client, turn, output='nothing sent')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_an_answer_to_the_call_ends_its_waiting_steps(self):
        client, turn, _ = self.script(approve=['exec'], approver='manual')
        request = self.ask(client, turn)
        self.announced(client, turn)
        self.assertIn('result', self.answer(client, turn, output='gave up'))
        # Its `approve_step` is told how it ended, as a denial says it.
        told = self.reply(client, request)['result']
        self.assertEqual((told['decision'], told['reason']), ('deny', 'the call was answered first'))
        [ended] = self.events(client, turn, 'step_decided')
        self.assertEqual((ended['decision'], ended['reason']), ('deny', 'the call was answered first'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('approvals', bot='Lead')['result']['approvals'], [])

    def test_a_step_goes_with_the_client_that_asked(self):
        daemon = SocketClient(self.binary, self.path / 'state.sqlite', self.url, 'echo')
        self.addCleanup(daemon.close)
        daemon.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC],
                       approve=['exec'], approver='manual')
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = daemon.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        deadline = time.monotonic() + 5
        while not daemon.request('tool_calls', tag='sonny')['result']['calls']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        asker = Connection(daemon.socket_path)
        asker.socket.sendall((json.dumps(dict(id=1, op='approve_step', bot='Lead', turn=turn, call_id='script-0',
                                              step='1', name='mcp__chat__send', arguments={})) + '\n').encode())
        while not daemon.request('approvals', bot='Lead')['result']['approvals']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        asker.close()
        while daemon.request('approvals', bot='Lead')['result']['approvals']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        events = daemon.request('events', bot='Lead', after=0, limit=256)['result']['events']
        [ended] = [e['data'] for e in events if e['event'] == 'step_decided']
        self.assertEqual((ended['decision'], ended['reason']), ('deny', 'its client stopped waiting'))
        self.assertIn('result', daemon.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='ok'))
        self.assertEqual(daemon.finished(turn)['data']['status'], 'completed')

    def test_a_pause_admits_no_take_and_no_step_until_resume(self):
        # A call parked for its client's answer, then a pause: neither
        # taking the call to run it nor a new step of it gets in while the
        # pause holds; both do once it is lifted.
        client, turn, _ = self.script(settings={'approval_hold_ms': 0})
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        self.assertTrue(client.request('pause', reason='look first')['result']['changed'])
        take = {'bot': 'Lead', 'turn': turn, 'call_id': 'script-0'}
        step = dict(take, step='1', name='mcp__docs__read', arguments={'path': 'a'})
        self.assertEqual(client.request('take_call', **take)['error'], 'daemon_paused')
        self.assertEqual(client.request('approve_step', **step)['error'], 'daemon_paused')
        [call] = client.request('tool_calls', tag='sonny')['result']['calls']
        self.assertIsNone(call['taken_ms'])
        rows = client.request('audit', bot='Lead')['result']['rows']
        self.assertEqual([row['step'] for row in rows], [None])
        self.assertTrue(client.request('resume')['result']['changed'])
        self.assertIn('taken_ms', client.request('take_call', **take)['result'])
        self.assertEqual(client.request('approve_step', **step)['result']['decision'], 'allow')
        self.assertIn('result', self.answer(client, turn, output='read a'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_step_allowed_while_paused_waits_for_resume(self):
        # A step put to its gate before the pause, of a call parked for its
        # answer: a verdict that lands while paused does not let it run.
        client, turn, _ = self.script(settings={'approval_hold_ms': 0}, approve=['exec'], approver='manual')
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        request = self.ask(client, turn)
        self.announced(client, turn)
        client.request('pause', reason='look first')
        self.verdict(client, turn, 'script-0/1')
        with self.assertRaises(queue.Empty):
            self.reply(client, request, timeout=1)
        client.request('resume')
        allowed = self.reply(client, request)['result']
        self.assertEqual((allowed['call_id'], allowed['decision']), ('script-0/1', 'allow'))
        self.assertIn('result', self.answer(client, turn, output='sent after resume'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_step_naming_a_tool_its_client_answers_is_decided_as_the_model_s_call_of_it(self):
        # A script calls the bot's other declared tools as steps, as Sonny's
        # scripts call its own: each decided as the same call from the model.
        client = self.client('echo')
        memory = {'name': 'memory', 'description': 'Keep facts.', 'kind': 'file',
                  'parameters': {'type': 'object', 'properties': {'save': {'type': 'string'}},
                                 'additionalProperties': False},
                  'answered_by': 'sonny'}
        client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC, START, memory],
                       approve=['start_task'], approver='manual')
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = self.submit(client)
        self.started(client, turn)
        step = dict(bot='Lead', turn=turn, call_id='script-0')
        # Read as its tool takes it, before anything else.
        misfit = client.request('approve_step', **step, step='1', name='memory', arguments={'nope': 1})
        self.assertEqual(misfit['error'], 'invalid_arguments')
        # Under no gate: allowed at once.
        allowed = client.request('approve_step', **step, step='2', name='memory',
                                 arguments={'save': 'make builds it'})['result']
        self.assertEqual(allowed['decision'], 'allow')
        # One its gate names waits for that gate's verdict.
        request = self.ask(client, turn, step='3', name='start_task', arguments={'name': 'fix'})
        [call] = self.announced(client, turn)['calls']
        self.assertEqual((call['call_id'], call['name'], call['gates']), ('script-0/3', 'start_task', ['manual']))
        self.verdict(client, turn, 'script-0/3')
        self.assertEqual(self.reply(client, request)['result']['decision'], 'allow')
        for ran in ('2', '3'):
            client.request('step_result', **step, step=ran, failed=False)
        self.answer(client, turn, output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Each a row of its own in the audit trail, as its tool declares it.
        rows = client.request('audit', bot='Lead')['result']['rows']
        steps = {row['step']: row for row in rows if row['step'] is not None}
        self.assertEqual(sorted(steps), ['2', '3'])
        self.assertEqual((steps['2']['tool'], steps['2']['kind']), ('memory', 'file'))
        self.assertEqual(steps['3']['tool'], 'start_task')

    def test_a_step_is_refused_what_its_call_would_refuse(self):
        client, turn, _ = self.script(tool=EXEC)
        ask = dict(bot='Lead', turn=turn, call_id='script-0', step='1', name='mcp__chat__send', arguments={})
        for change, error in [({'step': 'a b'}, 'invalid_step'), ({'name': ''}, 'invalid_step'), ({'name': 'x' * 513}, 'invalid_step'),
                              ({'arguments': []}, 'invalid_step'),
                              ({'arguments': {'text': 'x' * (768 * 1024)}}, 'step_arguments_limit'),
                              ({'call_id': 'nope'}, 'no_pending_call'), ({'bot': 'Other'}, 'turn_not_found')]:
            self.assertEqual(client.request('approve_step', **(ask | change))['error'], error, change)
        self.answer(client, turn, output='ok')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('approve_step', **ask)['error'], 'stale_turn')
        # A tool that takes no steps.
        self.setUp()
        client = self.lead()
        turn = self.submit(client)
        self.started(client, turn)
        self.assertEqual(client.request('approve_step', **(ask | {'turn': turn}))['error'], 'invalid_step')


if __name__ == '__main__':
    unittest.main()
