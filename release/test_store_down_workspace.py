"""Older daemons must not run a message whose workspace is unavailable."""
import sqlite3
import tempfile
import unittest
from pathlib import Path

import store_down


class BackFromWorkspaces(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.store = Path(folder.name) / "state.sqlite"
        db = sqlite3.connect(self.store)
        db.executescript("""
            CREATE TABLE bots(id INTEGER PRIMARY KEY, workspace TEXT);
            INSERT INTO bots VALUES (1,'/work');
            CREATE INDEX bots_open ON bots(id);
            CREATE INDEX workspace_owners ON bots(workspace,id);
            CREATE TABLE workspace_holds(bot_id INTEGER PRIMARY KEY);
            CREATE TABLE messages(workspace TEXT);
            CREATE TABLE turns(workspace TEXT);
            CREATE TABLE processes(id INTEGER PRIMARY KEY);
            CREATE TABLE workspace_processes(process INTEGER PRIMARY KEY, workspace TEXT);
            CREATE INDEX workspace_messages ON messages(workspace);
            CREATE INDEX workspace_turns ON turns(workspace);
            CREATE INDEX workspace_paths ON workspace_processes(workspace);
            CREATE TRIGGER workspace_started AFTER INSERT ON processes BEGIN SELECT 1; END;
            CREATE TRIGGER workspace_ended AFTER UPDATE ON processes BEGIN SELECT 1; END;
            PRAGMA user_version=130;
        """)
        db.close()

    def test_a_hold_must_be_resolved_before_going_back(self):
        db = sqlite3.connect(self.store)
        db.execute("INSERT INTO workspace_holds VALUES(1)")
        db.commit()
        self.addCleanup(db.close)
        for dry in (True, False):
            with self.assertRaisesRegex(SystemExit, 'workspace hold'):
                store_down.down(self.store, 129, dry=dry)
        self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (130,))
        self.assertEqual(db.execute("SELECT * FROM workspace_holds").fetchall(), [(1,)])

    def test_free_workspaces_need_no_downgrade_state(self):
        self.assertEqual(store_down.down(self.store, 129), 130)
        db = sqlite3.connect(self.store)
        self.addCleanup(db.close)
        self.assertEqual(db.execute("SELECT * FROM bots").fetchall(), [(1, '/work')])
        self.assertEqual(db.execute("SELECT name FROM sqlite_master WHERE name LIKE 'workspace_%'").fetchall(), [])
        self.assertEqual(db.execute("SELECT name FROM sqlite_master WHERE name='bots_open'").fetchone(), ('bots_open',))
