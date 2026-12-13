"""The growth gate counts every request, but must see a whole startup."""
import json
import unittest

from bench.store_growth import Startup, growth, judged, idle_footer


def reply(link, ident, op='bots', after=None):
    link.reply(json.dumps({'id': ident, 'result': {op: [], 'next_after': after}}).encode())


class StartupTests(unittest.TestCase):
    def setUp(self):
        self.start = Startup()
        self.link = self.start.connection()

    def test_independent_walks_can_reorder_and_use_multiple_pages(self):
        link = self.link
        link.request(dict(id=1, op='flagged', bot='*.*', flag='sonny.ask'))
        link.request(dict(id=2, op='bots', name='*.*', active=True))
        link.request(dict(id=3, op='bots', name='*.*', limit=2))
        reply(link, 3, after='p0.t0')
        reply(link, 1, 'flagged')
        reply(link, 2)
        self.assertFalse(self.start.ready.is_set())
        link.request(dict(id=4, op='bots', name='*.*', after='p0.t0'))
        link.reply(b'{"event":"follow_live"}')
        self.assertFalse(self.start.ready.is_set())
        reply(link, 4)
        self.assertTrue(self.start.ready.is_set())
        link.request(dict(op='bots', name='p0.*'))
        link.request(dict(op='bots', names=['p0.lead']))
        report = self.start.report(5)
        self.assertEqual(report['bots'], {'fleet': 1, 'fleet_more': 1, 'active': 1, 'project': 1, 'names': 1})
        self.assertNotIn('p0.', str(report))
        with self.assertRaisesRegex(RuntimeError, 'count'):
            self.start.report(6)

    def test_another_flag_does_not_prove_the_questions_walk(self):
        for number, active in enumerate((False, True), 1):
            self.link.request(dict(id=number, op='bots', name='*.*', active=active))
            reply(self.link, number)
        self.link.request(dict(id=3, op='flagged', bot='*.*', flag='other'))
        reply(self.link, 3, 'flagged')
        self.assertFalse(self.start.ready.is_set())
        self.link.request(dict(id=4, op='flagged', bot='*.*', flag='sonny.ask'))
        reply(self.link, 4, 'flagged', [21, 1])
        self.assertFalse(self.start.ready.is_set())
        self.link.request(dict(id=5, op='flagged', bot='*.*', flag='sonny.ask', after=[21, 1]))
        reply(self.link, 5, 'flagged')
        self.assertTrue(self.start.ready.is_set())

    def test_two_connections_or_a_filtered_listing_do_not_make_one_seed(self):
        link = self.link
        link.request(dict(id=1, op='bots', name='*.*', active=True))
        reply(link, 1)
        link.request(dict(id=2, op='flagged', bot='*.*', flag='sonny.ask'))
        reply(link, 2, 'flagged')
        other = self.start.connection()
        other.request(dict(id=1, op='bots', name='*.*'))
        reply(other, 1)
        link.request(dict(id=3, op='bots', name='*.*', open=True))
        reply(link, 3)
        self.assertFalse(self.start.ready.is_set())
        with self.assertRaisesRegex(RuntimeError, 'incomplete'):
            self.start.report(3)

    def test_missing_continuation_error_or_ambiguous_reply_cannot_complete(self):
        for broken in ('cursor', 'error', 'incomplete', 'duplicate'):
            with self.subTest(broken=broken):
                start = Startup()
                link = start.connection()
                link.request(dict(id=1, op='bots', name='*.*'))
                if broken == 'cursor':
                    reply(link, 1, after='p0.a')
                    link.request(dict(id=2, op='bots', name='*.*', after='p0.b'))
                elif broken == 'duplicate':
                    link.request(dict(id=1, op='bots', name='*.*', active=True))
                else:
                    link.reply(b'{"id":1,"error":"failed"}' if broken == 'error'
                               else b'{"id":1,"result":{"bots":[]}}')
                with self.assertRaisesRegex(RuntimeError, 'invalid'):
                    start.report(sum(start.bots.values()))

    def test_seen_cursor_does_not_count_as_terminal(self):
        self.link.request(dict(id=1, op='bots', name='*.*'))
        reply(self.link, 1, after='p0.a')
        self.link.request(dict(id=2, op='bots', name='*.*', after='p0.a'))
        reply(self.link, 2, after='p0.a')
        self.assertTrue(self.start.finished.is_set())
        self.assertFalse(self.start.ready.is_set())
        with self.assertRaisesRegex(RuntimeError, 'repeated cursor'):
            self.start.report(2)

    def test_idle_bar_belongs_below_the_composer(self):
        self.assertTrue(idle_footer(['› Message', '', '○ 5']))
        self.assertFalse(idle_footer(['○ 5', '› Message', '']))
        self.assertFalse(idle_footer(['› Message', '○ idle']))
        self.assertFalse(idle_footer(['› Message', '● 1  ○ 5']))

    def test_new_witness_does_not_excuse_the_original_count_failure(self):
        def steps(count):
            return {'start': {'requests': {'bots': count}, 'bytes': 0, 'statements': {},
                              'startup': {'bots': {'fleet': 2}}}}
        key = 'store start requests bots'
        found = growth('store', steps(6), steps(14))
        failed, _ = judged({key: found[key]}, {key: (1.86, 'fleet')})
        self.assertIn('bots requests 6 -> 14', failed[0])
