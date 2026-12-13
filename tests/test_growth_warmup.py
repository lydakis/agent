"""The second window counts only after the first host finishes its store work."""
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from bench.store_growth import Warmup, warm_sample


class WarmupTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.store = Path(temporary.name) / 'test.sqlite'
        self.record = Path(str(self.store) + '.sonny-migrated')
        self.log = Path(str(self.store) + '.companions') / 'sonny-tool-host.log'
        self.log.parent.mkdir()
        self.host = Warmup(self.store, 512, home=False)
        self.migrations = 'ask-relations\nask-flags-2\nmargin-relations\nquestion-reads-gone\ntool-sets\n'
        self.serving = dict(event='serving', pid=123)
        self.config = dict(event='pass', config=True, read=512, bots=512, configured=0, failed=0, busy=0)

    def emit(self, *events):
        with self.log.open('a') as stream:
            for event in events:
                stream.write(json.dumps(event) + '\n')

    def test_a_complete_no_change_pass_is_not_a_migration_barrier(self):
        with_home = Warmup(self.store, 512, home=True)
        self.emit(self.serving, self.config)
        self.record.write_text(self.migrations.replace('margin-relations\n', ''))
        self.assertFalse(self.host.ready())
        self.record.write_text(self.migrations)
        self.assertTrue(self.host.ready())
        self.assertFalse(with_home.ready())
        self.record.write_text(self.migrations + 'reaction-relations\n')
        self.assertTrue(with_home.ready())

    def test_a_record_does_not_prove_a_pass_or_accept_a_partial_log_line(self):
        self.record.write_text(self.migrations)
        self.emit(self.serving)
        with self.log.open('a') as stream:
            stream.write(json.dumps(self.config))
        self.assertFalse(self.host.ready())
        with self.log.open('a') as stream:
            stream.write('\n')
        self.assertTrue(self.host.ready())

    def test_a_failed_busy_or_incomplete_pass_is_not_steady_state(self):
        for change in (dict(bots=511, read=511), dict(read=511), dict(failed=1), dict(busy=1),
                       dict(configured=-1), dict(configured=513), dict(configured=None)):
            with self.subTest(change=change):
                self.log.unlink(missing_ok=True)
                self.record.unlink(missing_ok=True)
                host = Warmup(self.store, 512, home=False)
                self.record.write_text(self.migrations)
                self.emit(self.serving, {**self.config, **change})
                with self.assertRaisesRegex(RuntimeError, 'config'):
                    host.ready()

    def test_neither_a_stale_marker_nor_another_host_can_finish_the_pass(self):
        self.record.write_text(self.migrations)
        with self.assertRaisesRegex(RuntimeError, 'fresh'):
            Warmup(self.store, 512, home=False)
        self.emit(self.serving, self.config)
        self.assertTrue(self.host.ready())
        self.emit(self.serving)
        with self.assertRaisesRegex(RuntimeError, 'restart'):
            self.host.ready()

    def test_a_rescan_cannot_hide_a_failed_initial_pass(self):
        for event in ('config_unread', 'pass_incomplete'):
            with self.subTest(event=event):
                self.log.unlink(missing_ok=True)
                self.record.unlink(missing_ok=True)
                host = Warmup(self.store, 512, home=False)
                self.record.write_text(self.migrations)
                self.emit(self.serving, dict(event=event, config=True, error='private'),
                          {**self.config, 'config': False}, self.config)
                with self.assertRaisesRegex(RuntimeError, 'incomplete warmup config pass'):
                    host.ready()

    def test_a_reconnect_is_not_an_uninterrupted_warmup(self):
        self.record.write_text(self.migrations)
        self.emit(self.serving, self.config, dict(event='disconnected'))
        with self.assertRaisesRegex(RuntimeError, 'disconnected'):
            self.host.ready()

    def test_first_window_and_late_steps_are_never_subtracted_from_measured_start(self):
        self.emit(self.serving, self.config, {**self.config, 'configured': 8})
        self.record.write_text(self.migrations)
        counter = Mock(side_effect=[{'a': [3, 80, 33]}, {'a': [1, 11, 11]}, {'a': [1, 12, 12]}])
        with patch('builtins.print'):
            result = self.host.finish('N', counter, began=0, original=({'bots': 4}, 10, 200))
        self.assertEqual(result['first']['steps'], 80)
        self.assertEqual(result['first']['bytes'], 200)
        self.assertEqual(result['transition']['steps'], 11)
        self.assertTrue(result['transition']['complete'])
        self.assertEqual([row['configured'] for row in result['transition']['passes']], [0, 8])
        self.assertEqual(counter(), {'a': [1, 12, 12]})

    def test_a_timeout_preserves_both_phases_without_logging_payloads(self):
        self.emit(self.serving, dict(event='other', detail='private'))
        counter = Mock(side_effect=[{'private': [2, 35, 22]}, {'private': [3, 51, 28]}])
        with patch('builtins.print') as printed, self.assertRaisesRegex(RuntimeError, 'incomplete'):
            self.host.finish('N', counter, began=0, original=(dict(bots=12), 18, 240), limit=0)
        self.assertEqual(counter.call_count, 2)
        lines = [call.args[0] for call in printed.call_args_list]
        self.assertNotIn('private', str(lines))
        self.assertIn('"steps": 35', lines[0])
        self.assertIn('"steps": 51', lines[1])

    def test_history_counts_are_global_vm_steps_not_item_or_lineage_reads(self):
        item = 'SELECT CASE WHEN length(n.item)<=?2 THEN n.item END'
        place = 'SELECT parent,depth,skip,start FROM lineage WHERE node=?'
        report = warm_sample({item: [3, 90, 30], place: [4, 60, 15], 'other': [5, 20, 4]}, 2.75)
        self.assertEqual((report['seconds'], report['steps']), (2.75, 170))
        self.assertEqual(report['items'], [3, 90, 30])
        self.assertEqual(report['lineage'], [4, 60, 15])
