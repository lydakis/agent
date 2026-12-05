"""The copy the daemon takes before it migrates a store.

A store an older release left is copied beside itself, and the copy
checked, before the daemon migrates it, so a release can go back to it as
it was; the daemon's output says so first, with the store's size. A store
whose every step from its schema only adds (`ADDS_ONLY` in
src/store/db.rs) is migrated with no copy: release/store_down.py takes
those steps back with nothing lost.
"""
import os
import re
import sqlite3
import subprocess
import sys
import unittest
from pathlib import Path

from bench.runtime_client import Client
from tests.test_runtime import ModelFixture

ROOT = Path(__file__).resolve().parent.parent
COPYING = re.compile(r'^agent: copying the store \(\d+ MB\) before migrating it from schema (\d+) to (\d+)$')


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class StoreCopyTests(ModelFixture):
    def opened(self, store, name):
        """The schema the daemon opened `store` at, and the lines of its
        output that say it copied the store."""
        log = self.path / name
        with open(log, 'w') as output:
            client = Client(self.binary, store, self.url, stderr=output)
            schema = client.ready['schema']
            self.assertIn('result', client.request('bots'))
            client.close()
        said = [COPYING.match(line) for line in log.read_text().splitlines()]
        return schema, [line.groups() for line in said if line]

    def down(self, store, schema):
        done = subprocess.run([sys.executable, ROOT / 'release' / 'store_down.py', store, str(schema)],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        # Its own copy of the store, named by the second it was taken, is
        # not what this test looks at; two in one second would collide.
        for copy in self.path.glob('*.backup'):
            copy.unlink()

    def copies(self):
        return sorted(path.name for path in self.path.glob('*.backup.zst'))

    def columns(self, store, table):
        with sqlite3.connect(store) as conn:
            names = {row[1] for row in conn.execute(f'PRAGMA table_info({table})')}
        conn.close()
        return names

    def test_a_store_is_copied_only_when_a_step_does_more_than_add(self):
        store = self.path / 'state.sqlite'
        schema, copied = self.opened(store, 'new.log')
        self.assertEqual(copied, [])

        # 121 -> 122 rebuilds `turn_models` with the tier in its key, so
        # no store before 122 is opened without a copy: every step from 116
        # to 121 only adds, and 122 does more.
        self.down(store, 121)
        self.assertNotIn('tier', self.columns(store, 'turn_models'))
        self.assertEqual(self.opened(store, 'from-121.log'), (schema, [('121', str(schema))]))
        self.assertEqual(self.copies(), ['state.sqlite.schema-121.backup.zst'])
        self.assertIn('tier', self.columns(store, 'turn_models'))
        for copy in self.path.glob('*.backup.zst'):
            copy.unlink()
        # And store_down.py takes the adding steps back too.
        self.down(store, 116)
        self.assertFalse({'parent', 'audit'} & self.columns(store, 'answers'))

        # 113 -> 114 moves texts: the store is copied, and the daemon's
        # output says so.
        self.down(store, 113)
        self.assertEqual(self.opened(store, 'from-113.log'), (schema, [('113', str(schema))]))
        self.assertEqual(self.copies(), ['state.sqlite.schema-113.backup.zst'])


if __name__ == '__main__':
    unittest.main()
