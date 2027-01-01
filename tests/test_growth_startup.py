"""The growth gate counts every request, but must see a whole startup."""
import json
import unittest

from bench.store_growth import Startup, digest, growth, judged, idle_footer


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

    def test_a_reconnect_does_not_grow_a_start_and_a_read_of_every_agent_does(self):
        # The start CI failed on: the small store's window connected once
        # more (52 requests, not 47), and the walk of the lead's window is known.
        walk, page, new = 'WITH RECURSIVE chain', 'SELECT page', 'SELECT one agent'

        def start(requests, walked, **more):
            return {'start': {'requests': {'bots': requests}, 'bytes': 0, 'statements': {
                walk: [1, walked, walked], page: [5, 61682, 12336], **more}}}

        def failures(small, big):
            found = growth('lead', small, big)
            known = {f'lead start {kind} {digest(walk)}': (4.41, 'window') for kind in ('one run', 'steps per request')}
            return judged(found, known)[0]

        self.assertEqual(failures(start(52, 23273), start(47, 92825)), [])
        self.assertEqual(failures(start(45, 23273), start(53, 92825)), [])
        # Bounded in each run, and run once for each agent.
        failed = failures(start(47, 23273, **{new: [512, 5632, 11]}), start(47, 92825, **{new: [2048, 22528, 11]}))
        self.assertEqual(len(failed), 1)
        self.assertIn(f'steps per request {digest(new)}: {new}', failed[0])


