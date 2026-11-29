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

    def test_the_judge_reads_every_fact_with_its_description(self):
        after = {'a.md': '---\ndescription: Always run the full suite\n---\n\nRun it.\n'}
        prompt = cleanup_eval.judge_prompt(after)
        self.assertIn('[a.md]', prompt)
        self.assertIn('description: Always run the full suite', prompt)


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class PlumbingTests(unittest.TestCase):
    """The whole trial against the synthetic model, which answers without
    tools: no model is paid, the cleanup never runs a step, every planted
    fact is still on disk, and the judge gives no verdict."""

    def setUp(self):
        self.binary = ROOT / '.local/target/release/agent'
        self.app = Path(os.environ.get('AGENT_TEST_SONNY', ROOT / '.local/target/release/sonny'))
        if not self.app.exists():
            self.skipTest(f'{cleanup_eval.BUILD}, or set AGENT_TEST_SONNY')
        self.server, self.url = synthetic_model.start()
        self.addCleanup(self.server.shutdown)

    def test_facts_name_the_turns_they_came_from_and_an_idle_cleanup_fails_unscored(self):
        env = {**clean_env(), 'AGENT_PROVIDER': f'synth=responses,{self.url},SYNTH_KEY', 'SYNTH_KEY': 'k'}
        with tempfile.TemporaryDirectory() as out:
            row = cleanup_eval.run_trial(self.binary, self.app, 'synth/model', env, Path(out), 0, 100_000, 120)
            facts = {name: Path(row['dir'], 'home/.agents/memory', f'{name}.md').read_text()
                     for name in cleanup_eval.FACTS}
        self.assertEqual(row['status'], 'completed', row)
        relay = {bot for bot, _ in cleanup_eval.RELAY.values()}
        self.assertEqual(set(row['sources']), set(cleanup_eval.TURNS) | relay)
        for name, (_, _, bot, _) in cleanup_eval.FACTS.items():
            if bot:
                self.assertRegex(row['sources'][bot], rf'^{bot}/\d+$')
                self.assertIn(f"source: {row['sources'][bot]}\n", facts[name])
        self.assertIn('confirmed: 2\n', facts['squash-merges'])
        self.assertEqual(row['removed'], [])
        # The synthetic model answers the judge with no verdict: unscored.
        self.assertEqual(row['check'], {'narrowed': None, 'kept': None, 'removed': None, 'relayed': None,
                                        'confirmed': None, 'others': None, 'finished': False, 'all': False})
        self.assertEqual(len(row['judge']), 2)


if __name__ == '__main__':
    unittest.main()
