"""A turn at another effort than its bot's, on a model that takes a change
of effort inside the conversation, keeps the bot's effort on the request
and says the change where the turn starts, so the cache holds."""
import os
import unittest

from bench.runtime_client import Client
from bench.targets import clean_env
from tests import test_runtime
from tests.test_runtime import AnthropicModel, Model, ModelFixture, is_summary, unmarked

RUNTIME = unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1',
                              'set AGENT_TEST_RUNTIME=1 after a Rust release build')


class Turns:
    def turn(self, client, request_id, **effort):
        turn = client.request('submit', bot='Bob', request_id=request_id, prompt=request_id,
                              **effort)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return self.model.requests.get(timeout=3)


@RUNTIME
class ClaudeEffortMarkTests(Turns, ModelFixture):
    handler = AnthropicModel

    def anthropic(self, model):
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model=model, key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), effort='high'))
        return client

    def test_a_boosted_turn_keeps_the_bots_effort_and_marks_where_it_starts(self):
        client = self.anthropic('claude-opus-5-5')
        plain = self.turn(client, 'one')
        self.assertEqual(plain['output_config'], {'effort': 'high'})
        self.assertNotIn('system', [m['role'] for m in plain['messages']])
        boosted = self.turn(client, 'two', effort='max')
        self.assertEqual(boosted['output_config'], {'effort': 'high'})
        messages = boosted['messages']
        self.assertEqual(messages[-2], {'role': 'system', 'content': [], 'output_config': {'effort': 'max'}})
        self.assertEqual(messages[-1]['role'], 'user')
        # What the plain turn sent is still the boosted one's start.
        self.assertEqual(unmarked(messages[:len(plain['messages'])]), unmarked(plain['messages']))
        back = self.turn(client, 'three')
        self.assertEqual(back['output_config'], {'effort': 'high'})
        self.assertEqual([m['output_config']['effort'] for m in back['messages'] if m['role'] == 'system'],
                         ['max', 'high'])
        self.assertEqual(back['messages'][-2]['role'], 'system')
        # The boosted turn's request is the start of the next one's: the
        # change stays where it was said.
        self.assertEqual(unmarked(back['messages'][:len(messages)]), unmarked(messages))

    def test_a_fork_keeps_the_marks_of_the_turns_it_shares_after_its_source_goes(self):
        client = self.anthropic('claude-opus-5-5')
        self.turn(client, 'one', effort='max')
        checkpoint = client.request('inspect', bot='Bob')['result']['head']
        self.assertIn('result', client.request('fork', source='Bob', checkpoint=checkpoint, bot='Fork',
                                               workspace=str(self.path)))
        self.assertIn('result', client.request('delete', bot='Bob'))
        turn = client.request('submit', bot='Fork', request_id='two', prompt='two')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        request = self.model.requests.get(timeout=3)
        self.assertEqual(request['output_config'], {'effort': 'high'})
        self.assertEqual([m['output_config']['effort'] for m in request['messages'] if m['role'] == 'system'],
                         ['max', 'high'])

    def test_a_model_without_it_runs_the_turn_at_its_own_effort(self):
        client = self.anthropic('synthetic-claude')
        self.turn(client, 'one')
        boosted = self.turn(client, 'two', effort='max')
        self.assertEqual(boosted['output_config'], {'effort': 'max'})
        back = self.turn(client, 'three')
        self.assertEqual(back['output_config'], {'effort': 'high'})
        self.assertNotIn('system', [m['role'] for m in back['messages']])


