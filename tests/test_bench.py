import unittest
import json
import os
import queue
import socket
import subprocess
import sys
import tempfile
from copy import deepcopy
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import psutil

from bench import held_reads, lead_cache, lookout_scale, ui_loads
from bench.project_workspace import project_workspace
from bench.events import Events, percentiles
from bench.processes import Process, Tree
from bench.report import compare
from bench.runtime_client import Client
from bench.slow_socket import SlowSocket
from bench.socket_client import Connection
from bench.profiles import profile
from bench.targets import clean_env
from tests.test_runtime import ModelFixture


class ClientTests(unittest.TestCase):
    def test_a_failed_socket_connection_releases_its_descriptor(self):
        with tempfile.TemporaryDirectory(dir='/tmp') as directory, socket.socket(socket.AF_UNIX) as client:
            with patch('bench.socket_client.socket.socket', return_value=client):
                with self.assertRaises(OSError):
                    Connection(Path(directory) / 'missing.sock')
            self.assertEqual(client.fileno(), -1)

    def test_closing_a_slow_socket_disconnects_both_ends_of_an_active_session(self):
        with tempfile.TemporaryDirectory(dir='/tmp') as directory:
            daemon = str(Path(directory) / 'daemon.sock')
            with socket.socket(socket.AF_UNIX) as listener, socket.socket(socket.AF_UNIX) as client:
                listener.settimeout(2)
                client.settimeout(2)
                listener.bind(daemon)
                listener.listen()
                slow = SlowSocket(daemon, Path(directory) / 'slow.sock', delay_s=60)
                try:
                    client.connect(str(slow.path))
                    with (listener.accept()[0] as upstream, upstream.makefile('rb') as requests,
                          client.makefile('rb') as replies):
                        upstream.settimeout(2)
                        client.sendall(b'{"id":1,"op":"stats"}\n')
                        self.assertEqual(requests.readline(), b'{"id":1,"op":"stats"}\n')
                        upstream.sendall(b'{"id":1}\n{"event":"ready"}\n')
                        self.assertEqual(replies.readline(), b'{"event":"ready"}\n')
                        slow.close()
                        self.assertEqual(replies.read(1), b'')
                        self.assertEqual(requests.read(1), b'')
                finally:
                    slow.close()

    def test_unrelated_events_cannot_extend_a_request_deadline(self):
        client = SimpleNamespace(queue=queue.Queue(), saved=[])
        client.queue.put({"event": "text_delta"})
        client.queue.put({"id": 1})
        with patch("bench.runtime_client.time.monotonic", side_effect=[0, 0, 2]):
            with self.assertRaises(queue.Empty):
                Client.receive(client, lambda item: item.get("id") == 1, timeout=1)
        self.assertEqual(Client.receive(client, lambda item: item.get("id") == 1), {"id": 1})
        self.assertEqual(client.saved, [{"event": "text_delta"}])


