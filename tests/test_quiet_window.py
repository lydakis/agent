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

    def test_offsetting_skew_across_drain_invalidates_only_the_split(self):
        self.ask(self.a, 1)
        self.q.begin()
        self.tap.read += 1
        self.reply(self.a, {'id': 1, 'result': []})
        self.tap.read -= 1
        self.reply(self.b, {'event': 'ready'})
        r = self.finish()
        self.assertIn('counter_mismatch', r['invalid'])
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

    def test_overlong_load_has_totals_without_any_claim_of_a_split(self):
        self.q.begin()
        for i in range(1030):
            self.q.batch(i, i + 1, 2, 1, True)
        r = self.finish()
        self.assertEqual(r['work']['total']['offered'], 2060)
        self.assertEqual(r['work']['split_unavailable'], 'capacity')

    def test_global_follow_marker_and_pattern_are_not_inferred_from_a_source(self):
        self.q.begin()
        self.reply(self.a, {'event': 'follow_live', 'bot': '*'})
        self.reply(self.a, {'event': 'accepted', 'bot': 'p1.t', 'following': '*'})
        self.reply(self.a, {'event': 'accepted', 'bot': 'p1.t'})
        kinds = self.finish()['original']['by_kind']
        self.assertEqual(set(kinds), {'event.global.follow_live', 'event.global.accepted',
                                      'event.other.accepted'})

    def test_related_is_an_event_even_with_a_pending_matching_relation_id(self):
        self.ask(self.a, 7, 'relations')
        self.q.begin()
        # A global follow can deliver just the source. A relation ID is
        # data, not a response to a request with the same numeric ID.
        event = {'event': 'related', 'cursor': 9, 'bot': 'hidden.source',
                 'data': {'id': 7, 'kind': 'sonny.margin.ready', 'node': 1}}
        before = self.reply(self.a, event)
        self.assertIsNone(self.q.drained)
        self.now = 4
        response = self.reply(self.a, {'id': 7, 'result': {'relations': [event['data']]}})
        after = self.reply(self.b, dict(event, following='*.*',
                                        data={'id': 7, 'kind': 'hidden.kind', 'body': event}))
        ready = self.reply(self.b, event)
        report = self.finish()
        self.assertEqual(report['invalid'], [])
        label = 'event.other.related.margin_ready'
        self.assertEqual(report['to_drain']['by_kind'], {
            label: {'lines': 1, 'bytes': before},
            'earlier.result.relations': {'lines': 1, 'bytes': response}})
        self.assertEqual(report['after_drain']['by_kind'], {
            'event.fleet.related': {'lines': 1, 'bytes': after},
            label: {'lines': 1, 'bytes': ready}})
        self.assertEqual(report['original']['by_kind'][label], {'lines': 2, 'bytes': before + ready})
        self.assertNotIn('hidden', json.dumps(report))

    def test_an_unclassified_large_event_does_not_count_as_a_reply(self):
        self.ask(self.a, 1)
        self.q.begin()
        self.reply(self.a, b'{"event":"text_delta","data":{"id":1,"result":"' + b'x' * DECODE + b'"}}\n')
        r = self.finish()
        self.assertEqual(r['pending_close']['earlier'], 1)
        self.assertIsNone(r['after_drain'])


class TapTests(unittest.TestCase):
    def test_observation_does_not_change_forwarding_or_counts(self):
        import asyncio
        from bench.sonny_screen import Tap

        class Writer:
            def __init__(self):
                self.lines = []

            def write(self, line):
                self.lines.append(line)

            async def drain(self):
                pass

            def close(self):
                pass

        async def relay(watch):
            tap = Tap.__new__(Tap)
            tap.ops, tap.read, tap.lines, tap.sent = {}, 0, 0, 0
            tap.loop = asyncio.get_running_loop()
            tap.observer = None
            q = Quiet(tap) if watch else None
            await asyncio.to_thread(tap.observe, q)
            link = q.connection() if q else None
            up, down = asyncio.StreamReader(), asyncio.StreamReader()
            wrote, read = Writer(), Writer()
            up.feed_data(b'{"op":"bots","id":1}\n')
            up.feed_eof()
            await tap.pipe(up, wrote, True, link)
            opened = await asyncio.to_thread(tap.observe, q, q.begin if q else None)
            down.feed_data(b'{"event":"ready"}\n{"id":1,"result":[]}\n')
            down.feed_eof()
            await tap.pipe(down, read, False, link)
            ended = await asyncio.to_thread(tap.observe, None, q.end if q else None)
            if q:
                self.assertEqual(q.report()['original']['bytes'], ended[2] - opened[2])
                self.assertEqual(q.report()['invalid'], [])
            return opened, ended, wrote.lines, read.lines

        self.assertEqual(asyncio.run(relay(False)), asyncio.run(relay(True)))
