import unittest

from bench.mixed_session import audit, summary


class MixedSessionTests(unittest.TestCase):
    def test_equal_event_counts_can_hide_a_missing_finish(self):
        seen = [{'event': 'accepted', 'turn': 1}, {'event': 'accepted', 'turn': 2},
                {'event': 'message', 'turn': 2}, {'event': 'turn_finished', 'turn': 2},
                {'event': 'turn_finished', 'turn': 2}]
        self.assertEqual(audit([1, 2], seen), dict(expected=4, missing=1, duplicates=1, extra=1))

    def test_small_sample_keeps_the_maximum_and_count(self):
        self.assertEqual(summary([9, 1, 3, 2]), dict(count=4, p50=2, p95=9, p99=9, max=9))
