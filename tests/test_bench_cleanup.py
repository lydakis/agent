"""The store benches never remove what they find: a caller's root, an
output folder already there, a store, or files beside one. They remove
only the folders they made for the run, once it ends."""
import io
import os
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
        db.execute('CREATE TABLE bots(name, workspace)')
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

    def test_a_store_and_every_sidecar_are_refused_before_any_work(self):
        for end in ('', '-wal', '-shm', '-journal', '.owner-lock', '.exits',
                    '-index', '-index-wal', '-index-shm', '-index-journal', '-index.aside'):
            for kind in ('regular', 'dangling', 'link', 'folder', 'fifo'):
                with self.subTest(end=end, kind=kind), tempfile.TemporaryDirectory() as top:
                    top = Path(top)
                    path, target = top / f'out{end}', top / 'target'
                    if kind == 'regular':
                        keep(path)
                    elif kind == 'folder':
                        keep(path / 'sentinel')
                    elif kind == 'fifo':
                        os.mkfifo(path)
                    else:
                        if kind == 'link':
                            keep(target)
                        path.symlink_to(target)
                    before = path.lstat()
                    with patch.object(store_gen, 'seed') as seed, self.assertRaisesRegex(SystemExit, 'already exists'):
                        store_gen.make('agent', top / 'out', top / 'root')
                    seed.assert_not_called()
                    self.assertFalse((top / 'root').exists())
                    self.assertEqual((path.lstat().st_ino, path.lstat().st_mode), (before.st_ino, before.st_mode))
                    if kind in ('regular', 'folder', 'link'):
                        kept(self, [path / 'sentinel' if kind == 'folder' else path])
                    if kind == 'dangling':
                        self.assertFalse(target.exists())

    def test_a_damaged_index_archive_is_not_an_active_sidecar(self):
        with tempfile.TemporaryDirectory() as top, patch.object(store_gen, 'seed', seeded):
            top = Path(top)
            sentinels = keep(top / 'N-index.damaged-1/N-index', top / 'N-index.backup', top / 'N.exits-notes')
            store_gen.make('agent', top / 'N', top / 'root')
            kept(self, sentinels)

    def test_standalone_generation_requires_a_new_root(self):
        with tempfile.TemporaryDirectory() as top, patch.object(store_gen, 'seed') as seed:
            top = Path(top)
            sentinels = keep(top / 'root/seed.sock', top / 'root/w/p0/.git/config')
            with patch.object(sys, 'argv', ['store_gen', 'agent', str(top / 'out'), '--root', str(top / 'root')]), \
                    self.assertRaisesRegex(SystemExit, 'already exists'):
                store_gen.main()
            seed.assert_not_called()
            kept(self, sentinels)

    def test_the_seed_uses_a_private_socket_and_home_not_the_project_root(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            sentinels = keep(top / 'root/seed.sock', top / 'root/seed.sock.owner-lock', top / 'root/seed.sock.b/s')

            def launch(command, **options):
                env = options['env']
                home = Path(env['HOME'])
                self.assertNotEqual(home, top)
                self.assertEqual(home.stat().st_mode & 0o777, 0o700)
                self.assertEqual(env['XDG_RUNTIME_DIR'], str(home))
                self.assertNotIn('DBUS_SESSION_BUS_ADDRESS', env)
                self.assertEqual(Path(command[command.index('--socket') + 1]), home / 'seed.sock')
                raise RuntimeError('did not start')

            with patch.object(store_gen, 'folders', return_value=[]), patch.object(store_gen, 'start') as model, \
                    patch.object(store_gen.subprocess, 'Popen', side_effect=launch) as daemon:
                model.return_value = (model, 'unused')
                with self.assertRaisesRegex(RuntimeError, 'did not start'):
                    store_gen.seed('agent', top / 'store', top / 'root')
                daemon.assert_called_once()
                model.shutdown.assert_called_once()
            kept(self, sentinels)

    def test_a_seed_destination_filled_during_generation_is_not_replaced(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            cache = top / 'seed-1-8-12.sqlite'

            def fill(*args):
                seeded(*args)
                keep(cache)

            with patch.object(store_gen, 'seed', fill), self.assertRaises(FileExistsError):
                store_gen.make('agent', top / 'out', top / 'root', projects=1, seeds=top)
            kept(self, [cache])

    def test_an_explicit_cache_is_copied_not_overwritten_or_followed_through_a_link(self):
        with tempfile.TemporaryDirectory() as top, patch.object(store_gen, 'seed') as seed:
            top = Path(top)
            seeds = top / 'seeds'
            seeds.mkdir()
            path = seeds / 'seed-1-8-12.sqlite'
            path.symlink_to(top / 'missing')
            with self.assertRaises(SystemExit):
                store_gen.make('agent', top / 'out', top / 'root', projects=1, seeds=seeds)
            self.assertFalse((top / 'missing').exists())
            path.unlink()
            with closing(sqlite3.connect(path)) as db, db:
                db.execute('CREATE TABLE bots(name, workspace)')
                db.execute("INSERT INTO bots VALUES('p0.lead','old')")
            before = path.read_bytes()
            with patch.dict(os.environ, {'GIT_DIR': 'wrong'}), patch.object(store_gen.subprocess, 'run') as git:
                made = store_gen.make('agent', top / 'out', top / 'root', projects=1, seeds=seeds)
                self.assertNotIn('GIT_DIR', git.call_args.kwargs['env'])
            seed.assert_not_called()
            self.assertEqual(path.read_bytes(), before)
            with closing(sqlite3.connect(made)) as db:
                root, = db.execute('SELECT workspace FROM bots').fetchone()
                self.assertEqual(Path(root), (top / 'root/w/p0').resolve())
                self.assertTrue((Path(root) / '.agents/project.toml').exists())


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
