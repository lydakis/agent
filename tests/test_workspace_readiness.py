"""Workspace holds precede inference, not only tools. No external checkout."""
import os
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor

from bench.socket_client import Connection, SocketClient
from tests.test_runtime import ModelFixture


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class WorkspaceReadiness(ModelFixture):
    def setUp(self):
        super().setUp()
        self.root = self.path / 'owned'
        self.folder = self.root / 'src'
        self.folder.mkdir(parents=True)
        self.other = self.path / 'other'
        self.other.mkdir()
        self.connect()
        self.owner = self.ok('create', bot='owner', workspace=str(self.folder), settings={'hold_ms': 0})['bot_id']
        self.claim = dict(bot='owner', bot_id=self.owner, workspace=str(self.folder),
                          root=str(self.root), request_id='claim-1')

    def connect(self):
        self.c = SocketClient(self.binary, self.path / 'state.sqlite', self.url, 'echo')
        self.addCleanup(self.c.close)

    def ok(self, op, **kw):
        answer = self.c.request(op, **kw)
        self.assertIn('result', answer, answer)
        return answer['result']

    def hold(self, **kw):
        return self.ok('workspace_hold', **(self.claim | kw))['generation']

    def release(self, generation, **kw):
        return self.ok('workspace_ready', **(self.claim | dict(generation=generation) | kw))

    def send(self, key, delivery='steer'):
        return self.ok('submit', bot='owner', bot_id=self.owner, request_id=key, delivery=delivery, prompt=key)

    def completed(self, message):
        self.assertEqual(self.c.followers['owner'].finished(message)['data']['status'], 'completed')

    def test_held_steer_and_queue_survive_restart_with_stable_handles(self):
        seq = self.hold()
        self.assertEqual(seq, self.hold())
        first, second = self.send('first'), self.send('second', 'queue')
        self.assertEqual((first['status'], second['status']), ('queued', 'queued'))
        event = self.c.followers['owner'].receive(lambda e: e.get('event') == 'queued')
        self.assertEqual(event['data']['workspace_needed'], seq)
        self.c.close(kill=True)
        self.connect()
        self.assertEqual(self.ok('inspect', bot='owner')['bot_id'], self.owner)
        self.assertEqual(self.send('first')['handle'], first['handle'])
        self.assertEqual(self.send('second', 'queue')['handle'], second['handle'])
        self.ok('retry_held', bot='owner')
        record, = self.ok('workspace_holds')['holds']
        self.assertEqual(record, self.claim | dict(generation=seq, needed=True))
        self.assertIn('error', self.c.request('workspace_ready', **self.claim, generation=seq + 1))
        self.assertTrue(self.model.requests.empty())
        self.assertEqual(self.ok('stats')['active_turns'], 0)
        self.release(seq)
        for entry in [first, second]:
            self.completed(entry['message'])
        self.assertEqual(self.model.requests.qsize(), 2)
        self.assertEqual(len(self.ok('messages', bot='owner')['messages']), 2)
        self.assertEqual(self.ok('workspace_holds')['holds'], [])

    def test_generations_do_not_cross_owners_or_lifetimes(self):
        for kw in [dict(bot_id=self.owner + 1), dict(workspace=str(self.other)),
                   dict(root='/'), dict(root=str(self.other)), dict(root=str(self.root) + '/.')]:
            self.assertIn('error', self.c.request('workspace_hold', **(self.claim | kw)))
        old = self.hold()
        self.release(old)
        now = self.hold(request_id='next')
        self.assertGreater(now, old)
        for generation in [old, now]:
            self.assertIn('error', self.c.request('workspace_ready', **self.claim, generation=generation))
        self.assertIn('error', self.c.request('workspace_hold', **self.claim))
        self.release(now, request_id='next')

    def test_alias_fork_move_and_parent_are_excluded_but_sibling_runs(self):
        link = self.path / 'alias'
        link.symlink_to(self.folder)
        other = self.path / 'owned-later'
        other.mkdir()
        self.ok('create', bot='other', workspace=str(other))
        seq = self.hold()
        for op, values in [('create', dict(bot='inside', workspace=str(link))),
                           ('create', dict(bot='above', workspace=str(self.path))),
                           ('fork', dict(bot='copy', source='owner')),
                           ('submit', dict(bot='other', workspace=str(link), request_id='from', prompt='x')),
                           ('submit', dict(bot='owner', workspace=str(other), request_id='to', prompt='x'))]:
            self.assertEqual(self.c.request(op, **values).get('error'), 'workspace_held')
        held = self.send('sleeping')
        sibling = self.ok('submit', bot='other', request_id='s', prompt='s')
        self.assertEqual(self.c.finished(sibling['message'])['data']['status'], 'completed')
        self.assertEqual(self.model.requests.qsize(), 1)
        self.release(seq)
        self.ok('create', bot='inside', workspace=str(link))
        self.completed(held['message'])
        self.assertEqual(self.c.request('workspace_hold', **self.claim)['error'], 'workspace_in_use')

    def test_wake_winner_is_serialized_before_admission(self):
        gate = threading.Event()
        self.addCleanup(gate.set)
        self.model.reply_for = lambda request, user: (gate.wait(5), None)[1]
        second = Connection(self.c.socket_path)
        self.addCleanup(second.close)
        counts = [0, 0]
        with ThreadPoolExecutor(1) as worker:
            for n in range(10):
                gate.clear()
                barrier = threading.Barrier(2)
                claim = self.claim | dict(request_id=f'claim-{n}')

                def acquire():
                    barrier.wait(timeout=5)
                    return second.request('workspace_hold', **claim)

                # Exercise each ordering deterministically before the races.
                if n == 0:
                    entry = self.send(str(n))
                    reply = second.request('workspace_hold', **claim)
                elif n == 1:
                    reply = second.request('workspace_hold', **claim)
                    entry = self.send(str(n))
                else:
                    check = worker.submit(acquire)
                    barrier.wait(timeout=5)
                    entry = self.send(str(n))
                    reply = check.result()
                try:
                    if 'result' in reply:
                        counts[0] += 1
                        self.assertEqual(entry['status'], 'queued')
                        self.assertEqual(self.model.requests.qsize(), n)
                        self.release(reply['result']['generation'], request_id=claim['request_id'])
                    else:
                        counts[1] += 1
                        self.assertEqual(reply['error'], 'workspace_busy')
                        self.assertEqual(entry['status'], 'running')
                finally:
                    gate.set()
                self.completed(entry['message'])
        self.assertEqual(self.model.requests.qsize(), 10)
        self.assertTrue(all(counts), counts)

    def test_read_only_check_then_stale_release_even_across_pages(self):
        self.assertIsNone(self.ok('workspace_check', **self.claim)['generation'])
        self.assertFalse(self.ok('workspace_holds')['holds'])
        for n in range(21):
            name = f'idle{n}'
            directory = self.other / name
            directory.mkdir()
            ident = self.ok('create', bot=name, workspace=str(directory))['bot_id']
            self.hold(bot=name, bot_id=ident, workspace=str(directory), root=str(directory))
        seq = self.hold()
        self.assertEqual(seq, self.ok('workspace_check', **self.claim)['generation'])
        one = self.ok('workspace_holds')
        two = self.ok('workspace_holds', after=one['next_after'])
        self.assertEqual(len(one['holds']), 16)
        self.assertEqual(len(two['holds']), 6)
        self.assertNotIn('next_after', two)
        self.assertEqual(self.ok('workspace_holds', bot_id=self.owner)['holds'], [two['holds'][-1]])
        self.assertEqual(self.c.request('delete', bot='owner')['error'], 'workspace_held')
        self.assertEqual(self.c.request('submit', bot='owner', request_id='q', prompt='reject',
                                        delivery='reject')['error'], 'workspace_held')
        self.assertTrue(self.model.requests.empty())
        self.release(seq)
        self.assertEqual(self.c.request('workspace_ready', **self.claim, generation=seq)['error'], 'stale_workspace')

    def test_lapsed_attachment_needs_workspace_before_inference(self):
        seq = self.hold()
        note = self.ok('submit', bot='owner', request_id='note', delivery='attach', wait_ms=150, prompt='late')
        self.assertEqual(note['status'], 'attached')
        event = self.c.followers['owner'].receive(
            lambda e: e.get('event') == 'queued' and e['data'].get('lapsed') is True, timeout=4)
        self.assertEqual(event['data']['workspace_needed'], seq)
        self.assertTrue(self.ok('workspace_holds')['holds'][0]['needed'])
        self.assertTrue(self.model.requests.empty())
        self.release(seq)
        self.completed(note['message'])
        self.assertEqual(self.model.requests.qsize(), 1)
