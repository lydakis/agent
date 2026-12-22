"""A turn ended by an act, as Pi's `terminate`: a round whose every result
carries the end mark ends the turn with no further model call. A declared
tool's fixed result carries it when declared `ends_turn`, and `close_agent`
closing the calling agent carries it. Such a turn has no reply, but one that
closed its own agent hands back the last text it wrote. Each provider family's
route is covered: Responses over HTTP and over a WebSocket, and Anthropic
Messages."""
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path

from bench.runtime_client import Client, node_item
from tests import test_runtime
from tests.test_responses_socket import serve
from tests.test_runtime import UNTOLD

DONE = {'name': 'done_here', 'description': 'End the turn.', 'result': 'Ended.', 'ends_turn': True,
        'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': False}}
NOTE = {'name': 'note_it', 'description': 'Note something.', 'result': 'Noted.',
        'parameters': {'type': 'object', 'properties': {'text': {'type': 'string'}},
                       'required': ['text'], 'additionalProperties': False}}


def calls(*called):
    return 'calls:' + json.dumps([[name, arguments] for name, arguments in called])


def requests(model):
    taken = []
    while not model.requests.empty():
        taken.append(model.requests.get_nowait())
    return taken


def ended(client, bot, turn):
    """The turn's end as `turn_finished` tells it, and its text as `wait` gives it."""
    end = client.finished(turn)['data']
    answer = client.request('wait', handles=[f'{bot}/{turn}'], timeout_ms=1000)['result']
    return end, answer['results'][f'{bot}/{turn}']


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class ResponsesEndTurnTests(test_runtime.ModelFixture):
    def test_a_declared_result_marked_to_end_ends_the_turn_with_no_other_call(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE])
        # Words the model wrote beside the call are not the turn's answer.
        self.model.script_says = 'Nothing to add.'
        self.model.call_script = [('done_here', {})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        end, answer = ended(client, 'Lead', turn)
        self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
        self.assertEqual(answer['text'], '', answer)
        self.assertEqual(len(requests(self.model)), 1)
        # The next turn goes on from the result, as after any call.
        self.model.script_says = None
        again = client.request('submit', bot='Lead', request_id='2', prompt='hello')['result']['message']
        end, answer = ended(client, 'Lead', again)
        self.assertNotIn('ended_by_call', end)
        self.assertEqual(answer['text'], 'reply:hello')
        sent = requests(self.model)[-1]['input']
        self.assertEqual([i.get('type') for i in sent[-2:]], ['function_call_output', None])

    def test_a_round_with_any_result_unmarked_goes_on(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE, NOTE])
        # Beside another call's result, and as a call that failed: each
        # round goes on to another model call.
        self.model.call_script = [[('done_here', {}), ('note_it', {'text': 'x'})],
                                  ('done_here', {'extra': 1})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        end, answer = ended(client, 'Lead', turn)
        self.assertEqual(end['status'], 'completed', end)
        self.assertNotIn('ended_by_call', end)
        self.assertEqual(answer['text'], 'done')
        self.assertEqual(len(requests(self.model)), 3)

    def test_two_marked_results_in_one_round_end_it(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE])
        self.model.call_script = [[('done_here', {}), ('done_here', {})]]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        end, _ = ended(client, 'Lead', turn)
        self.assertTrue(end.get('ended_by_call'), end)
        self.assertEqual(len(requests(self.model)), 1)

    def test_a_steer_that_joins_meanwhile_still_gets_its_round(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE])
        self.model.call_script = [('done_here', {})]
        self.model.hold_script_at = 0
        self.model.script_held, self.model.script_release = threading.Event(), threading.Event()
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        self.assertTrue(self.model.script_held.wait(timeout=10))
        client.request('submit', bot='Lead', request_id='s', prompt='steer:look', delivery='steer')
        self.model.script_release.set()
        end, answer = ended(client, 'Lead', turn)
        self.assertEqual(end['status'], 'completed', end)
        self.assertNotIn('ended_by_call', end)
        self.assertEqual(answer['text'], 'done')
        self.assertEqual(len(requests(self.model)), 2)

    def test_a_steer_with_no_room_to_join_leaves_the_round_s_ending_as_it_was(self):
        # 4 KiB of context keeps 3 KiB for the running turn: a 3.5 KiB steer
        # cannot join it, so the round that ended the turn still ends it.
        client = self.client('echo', settings={**UNTOLD, 'context_bytes': 4096})
        client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE])
        self.model.call_script = [('done_here', {})]
        self.model.hold_script_at = 0
        self.model.script_held, self.model.script_release = threading.Event(), threading.Event()
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        self.assertTrue(self.model.script_held.wait(timeout=10))
        steer = client.request('submit', bot='Lead', request_id='s', prompt='x' * 3500,
                               delivery='steer')['result']['message']
        self.model.script_release.set()
        end, answer = ended(client, 'Lead', turn)
        self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
        self.assertEqual(answer['text'], '')
        # The steer runs as its own turn after.
        self.assertEqual(client.finished(steer)['data']['status'], 'completed')
        self.assertEqual(len(requests(self.model)), 2)

    def test_ends_turn_marks_a_fixed_result_never_an_answer(self):
        client = self.client('echo')
        refused = client.request('create', bot='Bad', workspace=str(self.path),
                                 declare=[dict(DONE, result='ok', answered_by='sonny')])
        self.assertEqual(refused['error'], 'invalid_declare', refused)
        created = client.request('create', bot='Lead', workspace=str(self.path), declare=[DONE])['result']
        self.assertTrue(created['declared'][0]['ends_turn'])

    def test_a_marked_tool_a_set_gives_ends_the_turn_as_its_own_would(self):
        client = self.client('echo')
        refused = client.request('declare_set', set='bad', tools=[{k: v for k, v in DONE.items() if k != 'result'} | {'answered_by': 'sonny'}])
        self.assertEqual(refused['error'], 'invalid_declare', refused)
        client.request('declare_set', set='agent', tools=[DONE])
        client.request('create', bot='Lead', workspace=str(self.path), sets=['agent'])
        self.model.call_script = [('done_here', {})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        end, answer = ended(client, 'Lead', turn)
        self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
        self.assertEqual((answer['text'], len(requests(self.model))), ('', 1))

    def test_closing_itself_ends_the_turn_and_closing_another_does_not(self):
        client = self.client('echo,close_agent')
        lead = client.request('create', bot='shop.lead', workspace=str(self.path),
                              settings={'namespace': 'shop'})['result']
        client.request('create', bot='shop.fix', workspace=str(self.path), settings={'namespace': 'shop'},
                       created_by='shop.lead', created_by_id=lead['bot_id'])
        turn = client.request('submit', bot='shop.lead', request_id='1',
                              prompt=calls(('close_agent', {'name': 'shop.fix'})))['result']['message']
        end, _ = ended(client, 'shop.lead', turn)
        self.assertNotIn('ended_by_call', end)
        self.assertEqual(len(requests(self.model)), 2)
        turn = client.request('submit', bot='shop.lead', request_id='2',
                              prompt=calls(('close_agent', {'name': 'shop.lead'})))['result']['message']
        end, answer = ended(client, 'shop.lead', turn)
        self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
        self.assertEqual(answer['text'], '')
        self.assertNotIn('reply_node', end)
        self.assertEqual(len(requests(self.model)), 1)
        self.assertTrue(client.request('inspect', bot='shop.lead')['result']['closed_ms'])

    def test_closing_itself_hands_back_the_last_text_of_the_turn(self):
        client = self.client('echo,close_agent')
        close = ('close_agent', {'name': 'Fix'})
        # The turn's rounds, the words beside each call, and its reply.
        cases = [
            ('beside the close', [close], ['Fixed.'], 'Fixed.'),
            ('a round earlier', [('echo', {'text': 'x'}), close], ['Fixed.', ''], 'Fixed.'),
            ('the last of two', [('echo', {'text': 'x'}), close], ['Looking.', 'Fixed.'], 'Fixed.'),
            # Nothing written in this turn: never an earlier turn's words.
            ('none', [close], [''], ''),
            # Closed, the agent hands its words back whichever call ends it.
            ('beside end_turn', [[close, ('done_here', {})]], ['Fixed.'], 'Fixed.'),
            ('then end_turn', [[close, ('echo', {'text': 'x'})], ('done_here', {})], ['Fixed.', ''], 'Fixed.'),
            # Open again for its next turn, `done_here` alone says nothing.
            ('end_turn alone', [('done_here', {})], ['Fixed.'], ''),
        ]
        client.request('create', bot='Fix', workspace=str(self.path), declare=[DONE])
        self.model.script_ids_per_turn = True
        for name, rounds, says, text in cases:
            with self.subTest(name):
                self.model.call_script, self.model.script_says = rounds, says
                turn = client.request('submit', bot='Fix', request_id=name.replace(' ', '-'), prompt='script')['result']['message']
                end, answer = ended(client, 'Fix', turn)
                self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
                self.assertEqual(answer['text'], text, answer)
                self.assertEqual('reply_node' in end, bool(text), end)
                if text:
                    read = client.request('history_items', bot='Fix', nodes=[end['reply_node']])['result']
                    self.assertIn(text, json.dumps(read['items'][0]['item']))
                self.assertEqual(len(requests(self.model)), len(rounds))


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class SocketEndTurnTests(unittest.TestCase):
    def test_a_marked_result_ends_the_turn_on_the_connection_and_the_next_continues(self):
        root = Path(__file__).resolve().parent.parent
        server = serve(self)
        server.call, server.says = 'done_here', 'Nothing to add.'
        with tempfile.TemporaryDirectory(dir=root / '.local') as directory:
            client = Client(root / '.local/target/release/agent', Path(directory) / 'agent.db',
                            f'http://127.0.0.1:{server.server_address[1]}/v1', family='responses-ws')
            self.addCleanup(client.close)
            client.request('create', bot='Bob', workspace=directory, declare=[dict(DONE, parameters={
                'type': 'object', 'properties': {'text': {'type': 'string'}}})])
            turn = client.request('submit', bot='Bob', request_id='r1', prompt='hello')['result']['message']
            end, answer = ended(client, 'Bob', turn)
            self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
            self.assertEqual(answer['text'], '')
            self.assertEqual(len(server.requests), 1)
            usage = [e for e in client.saved if e.get('event') == 'usage' and e.get('turn') == turn]
            self.assertEqual(len(usage), 1)
            # The next turn continues the same response chain with the
            # result and its prompt.
            server.call, server.says = 'echo', ''
            again = client.request('submit', bot='Bob', request_id='r2', prompt='again')['result']['message']
            self.assertEqual(client.finished(again)['data']['status'], 'completed')
            second = server.requests[1][1]
            self.assertEqual(second.get('previous_response_id'), 'resp_1')
            self.assertEqual([i.get('type') for i in second['input']], ['function_call_output', None])

    def test_closing_itself_hands_back_the_text_beside_the_call(self):
        root = Path(__file__).resolve().parent.parent
        server = serve(self)
        server.call, server.arguments, server.says = 'close_agent', {'name': 'Bob'}, 'Fixed.'
        with tempfile.TemporaryDirectory(dir=root / '.local') as directory:
            client = Client(root / '.local/target/release/agent', Path(directory) / 'agent.db',
                            f'http://127.0.0.1:{server.server_address[1]}/v1', family='responses-ws',
                            tools='echo,close_agent')
            self.addCleanup(client.close)
            client.request('create', bot='Bob', workspace=directory)
            turn = client.request('submit', bot='Bob', request_id='r1', prompt='hello')['result']['message']
            end, answer = ended(client, 'Bob', turn)
            self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
            self.assertEqual(answer['text'], 'Fixed.')


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class AnthropicEndTurnTests(test_runtime.AnthropicRuntimeTests):
    # Only this class's own tests: the base class's run where it is defined.
    def test_a_marked_result_ends_the_turn_and_the_text_beside_it_is_no_answer(self):
        client, model, path = self.start(tools='echo,shell,close_agent')
        client.request('create', bot='Bob', workspace=str(path), declare=[DONE])
        model.says = 'Nothing to add.'
        turn = client.request('submit', bot='Bob', request_id='1', prompt=calls(('done_here', {})))['result']['message']
        end, answer = ended(client, 'Bob', turn)
        self.assertEqual((end['status'], end.get('ended_by_call')), ('completed', True), end)
        self.assertEqual(answer['text'], '')
        self.assertEqual(len(requests(model)), 1)
        usage = [e for e in client.saved if e.get('event') == 'usage' and e.get('turn') == turn]
        self.assertEqual(len(usage), 1)
        # The next turn sends the result, then its prompt, and is answered.
        model.says = None
        again = client.request('submit', bot='Bob', request_id='2', prompt='hello')['result']['message']
        end, answer = ended(client, 'Bob', again)
        self.assertEqual(end['status'], 'completed', end)
        self.assertNotIn('ended_by_call', end)
        sent = requests(model)[-1]['messages']
        self.assertEqual([(m['role'], m['content'][0]['type']) for m in sent[-2:]],
                         [('user', 'tool_result'), ('user', 'text')])
        # Closing itself ends the turn too, and hands back what it wrote.
        model.says = 'Fixed.'
        turn = client.request('submit', bot='Bob', request_id='3',
                              prompt=calls(('close_agent', {'name': 'Bob'})))['result']['message']
        end, answer = ended(client, 'Bob', turn)
        self.assertTrue(end.get('ended_by_call'), end)
        self.assertEqual(answer['text'], 'Fixed.')
        self.assertEqual(len(requests(model)), 1)


# The base class's own tests run in test_runtime; here only the new ones.
for name in [n for n in dir(test_runtime.AnthropicRuntimeTests) if n.startswith('test_')]:
    if name not in AnthropicEndTurnTests.__dict__:
        setattr(AnthropicEndTurnTests, name, None)


if __name__ == '__main__':
    unittest.main()
