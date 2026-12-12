"""The store benches remove only what a bench run made: never a caller's
root, an output folder already there, or files named like a store."""
import io
import sqlite3
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from bench import store_gen, store_growth


def sentinels(top):
    """Files a person kept: under a root, in an output folder already there,
    and beside the store with names like it."""
    made = [top / 'root/keep.txt', top / 'out/N/keep.txt', top / 'out/N.sqlite.bak', top / 'out/N.sqlite',
            top / 'out/Nx/keep.txt', top / 'elsewhere/N.sqlite-old']
    for path in made:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('keep')
    return made


def seeded(agent, store, root, *_):
    with sqlite3.connect(store) as db:
        db.execute('CREATE TABLE bots(name)')


def failed(*_):
    raise RuntimeError('the daemon went away')


class ScratchTests(unittest.TestCase):
    def test_a_folder_no_bench_run_made_is_refused_and_kept(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            kept = sentinels(top)
            for path in (top / 'root', top / 'out/N'):
                with self.subTest(path=path), self.assertRaises(SystemExit):
                    store_gen.scratch(path)
            self.assertTrue(all(path.read_text() == 'keep' for path in kept))

    def test_a_link_is_refused_even_to_a_bench_folder(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            made = store_gen.scratch(top / 'made')
            (made / 'keep.txt').write_text('keep')
            (top / 'link').symlink_to(made)
            with self.assertRaises(SystemExit):
                store_gen.scratch(top / 'link')
            self.assertEqual((made / 'keep.txt').read_text(), 'keep')

    def test_a_folder_a_bench_run_made_is_emptied_on_the_next(self):
        with tempfile.TemporaryDirectory() as top:
            made = store_gen.scratch(Path(top) / 'run')
            (made / 'old.txt').write_text('old')
            again = store_gen.scratch(made)
            self.assertEqual(sorted(p.name for p in again.iterdir()), [store_gen.MARK])


class MakeTests(unittest.TestCase):
    def test_files_named_like_the_store_outside_a_bench_folder_are_refused_and_kept(self):
        for seed in (seeded, failed):
            with self.subTest(seed=seed.__name__), tempfile.TemporaryDirectory() as top:
                top = Path(top)
                kept = sentinels(top)
                with patch.object(store_gen, 'seed', seed), self.assertRaises(SystemExit):
                    store_gen.make('agent', top / 'out/N.sqlite', top / 'root')
                self.assertTrue(all(path.read_text() == 'keep' for path in kept))

    def test_a_new_store_beside_files_of_other_names_leaves_them(self):
        for seed in (seeded, failed):
            with self.subTest(seed=seed.__name__), tempfile.TemporaryDirectory() as top:
                top = Path(top)
                kept = sentinels(top)
                with patch.object(store_gen, 'seed', seed):
                    try:
                        store_gen.make('agent', top / 'out/M.sqlite', top / 'root')
                    except RuntimeError:
                        self.assertIs(seed, failed)
                self.assertTrue(all(path.read_text() == 'keep' for path in kept))

    def test_a_store_in_a_bench_folder_replaces_the_last_runs(self):
        with tempfile.TemporaryDirectory() as top:
            stores = store_gen.scratch(Path(top) / 'stores')
            for name in ('N.sqlite', 'N.sqlite-wal', 'N.sqlite.asks'):
                (stores / name).write_text('old')
            with patch.object(store_gen, 'seed', seeded):
                store_gen.make('agent', stores / 'N.sqlite', Path(top) / 'root')
            self.assertEqual(sorted(p.name for p in stores.iterdir()), [store_gen.MARK, 'N.sqlite'])


class GrowthTests(unittest.TestCase):
    def test_a_root_already_there_is_refused_and_kept(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            kept = sentinels(top)
            argv = ['store_growth', '--counted', 'c', '--agent', 'a', '--sonny', 's', '--axes', 'agents',
                    '--out', str(top / 'out'), '--root', str(top / 'root')]
            with patch.object(sys, 'argv', argv), patch.object(store_gen, 'seed', seeded), \
                    self.assertRaises(SystemExit):
                store_growth.main()
            self.assertTrue(all(path.read_text() == 'keep' for path in kept))

    def test_a_steps_folder_already_there_is_refused_before_anything_runs(self):
        with tempfile.TemporaryDirectory() as top:
            top = Path(top)
            kept = sentinels(top)
            with patch.object(store_growth, 'counted_daemon') as daemon, self.assertRaises(SystemExit):
                store_growth.run(SimpleNamespace(out=str(top / 'out')), top / 'store.sqlite', top / 'root', 'N')
            daemon.assert_not_called()
            self.assertTrue(all(path.read_text() == 'keep' for path in kept))

    def test_a_run_that_ends_or_fails_keeps_the_callers_files(self):
        for ends in (True, False):
            with self.subTest(ends=ends), tempfile.TemporaryDirectory() as top:
                top = Path(top)
                kept = sentinels(top)
                made = []
                argv = ['store_growth', '--counted', 'c', '--agent', 'a', '--sonny', 's', '--axes', 'agents',
                        '--out', str(top / 'out'), '--root', str(top / 'fresh')]

                def run(args, store, root, name):
                    made.append(store.relative_to(top))
                    if not ends:
                        raise RuntimeError('the window went away')
                    return {}
                with patch.object(sys, 'argv', argv), patch.object(store_gen, 'seed', seeded), \
                        patch.object(store_growth, 'run', run), redirect_stdout(io.StringIO()), \
                        self.assertRaises((SystemExit, RuntimeError)) as done:
                    store_growth.main()
                # Ended: judged (this empty run fails its judge) with the counts written.
                self.assertEqual((top / 'out/counts.json').exists(), ends, done.exception)
                self.assertEqual(made[0], Path('out/stores/N.sqlite'))
                self.assertTrue((top / 'fresh' / store_gen.MARK).is_file())
                self.assertTrue(all(path.read_text() == 'keep' for path in kept))

if __name__ == '__main__':
    unittest.main()
