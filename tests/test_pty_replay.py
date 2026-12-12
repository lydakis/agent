import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from bench.pty_frames import BEGIN, END, Updates, Frame, measure
from bench.pty_replay import PrivateFleet, destination, entering, expected, project, summary, witness
from bench.ui_loads import Fleet


class ReplayTests(unittest.TestCase):
    @patch('bench.pty_replay.sys.platform', 'linux')
    @patch.object(Fleet, 'serve')
    def test_service_manager_and_real_providers_are_unavailable_before_launch(self, serve):
        with tempfile.TemporaryDirectory() as temp:
            fleet = PrivateFleet.__new__(PrivateFleet)
            fleet.work = Path(temp)
            fleet.home = fleet.work / 'home'
            (fleet.home / '.agent').mkdir(parents=True)
            fleet.server = SimpleNamespace(server_port=1234)
            fleet.url = 'https://provider.invalid'
            with self.assertRaises(ValueError):
                fleet.serve()
            serve.assert_not_called()
            fleet.url = 'http://127.0.0.1:1234/v1'
            fleet.serve()
            fleet.serve()
            self.assertEqual(serve.call_count, 2)
            self.assertEqual(Path(fleet.env['XDG_RUNTIME_DIR']), fleet.work / 'runtime')
            self.assertEqual(list((fleet.work / 'runtime').iterdir()), [])
            self.assertFalse((Path(fleet.env['PATH']) / 'systemctl').exists())
            self.assertEqual((fleet.home / '.agent/config.toml').read_text(), 'auto_update = false\n')

    def test_only_complete_synchronized_updates_count(self):
        frames = Updates()
        self.assertEqual(list(frames.push(b'other' + BEGIN[:4], 1)), [])
        self.assertEqual(list(frames.push(BEGIN[4:] + b'destination' + END[:3], 2)), [])
        self.assertEqual(list(frames.push(END[3:] + BEGIN + b'next' + END, 3)),
                         [(1, b'other' + BEGIN + b'destination' + END), (3, BEGIN + b'next' + END)])
        for invalid in (END, BEGIN + BEGIN + END):
            with self.assertRaises(ValueError):
                list(Updates().push(invalid, 1))

    def test_pre_key_partial_and_tied_frames_are_not_a_result(self):
        for start in (10, 11):
            with self.assertRaises(ValueError):
                measure((10, 11), Frame(1, start, 12, 14, (), ()))
        result = measure((10, 11), Frame(1, 12, 13, 15, (), ()))
        self.assertEqual(result['received_ns'], 13)
        self.assertEqual(result['decoded_ns'], 15)

    def test_only_the_destination_assistant_body_counts(self):
        mark = witness(1)
        frame = lambda *lines: Frame(1, 1, 2, 3, lines, ())
        self.assertTrue(destination(1)(frame('  ' + mark, '› A message of your own')))
        for bad in (('md:3 newest reply of p1.lead',), (mark[:-1],), (mark, 'every project'),
                    ('› ' + mark,), (' ' * 120 + mark,), (mark, witness(2)), (mark, mark)):
            self.assertFalse(destination(1)(frame(*bad)))
        self.assertFalse(destination(2)(frame(mark)))
        with self.assertRaises(ValueError):
            entering(2)(frame(mark))

    def test_project_must_be_highlighted_not_just_present(self):
        lines = ('every project', 'Proj 000', 'Proj 001')
        for selected in ((), lines[1:], lines[1:2]):
            self.assertFalse(project(1)(Frame(1, 1, 2, 3, lines, selected)))
        self.assertTrue(project(1)(Frame(1, 1, 2, 3, lines, lines[2:])))

    def test_no_survivor_median_or_mislabelled_direction(self):
        rows = [dict(id=key, reply={'ms': 38.0}) for key in expected()]
        self.assertEqual(len(rows), 3 * 2 * 2 * 6 * 2)
        self.assertEqual(len(summary(rows)), 12)
        for bad in (rows[:-1], rows + rows[:1], rows[::-1], [rows[1], *rows[1:]],
                    [{**rows[0], 'reply': {'ms': None}}, *rows[1:]]):
            with self.assertRaises(ValueError):
                summary(bad)
