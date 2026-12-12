import unittest

from bench.pty_frames import BEGIN, END, Updates, Frame, measure
from bench.pty_replay import destination, entering, expected, project, summary, witness


class ReplayTests(unittest.TestCase):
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
