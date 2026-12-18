"""Each turn is told its bot's permissions in Codex's block, at the first
turn and again only where they change, on every family, with each request
starting as the one before it did, for the cache."""
import os
import unittest

from bench.runtime_client import Client
from bench.targets import clean_env
from tests.test_runtime import AnthropicModel, Model, ModelFixture, unmarked

RUNTIME = unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1',
                              'set AGENT_TEST_RUNTIME=1 after a Rust release build')
OPEN = '<permissions instructions>'


def texts(item):
    content = item.get('content')
    if not isinstance(content, list):
        return []
    return [part.get('text', '') for part in content if isinstance(part, dict)]


class Turns:
    def turn(self, client, request_id):
        turn = client.request('submit', bot='Bob', request_id=request_id, prompt=request_id)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return self.model.requests.get(timeout=3)

    def blocks(self, items, role):
        return [text for item in items if item.get('role') == role
                for text in texts(item) if text.startswith(OPEN)]


@RUNTIME
class ResponsesPermissionsTests(Turns, ModelFixture):
    handler = Model

    def test_a_turn_is_told_at_the_start_and_again_only_on_a_change(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        first = self.turn(client, 'one')
        said = self.blocks(first['input'], 'developer')
        self.assertEqual(len(said), 1, first['input'])
        self.assertIn('`sandbox_mode` is `danger-full-access`', said[0])
        self.assertIn('Approval policy is currently never.', said[0])
        # The block goes ahead of the prompt it was kept for.
        at = next(i for i, item in enumerate(first['input']) if OPEN in ''.join(texts(item)))
        self.assertEqual(first['input'][at + 1]['role'], 'user')
        # Unchanged: nothing more, and the request starts as the last one.
        second = self.turn(client, 'two')
        self.assertEqual(self.blocks(second['input'], 'developer'), said)
        self.assertEqual(second['input'][:len(first['input'])], first['input'])
        # Sandboxed since: the next turn is told the new block.
        self.assertIn('result', client.request('configure', bot='Bob', settings={'sandbox': 'workspace-write'}))
        third = self.turn(client, 'three')
        now = self.blocks(third['input'], 'developer')
        self.assertEqual(len(now), 2, third['input'])
        self.assertIn('`sandbox_mode` is `workspace-write`', now[1])
        self.assertIn('Network access is restricted.', now[1])
        self.assertIn(f'`{os.path.realpath(self.path)}`', now[1].replace(str(self.path), os.path.realpath(self.path)))
        self.assertEqual(third['input'][:len(second['input'])], second['input'])

    def test_a_bot_with_it_off_is_told_nothing(self):
        client = self.client(settings={'include_permissions_instructions': False})
        client.request('create', bot='Bob', workspace=str(self.path))
        self.assertEqual(self.blocks(self.turn(client, 'one')['input'], 'developer'), [])
        self.assertEqual(self.blocks(self.turn(client, 'two')['input'], 'developer'), [])


@RUNTIME
class ClaudePermissionsTests(Turns, ModelFixture):
    handler = AnthropicModel

    def test_claude_is_told_as_the_person_and_once(self):
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='claude-opus-5-5', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               settings={'sandbox': 'read-only'}))
        first = self.turn(client, 'one')
        said = self.blocks(first['messages'], 'user')
        self.assertEqual(len(said), 1, first['messages'])
        self.assertIn('`sandbox_mode` is `read-only`', said[0])
        second = self.turn(client, 'two')
        self.assertEqual(self.blocks(second['messages'], 'user'), said)
        self.assertEqual(unmarked(second['messages'][:len(first['messages'])]), unmarked(first['messages']))


if __name__ == '__main__':
    unittest.main()
