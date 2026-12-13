import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from bench.footprint import owner_index, rss_checkpoint
from bench.lookout_scale import Bench
from bench.perf_gate import compare


def footprint(cpu, jobs=3, next_ready=1, checkpoints=0):
    operations = {'begin': {'count': jobs}, 'commit': {'count': 9}, 'next_ready': {'count': next_ready}}
    if checkpoints:
        operations['checkpoint'] = {'count': checkpoints}
    return {'idle_rss_mib': 18.0, 'per_idle_bot_kib': 1.0, 'turns_rss_mib': 27.0, 'cpu_ms_per_turn': cpu,
            'operations': operations}


class WorkspaceFootprintTests(unittest.TestCase):
    def test_checkpoint_keeps_only_light_counters_in_native_units(self):
        process = Mock(pid=123)
        process.io_counters.return_value.write_bytes = 4096
        status = b'Name:\tagent\nVmRSS:\t19 kB\nRssAnon: 11 kB\nRssFile: 7 kB\nRssShmem: 1 kB\n'
        with patch.object(Path, 'read_bytes', return_value=status):
            self.assertEqual(rss_checkpoint(process), {
                'VmRSS': 19, 'RssAnon': 11, 'RssFile': 7, 'RssShmem': 1, 'write_bytes': 4096})
        with patch.object(Path, 'read_bytes', side_effect=PermissionError):
            self.assertIsNone(rss_checkpoint(process))

    def test_owner_allocation_is_distinct_from_absence_or_an_unreadable_store(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'state.sqlite'
            self.assertIsNone(owner_index(path))
            self.assertFalse(path.exists())
            db = sqlite3.connect(path)
            self.addCleanup(db.close)
            if not db.execute("SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')").fetchone()[0]:
                self.skipTest('SQLite dbstat required')
            db.executescript("CREATE TABLE bots(workspace TEXT, id INTEGER);"
                             "INSERT INTO bots VALUES('/shared',1),('/shared',2);")
            self.assertEqual(owner_index(path), {'bindings': 2, 'paths': 1, 'path_bytes': 14,
                                                 'owner_pages_bytes': 0})
            size, = db.execute('PRAGMA page_size').fetchone()
            db.execute('CREATE INDEX workspace_owners ON bots(workspace,id) WHERE workspace IS NOT NULL')
            db.commit()
            self.assertEqual(owner_index(path)['owner_pages_bytes'], size)


class PerfGateTests(unittest.TestCase):
    def screen(self, base, head):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        for side, runs in (('base', base), ('head', head)):
            folder = root / f'footprint-{side}-0'
            folder.mkdir()
            rows = [{'warmup': True, **footprint(99)}] + [{'warmup': False, **run} for run in runs]
            (folder / 'result.json').write_text(json.dumps({'runs': rows}))
        return compare(root, ['footprint'])

    def test_more_store_work_fails_and_timing_only_warns_when_runs_do_not_overlap(self):
        # Timed counts and overlapping runs say nothing.
        _, failed, warned = self.screen([footprint(1.0), footprint(1.5)],
                                        [footprint(1.4, next_ready=7), footprint(1.1, checkpoints=4)])
        self.assertEqual((failed, warned), ([], []))
        # Every head run slower than every base run, by more than 15%.
        _, failed, warned = self.screen([footprint(1.0), footprint(1.1)], [footprint(1.4), footprint(1.5)])
        self.assertEqual(failed, [])
        self.assertEqual(len(warned), 1)
        self.assertIn('CPU per turn', warned[0])
        # One store job more a turn fails, whatever the timings.
        _, failed, _ = self.screen([footprint(1.0), footprint(1.0)], [footprint(1.0), footprint(1.0, jobs=4)])
        self.assertEqual(failed, ['footprint: begin rose from 3 to 4'])

    def test_timing_with_zero_base_median(self):
        for base, head, change, warnings in [
            ([0], [0], '+0.0%', []),
            ([0, 0], [10, 10], 'new', ['footprint: CPU per turn, ms 0 -> 10 (new)']),
            ([0], [-1], '+0.0%', []),
            ([0, 0, 1], [2, 3, 4], 'new', ['footprint: CPU per turn, ms 0 -> 3 (new)']),
            ([0, 0, 2], [2, 3, 4], 'new', []),
            ([0, 0, 4], [2, 3, 4], 'new', []),
        ]:
            with self.subTest(base=base, head=head):
                rows, failed, warned = self.screen([footprint(v) for v in base], [footprint(v) for v in head])
                self.assertIn(('footprint', 'CPU per turn, ms', 0, head[len(head) // 2], change), rows)
                self.assertEqual(failed, [])
                self.assertEqual(warned, warnings)

    def test_missing_or_warmup_only_round_cannot_be_pooled_with_another(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for side, index, warmup in [('base', 1, False), ('head', 1, True),
                                        ('head', 2, False)]:
                output = root / f'footprint-{side}-{index}'
                output.mkdir()
                run = {**footprint(1), 'warmup': warmup}
                (output / 'result.json').write_text(json.dumps({'runs': [run]}))
            rows, failed, warned = compare(root, ['footprint'])
        self.assertEqual(failed, ['footprint: no measured head runs in round 1',
                                  'footprint: no measured base runs in round 2'])
        self.assertEqual((rows, warned), ([], []))

    def test_equal_totals_cannot_hide_unequal_rounds(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for side, short_round in [('base', 2), ('head', 1)]:
                for index in (1, 2):
                    output = root / f'footprint-{side}-{index}'
                    output.mkdir()
                    runs = [dict(footprint(1), warmup=index == short_round), footprint(1)]
                    (output / 'result.json').write_text(json.dumps({'runs': runs}))
            rows, failed, warned = compare(root, ['footprint'])
        self.assertEqual(failed, ['footprint: unequal measured runs in round 1 (base 2, head 1)',
                                  'footprint: unequal measured runs in round 2 (base 1, head 2)'])
        self.assertEqual((rows, warned), ([], []))

    def test_gate_requires_both_sides_and_reports_failed_lifecycle_runs(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            for side, statuses in [('head', ['ok', 'failed']), ('base', ['failed'])]:
                output = root / f'lifecycle-{side}-1'
                output.mkdir()
                (output / 'result.json').write_text(json.dumps({'runs': [{'status': s} for s in statuses]}))
            _, failed, _ = compare(root)
        self.assertTrue(any('footprint' in reason for reason in failed))
        for side in ('base', 'head'):
            self.assertTrue(any('lifecycle' in reason and side in reason for reason in failed))

    def test_a_turn_no_note_told_fails_where_the_base_told_every_one(self):
        def sonny(untold, p95):
            return {'lookout': {'10x100': {'untold': untold, 'note_delay_ms_p95': p95,
                                           'cpu_ms_per_1k_deltas': 10.0}}}
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        for side, run in (('base', sonny(0, 3000)), ('head', sonny(4, 1000))):
            folder = root / f'sonny-{side}-0'
            folder.mkdir()
            (folder / 'result.json').write_text(json.dumps({'runs': [run]}))
        _, failed, _ = compare(root, ['sonny'])
        # However much faster the head's notes are.
        self.assertEqual(failed, [
            'sonny: lookout at 10x100 left 4 ended turns untold, where the base told every one',
        ])


    def test_a_turn_counts_as_told_only_once_its_note_reaches_the_lead(self):
        class Control:
            def many(self, requests):
                return [{'result': {r[0]: replies[r[1]['bot']]}} for r in requests]
        replies = {'t1': [{'turn': 1, 'finished_ms': 100}], 't2': [{'turn': 1, 'finished_ms': 100}],
                   # Only the note about t1 opened a turn of the lead's.
                   'lead': [{'message': 7, 'turn': 7, 'request_id': 'lookout-a', 'started_ms': 400},
                            {'message': 8, 'turn': None, 'request_id': 'lookout-b'}]}
        bench = Bench.__new__(Bench)
        bench.args = type('Args', (), {'tasks': 2})()
        bench.control = Control()
        bench.tasks = lambda: ['t1', 't2']
        bench.leads = lambda: ['lead']
        bench.log_lines = lambda: [
            {'woke': ['t1/1/end'], 'lead': 'lead', 'request_id': 'lookout-a', 'at_ms': 200},
            {'woke': ['t2/1/end'], 'lead': 'lead', 'request_id': 'lookout-b', 'at_ms': 250}]
        notes = bench.note_delays(0)
        self.assertEqual((notes['told'], notes['untold'], notes['notes_undelivered']), (1, 1, 1))
        self.assertEqual((notes['submit_ms_p95'], notes['delay_ms_max']), (150, 300))


if __name__ == '__main__':
    unittest.main()