class TraceTests(unittest.TestCase):
    """Optional labels never establish, extend or invalidate the counted start."""
    def setUp(self):
        self.start = Startup()
        self.trace = self.start.trace
        self.now = 1
        self.trace.clock = lambda: self.now
        self.seed = self.start.connection()
        self.window = self.start.connection()
        for n, fields in enumerate((dict(op='bots', name='*.*'),
                                    dict(op='bots', name='*.*', active=True),
                                    dict(op='flagged', bot='*.*', flag='sonny.ask')), 1):
            self.seed.request(dict(id=n, **fields))
            reply(self.seed, n, 'flagged' if n == 3 else 'bots')
        self.window.request(dict(id=0, op='follow', bot='p0.*'))

    @staticmethod
    def send(link, **msg):
        link.reply((json.dumps(msg) + '\n').encode())

    def test_project_active_and_named_reads_straddle_the_two_distinct_cuts(self):
        w = self.window
        w.request(dict(id=1, op='bots', name='p0.*'))
        w.request(dict(id=2, op='bots', name='p0.*', after='private'))
        w.request(dict(id=3, op='submit', origin='sonny.upgrade', bot='p0.lead', prompt='private'))
        self.seed.request(dict(id=4, op='bots', names=['private']))
        self.trace.original(0)
        self.now = 3
        w.request(dict(id=4, op='bots', names=['p0.lead']))
        self.send(w, id=4, result=dict(bots=[dict(name='p0.lead', running_turn=None)]))
        self.send(self.seed, id=4, result=dict(bots=[]))
        self.send(w, id=3, result=dict(bot='p0.lead', turn=91, duplicate=False))
        self.now = 5
        w.request(dict(id=5, op='bots', name='p0.*', active=True))
        self.send(w, id=5, result=dict(bots=[]))
        self.send(w, event='turn_finished', turn=91, bot='p0.lead')
        report = self.start.report(7)
        self.assertEqual(report['bots']['project'], 2)
        self.assertEqual(report['bots']['project_more'], 1)
        self.assertEqual(report['bots']['names'], 2)
        seen = self.trace.report(4)
        self.assertEqual(seen['reads'], {
            'project.all': [1, 0, 1, 0], 'project.all_more': [1, 0, 1, 0],
            'seed.names': [1, 0, 1, 0], 'project.names': [0, 1, 1, 0],
            'project.active': [0, 1, 0, 1]})
        self.assertEqual(seen['answers'], {'names.empty': 1, 'names.lead_idle': 1, 'active.empty': 1})
        self.assertEqual(seen['active_after_idle_lead'], {'empty': 1})
        self.assertEqual(seen['submit'], {'upgrade': 1})
        self.assertEqual(seen['arrival'], 'before_idle')
        self.assertEqual(seen['finish'], 'after_idle')
        self.assertEqual(seen['idle'], 'between')
        self.assertEqual(seen['hooks']['calls'], 6 + 1 + 11)
        self.assertGreaterEqual(seen['hooks']['wall_ns'], seen['hooks']['max_ns'])
        self.assertGreaterEqual(seen['hooks']['cpu_ns'], 0)
        self.assertEqual(seen['unknown'], [])
        self.assertNotIn('private', str(seen))
        self.assertNotIn('p0.', str(seen))

    def test_another_links_event_or_ambiguous_submit_cannot_explain_the_cut(self):
        w = self.window
        w.request(dict(id=1, op='submit', bot='p0.lead', origin='private'))
        self.send(self.seed, event='turn_finished', turn=72, bot='p0.lead')
        self.send(w, event='turn_finished', turn=72, bot='private')
        self.send(w, event='turn_finished', turn=7, bot='p0.lead')
        self.send(w, id=1, result=dict(bot='p0.lead', turn=72, duplicate=False))
        self.assertEqual(self.trace.report(4)['finish'], 'unknown')
        self.now = 5
        w.request(dict(id=1, op='submit', bot='p0.lead', origin='sonny.start'))
        self.send(w, event='turn_finished', turn=81, bot='p0.lead')
        self.send(w, id=1, result=dict(bot='p0.lead', turn=81, duplicate=False))
        self.assertEqual(self.trace.report(6)['finish'], 'unknown')  # two submits
        self.assertEqual(self.trace.report(6)['arrival'], 'unknown')
        self.assertEqual(self.trace.report(6)['submit'], {'other': 1, 'start': 1})
        self.assertTrue(self.start.report(2))

    def test_event_before_reply_and_filtered_shapes(self):
        w = self.window
        w.request(dict(id=1, op='submit', bot='p0.lead'))
        self.send(w, event='turn_finished', turn=3, bot='p0.lead')
        self.now = 5
        self.send(w, id=1, result=dict(bot='p0.lead', turn=3, duplicate=False))
        w.request(dict(id=2, op='bots', name='p0.*', open=True))
        w.request(dict(id=3, op='bots', name='p0.*', turn_since_ms=0))
        seen = self.trace.report(4)
        self.assertEqual(seen['finish'], 'before_idle')
        self.assertEqual(seen['idle'], 'post_terminal')
        self.assertEqual(seen['submit'], {'unknown': 1})
        self.assertIn('origin', seen['unknown'])
        self.assertEqual(set(seen['reads']), {'project.open', 'project.recent'})
        self.assertTrue(self.start.report(4))

    def test_unknown_is_not_a_failure_or_permission_to_ignore_the_gate(self):
        w = self.window
        w.request(dict(id=1, op='bots', name='p0.*', active=True))
        w.reply(b'{"id":1,"result":{"bots":[' + b' ' * 65536 + b']}}\n')
        w.request(dict(id=2, op='bots', names=['private']))
        w.reply(b'invalid')
        w.request(dict(id=3, op='submit', bot='p0.lead'))
        self.send(w, id=3, result=dict(bot='p0.lead', turn=None))
        seen = self.trace.report(4)
        self.assertEqual(seen['finish'], 'unknown')
        self.assertTrue({'oversize', 'frame', 'pending'} <= set(seen['unknown']))
        self.assertNotIn('active.empty', seen['answers'])
        self.assertTrue(self.start.report(4))
        with self.assertRaisesRegex(RuntimeError, 'count'):
            self.start.report(3)

    def test_trace_capacity_never_caps_the_real_count(self):
        for n in range(1, 601):
            self.window.request(dict(id=n, op='bots', names=['private']))
        self.assertEqual(self.start.report(602)['bots']['names'], 600)
        self.assertIn('capacity', self.trace.report(1)['unknown'])

    def test_idle_before_submit_is_not_a_post_terminal_witness(self):
        self.now = 7
        w = self.window
        w.request(dict(id=3, op='submit', origin='sonny.restore', bot='p0.lead'))
        self.assertEqual(self.trace.report(4)['idle'], 'pre_submit')
        self.assertEqual(self.trace.report(7)['arrival'], 'same_tick')
        self.assertEqual(self.trace.report(7)['idle'], 'unknown')
        self.assertEqual(self.trace.report(8)['idle'], 'unknown')  # pending
        self.now = 8
        self.send(w, id=3, result=dict(bot='p0.lead', turn=17, duplicate=False))
        self.send(w, event='turn_finished', turn=17, bot='p0.lead')
        seen = self.trace.report(4)
        self.assertEqual(seen['arrival'], 'after_idle')
        self.assertEqual(seen['finish'], 'after_idle')
        self.assertEqual(seen['idle'], 'pre_submit')
        self.assertEqual(seen['submit'], {'restore': 1})

    def test_missing_freshness_is_not_a_new_turn(self):
        w = self.window
        w.request(dict(id=5, op='submit', bot='p0.lead'))
        self.send(w, id=5, result=dict(bot='p0.lead', turn=17))
        self.send(w, event='turn_finished', turn=17, bot='p0.lead')
        seen = self.trace.report(4)
        self.assertEqual(seen['arrival'], 'before_idle')
        self.assertEqual(seen['finish'], 'unknown')
        self.assertEqual(seen['idle'], 'unknown')
        self.assertIn('turn', seen['unknown'])
