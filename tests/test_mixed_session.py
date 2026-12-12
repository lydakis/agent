import unittest
from unittest.mock import Mock

from bench.mixed_session import audit, summary, switch_lead
from bench.ui_loads import DOWN, ENTER, LEFT, UP


class MixedSessionTests(unittest.TestCase):
    def test_picker_timings_are_separate_from_enter_to_reply(self):
        window = Mock()
        window.press.return_value.wait.side_effect = [
            {'projects': 11}, {'selected': 12}, {'reply': 13, 'empty': 14},
            {'projects': 21}, {'selected': 22}, {'reply': 23, 'empty': 24},
        ]
        self.assertEqual(switch_lead(window, 1), (11, 12, 13))
        self.assertEqual(switch_lead(window, 0), (21, 22, 23))
        self.assertEqual([press.args[0] for press in window.press.call_args_list],
                         [LEFT, DOWN, ENTER, LEFT, UP, ENTER])

    def test_equal_event_counts_can_hide_a_missing_finish(self):
        seen = [{'event': 'accepted', 'turn': 1}, {'event': 'accepted', 'turn': 2},
                {'event': 'message', 'turn': 2}, {'event': 'turn_finished', 'turn': 2},
                {'event': 'turn_finished', 'turn': 2}]
        self.assertEqual(audit([1, 2], seen), dict(expected=4, missing=1, duplicates=1, extra=1))

    def test_small_sample_keeps_the_maximum_and_count(self):
        self.assertEqual(summary([9, 1, 3, 2]), dict(count=4, p50=2, p95=9, p99=9, max=9))
