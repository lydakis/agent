"""The store benches never remove what they find: a caller's root, an
output folder already there, a store, or files beside one. They remove
only the folders they made for the run, once it ends."""
import io
import sqlite3
import sys
import tempfile
import unittest
from contextlib import closing, redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from bench import large_store, store_gen, store_growth


def keep(*paths):
    """Files a person kept there, as sentinels."""
    for path in paths:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('keep')
    return paths


def kept(test, paths):
    test.assertTrue(all(path.read_text() == 'keep' for path in paths), paths)


def seeded(agent, store, root, *_):
    with closing(sqlite3.connect(store)) as db, db:
        db.execute('CREATE TABLE bots(name)')
        db.execute('CREATE TABLE turns(bot)')
        db.execute("INSERT INTO turns VALUES ('p0.lead')")


def failed(*_):
    raise RuntimeError('the daemon went away')


def argv(tool, top, root=None):
    return [tool.__name__, *(['--counted', 'c'] if tool is store_growth else []), '--agent', 'a', '--sonny', 's',
            '--out', str(top / 'out'), *(['--root', str(root)] if root else [])]


class FolderTests(unittest.TestCase):
    def test_a_folder_already_there_or_a_link_is_refused_and_kept(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            sentinels = keep(top / 'root/keep.txt', top / 'mine/keep.txt')
            (top / 'link').symlink_to(top / 'mine')
            for path in (top / 'root', top / 'link'):
                with self.subTest(path=path), self.assertRaisesRegex(SystemExit, 'already exists'):
                    store_gen.folder(path)
            kept(self, sentinels)

    def test_a_folder_named_or_not_is_new_and_private(self):
        with tempfile.TemporaryDirectory() as top:
            for made in (store_gen.folder(Path(top) / 'new'), store_gen.folder()):
                try:
                    self.assertEqual(list(made.iterdir()), [])
                    self.assertEqual(made.stat().st_mode & 0o777, 0o700)
                finally:
                    made.rmdir()


class MakeTests(unittest.TestCase):
    def test_a_repeat_beside_the_first_store_keeps_what_was_saved_there(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            with patch.object(store_gen, 'seed', seeded):
                first = store_gen.make('agent', top / 'made/N.sqlite', top / 'root')
            sentinels = keep(top / 'made/N.sqlite.bak', top / 'made/N.sqlite-notes/keep.txt')
            # The same store again is refused: the first is not replaced.
            with patch.object(store_gen, 'seed', seeded), self.assertRaisesRegex(SystemExit, 'already exists'):
                store_gen.make('agent', first, top / 'root')
            with closing(sqlite3.connect(first)) as db:
                self.assertEqual(db.execute('SELECT * FROM turns').fetchall(), [('p0.lead',)])
            # Another store there, made or failing, leaves them all.
            for name, seed in (('M.sqlite', seeded), ('L.sqlite', failed)):
                with self.subTest(seed=seed.__name__), patch.object(store_gen, 'seed', seed):
                    try:
                        store_gen.make('agent', top / 'made' / name, top / 'root')
                    except RuntimeError:
                        self.assertIs(seed, failed)
                kept(self, sentinels)
            self.assertTrue(first.exists())

    def test_files_of_a_stores_sqlite_names_are_refused_and_kept(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            for end in ('-wal', '-shm', '-journal'):
                with self.subTest(end=end):
                    sentinels = keep(top / f'out/N.sqlite{end}')
                    with patch.object(store_gen, 'seed', seeded), self.assertRaisesRegex(SystemExit, 'already exists'):
                        store_gen.make('agent', top / 'out/N.sqlite', top / 'root')
                    kept(self, sentinels)
                    self.assertFalse((top / 'out/N.sqlite').exists())
                    sentinels[0].unlink()


class GrowthTests(unittest.TestCase):
    def sentinels(self, top):
        return keep(top / 'out/N/keep.txt', top / 'out/N.sqlite', top / 'out/N.sqlite.bak',
                    top / 'out/seeds/keep.txt', top / 'out/stores/keep.txt')

    def test_a_root_already_there_is_refused_and_kept(self):
        for tool in (store_growth, large_store):
            with self.subTest(tool=tool.__name__), tempfile.TemporaryDirectory() as top:
                top = Path(top)
                sentinels = (*self.sentinels(top), *keep(top / 'root/keep.txt'))
                with patch.object(sys, 'argv', argv(tool, top, top / 'root')), \
                        patch.object(store_gen, 'seed', seeded), self.assertRaisesRegex(SystemExit, 'already exists'):
                    tool.main()
                kept(self, sentinels)

    def test_a_steps_folder_already_there_is_refused_before_anything_runs(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            sentinels = keep(top / 'run/N/keep.txt')
            with patch.object(store_growth, 'counted_daemon') as daemon, self.assertRaises(FileExistsError):
                store_growth.run(SimpleNamespace(scratch=top / 'run'), top / 'store.sqlite', top / 'root', 'N')
            daemon.assert_not_called()
            kept(self, sentinels)

    def test_a_run_that_ends_or_fails_keeps_the_callers_files_and_removes_only_its_own(self):
        steps = {'open': {'seconds': 0.1, 'requests': {'bots': 1}, 'bytes': 10, 'statements': {}}}
        for tool, written in ((store_growth, 'counts.json'), (large_store, 'times.json')):
            for ends in (True, False):
                with self.subTest(tool=tool.__name__, ends=ends), tempfile.TemporaryDirectory() as top:
                    top = Path(top)
                    sentinels = self.sentinels(top)
                    roots = []

                    def run(args, store, root, name):
                        roots.append(root)
                        self.assertTrue(store.is_relative_to(args.scratch) and args.scratch.parent == top / 'out')
                        if not ends:
                            raise RuntimeError('the window went away')
                        return steps

                    with patch.object(sys, 'argv', argv(tool, top, top / 'fresh')), \
                            patch.object(store_gen, 'seed', seeded), patch.object(store_growth, 'run', run), \
                            patch.object(store_gen, 'lead_turns'), patch.object(store_gen, 'agents'), \
                            patch.object(store_gen, 'times'), redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                        try:
                            tool.main()
                        except RuntimeError:
                            self.assertFalse(ends)
                        except SystemExit as done:
                            # Ended, store growth is judged: this run's made-up counts fail it.
                            self.assertTrue(ends and tool is store_growth and done.code == 1, done)
                    self.assertEqual(roots[0], top / 'fresh')
                    self.assertEqual((top / 'out' / written).exists(), ends)
                    # Its own folders go once it ends, and stay to look at when it fails.
                    self.assertEqual((top / 'fresh').exists(), not ends)
                    self.assertEqual(len(list((top / 'out').glob('run-*'))), 0 if ends else 1)
                    kept(self, sentinels)


if __name__ == '__main__':
    unittest.main()
