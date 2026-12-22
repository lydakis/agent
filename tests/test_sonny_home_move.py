"""Sonny's one-time move of a shared install from ~/.agent to ~/.sonny, with a
real daemon: the first Sonny to start stops the daemon, renames the folder,
rewrites the paths the store keeps (`agent store rehome`) and starts the
daemon again, and the agents go on where they moved."""
import json
import os
from pathlib import Path
import subprocess
import time
import unittest

from bench.targets import clean_env
from tests.test_runtime import ModelFixture

# A start of Sonny that opens no window and changes nothing but the move:
# it reads the command rules from the home.
START = ('rules', 'check', 'true')


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class SonnyHomeMoveTests(ModelFixture):

    def setUp(self):
        super().setUp()
        self.sonny = self.binary.parent / 'sonny'
        self.home = (self.path / 'home').resolve()
        self.old = self.home / '.agent'
        self.new = self.home / '.sonny'
        (self.old / 'sonny').mkdir(parents=True)
        (self.old / 'sonny' / 'FEATURES.md').write_text('synthetic')
        # No user manager: the move lets go of no real scheduler.
        (self.path / 'run').mkdir()
        self.env = {**clean_env(), 'HOME': str(self.home), 'XDG_RUNTIME_DIR': str(self.path / 'run'),
                    'AGENT_BIN': str(self.binary.resolve()), 'AGENT_PROVIDER': f'openai=responses,{self.url}', 'GIT_CONFIG_GLOBAL': '/dev/null',
                    'GIT_AUTHOR_NAME': 't', 'GIT_AUTHOR_EMAIL': 't@example.com',
                    'GIT_COMMITTER_NAME': 't', 'GIT_COMMITTER_EMAIL': 't@example.com'}
        self.addCleanup(self.shutdown)

    def shutdown(self):
        for home in (self.new, self.old):
            if (home / 'state.sqlite').exists():
                self.run_('agent', 'shutdown', '--store', str(home / 'state.sqlite'), check=False, home=home)

    def run_(self, program, *args, cwd=None, check=True, home=None):
        binary = {'agent': self.binary, 'sonny': self.sonny, 'git': 'git'}[program]
        # Agent on Sonny's home, as Sonny runs it, when one is named.
        env = {**self.env, 'AGENT_HOME': str(home)} if home else self.env
        done = subprocess.run([str(binary), *args], env=env, capture_output=True, text=True,
                              timeout=120, cwd=cwd or self.path)
        if check:
            self.assertEqual(done.returncode, 0, done.stderr + done.stdout)
        return done

    def agent_run(self, store, prompt, *flags, cwd=None):
        return self.run_('agent', 'run', '--store', str(store), *flags, '--bot', 'demo.fix', prompt, cwd=cwd,
                         home=store.parent)

    def test_a_shared_install_moves_once_and_its_agents_go_on_there(self):
        repo = self.path / 'repo'
        repo.mkdir()
        self.run_('git', 'init', '-q', '-b', 'main', cwd=repo)
        (repo / 'a').write_text('one\n')
        self.run_('git', 'add', 'a', cwd=repo)
        self.run_('git', 'commit', '-qm', 'one', cwd=repo)
        worktree = self.old / 'worktrees' / 'demo.fix'
        self.run_('git', 'worktree', 'add', '-q', '-b', 'demo.fix', str(worktree), cwd=repo)
        (worktree / 'a').write_text('uncommitted\n')
        store = self.old / 'state.sqlite'
        self.agent_run(store, 'hello', '--model', 'openai/synthetic-model', '--tools', 'echo,shell', '--new',
                       cwd=worktree)
        inode = store.stat().st_ino

        # Asking the version or for help moves nothing.
        for asking in (['--version'], ['upgrade', '--help']):
            self.run_('sonny', *asking)
            self.assertTrue(self.old.exists(), asking)

        started = time.monotonic()
        moved = self.run_('sonny', *START)
        took = time.monotonic() - started
        print(f'\nmoved a shared install with its daemon running in {took:.2f} s')

        self.assertFalse(self.old.exists(), moved.stderr)
        new_store = self.new / 'state.sqlite'
        self.assertEqual(new_store.stat().st_ino, inode, 'the store moved by the rename, not a copy')
        self.assertTrue((self.new / 'FEATURES.md').exists())
        self.assertFalse((self.new / 'sonny').exists())
        new_worktree = self.new / 'worktrees' / 'demo.fix'
        # The worktree keeps its uncommitted change, and git finds it there.
        status = self.run_('git', 'status', '--porcelain', cwd=new_worktree).stdout
        self.assertEqual(status, ' M a\n')
        listed = self.run_('git', 'worktree', 'list', '--porcelain', cwd=repo).stdout
        self.assertIn(f'worktree {new_worktree}', listed)
        # The daemon was started again on the moved store.
        stats = self.run_('agent', 'stats', '--store', str(new_store), '--no-spawn', home=self.new)
        self.assertTrue(stats.stdout)

        # The agent goes on, in its moved folder.
        inspected = json.loads(self.run_('agent', 'inspect', '--store', str(new_store), '--bot', 'demo.fix', home=self.new).stdout)
        self.assertIn(str(new_worktree), json.dumps(inspected))
        self.assertNotIn(str(self.old) + '/', json.dumps(inspected))
        self.agent_run(new_store, 'shell:printf here > marker')
        self.assertEqual((new_worktree / 'marker').read_text(), 'here')
        turns = json.loads(self.run_('agent', 'turns', '--store', str(new_store), '--bot', 'demo.fix', home=self.new).stdout)
        self.assertEqual(len(turns['turns'] if isinstance(turns, dict) else turns), 2)
        # And a fork of it starts where it is.
        self.run_('agent', 'fork', '--store', str(new_store), '--source', 'demo.fix', '--bot', 'demo.copy', home=self.new)
        fork = json.loads(self.run_('agent', 'inspect', '--store', str(new_store), '--bot', 'demo.copy', home=self.new).stdout)
        self.assertIn(str(new_worktree), json.dumps(fork))

        # Once moved, a start does nothing more.
        self.run_('sonny', *START)
        self.assertFalse(self.old.exists())

    def test_a_standalone_agent_s_home_is_left_alone(self):
        (self.old / 'sonny' / 'FEATURES.md').unlink()
        (self.old / 'sonny').rmdir()
        store = self.old / 'state.sqlite'
        self.agent_run(store, 'hello', '--model', 'openai/synthetic-model', '--new')
        # Where a daemon of an earlier release walled Sonny's programs off.
        (self.old / 'sonny' / 'programs').mkdir(parents=True)
        self.run_('sonny', *START)
        self.assertTrue(store.exists())
        self.assertFalse(self.new.exists())

    def test_a_start_that_cannot_move_says_why_and_fails(self):
        self.new.mkdir()
        refused = self.run_('sonny', *START, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('both are there', refused.stderr)
        self.assertTrue((self.old / 'sonny').exists())


if __name__ == '__main__':
    unittest.main()
