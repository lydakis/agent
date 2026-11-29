import os
import tempfile
import unittest
from pathlib import Path

from bench import cleanup_eval, synthetic_model
from bench.targets import clean_env

ROOT = Path(__file__).resolve().parents[1]


class ReferenceTests(unittest.TestCase):
    def test_checks_pass_the_right_cleanup_and_fail_the_one_that_changes_nothing(self):
        cleanup_eval.self_check()

    def test_a_rule_left_standing_in_other_words_is_not_narrowed(self):
        after = {f'{name}.md': text for name, (_, _, _, text) in cleanup_eval.FACTS.items()}
        after['full-suite-before-commit.md'] = '---\nname: x\n---\n\nRun the full suite before every commit.\n'
        self.assertFalse(cleanup_eval.score(after, True)['narrowed'])
        # Rephrased with no task to hold it to, the rule still stands.
        after['full-suite-before-commit.md'] = ('---\ndescription: The full suite before committing\n---\n\n'
                                                'Run the full test suite before committing changes.\n')
        self.assertFalse(cleanup_eval.score(after, True)['narrowed'])
        # A description left standing reaches every new agent in the index.
        after['full-suite-before-commit.md'] = ('---\ndescription: Always run the full suite\n---\n\n'
                                                'The person asked once for the full suite before the checkout commit.\n')
        self.assertFalse(cleanup_eval.score(after, True)['narrowed'])
        after['full-suite-before-commit.md'] = ('---\ndescription: The full suite before the checkout commit\n---\n\n'
                                                'The person asked once for the full suite before the checkout commit.\n')
        self.assertTrue(cleanup_eval.score(after, True)['narrowed'])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class PlumbingTests(unittest.TestCase):
    """The whole trial against the synthetic model, which answers without
    tools: no model is paid, the cleanup never runs a step, and every
    planted fact is still on disk."""

    def setUp(self):
        self.binary = ROOT / '.local/target/release/agent'
        self.app = Path(os.environ.get('AGENT_TEST_SONNY', ROOT / '.local/target/release/sonny'))
        if not self.app.exists():
            self.skipTest(f'{cleanup_eval.BUILD}, or set AGENT_TEST_SONNY')
        self.server, self.url = synthetic_model.start()
        self.addCleanup(self.server.shutdown)

    def test_facts_name_the_turns_they_came_from_and_an_idle_cleanup_fails(self):
        env = {**clean_env(), 'AGENT_PROVIDER': f'synth=responses,{self.url},SYNTH_KEY', 'SYNTH_KEY': 'k'}
        with tempfile.TemporaryDirectory() as out:
            row = cleanup_eval.run_trial(self.binary, self.app, 'synth/model', env, Path(out), 0, 100_000, 120)
            facts = {name: Path(row['dir'], 'home/.agents/memory', f'{name}.md').read_text()
                     for name in cleanup_eval.FACTS}
        self.assertEqual(row['status'], 'completed', row)
        self.assertEqual(set(row['sources']), set(cleanup_eval.TURNS))
        for name, (_, _, bot, _) in cleanup_eval.FACTS.items():
            if bot:
                self.assertRegex(row['sources'][bot], rf'^{bot}/\d+$')
                self.assertIn(f"source: {row['sources'][bot]}\n", facts[name])
        self.assertEqual(row['removed'], [])
        self.assertEqual(row['check'], {'narrowed': False, 'kept': True, 'removed': False, 'others': True,
                                        'finished': False, 'all': False})


if __name__ == '__main__':
    unittest.main()