@RUNTIME
class ResponsesEffortMarkTests(Turns, ModelFixture):
    handler = Model

    def responses(self, model, settings=None):
        self.model.models = (model,)
        client = Client(self.binary, self.path / 'state.sqlite', self.url, model=model, settings=settings)
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), effort='high'))
        return client

    def test_a_boosted_turn_keeps_the_bots_effort_and_updates_the_configuration(self):
        client = self.responses('gpt-6-sol')
        plain = self.turn(client, 'one')
        self.assertEqual(plain['reasoning']['effort'], 'high')
        boosted = self.turn(client, 'two', effort='xhigh')
        self.assertEqual(boosted['reasoning']['effort'], 'high')
        self.assertEqual(boosted['input'][-2], {'type': 'configuration_update', 'reasoning': {'effort': 'xhigh'}})
        self.assertEqual(boosted['input'][-1]['role'], 'user')
        self.assertEqual(boosted['input'][:len(plain['input'])], plain['input'])
        back = self.turn(client, 'three')
        self.assertEqual(back['reasoning']['effort'], 'high')
        self.assertEqual([i['reasoning']['effort'] for i in back['input'] if i.get('type') == 'configuration_update'],
                         ['xhigh', 'high'])
        self.assertEqual(back['input'][:len(boosted['input'])], boosted['input'])

    def test_a_window_keeps_room_for_its_marks_within_the_item_limit(self):
        client = self.responses('gpt-6-sol', settings={'context_items': 6})
        for n in range(8):
            turn = client.request('submit', bot='Bob', request_id=f't{n}', prompt=f'turn {n}',
                                  **({'effort': 'xhigh'} if n % 2 else {}))['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get_nowait())
        work = [r for r in requests if not is_summary(r)]
        self.assertTrue(any(i.get('type') == 'configuration_update' for r in work for i in r['input']))
        self.assertTrue(all(len(r['input']) <= 6 for r in work), [len(r['input']) for r in work])

    def test_max_is_sent_and_a_refusal_does_not_strip_the_replayed_reasoning(self):
        client = self.responses('synthetic-model')
        reasoning = {'type': 'reasoning', 'summary': [], 'encrypted_content': 'opaque'}
        self.model.history_reasoning = reasoning
        self.turn(client, 'first')
        self.model.history_reasoning = None
        for name, refusal in [
                ('param', b'{"error":{"param":"reasoning.effort","message":"Unsupported value: max"}}'),
                ('root', b'{"param":"effort","message":"Unsupported value"}')]:
            self.model.effort_refusal = refusal
            turn = client.request('submit', bot='Bob', request_id=name, prompt=name, effort='max')['result']['message']
            end = client.finished(turn)['data']
            self.assertEqual((end['status'], end['error']), ('failed', 'provider_effort_refused'))
            sent = self.model.requests.get(timeout=3)
            self.assertEqual(sent['reasoning']['effort'], 'max')
            self.assertIn(reasoning, sent['input'])
            self.assertTrue(self.model.requests.empty())
        self.model.effort_refusal = None
        back = self.turn(client, 'again')
        self.assertEqual(back['reasoning']['effort'], 'high')
        self.assertIn(reasoning, back['input'])

    def test_an_earlier_model_runs_the_turn_at_its_own_effort(self):
        client = self.responses('synthetic-model')
        self.turn(client, 'one')
        boosted = self.turn(client, 'two', effort='xhigh')
        self.assertEqual(boosted['reasoning']['effort'], 'xhigh')
        self.assertFalse([i for i in boosted['input'] if i.get('type') == 'configuration_update'])


def developer(item):
    """A developer message's text, or None for any other item."""
    if item.get('role') != 'developer':
        return None
    return item['content'][0]['text']


@RUNTIME
class PersistentModeTests(Turns, ModelFixture):
    """GPT-6.3 Astra's persistent effort, as Codex runs it: `disabled` on
    the wire, the mode's instructions where it starts and a notice where it
    stops, each turn's budget, and the time after the window on each call."""
    handler = Model

    def responses(self, model, effort):
        self.model.models = (model,)
        client = Client(self.binary, self.path / 'state.sqlite', self.url, model=model)
        self.addCleanup(client.close)
        return client, client.request('create', bot='Bob', workspace=str(self.path), effort=effort)

    def test_a_persistent_turn_says_the_mode_its_budget_and_the_time(self):
        client, created = self.responses('gpt-6.3-astra', 'high')
        self.assertIn('result', created)
        plain = self.turn(client, 'one')
        self.assertEqual(plain['reasoning']['effort'], 'high')
        self.assertEqual([developer(i) for i in plain['input'][1:] if developer(i)], [])
        persistent = self.turn(client, 'two', effort='persistent')
        # The bot's own effort stays on the request, and its cache with it.
        self.assertEqual(persistent['reasoning']['effort'], 'high')
        added = persistent['input'][len(plain['input']):]
        self.assertEqual(added[1], {'type': 'configuration_update', 'reasoning': {'effort': 'disabled'}})
        self.assertTrue(developer(added[2]).startswith('<persistent_mode>\n## Overview\n\nYou are now in persistent mode'))
        self.assertRegex(developer(added[3]), r'(?s)^<developer_instructions># Instructions\n\nBe extremely persistent\..*'
                         r'</developer_instructions>\n\nThe task deadline is \d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC\.$')
        self.assertEqual(added[4]['role'], 'user')
        self.assertRegex(developer(added[5]),
                         r'^<current_time_reminder>It is \d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC\.</current_time_reminder>$')
        self.assertEqual(len(added), 6)
        self.assertEqual(persistent['input'][:len(plain['input'])], plain['input'])
        back = self.turn(client, 'three')
        self.assertEqual(back['reasoning']['effort'], 'high')
        # All the persistent turn said stays where it was said, but the time.
        self.assertEqual(back['input'][:len(persistent['input']) - 1], persistent['input'][:-1])
        stopped = back['input'][len(persistent['input']) - 1:]
        self.assertEqual(stopped[1], {'type': 'configuration_update', 'reasoning': {'effort': 'high'}})
        self.assertEqual(developer(stopped[2]),
                         '<persistent_mode>\nThe previously provided persistent-mode instructions no longer apply.\n</persistent_mode>')
        self.assertEqual(developer(stopped[3]), 'The previous reasoning budget and deadline no longer apply.')
        self.assertEqual(stopped[4]['role'], 'user')
        self.assertEqual(len(stopped), 5)

    def test_a_persistent_bot_sends_disabled_and_the_mode_from_its_first_turn(self):
        client, created = self.responses('gpt-6.3-astra', 'persistent')
        self.assertIn('result', created)
        first = self.turn(client, 'one')
        self.assertEqual(first['reasoning']['effort'], 'disabled')
        texts = [developer(i) for i in first['input']]
        # Its permissions go first, as Codex's initial context opens with them.
        self.assertTrue(texts[0].startswith('<permissions instructions>'))
        self.assertTrue(texts[1].startswith('<persistent_mode>'))
        self.assertTrue(texts[2].startswith('<developer_instructions># Instructions'))
        self.assertEqual(first['input'][3]['role'], 'user')
        self.assertTrue(texts[4].startswith('<current_time_reminder>'))
        second = self.turn(client, 'two')
        # The next turn has its own budget, and the mode is not said again.
        texts = [developer(i) or '' for i in second['input']]
        self.assertEqual(sum(t.startswith('<persistent_mode>') for t in texts), 1)
        self.assertEqual(sum(t.startswith('<developer_instructions># Instructions') for t in texts), 2)
        self.assertEqual(sum(t.startswith('<current_time_reminder>') for t in texts), 1)

    def test_a_model_that_does_not_serve_it_is_refused_before_any_call(self):
        client, created = self.responses('gpt-6-sol', 'persistent')
        self.assertEqual(created['error'], 'invalid_effort')
        created = client.request('create', bot='Bob', workspace=str(self.path), effort='high')
        self.assertIn('result', created)
        turn = client.request('submit', bot='Bob', request_id='p', prompt='p', effort='persistent')['result']['message']
        end = client.finished(turn)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'invalid_effort'))
        self.assertTrue(self.model.requests.empty())


@RUNTIME
class SwitchedEffortMarkTests(unittest.TestCase):
    start = test_runtime.SwitchFamilyTests.start
    run_turn = test_runtime.SwitchFamilyTests.run_turn

    def test_max_marks_survive_a_switch_to_responses(self):
        client, openai, anthropic, path = self.start()
        openai.models = ('gpt-6-sol',)
        client.request('create', bot='Bob', workspace=str(path), model='anthropic/claude-opus-5-5', effort='high')
        turn = client.request('submit', bot='Bob', request_id='1', prompt='one', effort='max')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.run_turn(client, '2', 'two')
        self.assertIn('result', client.request('configure', bot='Bob', model='openai/gpt-6-sol', effort='high'))
        self.run_turn(client, '3', 'three')
        request = openai.requests.get(timeout=3)
        self.assertEqual(request['reasoning']['effort'], 'high')
        self.assertEqual([i['reasoning']['effort'] for i in request['input'] if i.get('type') == 'configuration_update'],
                         ['max', 'high'])


if __name__ == '__main__':
    unittest.main()
