"""Fleet outcomes, measured latency boundaries, and viable parking configuration."""
import os
import queue
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from queue import Queue
from types import SimpleNamespace
from unittest.mock import Mock, patch

from bench import live_fleet, sustained
from bench.fleet_screen import Screen


class FleetScreenTests(unittest.TestCase):
    def test_outcomes_and_latency_use_submission_to_receipt_not_batch_processing(self):
        screen = Screen.__new__(Screen)
        screen.bots = screen.max_active = 3
        screen.finished = {}
        now = [0.0]
        outcomes = [{'status': 'completed'}, {'status': 'failed', 'error': 'provider_http_429'},
                    {'status': 'interrupted', 'error': 'cancelled'}]

        def submit(op, *, bot, **kwargs):
            index = int(bot[1:])
            # The reply costs 10 ms and the completion is received at
            # 20, 40 or 60 ms from submission; subsequent submissions delay processing that event.
            received = now[0] + .020 * (index + 1)
            now[0] += .010
            screen.absorb({'event': 'turn_finished', 'turn': index + 1,
                           'data': outcomes[index], '_received_at': received})
            return {'result': {'message': index + 1, 'turn': index + 1}}

        screen.client = SimpleNamespace(request=submit)
        screen.pump = lambda timeout: now.__setitem__(0, now[0] + 1.0)
        screen.sample = lambda label: {}
        with patch('bench.fleet_screen.time.monotonic', side_effect=lambda: now[0]):
            result = screen.run_all('test', 'hello')
        self.assertEqual((result['finished'], result['completed'], result['failed']), (3, 1, 2))
        self.assertEqual(result['refusals'], {'finished:provider_http_429': 1, 'finished:cancelled': 1})
        self.assertAlmostEqual(result['turns_per_second'] * 3, result['finished_per_second'], delta=.2)
        self.assertEqual((result['p50_ms'], result['p95_ms'], result['max_ms']), (40, 60, 60))

    def test_zero_active_limit_submits_the_whole_fleet_before_waiting(self):
        for limit, expected_batches in ((0, [5]), (2, [2, 2, 1])):
            with self.subTest(limit=limit):
                screen = Screen.__new__(Screen)
                screen.bots, screen.max_active = 5, limit
                screen.finished = {}
                outstanding, batches = [], []

                def submit(op, *, bot, **kwargs):
                    turn = int(bot[1:]) + 1
                    outstanding.append(turn)
                    return {'result': {'message': turn, 'turn': turn}}

                def pump(timeout):
                    batches.append(len(outstanding))
                    for turn in outstanding:
                        screen.absorb({'event': 'turn_finished', 'turn': turn,
                                       'data': {'status': 'completed'}, '_received_at': 1.0})
                    outstanding.clear()

                screen.client = SimpleNamespace(request=submit)
                screen.pump = pump
                screen.sample = lambda label: {}
                with patch('bench.fleet_screen.time.monotonic', return_value=0.0):
                    result = screen.run_all('test', 'hello')
                self.assertEqual(result['completed'], 5)
                self.assertEqual(batches, expected_batches)
                self.assertEqual(result['peak_in_flight'], max(expected_batches))

    def test_burst_deadline_applies_during_submission_and_uses_receipt_time(self):
        screen = Screen.__new__(Screen)
        screen.bots, screen.max_active = 4, 0
        screen.finished = {}
        now = [0.0]

        def submit(op, *, bot, **kwargs):
            message = {'b0': 11, 'b1': 12, 'b2': 13}[bot]
            if bot == 'b2':
                # The last submission overlaps the cutoff. Two finishes are
                # already queued when the controller gets the reply.
                now[0] = 1.5
                for turn, at in [(11, .75), (12, 1.0)]:
                    screen.client.queue.put({'event': 'turn_finished', 'turn': turn,
                                             'data': {'status': 'completed'}, '_received_at': at})
            return {'result': {'message': message}}

        screen.client = SimpleNamespace(request=submit, saved=[], queue=Queue())
        screen.sample = lambda label: {}
        with patch('bench.fleet_screen.time.monotonic', side_effect=lambda: now[0]):
            result = screen.run_all('burst', 'hello', timeout=1)
        self.assertTrue(result['timed_out'])
        self.assertEqual(result['unfinished'], {'b1': 12, 'b2': 13})
        self.assertEqual(result['unsubmitted'], ['b3'])
        self.assertEqual((result['finished'], result['failed'], result['max_ms']), (1, 0, 750))
        self.assertEqual((result['seconds'], result['turns_per_second']), (1, 1))

    def test_held_turn_only_waits_for_the_remaining_burst_time(self):
        screen = Screen.__new__(Screen)
        screen.bots = screen.max_active = 1
        screen.finished = {}
        screen.sample = lambda label: {}
        screen.client = Mock()
        screen.client.request.return_value = {'result': {'message': 7}}
        now = [0.0]

        def pump(timeout):
            self.assertEqual(timeout, .01 - now[0])
            now[0] += timeout

        screen.pump = pump
        with patch('bench.fleet_screen.time.monotonic', side_effect=lambda: now[0]):
            result = screen.run_all('burst', 'hold:', timeout=.01)
        self.assertEqual(result['unfinished'], {'b0': 7})
        self.assertEqual(result['unsubmitted'], [])
        self.assertIsNone(result['p95_ms'])
        self.assertEqual(result['failed'], 0)

    def test_burst_timeout_must_be_positive_and_finite(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / 'screen'
            for timeout in (0, -1, float('nan'), float('inf')):
                with self.subTest(timeout=timeout), self.assertRaisesRegex(ValueError, 'burst-timeout'):
                    Screen(Path('agent'), out, 2, 2, None, 0, 0, burst_timeout=timeout)
                self.assertFalse(out.exists())

    def test_permanent_errors_do_not_retry_forever(self):
        screen = Screen.__new__(Screen)
        screen.bots = screen.max_active = screen.parked = 1
        screen.pump = lambda *args: self.fail('unexpected retry')
        for run in (lambda: screen.run_all('test', 'hi'), screen.park):
            def request(op, *, request_id, **kwargs):
                if request_id == 'anchor':
                    return {'result': {'message': 1}}
                return {'error': 'bot_not_found'}

            screen.client = SimpleNamespace(request=request)
            with self.assertRaisesRegex(RuntimeError, 'bot_not_found'):
                run()

    def test_single_slot_parking_is_rejected_before_creating_the_workspace(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / 'screen'
            with self.assertRaisesRegex(ValueError, 'parking requires.*2'):
                Screen(Path('agent'), out, bots=2, max_active=1, model=None,
                       parked=1, delay_ms=0)
            self.assertFalse(out.exists())


class LiveMeasurementTests(unittest.TestCase):
    def test_only_finished_turns_have_latency_and_pending_turns_still_overlap(self):
        turns = [dict(started_ms=10, finished_ms=50), dict(started_ms=15, finished_ms=None),
                 dict(started_ms=50, finished_ms=60), dict(started_ms=None, finished_ms=None)]
        self.assertEqual(live_fleet.turn_times(turns), (2, dict(p50=10, p95=40, max=40)))
        self.assertEqual(live_fleet.turn_times(turns[1:2]), (1, None))

    def test_live_fleet_passes_requested_effort_to_each_measured_bot(self):
        def cli(args, **kwargs):
            if args[1] == 'run':
                return SimpleNamespace(returncode=0, stdout='{"handle":"f0/1"}')
            if args[1] == 'wait':
                return SimpleNamespace(stdout='{"results":{"f0/1":{}}}')
            return SimpleNamespace(stdout='[]')

        with tempfile.TemporaryDirectory() as directory, patch('bench.live_fleet.subprocess.run', side_effect=cli) as run:
            out = Path(directory)
            daemon = Mock(info={'cmdline': ['serve', str(out / 'state.sqlite')]})
            daemon.memory_info.return_value.rss = 1024
            daemon.num_threads.return_value = 2
            with patch('bench.live_fleet.psutil.process_iter', return_value=[daemon]):
                live_fleet.run(Path(__file__), out, 1, 'openai/synthetic', None, 'high')
            [args] = [call.args[0] for call in run.call_args_list if call.args[0][1] == 'run' and 'f0' in call.args[0]]
            self.assertEqual(args[args.index('--effort') + 1], 'high')

    def test_live_worker_error_fails_the_run_and_stops_the_daemon(self):
        with tempfile.TemporaryDirectory() as directory, patch('bench.live_fleet.subprocess.run') as run:
            out = Path(directory)
            daemon = Mock(info={'cmdline': ['serve', str(out / 'state.sqlite')]})
            run.side_effect = [Mock(), OSError('submit failed'), Mock()]
            with patch('bench.live_fleet.psutil.process_iter', return_value=[daemon]):
                with self.assertRaisesRegex(OSError, 'submit failed'):
                    live_fleet.run(Path(__file__), out, 1, 'openai/synthetic', None, 'high')
            self.assertEqual([call.args[0][1] for call in run.call_args_list], ['run', 'run', 'shutdown'])

    def test_sustained_refusal_never_waits_for_a_missing_finish(self):
        for op in ('create', 'submit'):
            with self.subTest(op=op), tempfile.TemporaryDirectory() as directory, \
                    patch.dict(os.environ, OPENAI_API_KEY='synthetic'), patch('bench.sustained.Client') as make:
                client = make.return_value
                client.process.pid = os.getpid()
                client.request.side_effect = lambda name, **kw: {'error': 'refused'} if name == op else {'result': {}}
                with self.assertRaisesRegex(RuntimeError, f'{op} failed: refused'):
                    sustained.run(None, Path(directory), 1, 1, 'openai/synthetic', 8, 30)
                client.close.assert_called_once_with(kill=True)

    def test_sustained_uses_receipt_time_and_the_actual_last_window_length(self):
        now = [0.0]
        client = Mock(saved=[], process=SimpleNamespace(pid=os.getpid()))

        def request(op, **kw):
            if op == 'submit':
                # Process both events only after the six-second run has ended.
                at = 1.0 if kw['bot'] == 'b0' else 5.0
                client.saved.append({'event': 'turn_finished', 'bot': kw['bot'], '_received_at': at,
                                     'data': {'status': 'completed'}})
                if kw['bot'] == 'b1':
                    now[0] = 6.0
                return {'result': {'message': 1 + int(kw['bot'][1:])}}
            return {'result': {}}

        client.request.side_effect = request
        with tempfile.TemporaryDirectory() as directory, patch('bench.sustained.time.monotonic', side_effect=lambda: now[0]):
            out = Path(directory)
            result = sustained.measure(client, Path(__file__), out, out, 2, .1, 'openai/synthetic', 8, 4, None)
        self.assertEqual([(w['start_s'], w['p95_ms'], w['turns_per_s']) for w in result['windows']],
                         [(0, 1000, .25), (4, 5000, .5)])
        self.assertEqual(result['unfinished'], {})

    def test_sustained_stops_at_the_deadline_with_a_held_turn_and_a_late_finish(self):
        now = [0.0]

        def wait(timeout):
            self.assertEqual(timeout, 6.0)
            now[0] += timeout
            raise queue.Empty

        def request(op, **kw):
            if op == 'submit':
                return {'result': {'message': 1 + int(kw['bot'][1:])}}
            if op == 'shutdown':
                # The reader received one finish in time, the other at the cutoff.
                for bot, at in [('b0', 5.9), ('b1', 6.0)]:
                    client.saved.append({'event': 'turn_finished', 'bot': bot, '_received_at': at,
                                         'data': {'status': 'completed'}})
            return {'result': {}}

        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, OPENAI_API_KEY='synthetic'), \
                patch('bench.sustained.Client') as make, patch('bench.sustained.time.monotonic', side_effect=lambda: now[0]):
            client = make.return_value
            client.process.pid = os.getpid()
            client.saved = []
            client.queue.get.side_effect = wait
            client.request.side_effect = request
            out = Path(directory)
            with closing(sqlite3.connect(out / 'state.sqlite')) as db:
                db.executescript("""
                    CREATE TABLE turns(id, status, input_tokens, output_tokens, finished_ms);
                    INSERT INTO turns VALUES (1, 'completed', 10, 2, 5900),
                                             (2, 'completed', 20, 4, 6000),
                                             (3, 'paced', 0, 0, NULL);
                """)
            result = sustained.run(Path(__file__), out, 3, .1, 'openai/synthetic', 8, 4)
        client.queue.get.assert_called_once()
        client.close.assert_called_once_with()
        self.assertEqual(result['unfinished'], {'b1': 2, 'b2': 3})
        self.assertEqual(result['failed_by_code'], {})
        self.assertEqual([w['completed'] for w in result['windows']], [0, 1])
        self.assertEqual(result['totals'], dict(turns=1, completed=1, failed={}, input_tokens=10, output_tokens=2))


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class FleetRestartTests(unittest.TestCase):
    def test_restart_continues_held_turns_for_single_and_full_wave_fleets(self):
        root = Path(__file__).resolve().parent.parent
        # 600 cut off at once publish past the store's channel of 1,024
        # before the daemon serves anyone: each turn's continuation writes
        # more than one event.
        for bots, limit in ((1, 0), (8, 0), (8, 2), (600, 600)):
            with self.subTest(bots=bots, limit=limit), tempfile.TemporaryDirectory(dir=root/'.local') as d:
                screen = Screen(root/'.local/target/release/agent', Path(d), bots=bots,
                                max_active=limit, model=None, parked=0, delay_ms=0)
                screen.daemon()
                original = screen.client
                try:
                    screen.create_all()
                    # Full-batch completion used to skip the kill entirely.
                    screen.restart()
                    phase = screen.phases['restart']
                    expected = min(limit or bots, bots)
                    self.assertIsNotNone(original.process.poll())
                    self.assertEqual(phase['in_flight_at_kill'], expected)
                    # The daemon continues each turn the kill cut off.
                    self.assertEqual(phase['cut_off'], {'completed': expected})
                    for i in range(expected):
                        row = screen.client.request('turns', bot=f'b{i}')['result']['turns'][-1]
                        self.assertEqual(row['status'], 'completed')
                    # Recovery releases the active slots for new work.
                    self.assertEqual(screen.run_all('after', 'delay:0')['completed'], bots)
                finally:
                    original.close(kill=True)
                    if screen.client is not original:
                        screen.client.close(kill=True)
                    screen.server.release.set()
                    screen.server.shutdown()
                    screen.server.server_close()
