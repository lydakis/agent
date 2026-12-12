"""Reading another agent's conversation with the history tool."""
import json
import os
import unittest

from bench.runtime_client import node_item
from tests.test_runtime import ModelFixture


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class SiblingTests(ModelFixture):
    def output(self, client, bot, call_id):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == call_id][-1]
        return json.loads(node_item(client, bot, done['data']['node'])['result']['output'])

    def test_history_in_a_single_response_shares_readers_and_records_in_order(self):
        client = self.client('echo,history', extra=('--max-readers', '3'))
        for bot in ('Ann', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        other = client.request('submit', bot='Ann', request_id='a', prompt='first look')['result']['message']
        self.assertEqual(client.finished(other)['data']['status'], 'completed')
        # One list inside call_script is one model response. The fourth,
        # invalid, breaks the group; a failed lookup is still in the group.
        self.model.call_script = [[('history', {'bot': 'Ann'}), ('history', {'bot': 'Ann', 'turn': 1}),
                                   ('history', {'bot': 'Nobody'}), ('history', {})]]
        turn = client.request('submit', bot='Bob', request_id='b', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        kinds = ('tool_started', 'tool_completed')
        tools = [(e['event'], e['data']['call_id']) for e in events if e['event'] in kinds]
        self.assertEqual(tools, [(kind, call) for kind in kinds for call in ('script-0', 'script-0.1', 'script-0.2')]
                         + [(kind, 'script-0.3') for kind in kinds])
        self.assertEqual(self.output(client, 'Bob', 'script-0')['bot'], 'Ann')
        self.assertIn('first look', self.output(client, 'Bob', 'script-0.1')['text'])
        self.assertEqual(self.output(client, 'Bob', 'script-0.2')['error'], 'bot_not_found')
        self.assertEqual(self.output(client, 'Bob', 'script-0.3')['error'], 'invalid_tool_arguments')

    def test_an_agent_lists_and_reads_another_agents_turns(self):
        client = self.client('echo,history')
        for bot in ('Ann', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        turns = []
        for n, prompt in enumerate(('first look', 'second look')):
            turns.append(client.request('submit', bot='Ann', request_id=str(n), prompt=prompt)['result']['message'])
            self.assertEqual(client.finished(turns[-1])['data']['status'], 'completed')
        self.model.call_script = [('history', {'bot': 'Ann'}), ('history', {'bot': 'Ann', 'turn': 1}),
                                  ('history', {'bot': 'Nobody'}), ('history', {}),
                                  ('history', {'handle': f'Ann/{turns[1]}'}),
                                  ('history', {'handle': 'Ann/999999'}),
                                  ('history', {'handle': f'Ann/{turns[1]}', 'bot': 'Ann'})]
        turn = client.request('submit', bot='Bob', request_id='b', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Each call is a separate model response. No start crosses the
        # previous result even when all the tools are history reads.
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        tools = [(e['event'], e['data']['call_id']) for e in events
                 if e['event'] in ('tool_started', 'tool_completed')]
        self.assertEqual(tools, [(kind, f'script-{i}') for i in range(7)
                                 for kind in ('tool_started', 'tool_completed')])
        # Newest first, numbered as Ann's history numbers them.
        listed = self.output(client, 'Bob', 'script-0')
        self.assertEqual(listed['bot'], 'Ann')
        self.assertEqual([(t['turn'], t['handle'], t['status'], t['prompt']) for t in listed['turns']],
                         [(2, f'Ann/{turns[1]}', 'completed', 'second look'),
                          (1, f'Ann/{turns[0]}', 'completed', 'first look')])
        page = self.output(client, 'Bob', 'script-1')
        self.assertEqual((page['turn'], page['done']), (1, True))
        self.assertIn('first look', page['text'])
        self.assertNotIn('second look', page['text'])
        self.assertEqual(self.output(client, 'Bob', 'script-2')['error'], 'bot_not_found')
        # Its own turns are in its context: only a turn of them is read.
        self.assertEqual(self.output(client, 'Bob', 'script-3')['error'], 'invalid_tool_arguments')
        # A handle, as run and wait give one, reads the turn it names.
        page = self.output(client, 'Bob', 'script-4')
        self.assertEqual(page['turn'], 2)
        self.assertIn('second look', page['text'])
        self.assertEqual(self.output(client, 'Bob', 'script-5')['error'], 'turn_not_in_history')
        self.assertEqual(self.output(client, 'Bob', 'script-6')['error'], 'invalid_tool_arguments')


if __name__ == '__main__':
    unittest.main()
