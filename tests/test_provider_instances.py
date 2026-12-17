"""Several instances of one provider: each bot sticks to one, moves to its
next while that one is rate limited, and comes back once it opens."""
import os
import time
import unittest

from tests.test_runtime import ModelFixture
from bench.runtime_client import PROTECTING, Client
from bench.targets import clean_env


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class ProviderInstanceTests(ModelFixture):
    def client(self):
        # Two accounts on one endpoint, told apart by their keys.
        client = Client(self.binary, self.path / 'state.sqlite', self.url, 'echo',
                        provider='openai@KEY_A',
                        env={**clean_env(), 'KEY_A': 'a', 'KEY_B': 'b'},
                        extra=(*PROTECTING, '--provider', f'openai@KEY_B=responses,{self.url}'))
        self.addCleanup(client.close)
        return client

    def run_turn(self, client, bot, request_id):
        turn = client.request('submit', bot=bot, request_id=request_id, prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return turn

    def test_bots_leave_a_limited_instance_and_come_back(self):
        self.model.keys = []
        self.model.limited_keys = {'Bearer a'}
        client = self.client()
        providers = client.ready['providers']
        self.assertEqual(sorted(providers['openai']['instances']), ['openai@KEY_A', 'openai@KEY_B'])
        bots = [f'bot{n}' for n in range(12)]
        moved = {}
        for bot in bots:
            client.request('create', bot=bot, workspace=str(self.path), model='openai/synthetic-model')
            turn = self.run_turn(client, bot, 'first')
            events = [m for m in client.saved if m.get('event') == 'instance_changed' and m.get('turn') == turn]
            for event in events:
                client.saved.remove(event)
                self.assertEqual((event['from'], event['to'], event['error']),
                                 ('openai@KEY_A', 'openai@KEY_B', 'provider_http_429'))
                moved[bot] = event
        # Every answer came from the open account; the limited one was
        # asked once, and closed for its Retry-After after that.
        answered = [key for key in self.model.keys if key == 'Bearer b']
        self.assertEqual(len(answered), len(bots))
        self.assertEqual(self.model.keys.count('Bearer a'), 1)
        # Bots ranked across both accounts, so some moved.
        self.assertTrue(0 < len(moved) < len(bots), moved)
        stats = client.request('stats')['result']['providers']['openai']
        self.assertEqual(sorted(stats['instances']), ['openai@KEY_A', 'openai@KEY_B'])
        self.assertEqual(stats['away'], len(moved))
        # Each call's usage names the account it went to.
        events = client.request('events', bot=next(iter(moved)), after=0, limit=256)['result']['events']
        self.assertEqual([e['data'].get('instance') for e in events if e['event'] == 'usage'], ['openai@KEY_B'])
        # The limit lifts: a moved bot's next call goes home, and says so.
        self.model.limited_keys = set()
        time.sleep(2.2)
        bot = next(iter(moved))
        self.model.keys.clear()
        turn = self.run_turn(client, bot, 'again')
        back = client.receive(lambda m: m.get('event') == 'instance_changed' and m.get('turn') == turn)
        self.assertEqual((back['from'], back['to'], back['error']), ('openai@KEY_B', 'openai@KEY_A', None))
        self.assertEqual(self.model.keys, ['Bearer a'])
        # One that stayed home stays put and says nothing.
        stayed = next(bot for bot in bots if bot not in moved)
        self.model.keys.clear()
        turn = self.run_turn(client, stayed, 'again')
        self.assertEqual(self.model.keys, ['Bearer b'])
        self.assertFalse([m for m in client.saved if m.get('event') == 'instance_changed' and m.get('turn') == turn])

    def test_a_spent_allowance_moves_bots_too(self):
        self.model.keys = []
        self.model.limited_keys = {'Bearer a'}
        self.model.limited_body = b'{"error":{"type":"insufficient_quota","code":"insufficient_quota"}}'
        client = self.client()
        moved = []
        for bot in (f'bot{n}' for n in range(12)):
            client.request('create', bot=bot, workspace=str(self.path), model='openai/synthetic-model')
            turn = self.run_turn(client, bot, 'first')
            moved += [m for m in client.saved if m.get('event') == 'instance_changed' and m.get('turn') == turn]
        self.assertTrue(moved)
        self.assertEqual({(m['from'], m['to'], m['error']) for m in moved},
                         {('openai@KEY_A', 'openai@KEY_B', 'provider_quota_exhausted')})
        self.assertEqual(self.model.keys.count('Bearer a'), 1)

    def test_every_instance_limited_parks_until_the_first_opens(self):
        self.model.keys = []
        self.model.limited_keys = {'Bearer a', 'Bearer b'}
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path), model='openai/synthetic-model')
        turn = client.request('submit', bot='Bob', request_id='r', prompt='hello')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        # Both accounts were asked once each, and nothing more while closed.
        self.assertEqual(sorted(self.model.keys), ['Bearer a', 'Bearer b'])
        self.model.limited_keys = set()
        self.assertEqual(client.finished(turn, timeout=10)['data']['status'], 'completed')
        self.assertEqual(len(self.model.keys), 3)


if __name__ == '__main__':
    unittest.main()
