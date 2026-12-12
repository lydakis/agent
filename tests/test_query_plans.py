"""The offline SQL audit must reject missing indexes on growing tables."""
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

from bench.query_plans import connect, statements


class QueryPlanTests(unittest.TestCase):
    def test_deletion_variants_preserve_running_processes_only_when_pruning(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text()
        queries = set(statements(source))
        for table in ('artifacts', 'processes', 'tools'):
            with self.subTest(table=table):
                self.assertIn(f'DELETE FROM {table} WHERE turn=?', queries)
        self.assertIn("DELETE FROM processes WHERE turn=? AND status!='running'", queries)
        # Every filter and direction of a listing is planned, with its
        # records and without.
        bots = [q for q in queries if q.startswith('SELECT name,head,') and ' FROM bots WHERE name ' in q]
        self.assertEqual(len(bots), 48)
        self.assertEqual(len([q for q in bots if ',settings,fallback,compaction_model' in q]), 24)
        self.assertTrue(any('name IN (SELECT value FROM json_each(?6))' in q for q in bots))
        self.assertTrue(any('running_turn IS NOT NULL AND closed_ms IS NULL ORDER BY name' in q
                            for q in bots))
        self.assertTrue(any('name GLOB ?3 AND running_turn IS NOT NULL ORDER BY name' in q for q in bots))
        self.assertTrue(any('name GLOB ?3 AND created_by_id = ?4 AND running_turn IS NOT NULL' in q
                            for q in bots))
        # A bot's instructions live in their own table, so a listing's rows
        # stay small and never spill into overflow pages.
        ddl = source.split('CREATE TABLE IF NOT EXISTS bots(', 1)[1].split(');', 1)[0]
        self.assertNotIn('instructions', ddl)
        self.assertTrue(all('instructions' not in q for q in bots))
        self.assertTrue(any('ORDER BY t.id DESC LIMIT ?4' in q for q in queries))
        self.assertTrue(any('ORDER BY t.id ASC LIMIT ?4' in q for q in queries))
        # A prune never drops a running process; a deletion refuses a bot
        # that still has one instead of filtering.
        prune = source.split('fn prune_records(', 1)[1].split('\n    pub fn ', 1)[0]
        self.assertNotIn('DELETE FROM processes WHERE turn=?")', prune)
        self.assertIn("status!='running'", prune)
        delete = source.split('fn delete_bot_piece_for(', 1)[1].split('\n    pub fn ', 1)[0]
        self.assertIn("p.status='running'", delete)
        self.assertNotIn("status!='running'", delete)

    def test_absorption_reads_only_waiting_messages(self):
        # A bot's finished turns grow without bound; the candidates for a
        # round boundary come from the two partial indexes alone.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        query = next(q for q in statements(source) if q.startswith('SELECT s.id,s.text,length('))
        conn = sqlite3.connect(':memory:')
        conn.executescript(ddl)
        steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, ('Bob', 1, 8, 9, 1))]
        searches = [s for s in steps if s.startswith('SEARCH messages USING')]
        self.assertEqual(sorted(searches), ['SEARCH messages USING INDEX messages_attached (bot=? AND id<?)',
                                            'SEARCH messages USING INDEX messages_steers (bot=? AND id<?)'], steps)

    def test_the_persons_words_are_read_by_their_own_index(self):
        # A lead's messages grow with every note; the person's own words
        # before a turn are read through the partial index of theirs alone.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        [query] = [q for q in statements(source) if 'o.chars' in q and 'm.person IS NULL' in q]
        conn = sqlite3.connect(':memory:')
        conn.executescript(ddl)
        steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, ('Ann', 9))]
        self.assertEqual(steps, ['SEARCH m USING INDEX messages_persons (bot=? AND id<?)',
                                 'SEARCH o USING INTEGER PRIMARY KEY (rowid=?) LEFT-JOIN'], steps)

    def test_messages_in_line_by_pattern_are_read_by_their_own_indexes(self):
        # A pattern's bots may hold millions of messages; those still in
        # line come from the partial indexes of queued and ready ones.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        queries = [q for q in statements(source) if 'WHERE m.bot GLOB ?1 AND m.id>?2' in q and 'status=' in q]
        self.assertEqual(len(queries), 6)
        conn = connect(':memory:')
        conn.executescript(ddl)
        for query in queries:
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, ('shop.*', 0, 9, 8))]
            self.assertIn('SEARCH m USING INTEGER PRIMARY KEY (rowid=?)', steps)
            self.assertIn('SCAN messages USING COVERING INDEX messages_queued', steps)
            self.assertIn('SCAN messages USING COVERING INDEX messages_ready_bot', steps)

    def test_next_expiry_uses_two_index_probes(self):
        # `next_expiry` must probe `bots_expiring` with LIMIT 1 / EXISTS
        # instead of scanning every expiring bot with MIN(CASE ...)/MAX(...).
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        [query] = [q for q in statements(source) if 'ORDER BY expires_at LIMIT 1' in q and 'EXISTS(' in q]
        conn = connect(':memory:')
        conn.executescript(ddl)
        steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, (1000,))]
        self.assertIn('SEARCH bots USING INDEX bots_expiring (expires_at>?)', steps)
        self.assertIn('SEARCH bots USING INDEX bots_expiring (expires_at>? AND expires_at<?)', steps)
        self.assertFalse(any(s.startswith('SCAN bots') for s in steps), steps)

    def test_relations_matching_prefix_seeks_bots_by_name(self):
        # A prefix pattern in `relations_matching` bounds `bots(name)` and
        # probes `forks(bot_id)` by primary key instead of scanning all forks.
        root = Path(__file__).resolve().parent.parent
        db_source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        rel_source = (root / 'src/store/db/relations.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = db_source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        [query] = [q for q in statements(rel_source)
                   if 'FROM forks JOIN bots b ON b.id=forks.bot_id' in q and 'b.name >= ?2' in q]
        conn = connect(':memory:')
        conn.executescript(ddl)
        steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, ('p1.*', 'p1.'))]
        self.assertEqual(steps, [
            'SEARCH b USING INDEX sqlite_autoindex_bots_1 (name>? AND name<?)',
            'SEARCH forks USING PRIMARY KEY (bot_id=?)',
        ], steps)

    def test_current_schema_passes_and_missing_indexes_fail(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text()
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        # Use the current runtime's schema and statements, not simplified copies.
        for index, table in [(None, None), ('checkpoints_head', 'checkpoints'),
                             ('compactions_cut', 'compactions'),
                             ('messages_node', 'messages'),
                             ('nodes_turn', 's'),
                             ('processes_turn', 'processes'),
                             ('turns_running', 'turns'), ('turns_waiting', 'turns'),
                             # Either index of running commands counts them.
                             ('processes_running processes_bot_running', 'processes')]:
            with self.subTest(index=index), tempfile.TemporaryDirectory() as directory:
                store = Path(directory) / 'store.sqlite'
                with sqlite3.connect(store) as conn:
                    conn.executescript(ddl)
                    for dropped in (index or '').split():
                        conn.execute(f'DROP INDEX {dropped}')
                result = subprocess.run(
                    [sys.executable, '-m', 'bench.query_plans', str(store)],
                    cwd=root, capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 1 if index else 0,
                                 result.stdout + result.stderr)
                if index:
                    self.assertIn(f'SCAN {table}', result.stdout)
                else:
                    self.assertIn('0 table scans', result.stdout)

    def test_plans_read_no_bound_value(self):
        # As the daemon plans, a GLOB pattern's prefix bounds no index
        # unless the query writes the bound out.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text()
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        with tempfile.TemporaryDirectory() as directory:
            store = Path(directory) / 'store.sqlite'
            with sqlite3.connect(store) as conn:
                conn.executescript(ddl)
            conn = connect(store)
            plan = lambda sql: ' | '.join(r[3] for r in conn.execute('EXPLAIN QUERY PLAN ' + sql, ('m-*', 'm-')))
            self.assertEqual(plan('SELECT id FROM bots WHERE name GLOB ?1 AND ?2 IS NOT NULL'), 'SCAN bots')
            self.assertIn('(name>? AND name<?)', plan(
                "SELECT id FROM bots WHERE name GLOB ?1 AND name >= ?2 AND name < ?2 || CAST(x'ff' AS TEXT)"))
            conn.close()

    def test_open_bot_listings_use_partial_open_indexes(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        conn = connect(':memory:')
        conn.executescript(ddl)
        bots = [q for q in statements(source)
                if q.startswith('SELECT name,head,') and ' FROM bots WHERE name ' in q
                and 'closed_ms IS NULL' in q and 'json_each' not in q and 'running_turn IS NOT NULL' not in q]
        self.assertGreaterEqual(len(bots), 4)
        for query in bots:
            want = 'bots_open_maker' if 'created_by_id = ?4' in query else 'bots_open'
            params = ('', 64, 'a*', 1, 'a') if '?5' in query else (('', 64, None, 1) if '?4' in query else ('', 64))
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, params)]
            self.assertTrue(any(f'SEARCH bots USING INDEX {want}' in s for s in steps), (query, steps))
            self.assertFalse(any(s.startswith('SCAN bots') for s in steps), (query, steps))

    def test_ready_pickers_use_unheld_and_held_partial_indexes(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        conn = connect(':memory:')
        conn.executescript(ddl)
        queries = list(statements(source))
        [unheld] = [q for q in queries if 'INDEXED BY messages_unheld_ready' in q]
        [held_probe] = [q for q in queries if 'INDEXED BY messages_held' in q]
        [held_fallback] = [q for q in queries if 'INDEXED BY messages_ready' in q]
        self.assertIn('ORDER BY id LIMIT 1', unheld)
        self.assertIn('LIMIT ?2', held_probe)
        self.assertNotIn('MIN(id)', held_probe)
        self.assertIn('AND id<?2 ORDER BY id LIMIT 1', held_fallback)
        unheld_steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + unheld)]
        self.assertEqual(unheld_steps, ['SCAN messages USING INDEX messages_unheld_ready'])
        probe_steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + held_probe, (1000, 65))]
        self.assertEqual(probe_steps, ['SEARCH messages USING INDEX messages_held (due_ms<?)'])
        fallback_steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + held_fallback, (1000, 500))]
        self.assertEqual(fallback_steps, ['SEARCH messages USING INDEX messages_ready (id<?)'])

    def test_events_matching_by_kinds_uses_covering_events_kind_bot_cursor(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        conn = connect(':memory:')
        conn.executescript(ddl)
        single = ("SELECT id,turn,kind,data,bot,written_ms,message FROM events WHERE id IN "
                  "(SELECT id FROM events INDEXED BY events_kind_bot_cursor "
                  "WHERE kind=?3 AND id>?1 AND id<=?5 AND bot GLOB ?4 ORDER BY id LIMIT ?2) "
                  "ORDER BY id LIMIT ?2")
        steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + single, (0, 64, 'done', 'p1.*', 1000))]
        self.assertIn('SEARCH events USING COVERING INDEX events_kind_bot_cursor (kind=? AND id>? AND id<?)', steps)
        self.assertIn('SEARCH events USING INTEGER PRIMARY KEY (rowid=?)', steps)


if __name__ == '__main__':
    unittest.main()