class ConversationOpenTests(unittest.TestCase):
    """bench.conversation_open's screen tests, on frames as Sonny writes
    them: each a synchronized update (mode 2026)."""

    def term(self):
        import threading
        import pyte
        from bench.sonny_screen import Terminal
        term = ui_loads.Term.__new__(ui_loads.Term)
        term.watches, term.stamp_lock, term.lock = [], threading.Lock(), threading.Lock()
        term.whole_frames, term.mid_frame, term.drawn, term.last = True, False, 0, b''
        term.screen = Terminal(ui_loads.COLUMNS, ui_loads.ROWS)
        term.stream = pyte.ByteStream(term.screen)
        return term

    @staticmethod
    def frame(*rows, begin=True, end=True):
        """Rows written at their places, a screen cleared first."""
        drawn = b''.join(f'\x1b[{at};1H{text}'.encode() for at, text in rows)
        return (b'\x1b[?2026h\x1b[H\x1b[2J' if begin else b'') + drawn + (b'\x1b[?2026l' if end else b'')

    def stamped(self, chunks):
        from bench.conversation_open import FILLED
        term = self.term()
        watch = term.expect(filled=FILLED)
        for at, chunk in enumerate(chunks, 1):
            term.take(chunk, float(at))
        return watch.seen.get('filled')

    def test_the_prompt_alone_never_counts_as_the_newest_reply(self):
        from bench.conversation_open import NEWEST, OLDER
        rows = [(1, '  a script ran'), (3, f'• {OLDER}'), (5, f'› md:0 {NEWEST}')]
        self.assertIsNone(self.stamped([self.frame(*rows)]))
        self.assertEqual(self.stamped([self.frame(*rows, (7, f'• {NEWEST}'))]), 1.0)

    def test_a_frame_counts_once_written_whole_however_the_terminal_reads_it(self):
        from bench.conversation_open import NEWEST, OLDER
        rows = [(1, '  a script ran'), (3, f'• {OLDER}'), (5, f'› md:0 {NEWEST}'), (7, f'• {NEWEST}')]
        whole = self.frame(*rows)
        # Split mid-frame, the end of the update in the next read, its
        # escape split too: stamped only with the frame's end.
        for cut in (len(whole) - 3, len(whole) - 10, len(whole) // 2):
            self.assertEqual(self.stamped([whole[:cut], whole[cut:]]), 2.0, cut)
        # Every row in, the update not ended: not yet.
        self.assertIsNone(self.stamped([self.frame(*rows, end=False)]))
        # Two frames in one read, the first without the newest reply.
        first = self.frame(*rows[:3])
        self.assertEqual(self.stamped([first + whole]), 1.0)
        # The reply before it missing from the frame: not filled.
        self.assertIsNone(self.stamped([self.frame(rows[0], rows[2], rows[3])]))


class OutputTests(unittest.TestCase):
    def test_project_seed_workspace_is_exclusive_and_preserves_existing_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            fixed = root / 'projects-open'
            seed, out = root / 'seed', root / 'out'
            with project_workspace(seed, out, fixed) as work:
                self.assertEqual(work, fixed)
                (work / 'keep').write_text('existing')
                with self.assertRaisesRegex(SystemExit, 'occupied'):
                    with project_workspace(seed, out, fixed):
                        self.fail('second run acquired the same workspace')
                self.assertEqual((work / 'keep').read_text(), 'existing')
            self.assertFalse(fixed.exists())
            with self.assertRaisesRegex(SystemExit, 'outside'):
                with project_workspace(seed, fixed / 'out', fixed):
                    self.fail('would remove the result at cleanup')
            self.assertFalse(fixed.exists())

    def test_unseeded_project_runs_get_distinct_workspaces(self):
        with project_workspace(None, 'out') as first:
            with project_workspace(None, 'out') as second:
                self.assertNotEqual(second, first)
            self.assertTrue(first.is_dir())
            self.assertFalse(second.exists())
        self.assertFalse(first.exists())

    def test_lookout_refuses_an_existing_store_before_starting_its_model(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            (out / 'state.sqlite').write_bytes(b'existing store')
            with patch.object(subprocess, 'Popen', side_effect=AssertionError('started on existing output')):
                with self.assertRaisesRegex(FileExistsError, 'output directory'):
                    lookout_scale.Bench(SimpleNamespace(out=out, judge_ms=0))
            self.assertEqual(list(out.iterdir()), [out / 'state.sqlite'])
            self.assertEqual((out / 'state.sqlite').read_bytes(), b'existing store')

    def test_reusing_a_benchmark_output_directory_preserves_its_contents(self):
        for module, args in [('tool_sets', ['--binary', 'missing', '--out']),
                             ('bot_listing', ['--binary', 'missing', '--out']),
                             ('store_shrink', ['missing', 'missing-fixture']),
                             ('lead_cache', ['run', '--bin', 'missing', '--out'])]:
            with self.subTest(module=module), tempfile.TemporaryDirectory() as directory:
                out = Path(directory) / 'output'
                out.mkdir()
                previous = out / 'previous-results'
                previous.write_bytes(b'previous run')
                result = subprocess.run([sys.executable, '-m', f'bench.{module}', *args, str(out)],
                                        env=dict(clean_env(), HOME=directory), capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(previous.exists())
                self.assertEqual(previous.read_bytes(), b'previous run')


class ProcessTests(unittest.TestCase):
    def test_lookout_samples_live_process_cpu_and_resident_memory(self):
        pid = os.getpid()
        sampler = lookout_scale.Sampler(pid)
        self.assertGreater(lookout_scale.cpu_seconds(pid), 0)
        stats = sampler.done()
        self.assertGreater(stats['peak_rss_mib'], 0)
        if sys.platform != 'linux':
            self.assertIsNone(stats['new_sockets'])

    def test_detailed_memory_is_opt_in_and_never_substitutes_missing_values(self):
        rows = [Process(10, 1, 10, 100, .2, 'a'), Process(11, 10, 10, 200, .1, 'b')]
        with patch('bench.processes.detailed_memory', side_effect=[(60, 30), (80, 40)]) as measure:
            self.assertIsNone(Tree(10).sample(rows)['pss_bytes'])
            measure.assert_not_called()
            result = Tree(10).sample(rows, memory_detail=True)
            self.assertEqual(result['pss_bytes'], 140)
            self.assertEqual(result['private_bytes'], 70)
        with patch('bench.processes.detailed_memory', side_effect=[(None, 30), (None, 40)]):
            result = Tree(10).sample(rows, memory_detail=True)
            self.assertIsNone(result['pss_bytes'])
            self.assertEqual(result['private_bytes'], 70)
        for failure in (psutil.AccessDenied(11), psutil.NoSuchProcess(11)):
            with patch('bench.processes.detailed_memory', side_effect=[(60, 30), failure]):
                result = Tree(10).sample(rows, memory_detail=True)
                self.assertIsNone(result['pss_bytes'])
                self.assertIsNone(result['private_bytes'])
                self.assertEqual(result['rss_bytes'], 300)

    def test_denied_counters_are_unavailable_instead_of_zero(self):
        row = Process(10, 1, 10, None, None, "a")
        with patch('bench.processes.counters', side_effect=psutil.AccessDenied(10)):
            result = Tree(10).sample([row])
        self.assertIsNone(result['rss_bytes'])
        self.assertIsNone(result['root_rss_bytes'])
        self.assertIsNone(result['threads'])
        self.assertEqual(result['unreadable_processes'], 1)

    def test_kernel_pid_never_becomes_a_tree_root_via_getpgid_zero(self):
        # getpgid(0) means the caller's group, not the kernel process's group.
        rows = [Process(0, 0, 10, 0, 0, "kernel"),
                Process(1, 0, 1, 100, 10, "init"),
                Process(10, 1, 10, 200, 1, "target"),
                Process(20, 1, 20, 500, 5, "unrelated")]
        self.assertEqual(Tree(10).sample(rows)["processes"], 1)

    def test_process_tree_includes_reparented_group_and_descendants_only(self):
        tree = Tree(10)
        rows = [Process(10, 1, 10, 100, 0.2, "a", 2),
                Process(11, 10, 11, 200, 0.4, "b", 3),
                Process(12, 1, 10, 300, 0.1, "c", 1),
                Process(99, 1, 99, 900, 9, "d", 9)]
        result = tree.sample(rows)
        self.assertEqual(result["processes"], 3)
        self.assertEqual(result["rss_bytes"], 600)
        self.assertEqual(result["root_rss_bytes"], 100)
        self.assertEqual(result['threads'], 6)
        self.assertAlmostEqual(result["observed_cpu_seconds"], 0.7)
        # Keep observed descendants after reparenting, but do not follow PID reuse.
        result = tree.sample([Process(11, 1, 11, 250, 0.6, "b"),
                              Process(10, 1, 99, 1000, 9, "new")])
        self.assertEqual(result["rss_bytes"], 250)
        self.assertEqual(result["root_rss_bytes"], 0)
        self.assertIsNone(result['threads'])
        self.assertAlmostEqual(result["observed_cpu_seconds"], 0.9)

    def test_reused_child_pid_is_counted_as_new_process_when_still_owned(self):
        tree = Tree(10)
        root = Process(10, 1, 10, 100, 0.2, "a")
        tree.sample([root, Process(11, 10, 10, 200, 0.4, "b")])
        result = tree.sample([root, Process(11, 10, 10, 200, 0.1, "c")])
        self.assertAlmostEqual(result["observed_cpu_seconds"], 0.7)


class PercentileTests(unittest.TestCase):
    def test_nearest_rank_counts_from_one_and_rounds_up(self):
        self.assertEqual(percentiles([]), {'p50': None, 'p95': None, 'p99': None})
        self.assertEqual(percentiles([8, 2]), {'p50': 2, 'p95': 8, 'p99': 8})
        self.assertEqual(percentiles(range(11, 0, -1), (50, 90, 95)),
                         {'p50': 6, 'p90': 10, 'p95': 11})

    def test_one_slow_sample_in_a_hundred_is_the_maximum(self):
        ms = [1000] + [10] * 99
        reads = held_reads.summary([v / 1000 for v in ms])
        keys = ui_loads.input_latencies(ms)
        for result in (reads, keys):
            self.assertEqual(result['p99_ms'], 10)
            self.assertEqual(result['max_ms'], 1000)
        self.assertEqual(keys['over_100ms'], 1)

    def test_ui_report_keeps_the_median_and_uses_nearest_rank_for_p95(self):
        with tempfile.TemporaryDirectory() as out:
            data = {'size': 50, 'build': 'test', 'lead': [{'ms': v} for v in range(20, 0, -1)]}
            Path(out, 'round-1.json').write_text(json.dumps(data))
            self.assertIn('| lead ms | 10.5 (p95 19) |', ui_loads.report(out))


class EventTests(unittest.TestCase):
    def test_only_static_diagnostics_are_retained_and_cannot_be_success(self):
        self.events.add({'event': 'diagnostic', 'stage': 'benchmark',
                         'code': 'provider_connection_os_49', 'ignored': 'DO_NOT_RETAIN'}, .4)
        self.assertEqual(self.events.diagnostic, {'stage': 'benchmark', 'code': 'provider_connection_os_49'})
        self.assertNotIn('DO_NOT_RETAIN', str(self.events.diagnostic))
        with self.assertRaises(ValueError):
            self.events.finish()
        with self.assertRaises(ValueError):
            Events({}).add({'event': 'diagnostic', 'stage': 'benchmark', 'code': 'secret message'}, 0)

    def setUp(self):
        self.events = Events({"concurrency": 1, "turns": 1, "chunks": 2,
                              "chunk_bytes": 4})
        self.events.add({"event": "ready"}, 0.1)
        self.events.add({"event": "turn_start", "agent": "bob", "turn": "0"}, 0.2)

    def test_complete_stream_and_observer_latencies(self):
        for seq, when in [(0, 0.3), (1, 0.4)]:
            self.events.add({"event": "chunk", "agent": "bob", "turn": "0",
                             "seq": seq, "bytes": 4}, when)
        self.events.add({"event": "turn_end", "agent": "bob", "turn": "0"}, 0.5)
        result = self.events.finish()
        self.assertEqual(result["completed_turns"], 1)
        self.assertAlmostEqual(result["observed_first_chunk_ms"]["p50"], 100)
        self.assertAlmostEqual(result["observed_turn_ms"]["p99"], 300)

    def test_incomplete_or_out_of_order_stream_is_not_a_success(self):
        with self.assertRaises(ValueError):
            self.events.add({"event": "chunk", "agent": "bob", "turn": "0",
                             "seq": 1, "bytes": 4}, 0.3)
        with self.assertRaises(ValueError):
            self.events.finish()

    def test_parallel_turns_on_one_agent_are_rejected(self):
        with self.assertRaises(ValueError):
            self.events.add({"event": "turn_start", "agent": "bob", "turn": "1"}, 0.3)


class LeadCacheTests(unittest.TestCase):
    def test_a_prefix_cache_reuses_whole_blocks_past_its_minimum(self):
        self.assertEqual(lead_cache.cached_tokens(4 * 1023), 0)
        self.assertEqual(lead_cache.cached_tokens(4 * 1024), 1024)
        self.assertEqual(lead_cache.cached_tokens(4 * (1024 + 200)), 1024 + 128)

    def test_diff_names_the_part_of_the_request_that_moved(self):
        import json
        import tempfile
        from contextlib import redirect_stdout
        from io import StringIO
        from pathlib import Path

        def request(instructions, *said):
            return {'tools': [{'name': 'exec'}], 'instructions': instructions,
                    'input': [{'role': 'user', 'content': text} for text in said]}
        rows = [request('lead', 'one'), request('lead', 'one', 'two'),
                request('lead, with a fact saved', 'one', 'two', 'three'),
                request('lead, with a fact saved', 'summary')]
        with tempfile.TemporaryDirectory() as out:
            (Path(out) / 'requests.jsonl').write_text(''.join(
                json.dumps({'n': n, 'key': 'k-1', 'shared': 0, 'request': r}) + '\n'
                for n, r in enumerate(rows, 1)))
            with redirect_stdout(StringIO()):
                totals, moves = lead_cache.diff(out, show=0)
        self.assertEqual(totals['k-1']['requests'], 4)
        self.assertEqual(moves, {'k-1': {'instructions': 1, 'input': 1}})


class ReportTests(unittest.TestCase):
    def result(self, engine='rust'):
        return {'schema': 1, 'compatibility': {'workload': 'a'},
                'target_metadata': {'engine': engine, 'comparison_profile': profile(engine)},
                'workload': {'concurrency': 1}, 'runs': [{
                    'status': 'ok', 'wall_seconds': 1,
                    'target': {'rss_bytes': 100, 'observed_cpu_seconds': .1},
                    'events': {'observed_turn_ms': {'p99': 1}, 'observed_first_chunk_ms': {'p99': 1}},
                    'provider': {'peak_active_requests': 1, 'request_body_bytes': 10,
                                 'response_body_bytes': 10, 'connections_used': 1}}]}

    def test_only_matched_regressions_get_percentage_claims(self):
        base = self.result()
        self.assertEqual(compare(base, deepcopy(base))['classification'], 'matched_configuration_regression')
        with self.assertRaisesRegex(ValueError, 'exploratory'):
            compare(base, self.result('pi'))
        report = compare(base, self.result('pi'), exploratory=True)
        self.assertEqual(report['classification'], 'exploratory_unmatched_footprints')
        self.assertNotIn('change_percent', report['metrics']['peak_target_rss_bytes'])
        self.assertTrue(report['feature_gaps'])

    def test_durability_mismatch_missing_profile_and_underload_cannot_be_ranked(self):
        base = self.result()
        changed = deepcopy(base)
        changed['target_metadata']['comparison_profile']['contract']['durability'] = 'ephemeral'
        for candidate in (changed, {**base, 'target_metadata': {}}):
            with self.assertRaises(ValueError):
                compare(base, candidate)
            report = compare(base, candidate, exploratory=True)
            self.assertNotIn('change_percent', report['metrics']['peak_target_rss_bytes'])
        changed = deepcopy(base)
        changed['runs'][0]['provider']['peak_active_requests'] = 0
        with self.assertRaisesRegex(ValueError, 'concurrency'):
            compare(base, changed)

    def test_incompatible_or_failed_results_are_not_compared(self):
        base = {"schema": 1, "compatibility": {"workload": "a"},
                "runs": [{"status": "ok", "wall_seconds": 1}]}
        changed = {**base, "compatibility": {"workload": "b"}}
        with self.assertRaises(ValueError):
            compare(base, changed)
        changed = {**base, "runs": [{"status": "timeout"}]}
        with self.assertRaises(ValueError):
            compare(base, changed)

    def test_only_explicit_model_protocol_difference_can_be_exploratory(self):
        base, fx = self.result(), self.result('fx')
        base['compatibility']['provider_protocol'] = 'responses'
        fx['compatibility']['provider_protocol'] = 'gateway'
        with self.assertRaises(ValueError):
            compare(base, fx)
        report = compare(base, fx, exploratory=True)
        self.assertTrue(any('provider_protocol' in gap for gap in report['feature_gaps']))
        self.assertNotIn('change_percent', report['metrics']['peak_target_rss_bytes'])
        for key, value in (('provider_protocol', 'binary'), ('host_id', 'other'),
                           ('observer_sha256', 'other'), ('workload', 'other')):
            changed = deepcopy(fx)
            changed['compatibility'][key] = value
            with self.assertRaises(ValueError):
                compare(base, changed, exploratory=True)

    def test_messages_protocol_and_per_agent_guards_are_exploratory_gaps(self):
        base, claude = self.result(), self.result('claude-code')
        base['compatibility'].update(provider_protocol='responses', rss_limit_mib=512, process_limit=16)
        claude['compatibility'].update(provider_protocol='anthropic_messages',
                                       rss_limit_mib=16384, process_limit=512)
        with self.assertRaises(ValueError):
            compare(base, claude)
        report = compare(base, claude, exploratory=True)
        self.assertTrue(any('anthropic_messages versus responses' in gap for gap in report['feature_gaps']))
        self.assertTrue(any('guard limits' in gap for gap in report['feature_gaps']))
        self.assertNotIn('change_percent', report['metrics']['peak_target_rss_bytes'])
        same = deepcopy(claude)
        same['compatibility']['rss_limit_mib'] = 512
        with self.assertRaises(ValueError):  # Guards differ: never a ranked comparison.
            compare(claude, same)




class DaemonRunnerTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1',
                         'set AGENT_TEST_RUNTIME=1 after a Rust release build')
    def test_large_daemon_deltas_are_normalized_after_framing(self):
        import json
        from pathlib import Path
        from tempfile import TemporaryDirectory
        from types import SimpleNamespace
        from bench.runner import run_once
        binary = Path('.local/target/release/agent').resolve()
        options = SimpleNamespace(protocol='responses', driver='daemon', timeout=15,
                                  interval=.05, discovery_interval=.2,
                                  rss_limit_mib=512, process_limit=16)
        # One reaches the old complete-line bound; the other also exceeds it
        # while the newline is still in a later pipe read.
        for chunk_bytes in (65536, 131072):
            with self.subTest(chunk_bytes=chunk_bytes), TemporaryDirectory() as tmp:
                directory = Path(tmp)
                config = dict(version=1, concurrency=1, turns=2, chunks=3,
                              chunk_bytes=chunk_bytes, chunk_delay_ms=100, history_bytes=32)
                (directory / 'workload.json').write_text(json.dumps(config))
                result = run_once([str(binary), 'serve'],
                                  config, options, directory, 0)
                self.assertEqual(result['status'], 'ok', result)
                self.assertEqual(result['events']['stream_payload_bytes'], 6 * chunk_bytes)


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1',
                     'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class LiveFleetTests(ModelFixture):
    def test_selected_model_and_tools_reach_every_bot_without_environment_dependence(self):
        import subprocess
        from bench import live_fleet

        original_run = subprocess.run

        def local_run(command, **kwargs):
            # Redirect only provider transport. All CLI parsing, submission,
            # model selection, tool execution and reporting remain real.
            command = list(command)
            if '--provider' in command:
                command[command.index('--provider') + 1] = f'openai=responses,{self.url}'
            return original_run(command, **kwargs)

        for label, defaults in (('unset', {}), ('conflicting', {'AGENT_MODEL': 'unregistered/wrong-model'})):
            with self.subTest(environment=label):
                out = self.path / label
                with patch.dict(os.environ, dict(clean_env(), **defaults), clear=True), \
                     patch.object(live_fleet.subprocess, 'run', side_effect=local_run), \
                     patch.object(live_fleet, 'PROMPT', 'shell:wc -l notes.txt'):
                    try:
                        result = live_fleet.run(self.binary, out, 2, 'openai/synthetic-model', None, 'low')
                    finally:
                        original_run([str(self.binary), 'shutdown', '--store', str(out / 'state.sqlite')],
                                     env=clean_env(), capture_output=True, timeout=5)
                self.assertEqual(result['submitted'], 2)
                self.assertEqual(result['submit_failures'], [])
                self.assertEqual(result['statuses'], {'completed': 2})
                self.assertEqual(result['errors'], {})
                self.assertEqual(result['model'], 'openai/synthetic-model')
                # One warmup plus a shell call and final answer for each bot.
                requests = [self.model.requests.get(timeout=3) for _ in range(5)]
                self.assertEqual({r['model'] for r in requests}, {'synthetic-model'})
                for request in requests:
                    self.assertEqual([tool['name'] for tool in request['tools']],
                                     ['shell', 'read', 'write', 'edit', 'wait'])
                self.assertTrue(self.model.requests.empty())


if __name__ == "__main__":
    unittest.main()
