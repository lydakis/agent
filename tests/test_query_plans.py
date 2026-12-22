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
        self.assertEqual(len(bots), 96)
        self.assertEqual(len([q for q in bots if ',settings,fallback,compaction_model' in q]), 48)
        self.assertTrue(any('closed_ms IS NULL AND (running_turn IS NOT NULL OR '
                            'COALESCE(last_finished_ms,last_started_ms) >= ?7) ORDER BY name' in q for q in bots))
        self.assertTrue(any('name IN (SELECT value FROM json_each(?6))' in q for q in bots))
        self.assertTrue(any('running_turn IS NOT NULL AND +closed_ms IS NULL ORDER BY name' in q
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

    def test_open_bot_pages_seek_only_open_names_for_either_projection(self):
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        pages = [q for q in statements(source) if q.startswith('SELECT name,head,')
                 and ' FROM bots WHERE name ' in q and 'closed_ms IS NULL' in q
                 and 'json_each' not in q]
        self.assertEqual(len(pages), 32)  # records, prefix, maker, active and turn_since_ms
        conn = connect(':memory:')
        try:
            conn.executescript(ddl)
            for query in pages:
                maker = 'created_by_id = ?4' in query
                active = ' AND running_turn IS NOT NULL' in query
                if active:
                    want = 'bots_maker' if maker else 'bots_running'
                else:
                    want = 'bots_open_maker' if maker else 'bots_open'
                # Use the same fixed slots and NULL padding as Database::page.
                prefix = '?5' in query
                args = ['', 64]
                if prefix or maker:
                    args.extend(['a*' if prefix else None, 1 if maker else None])
                if prefix:
                    args.append('a')
                if '?7' in query:
                    args.extend([None] * (6 - len(args)))
                    args.append(0)
                plan = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, args)]
                self.assertTrue(any(f'INDEX {want} (' in step for step in plan), (query, plan))
                self.assertFalse(any('SCAN bots' in step or 'TEMP B-TREE' in step for step in plan), plan)
        finally:
            conn.close()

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

    def test_chunked_bot_deletion_seeks_by_bot(self):
        # Bot deletion chunks events, turns (with bounded step_calls cleanup),
        # and messages through their covering indexes with no table scans or
        # temporary B-trees.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        queries = set(statements(source))
        conn = connect(':memory:')
        try:
            conn.executescript(ddl)
            event_matches = [q for q in queries
                             if q.startswith('DELETE FROM events WHERE id IN (SELECT id FROM events WHERE bot=?1 LIMIT ?2)')]
            self.assertEqual(len(event_matches), 1, event_matches)
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + event_matches[0], ('Bob', 1024))]
            self.assertTrue(any('INDEX events_bot_cursor (bot=?)' in step for step in steps), steps)
            self.assertFalse(any('SCAN ' in step or 'TEMP B-TREE' in step for step in steps), steps)

            select_upto = 'SELECT id FROM turns WHERE bot=?1 ORDER BY id LIMIT 1 OFFSET ?2'
            self.assertIn(select_upto, queries)
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + select_upto, ('Bob', 511))]
            self.assertTrue(any('INDEX turns_bot_id (bot=?)' in step for step in steps), steps)
            self.assertFalse(any('SCAN ' in step or 'TEMP B-TREE' in step for step in steps), steps)

            step_matches = [q for q in queries
                            if q.startswith('DELETE FROM step_calls WHERE id IN (SELECT s.id FROM turns t JOIN step_calls s ON s.turn=t.id WHERE t.bot=?1 AND t.id<=?2')]
            self.assertEqual(len(step_matches), 1, step_matches)
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + step_matches[0], ('Bob', 512, 256))]
            self.assertTrue(any('INDEX turns_bot_id (bot=? AND id<?)' in step for step in steps), steps)
            self.assertTrue(any('INDEX step_calls_call (turn=?)' in step for step in steps), steps)
            self.assertTrue(any('INDEX stepped_calls_turn (turn=?)' in step for step in steps), steps)
            self.assertFalse(any('SCAN ' in step or 'TEMP B-TREE' in step for step in steps), steps)

            delete_turns = 'DELETE FROM turns WHERE bot=?1 AND id<=?2'
            self.assertIn(delete_turns, queries)
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + delete_turns, ('Bob', 512))]
            self.assertTrue(any('INDEX turns_bot_id (bot=? AND id<?)' in step for step in steps), steps)
            self.assertFalse(any('SCAN ' in step or 'TEMP B-TREE' in step for step in steps), steps)

            delete_messages = 'DELETE FROM messages WHERE id IN (SELECT id FROM messages WHERE bot=?1 AND id<=?2 LIMIT ?3)'
            self.assertIn(delete_messages, queries)
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + delete_messages, ('Bob', 512, 512))]
            self.assertTrue(any('INDEX messages_bot_id (bot=? AND id<?)' in step for step in steps), steps)
            self.assertFalse(any('SCAN ' in step or 'TEMP B-TREE' in step for step in steps), steps)
        finally:
            conn.close()

    def test_chunked_bot_deletion_vm_steps_scale_linearly(self):
        # Running the production chunked deletion queries via SQLite's progress
        # handler must scale linearly (~2x on doubling), never quadratically.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        queries = set(statements(source))
        select_upto = 'SELECT id FROM turns WHERE bot=?1 ORDER BY id LIMIT 1 OFFSET ?2'
        [delete_steps] = [q for q in queries
                          if q.startswith('DELETE FROM step_calls WHERE id IN (SELECT s.id FROM turns t JOIN step_calls s ON s.turn=t.id WHERE t.bot=?1 AND t.id<=?2')]
        delete_turns = 'DELETE FROM turns WHERE bot=?1 AND id<=?2'
        delete_messages = 'DELETE FROM messages WHERE id IN (SELECT id FROM messages WHERE bot=?1 AND id<=?2 LIMIT ?3)'

        def measure(turns):
            conn = connect(':memory:')
            try:
                conn.executescript(ddl)
                conn.execute('PRAGMA foreign_keys=OFF')
                conn.executemany(
                    "INSERT INTO messages(id,bot,request_id,delivery,status,text) VALUES (?,'Bob','r'||?,'queue','taken','hi')",
                    [(i, i) for i in range(1, turns + 1)],
                )
                conn.executemany(
                    "INSERT INTO turns(id,bot,status,started_ms) VALUES (?,'Bob','completed',?)",
                    [(i, i) for i in range(1, turns + 1)],
                )
                conn.commit()
                conn.execute('PRAGMA foreign_keys=ON')
                vm_steps = [0]

                def progress():
                    vm_steps[0] += 1
                    return 0

                conn.set_progress_handler(progress, 1)
                turn_budget = 512
                step_budget = 256
                while True:
                    row = conn.execute(select_upto, ('Bob', turn_budget - 1)).fetchone()
                    upto = row[0] if row else (1 << 62)
                    if conn.execute(delete_steps, ('Bob', upto, step_budget)).rowcount == step_budget:
                        continue
                    conn.execute(delete_turns, ('Bob', upto))
                    msgs = conn.execute(delete_messages, ('Bob', upto, turn_budget)).rowcount
                    if row is None and msgs < turn_budget:
                        break
                conn.set_progress_handler(None, 0)
                return vm_steps[0]
            finally:
                conn.close()

        s2k = measure(2048)
        s4k = measure(4096)
        s8k = measure(8192)
        r1 = s4k / s2k
        r2 = s8k / s4k
        self.assertLess(r1, 2.2, (s2k, s4k, r1))
        self.assertLess(r2, 2.2, (s4k, s8k, r2))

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

    def test_history_and_omitted_walks_use_narrow_lineage_table(self):
        # History and omitted-turn walks must stay on the narrow `lineage`
        # table (31 B/row) and `nodes_turn` index instead of walking `nodes`.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        all_queries = list(statements(source))
        conn = connect(':memory:')
        try:
            conn.executescript(ddl)
            [omitted] = [q for q in all_queries if 'JOIN lineage t ON t.node=p.start' in q
                         and 'FROM openings WHERE node=c.id' in q]
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + omitted, (1, 5, 1))]
            self.assertFalse(any('nodes' in s for s in steps), steps)
            self.assertIn('SEARCH openings USING INTEGER PRIMARY KEY (rowid=?)', steps)

            [turns] = [q for q in all_queries if 'JOIN lineage t ON t.node=h.start' in q
                       and 'LEFT JOIN turns t ON t.id=n.turn' in q]
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + turns, (1, 20))]
            self.assertIn('SEARCH h USING INTEGER PRIMARY KEY (rowid=?)', steps)
            self.assertIn('SEARCH t USING INTEGER PRIMARY KEY (rowid=?)', steps)
            self.assertIn('SEARCH n USING INTEGER PRIMARY KEY (rowid=?)', steps)

            [number] = [q for q in all_queries
                        if q == 'SELECT id,turn_seq FROM nodes WHERE turn=?1 AND turn_seq IS NOT NULL LIMIT 1']
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + number, (1,))]
            self.assertEqual(steps, ['SEARCH nodes USING INDEX nodes_turn (turn=?)'])

            lineage_walks = [q for q in all_queries
                             if 'SELECT node,parent,depth FROM lineage WHERE node=?1' in q]
            self.assertEqual(len(lineage_walks), 2)
            for query in lineage_walks:
                steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, (10, 1))]
                self.assertIn('SEARCH lineage USING INTEGER PRIMARY KEY (rowid=?)', steps)
                self.assertIn('SEARCH l USING INTEGER PRIMARY KEY (rowid=?)', steps)
                self.assertFalse(any('nodes' in s for s in steps), steps)
        finally:
            conn.close()

    def test_tool_calls_and_answers_cleanup_use_indexes(self):
        # tool_calls must pin the partial answers_waiting index, and the
        # startup answers cleanup must stay indexed.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        all_queries = list(statements(source))
        conn = connect(':memory:')
        try:
            conn.executescript(ddl)
            [tool_calls] = [q for q in all_queries
                            if 'FROM answers a INDEXED BY answers_waiting' in q
                            and "e.kind='yield_asked'" in q]
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + tool_calls, ('sonny', 0, 65))]
            self.assertIn('SEARCH a USING INDEX answers_waiting (tag=? AND id>?)', steps)
            self.assertIn('SEARCH t USING INTEGER PRIMARY KEY (rowid=?)', steps)
            self.assertIn('SEARCH l USING INDEX sqlite_autoindex_tools_1 (turn=? AND call_id=?) LEFT-JOIN', steps)
            self.assertFalse(any('SCAN ' in s or 'TEMP B-TREE' in s for s in steps), steps)

            [open_purge] = [q for q in all_queries
                            if 'DELETE FROM answers WHERE id IN ( SELECT a.id FROM answers a INDEXED BY answers_waiting' in q]
            steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + open_purge)]
            self.assertIn('SCAN a USING INDEX answers_waiting', steps)
            self.assertIn('SEARCH t USING INDEX sqlite_autoindex_tools_1 (turn=? AND call_id=?)', steps)
            self.assertFalse(any(s == 'SCAN answers' or 'TEMP B-TREE' in s for s in steps), steps)
        finally:
            conn.close()

    def test_window_walks_avoid_temp_btree_sort(self):
        # walk_nodes point lookups and recursive CTEs must seek nodes by PK
        # without a redundant TEMP B-TREE sort for ORDER BY depth DESC.
        root = Path(__file__).resolve().parent.parent
        source = (root / 'src/store/db.rs').read_text().split('#[cfg(test)]', 1)[0]
        ddl = source.split('tx.execute_batch("', 1)[1].split('")?;', 1)[0]
        all_queries = list(statements(source))
        conn = connect(':memory:')
        try:
            conn.executescript(ddl)
            walks = [q for q in all_queries
                     if 'WITH RECURSIVE chain(id,parent,depth,total_bytes,total_elided,' in q]
            self.assertEqual(len(walks), 2)
            for query in walks:
                params = (10, 1) if 'WHERE c.depth>?2' in query else (10, 1000, 1000, 10, 100, 0)
                steps = [row[3] for row in conn.execute('EXPLAIN QUERY PLAN ' + query, params)]
                self.assertIn('SEARCH nodes USING INTEGER PRIMARY KEY (rowid=?)', steps)
                self.assertIn('SEARCH n USING INTEGER PRIMARY KEY (rowid=?)', steps)
                self.assertFalse(any('TEMP B-TREE' in s for s in steps), steps)
        finally:
            conn.close()


if __name__ == '__main__':
    unittest.main()
