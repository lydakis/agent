"""The turn ledger (bench/turn_ledger.py) read from a store a real daemon
wrote: who started each turn, what each left behind, and which Lookout
source woke the turns Lookout started."""
import json
import os
import time
import unittest

from bench import turn_ledger
from tests.test_runtime import ModelFixture

TOOLS = 'echo,shell,write,send_message'
END = {'name': 'end_turn', 'description': 'End the turn.', 'result': 'Turn ended.', 'ends_turn': True,
       'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': False}}


def calls(*called):
    return 'calls:' + json.dumps([[name, arguments] for name, arguments in called])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class TurnLedgerTests(ModelFixture):
    def test_each_turn_is_labeled_by_who_started_it_and_what_it_left(self):
        since = int(time.time() * 1000) - 1000
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix'):
            client.request('create', bot=bot, workspace=str(self.path), settings={'namespace': 'shop'},
                           declare=[END])

        def run(bot, request_id, prompt, **fields):
            turn = client.request('submit', bot=bot, request_id=request_id, prompt=prompt, **fields)
            turn = turn['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return turn

        run('shop.fix', 'w', calls(('write', {'path': 'a.txt', 'content': 'a'})))
        run('shop.fix', 's', calls(('shell', {'command': 'true'})))
        sent = run('shop.lead', 'm', calls(('send_message', {'to': 'shop.fix', 'message': 'hi'})))
        listed = client.request('messages', bot='shop.fix', after=0)['result']['messages']
        client.finished(next(m['message'] for m in listed if m.get('from', {}).get('turn') == sent))
        run('shop.lead', 'lookout-a', calls(('end_turn', {})), origin='lookout')
        # A read in one round, then the end: it only looked.
        self.model.call_script = [('echo', {'text': 'x'}), ('end_turn', {})]
        run('shop.lead', 'lookout-b', 'script', origin='lookout')
        self.model.call_script = None
        run('shop.lead', 'lookout-c', 'hello', origin='lookout')
        # Lookout's log names the sources each note carried.
        log = self.path / 'state.sqlite.lookout.jsonl'
        log.write_text(''.join(json.dumps(line) + '\n' for line in (
            {'at_ms': since + 1, 'lead': 'shop.lead', 'seated': True},
            {'at_ms': since + 2, 'lead': 'shop.lead', 'woke': ['ci/1/5/0'], 'request_id': 'lookout-a'},
            {'at_ms': since + 3, 'lead': 'shop.lead', 'woke': ['ci/2/6/0'], 'request_id': 'lookout-b'},
            {'at_ms': since + 4, 'lead': 'shop.lead', 'woke': ['tasks/shop.fix/9/ended', 'ci/3/7/0'],
             'request_id': 'lookout-c'})))
        client.close()

        report = turn_ledger.ledger(self.path / 'state.sqlite', since, int(time.time() * 1000) + 1000, log)

        def labels(group):
            return {label: group[label]['turns'] for label in turn_ledger.LABELS if group[label]['turns']}

        started = report['started_by']
        # The person's three: a write, a command, a message sent on.
        self.assertEqual(labels(started['person']), {'wrote': 1, 'ran': 1, 'passed': 1}, started)
        # The message sent on started the task's turn, which replied.
        self.assertEqual(labels(started['agent']), {'replied': 1}, started)
        self.assertEqual(labels(started['lookout']), {'nothing': 1, 'looked': 1, 'replied': 1}, started)
        sources = report['lookout_sources']
        self.assertEqual(labels(sources['ci']), {'nothing': 1, 'looked': 1}, sources)
        self.assertEqual(labels(sources['several']), {'replied': 1}, sources)
        self.assertEqual(sources['ci']['yield'], 0.0)
        self.assertEqual(report['total']['turns'], 7)
        # The text report reads the same numbers.
        self.assertIn('Turns Lookout started, by source', turn_ledger.text(report))
