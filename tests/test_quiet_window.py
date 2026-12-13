"""Synthetic intercepted frames: never launch a fleet to test the observer."""
from collections import Counter
import json
from types import SimpleNamespace
import unittest

from bench.quiet_window import Quiet, MAX_PENDING, DECODE


class QuietTests(unittest.TestCase):
    def setUp(self):
        self.now = 1
        self.tap = SimpleNamespace(ops=Counter(), sent=0, read=0, lines=0)
        self.q = Quiet(self.tap, clock=lambda: self.now)
        self.a = self.q.connection()
        self.b = self.q.connection()

    def ask(self, link, ident, op='bots'):
        self.tap.ops[op] += 1
        self.tap.sent += 11
        link.request({'id': ident, 'op': op})

    def reply(self, link, data):
        line = data if isinstance(data, bytes) else json.dumps(data).encode() + b'\n'
        self.tap.read += len(line)
        self.tap.lines += 1
        link.reply(line)
        return len(line)

    def finish(self):
        self.now += 20
        self.q.end()
        return self.q.report()

    def test_same_id_on_two_links_and_reuse_after_reply(self):
        self.ask(self.a, 1)
        self.ask(self.b, 1, 'follow')
        self.q.begin()
        self.now = 4
        n = self.reply(self.a, {'result': {'id': 42}, 'id': 1})
        self.ask(self.a, 1, 'inspect')
        n += self.reply(self.a, {'event': 'follow_live', 'bot': 'quiet.*'})
        self.assertIsNone(self.q.drained)
        n += self.reply(self.b, {'id': 1, 'error': 'synthetic'})
        # Same timestamp: only the loop order distinguishes these lines.
        m = self.reply(self.b, {'event': 'pruned', 'following': '*.*', 'bot': 'quiet.lead'})
        m += self.reply(self.a, {'id': 1, 'result': None})
        r = self.finish()
        self.assertEqual(r['pending_open'], 2)
        self.assertEqual(r['pending_close'], {'earlier': 0, 'new': 0})
        self.assertEqual(r['to_drain']['elapsed_ns'], 3)
        self.assertEqual(r['to_drain']['bytes'], n)
        self.assertEqual(r['after_drain']['bytes'], m)
        self.assertEqual(r['original']['bytes'], n + m)
        self.assertEqual(r['to_drain']['requests'], 1)
        self.assertEqual(r['after_drain']['sent'], 0)
        self.assertEqual(r['original']['lines'], 5)
        self.assertEqual(r['original']['by_kind']['earlier.error.follow']['lines'], 1)
        self.assertEqual(r['original']['by_kind']['event.fleet.pruned']['lines'], 1)

    def test_empty_boundary_is_identity_and_no_sensitive_values_leak(self):
        self.q.begin()
        self.ask(self.a, 2**64 - 1, 'hello')
        self.reply(self.a, {'result': {'bot': 'private'}, 'id': 2**64 - 1})
        self.reply(self.b, {'event': 'private', 'bot': 'private', 'data': {'id': 98}})
        self.ask(self.b, 9, 'private')
        r = self.finish()
        self.assertEqual(r['original'], r['after_drain'])
        self.assertEqual(r['to_drain']['elapsed_ns'], 0)
        self.assertEqual(r['pending_close']['new'], 1)
        self.assertNotIn('private', json.dumps(r))

    def test_unfinished_or_disconnected_never_looks_like_zero_reads(self):
        self.ask(self.a, 7)
        self.q.begin()
        self.a.closed()
        self.ask(self.b, 7)
        n = self.reply(self.b, {'id': 7, 'result': []})
        r = self.finish()
        self.assertIsNone(r['after_drain'])
        self.assertEqual(r['original']['bytes'], n)
        self.assertEqual(r['pending_close']['earlier'], 1)
        self.assertIn('closed_pending', r['invalid'])

    def test_missing_deadline_retains_censored_time_and_all_work(self):
        self.ask(self.a, 3)
        self.q.begin()
        self.q.batch(2, 9, 1000, 999, False)
        r = self.finish()
        self.assertIsNone(r['after_drain'])
        self.assertEqual(r['censored_ns'], 20)
        self.assertEqual(r['work']['total']['offered'], 1000)
        self.assertEqual(r['work']['total']['accepted'], 999)
        self.assertEqual(r['work']['total']['past_idle_poll'], 0)
        self.assertEqual(r['work']['total']['timeouts'], 1)

    def test_invalid_frames_and_drift_do_not_erase_primary_counts(self):
        for mistake in ('partial', 'bad', 'duplicate', 'bool', 'unknown', 'overflow', 'skew'):
            with self.subTest(mistake):
                self.setUp()
                self.q.begin()
                if mistake == 'duplicate':
                    self.ask(self.a, 5)
                    self.ask(self.a, 5)
                elif mistake == 'bool':
                    self.ask(self.a, True)
                elif mistake == 'overflow':
                    for i in range(MAX_PENDING + 1):
                        self.ask(self.a, i)
                    self.assertLessEqual(len(self.q.pending), MAX_PENDING)
                elif mistake == 'skew':
                    self.tap.read += 17
                else:
                    self.reply(self.a, {'bad': b'invalid\n', 'unknown': b'{"id":3,"result":[]}\n',
                                        'partial': b'{"event":"ready"}'}[mistake])
                r = self.finish()
                self.assertTrue(r['invalid'])
                self.assertIsNone(r['after_drain'])
                self.assertEqual(r['original']['bytes'], self.tap.read)

    def test_large_reply_and_uncertain_batch_intersection(self):
        self.ask(self.a, 4)
        self.q.begin()
        self.now = 8
        self.reply(self.a, b'{"id":4,"result":"' + b'x' * DECODE + b'"}\n')
        self.q.batch(2, 3, 10, 9, True)
        self.q.batch(4, 9, 10, 10, True)
        self.q.batch(10, 13, 10, 10, True)
        r = self.finish()
        self.assertEqual(r['prefix_only'], 1)
        self.assertEqual(r['work']['crossing']['accepted'], 10)
        self.assertEqual(r['work']['before']['accepted'], 9)
        self.assertEqual(r['work']['after']['accepted'], 10)
        self.assertEqual(r['work']['total']['past_idle_poll'], 29)
