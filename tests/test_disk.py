"""Declared background disk admission, with real process leases instead of filling a drive."""
from contextlib import closing
import fcntl
import json
import os
import sqlite3
import time
import unittest

from bench.runtime_client import Client
from bench.targets import clean_env
from tests.test_runtime import ModelFixture


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust build')
class DiskTests(ModelFixture):
    def setUp(self):
        super().setUp()
        self.store = self.path / 'state.sqlite'
        self.device = self.path.stat().st_dev
        locks = self.path / '.agent/run'
        locks.mkdir(parents=True)
        self.blocked = (locks / f'disk-{self.device:x}.lock').open('a')
        os.fchmod(self.blocked.fileno(), 0o600)
        self.addCleanup(self.blocked.close)
        self.pressure(True)

    def pressure(self, low, slots=1):
        self.limits = dict(device=self.device, min_free_bytes=2, bytes_per_active=1, max_parallel=slots)
        # A POSIX range lock conflicts with an OFD permit; byte zero is the gate.
        fcntl.lockf(self.blocked, fcntl.LOCK_EX if low else fcntl.LOCK_UN, 1, 1)

    def guard(self, **changes):
        return dict(wait='hold', limits={**self.limits, **changes})

    def start(self, store=None, extra_env=None, **kwargs):
        client = Client(self.binary, store or self.store, self.url, 'shell,wait,write_stdin',
                        env={**clean_env(), 'HOME': str(self.path), **(extra_env or {})}, **kwargs)
        self.addCleanup(client.close)
        return client

    def script(self, client, workspace=None, wait=False, **create):
        # No Sonny, agent config, tool host, source files or disk observer.
        tool = dict(name='job', description='A client-owned tool.', parameters={'type': 'object'},
                    answered_by='runner', steps=True)
        self.model.call_script = [('job', {})]
        if wait:
            self.model.call_script.append(('wait', {'handles': ['proc:1']}))
        made = client.request('create', bot='Build', workspace=str(workspace or self.path), declare=[tool], **create)
        self.assertIn('result', made)
        turn = client.request('submit', bot='Build', request_id='build', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        return turn

    def launch(self, client, command='echo ran >> output', workspace=None, wait=False, **create):
        turn = self.script(client, workspace=workspace, wait=wait, **create)
        args = dict(bot='Build', turn=turn, call_id='script-0', step='build', name='shell',
                    arguments={'command': command, 'background': True}, disk=self.guard())
        if create.get('approve'):
            client.next_id += 1
            client.process.stdin.write(json.dumps(dict(args, op='run_step', id=client.next_id)) + '\n')
            client.process.stdin.flush()
            request = client.next_id
            client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)
            [approval] = client.request('approvals', bot='Build')['result']['approvals']
            client.request('answer', bot='Build', turn=turn, call_id=approval['call_id'],
                           request=approval['request'], decision='allow', by='manual')
            response = client.receive(lambda m: m.get('id') == request)
        else:
            response = client.request('run_step', **args)
        self.assertIn('result', response, response)
        self.assertEqual(json.loads(response['result']['output']), {'handle': 'proc:1', 'background': True})
        client.request('tool_result', bot='Build', turn=turn, call_id='script-0', output='proc:1')
        if wait:
            client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        else:
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return turn

    def result(self, client):
        return client.request('wait', handles=['proc:1'], timeout_ms=4000)['result']['results']['proc:1']

    def test_a_parked_build_holds_no_slots_and_recovers_without_a_model_retry(self):
        client = self.start(extra=('--max-active', '1', '--max-processes', '1'))
        turn = self.launch(client, wait=True, settings={'env': {'EXAMPLE': 'sentinel-value'}})
        self.assertFalse((self.path / 'output').exists())
        with closing(sqlite3.connect(self.store)) as db:
            self.assertNotIn('sentinel-value', db.execute('SELECT request FROM disk_waits').fetchone()[0])
        count = self.model.requests.qsize()
        client.request('create', bot='Other', workspace=str(self.path))
        light = client.request('submit', bot='Other', request_id='light', prompt='bgwait:printf light')
        self.assertIn('result', light)
        self.assertEqual(client.finished(light['result']['message'])['data']['status'], 'completed')
        self.assertFalse((self.path / 'output').exists())
        before = self.model.requests.qsize()
        self.assertGreater(before, count)
        self.pressure(False)
        self.assertEqual(client.finished(turn, timeout=10)['data']['status'], 'completed')
        self.assertEqual((self.path / 'output').read_text(), 'ran\n')
        self.assertEqual(self.model.requests.qsize(), before + 1)  # Final round only.

    def guarded(self, client, turn, step, command='touch ran', **args):
        return client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=step,
                              name='shell', arguments=dict(command=command, background=True, **args),
                              disk=self.guard())['result']

    def test_a_client_step_cannot_be_reused_as_a_guarded_step_even_before_a_gate(self):
        client = self.start()
        turn = self.script(client, approve=['shell'], approver='manual', approve_expire_ms=2000)
        key = dict(bot='Build', turn=turn, call_id='script-0', step='taken')
        args = dict(name='shell', arguments={'command': 'touch ran', 'background': True})
        for _ in range(2):
            # A client retry with the same owner stays a client step.
            self.assertEqual(client.request('approve_step', **key, **args, record=True)['result']['decision'],
                             'allow')
        self.assertEqual(client.request('run_step', **key, **args, disk=self.guard())['error'], 'step_exists')
        self.assertIn('result', client.request('step_result', **key, output='client result'))
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM events WHERE turn=? AND kind=?',
                                        (turn, 'approval_requested')).fetchone(), (0,))
            self.assertEqual(db.execute('SELECT count(*) FROM disk_preflight').fetchone(), (0,))
            self.assertEqual(db.execute('SELECT count(*) FROM processes').fetchone(), (0,))

    def test_an_allowed_daemon_step_is_not_available_for_client_execution(self):
        client = self.start()
        turn = self.script(client)
        key = dict(bot='Build', turn=turn, call_id='script-0', step='owned')
        receipt = self.guarded(client, turn, 'owned')
        for record in (False, True):
            self.assertEqual(client.request('approve_step', **key, name='shell', record=record,
                                            arguments={'command': 'touch other'})['error'], 'step_exists')
        self.assertEqual(client.request('step_result', **key, output='client result')['error'], 'no_allowed_step')
        self.assertEqual(client.request('rejoin_step', **key)['result']['output'], receipt['output'])

    def test_only_unclaimed_preparation_recovers_a_definite_miss(self):
        # Reconstruct the two commit boundaries without relying on a slow mount:
        # one step still has its marker, one already consumed it to claim.
        client = self.start()
        turn = self.script(client)
        step = dict(bot='Build', turn=turn, call_id='script-0')
        self.assertIn('proc:1', self.guarded(client, turn, 'queued')['output'])
        self.assertIn('proc:2', self.guarded(client, turn, 'before')['output'])
        client.close(kill=True)
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_preflight').fetchone(), (0,))
            db.execute('PRAGMA foreign_keys=ON')
            db.execute('DELETE FROM processes WHERE id=2')
            self.assertEqual(db.execute("DELETE FROM events WHERE turn=? AND kind='step_completed'",
                                        (turn,)).rowcount, 2)
            self.assertEqual(db.execute("UPDATE audit SET outcome='unknown',ms=NULL WHERE id IN "
                                        "(SELECT audit FROM steps WHERE turn=?)", (turn,)).rowcount, 2)
            db.execute("UPDATE steps SET ended_ms=NULL WHERE turn=?", (turn,))
            db.execute("UPDATE step_calls SET output=NULL,failed=NULL WHERE turn=?", (turn,))
            db.execute("INSERT INTO disk_preflight SELECT audit FROM steps WHERE turn=? AND call_id='script-0/before'",
                       (turn,))
            db.commit()
        for _ in range(2):
            client = self.start()
            result = client.request('rejoin_step', **step, step='before')['result']
            self.assertTrue(result['failed'])
            miss = json.loads(result['output'])
            self.assertEqual((miss['error'], miss['ran'], miss['retryable']), ('disk_not_started', False, True))
            self.assertEqual(client.request('rejoin_step', **step, step='queued')['error'], 'tool_outcome_unknown')
            with closing(sqlite3.connect(self.store)) as db:
                self.assertEqual(db.execute('SELECT count(*) FROM disk_preflight').fetchone(), (0,))
                self.assertEqual(db.execute('SELECT count(*) FROM disk_waits').fetchone(), (1,))
                self.assertEqual(db.execute("SELECT count(*) FROM events WHERE turn=? AND kind='step_completed'",
                                            (turn,)).fetchone(), (2,))
            client.close()
        self.assertFalse((self.path / 'ran').exists())

    def test_133_adds_only_the_empty_preflight_table(self):
        self.start().close()
        with closing(sqlite3.connect(self.store)) as db:
            db.executescript('DROP TABLE disk_preflight; PRAGMA user_version=133;')
        self.start().close()
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (134,))
            self.assertEqual(db.execute('SELECT count(*) FROM disk_preflight').fetchone(), (0,))
            self.assertFalse(list(self.path.glob('*.backup*')))

    def test_zero_hold_attempts_once_without_an_executable_wait(self):
        client = self.start()
        turn = self.script(client, settings={'hold_ms': 0})
        missed = self.guarded(client, turn, 'miss')
        self.assertTrue(missed['failed'], missed)
        result = json.loads(missed['output'])
        self.assertEqual((result['error'], result['ran'], result['retryable']), ('disk_not_started', False, True))
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM processes').fetchone(), (0,))
        self.pressure(False)
        self.assertIn('proc:1', self.guarded(client, turn, 'now', 'echo now')['output'])
        self.assertEqual(self.result(client)['stdout'], 'now\n')
        self.assertFalse((self.path / 'ran').exists())

    def test_hold_expiry_does_not_need_a_process_slot_or_run_a_late_command(self):
        self.pressure(False)
        client = self.start(extra=('--max-processes', '1'))
        turn = self.script(client, settings={'hold_ms': 500})
        ordinary = client.request('run_step', bot='Build', turn=turn, call_id='script-0', step='ordinary',
                                  name='shell', arguments={'command': 'sleep 30', 'background': True})
        self.assertIn('proc:1', ordinary['result']['output'])
        self.assertIn('proc:2', self.guarded(client, turn, 'guarded')['output'])
        result = client.request('wait', handles=['proc:2'], timeout_ms=5000)['result']['results']['proc:2']
        self.assertEqual((result['error'], result['ran'], result['retryable']), ('disk_hold_expired', False, True))
        self.assertTrue(client.request('stop_process', bot='Build', handle='proc:1')['result']['stopped'])
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_waits').fetchone(), (0,))
        self.assertFalse((self.path / 'ran').exists())

    def test_expiry_and_explicit_cancellation_work_even_while_paused(self):
        client = self.start()
        turn = self.script(client, settings={'hold_ms': 1500})
        self.guarded(client, turn, 'first')
        self.guarded(client, turn, 'second')
        self.assertTrue(client.request('pause', reason='check')['result']['changed'])
        stopped = client.request('stop_process', bot='Build', handle='proc:2')['result']
        self.assertFalse(stopped['ran'])
        self.pressure(False)
        self.assertEqual(self.result(client)['error'], 'disk_hold_expired')
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_waits').fetchone(), (0,))
        self.assertTrue(client.request('resume')['result']['changed'])
        self.assertFalse((self.path / 'ran').exists())

    def test_restart_cannot_extend_a_frozen_hold_or_bypass_an_expired_row(self):
        client = self.start()
        self.launch(client, settings={'hold_ms': 1500})
        with closing(sqlite3.connect(self.store)) as db:
            deadline = db.execute('SELECT expires FROM disk_waits').fetchone()[0]
        self.assertIn('result', client.request('configure', bot='Build', settings={'hold_ms': 60_000}))
        client.close()
        remaining = max(0, deadline / 1000 - time.time())
        self.assertLessEqual(remaining, 1.5)
        time.sleep(remaining + .05)
        self.pressure(False)
        result = self.result(self.start())
        self.assertEqual((result['error'], result['ran']), ('disk_hold_expired', False))
        self.assertFalse((self.path / 'output').exists())

    def test_waiting_longer_than_execution_timeout_does_not_use_it_up(self):
        client = self.start()
        turn = self.script(client, settings={'hold_ms': 30_000})
        self.guarded(client, turn, 'queued', 'echo ran', timeout_ms=500)
        self.assertEqual(client.request('wait', handles=['proc:1'], timeout_ms=700)['result']['pending'], ['proc:1'])
        self.pressure(False)
        self.assertEqual(self.result(client)['stdout'], 'ran\n')

    def test_full_disk_line_rejects_only_new_guarded_work(self):
        client = self.start(extra=('--max-processes', '1'))
        turn = self.script(client)
        def step(i, command, **kwargs):
            return client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=str(i),
                                  name='shell', arguments={'command': command, 'background': True}, **kwargs)

        accepted = step(1, 'echo first > output', disk=self.guard())
        self.assertIn('proc:1', accepted['result']['output'])
        rejected = step(2, 'echo wrong > output', disk=self.guard())
        self.assertIn('capacity_exhausted', str(rejected))
        light = step(3, 'echo light')
        self.assertIn('proc:2', light['result']['output'])
        result = client.request('wait', handles=['proc:2'], timeout_ms=4000)['result']['results']['proc:2']
        self.assertEqual(result['stdout'], 'light\n')
        self.assertFalse((self.path / 'output').exists())
        self.pressure(False)
        self.assertEqual(self.result(client)['exit_code'], 0)
        self.assertEqual((self.path / 'output').read_text(), 'first\n')
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT pending,bytes FROM disk_usage').fetchone(), (0, 0))

    def test_cancellation_promotes_the_next_command_even_after_reopen(self):
        client = self.start()
        turn = self.script(client)
        for i in (1, 2):
            response = client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=str(i),
                                      name='shell', arguments={'command': f'echo {i}', 'background': True},
                                      disk=self.guard())
            self.assertIn(f'proc:{i}', response['result']['output'])
        result = client.request('run_step', bot='Build', turn=turn, call_id='script-0', step='stop',
                                name='write_stdin', arguments={'handle': 'proc:1', 'kill': True})
        self.assertFalse(json.loads(result['result']['output'])['ran'])
        client.request('tool_result', bot='Build', turn=turn, call_id='script-0', output='proc:2')
        client.finished(turn)
        client.close()
        self.pressure(False)
        client = self.start()
        result = client.request('wait', handles=['proc:2'], timeout_ms=4000)['result']['results']['proc:2']
        self.assertEqual(result['stdout'], '2\n')

    def test_runnable_command_past_a_page_of_blocked_distinct_limits(self):
        self.pressure(False)
        client = self.start(extra=('--max-processes', '0'))
        turn = self.script(client)
        for i in range(129):
            minimum = 9_000_000_000_000_000_000 - i if i < 128 else 2
            response = client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=str(i),
                                      name='shell', arguments={'command': f'echo {i}', 'background': True},
                                      disk=self.guard(min_free_bytes=minimum))
            self.assertIn(f'proc:{i + 1}', response['result']['output'])
        result = client.request('wait', handles=['proc:129'], timeout_ms=10000)['result']['results']['proc:129']
        self.assertEqual(result['stdout'], '128\n')

    def test_high_watermark_does_not_starve_lighter_work_on_the_same_volume(self):
        self.pressure(False)
        client = self.start()
        turn = self.script(client)
        for index, minimum in [(1, 9_000_000_000_000_000_000), (2, 2)]:
            response = client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=str(index),
                                      name='shell', arguments={'command': f'echo {index}', 'background': True},
                                      disk=self.guard(min_free_bytes=minimum))
            self.assertIn(f'proc:{index}', response['result']['output'])
        result = client.request('wait', handles=['proc:2'], timeout_ms=4000)['result']['results']['proc:2']
        self.assertEqual(result['stdout'], '2\n')
        [waiting] = client.request('processes', bot='Build')['result']['processes']
        self.assertEqual((waiting['kind'], waiting['handle']), ('disk', 'proc:1'))

    def test_total_payload_is_bounded_without_a_process_limit(self):
        client = self.start(extra=('--max-processes', '0'))
        turn = self.script(client)
        def offer(step, command):
            return client.request('run_step', bot='Build', turn=turn, call_id='script-0', step=str(step),
                                  name='shell', arguments={'command': command, 'background': True}, disk=self.guard())

        # Valid, large steps. The queue counts bytes across all of them,
        # not the number of permitted process slots or one shell's size.
        command = 'true #' + 'a' * (600 * 1024)
        for i in range(13):
            self.assertIn(f'proc:{i + 1}', offer(i, command)['result']['output'])
        self.assertIn('capacity_exhausted', str(offer(13, command)))
        self.assertIn('proc:14', offer(14, 'true')['result']['output'])
        with closing(sqlite3.connect(self.store)) as db:
            accounted = db.execute('SELECT pending,bytes FROM disk_usage').fetchone()
            self.assertEqual(accounted, db.execute('SELECT count(*),sum(size) FROM disk_waits').fetchone())
            self.assertLessEqual(accounted[1], 8 << 20)
            self.assertEqual(accounted[0], 14)

    def test_previous_schema_adds_an_empty_queue_preserving_owners(self):
        client = self.start()
        made = client.request('create', bot='Reader', workspace=str(self.path))['result']['bot_id']
        client.close()
        with closing(sqlite3.connect(self.store)) as db:
            db.executescript('DROP TRIGGER disk_close; DROP TABLE disk_waits; DROP TABLE disk_usage; PRAGMA user_version=131;')
        client = self.start()
        self.assertEqual(client.request('inspect', bot='Reader')['result']['bot_id'], made)
        self.launch(client)
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_waits').fetchone(), (1,))

    def test_projection_upgrade_is_additive_and_reopen_keeps_the_live_wait(self):
        client = self.start()
        self.launch(client)
        client.close()
        with closing(sqlite3.connect(self.store)) as db:
            original = db.execute('SELECT * FROM disk_waits').fetchall()
            db.executescript('DROP TRIGGER disk_promote; DROP TABLE disk_probes; PRAGMA user_version=132;')
        for _ in range(2):
            client = self.start()
            with closing(sqlite3.connect(self.store)) as db:
                self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (134,))
                self.assertEqual(db.execute('SELECT * FROM disk_waits').fetchall(), original)
                auth = json.loads(db.execute('SELECT request FROM disk_waits').fetchone()[0])['authority']
                self.assertEqual(db.execute('SELECT process,device,head,authority FROM disk_probes').fetchall(),
                                 [(1, self.device, 1, bytes(auth))])
                self.assertFalse(list(self.path.glob('*.backup*')))
            client.close()
        self.pressure(False)
        client = self.start()
        self.assertEqual(self.result(client)['exit_code'], 0)
        self.assertEqual((self.path / 'output').read_text(), 'ran\n')
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_probes').fetchone(), (0,))

    def test_a_mismatched_probe_never_grants_authority(self):
        client = self.start()
        self.launch(client)
        client.close()
        with closing(sqlite3.connect(self.store)) as db:
            db.execute('UPDATE disk_probes SET authority=zeroblob(32)')
            db.commit()
        self.pressure(False)
        self.assertEqual(self.result(self.start())['error'], 'disk_authority_changed')
        self.assertFalse((self.path / 'output').exists())

    def test_empty_132_gets_a_projection_only_once(self):
        self.start().close()
        with closing(sqlite3.connect(self.store)) as db:
            db.executescript('DROP TRIGGER disk_promote; DROP TABLE disk_probes; PRAGMA user_version=132;')
        for _ in range(2):
            self.start().close()
            with closing(sqlite3.connect(self.store)) as db:
                self.assertEqual(db.execute('PRAGMA user_version').fetchone(), (134,))
                self.assertEqual(db.execute('SELECT count(*) FROM disk_probes').fetchone(), (0,))

    def test_a_queued_handle_rejoins_without_resubmitting_or_releasing_its_workspace(self):
        client = self.start()
        turn = self.script(client)
        step = dict(bot='Build', turn=turn, call_id='script-0', step='guard')
        result = client.request('run_step', **step, name='shell', disk=self.guard(),
                                arguments=dict(command='echo once >> output', background=True))['result']
        self.assertEqual(json.loads(result['output'])['handle'], 'proc:1')
        client.close(kill=True)
        client = self.start()
        self.assertEqual(client.request('rejoin_step', **step)['result']['output'], result['output'])
        client.request('tool_result', bot='Build', turn=turn, call_id='script-0', output='proc:1')
        client.finished(turn)
        owner = client.request('inspect', bot='Build')['result']['bot_id']
        claim = dict(bot='Build', bot_id=owner, workspace=str(self.path), root=str(self.path), request_id='own')
        self.assertEqual(client.request('workspace_hold', **claim)['error'], 'workspace_busy')
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT process FROM disk_waits').fetchall(), [(1,)])
            self.assertEqual(db.execute('SELECT workspace FROM workspace_processes').fetchall(), [(str(self.path),)])
        self.pressure(False)
        self.assertEqual(self.result(client)['exit_code'], 0)
        self.assertEqual((self.path / 'output').read_text(), 'once\n')

    def test_restart_only_replays_a_provably_unstarted_handle(self):
        client = self.start()
        self.launch(client)
        client.close(kill=True)
        self.pressure(False)
        client = self.start()
        self.assertEqual(self.result(client)['exit_code'], 0)
        client.close()
        self.start()
        self.assertEqual((self.path / 'output').read_text(), 'ran\n')

    def test_restart_does_not_replay_an_ambiguous_launch(self):
        self.pressure(False)
        client = self.start()
        self.launch(client, 'echo started >> output; sleep 1')
        output = self.path / 'output'
        deadline = time.monotonic() + 4
        while not output.exists():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.02)
        client.close(kill=True)
        self.assertEqual(self.result(self.start())['error'], 'process_lost')
        self.assertEqual(output.read_text(), 'started\n')

    def test_close_and_reopen_do_not_revive_an_old_owners_command(self):
        client = self.start()
        self.launch(client)
        self.assertTrue(client.request('close', bot='Build')['result']['closed'][0]['was_open'])
        client.request('submit', bot='Build', request_id='again', prompt='hi')
        self.pressure(False)
        self.assertEqual(self.result(client)['error'], 'disk_authority_changed')
        self.assertFalse((self.path / 'output').exists())

    def test_a_permission_change_before_recovery_invalidates_the_command(self):
        client = self.start()
        self.launch(client)
        self.assertIn('result', client.request('configure', bot='Build', settings={'sandbox': 'read-only'}))
        self.pressure(False)
        self.assertEqual(self.result(client)['error'], 'disk_authority_changed')
        self.assertFalse((self.path / 'output').exists())

    def test_changed_daemon_environment_cannot_inherit_approval_after_restart(self):
        client = self.start(extra_env={'EXAMPLE': 'previous'})
        self.launch(client)
        client.close()
        self.pressure(False)
        client = self.start(extra_env={'EXAMPLE': 'different'})
        self.assertEqual(self.result(client)['error'], 'disk_authority_changed')
        self.assertFalse((self.path / 'output').exists())

    def test_healthy_parallelism_and_shared_permits_across_three_stores(self):
        self.pressure(False, slots=2)
        clients = [self.start(self.path / f'store-{i}.sqlite') for i in range(3)]
        for i, client in enumerate(clients):
            self.launch(client, f'touch started-{i}; while [ ! -e release ]; do sleep 0.05; done',
                        settings={'quiet_background': True})
            if i == 2:
                break
            deadline = time.monotonic() + 5
            while not (self.path / f'started-{i}').exists():
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.02)
        for i, client in enumerate(clients):
            [row] = client.request('processes', bot='Build')['result']['processes']
            self.assertEqual(row['kind'], 'disk' if i == 2 else 'background', row)
        self.assertFalse((self.path / 'started-2').exists())
        (self.path / 'release').touch()
        for client in clients:
            self.assertEqual(self.result(client)['exit_code'], 0)
        self.assertTrue((self.path / 'started-2').exists())

    def test_reject_invalid_nonbackground_and_wrong_device_before_launch(self):
        client = self.start()
        turn = self.script(client)
        base = dict(bot='Build', turn=turn, call_id='script-0', name='shell')
        for i, (args, limits) in enumerate([
                ({}, self.guard()),
                ({'background': True}, self.limits),
                ({'background': True}, {'limits': self.limits}),
                ({'background': True}, {'wait': 'forever', 'limits': self.limits}),
                ({'background': True}, None),
                ({'background': True}, self.guard(other=1)),
                ({'background': True}, self.guard(max_parallel=0)),
                ({'background': True}, self.guard(bytes_per_active=0)),
                ({'background': True}, self.guard(device=self.device + 1)),
        ]):
            result = client.request('run_step', step=str(i), **base,
                                    arguments={'command': 'touch output', **args}, disk=limits)
            self.assertTrue('error' in result or result['result']['failed'], result)
        self.assertFalse((self.path / 'output').exists())
        self.assertEqual(client.request('processes', bot='Build')['result']['processes'], [])

    def test_direct_shell_never_accepts_a_guard_as_an_ordinary_command(self):
        client = self.start()
        self.model.call_script = [('shell', {'command': 'touch output', 'background': True,
                                             'disk_intensive': True})]
        client.request('create', bot='Build', workspace=str(self.path))
        turn = client.request('submit', bot='Build', request_id='direct', prompt='script')['result']['message']
        client.finished(turn)
        self.assertEqual(client.request('processes', bot='Build')['result']['processes'], [])
        self.assertFalse((self.path / 'output').exists())
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM processes').fetchone(), (0,))

    def test_a_lifted_gate_cannot_enqueue_after_close_and_reopen(self):
        client = self.start(settings={'approval_hold_ms': 0})
        turn = self.script(client, approve=['shell'], approver='auto')
        client.next_id += 1
        request = client.next_id
        step = dict(op='run_step', id=request, bot='Build', turn=turn, call_id='script-0',
                    step='build', name='shell', arguments={'command': 'touch output', 'background': True},
                    disk=self.guard())
        client.process.stdin.write(json.dumps(step) + '\n')
        client.process.stdin.flush()
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested'
                                and m.get('turn') == turn)['data']['calls']
        gate = dict(bot='Build', turn=turn, call_id=call['call_id'], request=call['request'], tag='auto')
        client.request('answer', **gate, decision='ask', reason='manual review', by='approver')
        client.request('submit', bot='Build', request_id='s', prompt='steer:look', delivery='steer')
        client.receive(lambda m: m.get('event') == 'call_lifted' and m.get('turn') == turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertTrue(client.request('close', bot='Build')['result']['closed'][0]['was_open'])
        again = client.request('submit', bot='Build', request_id='again', prompt='hi')['result']['message']
        client.finished(again)
        self.assertIn('result', client.request('answer', **gate, decision='allow', by='person'))
        reply = client.receive(lambda m: m.get('id') == request)
        self.assertEqual(json.loads(reply['result']['output'])['error'], 'disk_authority_changed')
        with closing(sqlite3.connect(self.store)) as db:
            self.assertEqual(db.execute('SELECT count(*) FROM disk_waits').fetchone(), (0,))

    def test_pending_approval_authority_is_not_extended(self):
        client = self.start()
        self.launch(client, approve=['shell'], approver='manual', approve_expire_ms=1000)
        self.assertEqual(self.result(client)['error'], 'approval_expired')
        self.assertFalse((self.path / 'output').exists())

    def test_pending_kill_is_durable(self):
        client = self.start()
        self.launch(client)
        self.model.call_script.append(('write_stdin', {'handle': 'proc:1', 'kill': True}))
        turn = client.request('submit', bot='Build', request_id='kill', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        client.close()
        self.pressure(False)
        self.assertFalse(self.result(self.start())['ran'])
        self.assertFalse((self.path / 'output').exists())

    def test_replaced_workspace_does_not_inherit_a_queued_command(self):
        original = self.path / 'workspace'
        original.mkdir()
        client = self.start()
        self.launch(client, workspace=original)
        original.rename(self.path / 'earlier')
        original.mkdir()
        self.pressure(False)
        self.assertEqual(self.result(client)['error'], 'disk_workspace_changed')
        self.assertFalse((original / 'output').exists())
