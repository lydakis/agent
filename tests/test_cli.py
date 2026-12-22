"""The agent command: daemon startup, run/follow/ls, peers, and socket rendezvous."""
import contextlib
from contextlib import closing
import fcntl
import functools
import hashlib
import http.server
import shlex
import shutil
import sys
import json
import re
import concurrent.futures
import threading
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest

from bench.runtime_client import Client
from bench.socket_client import Connection, SocketClient
from bench.targets import clean_env
from tests.test_runtime import Model, ModelFixture

# The digest the store finds the empty text by.
EMPTY_DIGEST = hashlib.sha256(b'').hexdigest()

# The socket protocol version a daemon of this build announces in `ready`.
PROTOCOL = int(re.search(r'pub const PROTOCOL: u64 = (\d+);',
                         (Path(__file__).parent.parent/'client/src/lib.rs').read_text()).group(1))


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class SocketAndCliTests(ModelFixture):
    """The daemon over a Unix socket, driven through the agent command."""

    def setUp(self):
        super().setUp()
        self.store = self.path / 'state.sqlite'
        self.socket = self.path / 'state.sqlite.sock'
        self.base = [str(self.binary)]
        self.common = ['--store', str(self.store), '--provider', f'openai=responses,{self.url}',
                       '--model', 'openai/synthetic-model', '--tools', 'echo,shell']
        # Continuing a bot: what it runs and may call is its own, not a flag.
        self.again = self.common[:4]
        self.addCleanup(self.shutdown)

    def shutdown(self):
        if self.socket.exists():
            subprocess.run([*self.base, 'shutdown', '--store', str(self.store)], env=clean_env(),
                           capture_output=True, timeout=35)

    def agent(self, *args, check=True, timeout=30, stdin=None):
        result = subprocess.run([*self.base, *args], env=clean_env(), capture_output=True, text=True,
                                timeout=timeout, cwd=self.path, input=stdin)
        if check:
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return result

    def test_a_daemon_raises_its_open_file_limit_and_its_commands_inherit_it(self):
        import resource
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        if hard != resource.RLIM_INFINITY and hard <= 256:
            self.skipTest('the hard limit leaves nothing to raise')
        low = lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (256, hard))
        result = subprocess.run([*self.base, 'run', *self.common, '--new', '--bot', 'Bob',
                                 'shell:ulimit -n > limit'],
                                env=clean_env(), capture_output=True, text=True, timeout=30,
                                cwd=self.path, preexec_fn=low)
        self.assertEqual(result.returncode, 0, result.stderr)
        files = json.loads(self.agent('stats', '--store', str(self.store)).stdout)['files']
        self.assertGreater(files['limit'], 256)
        self.assertEqual((self.path/'limit').read_text().strip(), str(files['limit']))
        if sys.platform != 'darwin':
            self.assertEqual(files['limit'], hard)
        self.assertGreater(files['open'], 3)

    def test_stats_report_the_room_left_in_each_temporary_folder(self):
        temp = self.path / 'temp'
        temp.mkdir()
        result = subprocess.run([*self.base, 'run', *self.common, '--new', '--bot', 'Bob', 'hello'],
                                env=dict(clean_env(), TMPDIR=str(temp)), capture_output=True,
                                text=True, timeout=30, cwd=self.path)
        self.assertEqual(result.returncode, 0, result.stderr)
        rooms = json.loads(self.agent('stats', '--store', str(self.store)).stdout)['temp']
        # The daemon's TMPDIR first, then /tmp, each as named.
        self.assertEqual([room['path'] for room in rooms], [str(temp), '/tmp'])
        for room in rooms:
            self.assertGreater(room['bytes_total'], 0)
            self.assertLessEqual(room['bytes_free'], room['bytes_total'])
            self.assertEqual(set(room), {'path', 'bytes_free', 'bytes_total', 'inodes_free', 'inodes_total'})

    def test_listings_filter_and_stop_at_their_limit(self):
        for bot in ('p.lead', 'p.worker', 'q.lead'):
            self.agent('run', *self.common, '--new', '--bot', bot, 'hello')
        for n in range(3):
            self.agent('run', *self.again, '--bot', 'p.lead', f'again {n}')
        store = ['--store', str(self.store)]
        names = lambda *flags: [b['name'] for b in json.loads(self.agent('ls', *store, *flags).stdout)]
        self.assertEqual(names('--name', 'p.*'), ['p.lead', 'p.worker'])
        self.assertEqual(names('--name', '*.lead'), ['p.lead', 'q.lead'])
        self.assertEqual(names('--limit', '2'), ['p.lead', 'p.worker'])
        self.assertEqual(names('--active'), [])
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        self.addCleanup(self.model.release_headers.set)
        held = json.loads(self.agent('run', *self.again, '--bot', 'p.worker', '--detach', 'gate').stdout)
        self.assertEqual(names('--active'), ['p.worker'])
        self.assertEqual(self.agent('ls', *store, '--active', '--pretty').stdout.split()[0], 'p.worker')
        self.model.release_headers.set()
        self.agent('wait', *store, held['handle'])
        turns = lambda *flags: [t['turn'] for t in json.loads(self.agent('turns', *store, '--bot', 'p.lead', *flags).stdout)]
        # Turn ids count across bots.
        self.assertEqual(turns(), [1, 4, 5, 6])
        self.assertEqual(turns('--newest', '--limit', '2'), [6, 5])
        self.assertEqual(turns('--newest'), [6, 5, 4, 1])
        self.assertEqual(turns('--limit', '2', '--after', '1'), [4, 5])
        for flags in (('--limit', '0'), ('--limit', 'x')):
            refused = self.agent('ls', *store, *flags, check=False)
            self.assertEqual((refused.returncode, json.loads(refused.stderr)['error']), (2, 'usage'))
        bad = self.agent('ls', *store, '--name', '', check=False)
        self.assertEqual(json.loads(bad.stderr)['error'], 'invalid_bot_filter')

    def test_run_starts_a_daemon_streams_the_turn_and_resumes_the_bot(self):
        missing = self.agent('run', *self.again, '--bot', 'Bob', 'hello', check=False)
        self.assertEqual(missing.returncode, 1)
        self.assertIn('bot_not_found', missing.stderr)
        first = self.agent('run', *self.common, '--new', '--bot', 'Bob', '--pretty', 'hello')
        self.assertIn('reply:hello', first.stdout)
        self.assertIn('/1 (new bot) in ' + str(self.path.resolve()), first.stderr)
        self.assertIn('completed', first.stderr)
        self.assertTrue(self.socket.exists())
        second = self.agent('run', '--store', str(self.store), '--bot', 'Bob', 'tool:again')
        events = [json.loads(line) for line in second.stdout.splitlines()]
        kinds = [e.get('event') for e in events]
        self.assertEqual(kinds[0], 'accepted')
        self.assertIn('tool_started', kinds)
        self.assertIn('tool_completed', kinds)
        self.assertEqual(kinds[-1], 'turn_finished')
        self.assertTrue(all(e.get('turn') == 2 for e in events if e.get('turn') is not None))
        self.assertTrue(all('cursor' in e for e in events if e.get('durable') is not False))
        listing = self.agent('ls', '--store', str(self.store), '--pretty').stdout
        self.assertIn('Bob', listing)
        self.assertIn('openai/synthetic-model', listing)
        duplicate = self.agent('run', *self.common, '--new', '--bot', 'Bob', 'hello', check=False)
        self.assertEqual(duplicate.returncode, 1)
        exists = json.loads(duplicate.stderr)
        self.assertEqual((exists['error'], exists['bot_id']), ('bot_exists', 1))
        # A bot keeps its folder wherever it is invoked from; --workspace moves it.
        elsewhere = self.path / 'elsewhere'
        elsewhere.mkdir()
        def run_from(cwd, command, *flags):
            done = subprocess.run([*self.base, 'run', '--store', str(self.store), '--bot', 'Bob', *flags,
                                   command], env=clean_env(), capture_output=True, text=True, timeout=30, cwd=cwd)
            self.assertEqual(done.returncode, 0, done.stderr)
            return next(json.loads(l) for l in done.stdout.splitlines() if json.loads(l).get('event') == 'accepted')
        kept = run_from(elsewhere, 'shell:printf kept > marker')
        self.assertEqual((self.path / 'marker').read_text(), 'kept')
        self.assertFalse((elsewhere / 'marker').exists())
        self.assertEqual(kept['data']['workspace'], str(self.path.resolve()))
        moved = run_from(self.path, 'shell:printf moved > marker', '--workspace', str(elsewhere))
        self.assertEqual((elsewhere / 'marker').read_text(), 'moved')
        self.assertEqual(moved['data']['workspace'], str(elsewhere.resolve()))
        self.assertEqual(moved['data']['model'], 'openai/synthetic-model')
        stays = run_from(self.path, 'shell:printf stays > marker')
        self.assertEqual((elsewhere / 'marker').read_text(), 'stays')
        self.assertEqual(stays['data']['workspace'], str(elsewhere.resolve()))
        listed = {b['name']: b['workspace'] for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)}
        self.assertEqual(listed['Bob'], str(elsewhere.resolve()))
        # Continuing a bot never reads the caller's folder, so a deleted one does not matter.
        gone = self.path / 'gone'
        gone.mkdir()
        from_gone = subprocess.run(['sh', '-c', 'cd "$0" && rmdir "$0" && exec "$@"', str(gone), *self.base,
                                    'run', '--store', str(self.store), '--bot', 'Bob', 'shell:printf gone > marker'],
                                   env=clean_env(), capture_output=True, text=True, timeout=30)
        self.assertEqual(from_gone.returncode, 0, from_gone.stderr)
        self.assertEqual((elsewhere / 'marker').read_text(), 'gone')
        failing = self.agent('run', '--store', str(self.store), '--bot', 'Bob', 'truncate', check=False)
        self.assertEqual(failing.returncode, 1)
        last = json.loads(failing.stdout.splitlines()[-1])
        self.assertEqual((last['event'], last['data']['error']), ('turn_finished', 'missing_completion'))
        # A failed run says why on stderr too, where a caller that checks the exit looks.
        self.assertIn('agent: failed: missing_completion', failing.stderr)
        pretty = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--pretty', 'truncate', check=False)
        self.assertIn('missing_completion', pretty.stderr)
        self.agent('shutdown', '--store', str(self.store))
        self.assertFalse(self.socket.exists())

    def test_shutdown_returns_once_the_daemon_has_exited(self):
        handle = json.loads(self.agent('run', *self.common, '--new', '--bot', 'Bob', '--detach', 'wait').stdout)
        self.model.requests.get(timeout=3)
        pid = json.loads(self.agent('start', '--store', str(self.store)).stdout)['pid']
        stopped = self.agent('shutdown', '--store', str(self.store))
        self.assertEqual(json.loads(stopped.stdout), {'stopped': True, 'pid': pid})
        # The active turn's record is committed and the store is released:
        # a caller may copy or reopen it now.
        self.assertFalse(self.socket.exists())
        with open(f'{self.store}.owner-lock', 'r+') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with sqlite3.connect(self.store) as db:
            status, = db.execute('SELECT status FROM turns WHERE id=?', (handle['message'],)).fetchone()
        self.assertNotIn(status, ('queued', 'ready', 'running'))

    def test_shutdown_with_no_grace_ends_promptly_while_turns_stream_and_run_commands(self):
        # A turn stalled mid-stream on the model, one waiting for its reply
        # to begin, and two in a long command.
        self.model.release_headers = threading.Event()
        self.model.release_headers.set()
        self.model.all_streaming = threading.Event()
        self.addCleanup(self.model.all_streaming.set)
        command = lambda line: 'calls:' + json.dumps([['shell', {'command': line, 'timeout_ms': 120000}]])
        sleeping = lambda: subprocess.run(['pgrep', '-f', '^sleep 67$'], capture_output=True, text=True).stdout.split()
        # One command deaf to SIGTERM, one that left a child holding its
        # output open, as a test run's leaked processes do.
        prompts = {'Streams': 'gate', 'Waits': 'wait',
                   'Deaf': command("trap '' TERM; sleep 67; true"), 'Leaks': command('(sleep 67 &); sleep 67')}
        for bot, prompt in prompts.items():
            self.agent('run', *self.common, '--new', '--bot', bot, '--detach', prompt)
        for _ in prompts:
            self.model.requests.get(timeout=5)
        deadline = time.monotonic() + 10
        while len(sleeping()) != 3:
            self.assertLess(time.monotonic() - deadline, 0, 'the commands did not start')
            time.sleep(.05)
        started = time.monotonic()
        self.agent('shutdown', '--store', str(self.store))
        # Well inside the model's stall and the commands' time, and far
        # inside the client's own wait for the exit.
        self.assertLess(time.monotonic() - started, 3)
        self.assertFalse(self.socket.exists())
        self.assertEqual(sleeping(), [])
        # Each turn waits for the next start, none ended or left running.
        with closing(sqlite3.connect(self.store)) as db:
            statuses = db.execute('SELECT status FROM turns').fetchall()
        self.assertEqual(statuses, [('paced',)] * 4)

    def test_turns_a_stop_cut_mid_command_all_go_on_at_the_next_start(self):
        # An upgrade replaced the daemon while turns ran commands: each is
        # parked by the stop, and the next start continues every one of
        # them at once, its cut command answered as cut.
        command = lambda line: 'calls:' + json.dumps([['shell', {'command': line, 'timeout_ms': 120000}]])
        sleeping = lambda: subprocess.run(['pgrep', '-f', '^sleep 68$'], capture_output=True, text=True).stdout.split()
        bots = [f'Cut{n}' for n in range(4)]
        for bot in bots:
            self.agent('run', *self.common, '--new', '--bot', bot, '--detach', command('sleep 68'))
        for _ in bots:
            self.model.requests.get(timeout=5)
        deadline = time.monotonic() + 10
        while len(sleeping()) != len(bots):
            self.assertLess(time.monotonic() - deadline, 0, 'the commands did not start')
            time.sleep(.05)
        # Past the time a call waits live before its turn parks on it.
        time.sleep(3)
        replaced = json.loads(self.agent('start', '--replace', *self.common[:4]).stdout)
        self.assertEqual(replaced['event'], 'ready')
        deadline = time.monotonic() + 20
        while True:
            with closing(sqlite3.connect(self.store)) as db:
                statuses = db.execute('SELECT status, waiting FROM turns ORDER BY id').fetchall()
            if all(status == 'completed' for status, _ in statuses):
                break
            self.assertLess(time.monotonic() - deadline, 0, statuses)
            time.sleep(.1)

    def test_shutdown_grace_lets_the_running_turn_finish(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        handle = json.loads(self.agent('run', *self.common, '--new', '--bot', 'Bob', '--detach', 'gate').stdout)
        self.model.requests.get(timeout=3)
        for bad in ('-1s', '25h', 'soon', '5'):
            usage = self.agent('shutdown', '--store', str(self.store), '--grace', bad, check=False)
            self.assertEqual(usage.returncode, 2, usage.stderr)
            self.assertEqual(json.loads(usage.stderr)['error'], 'usage')
        # A refusal echoing a huge argument stays small, either way it prints.
        flag = '--' + 'x' * 100_000
        huge = self.agent('run', '--store', str(self.store), flag, check=False)
        self.assertEqual(json.loads(huge.stderr)['error'], 'usage')
        self.assertLess(len(huge.stderr), 8192)
        huge = self.agent('run', '--store', str(self.store), '--pretty', flag, check=False)
        self.assertTrue(huge.stderr.startswith('agent: usage: '))
        self.assertLess(len(huge.stderr), 8192)
        # A --pretty the parser took as a missing value is not a request for it.
        missing = self.agent('run', '--store', str(self.store), '--bot', '--pretty', check=False)
        self.assertEqual((missing.returncode, json.loads(missing.stderr)['error']), (2, 'usage'))
        # One accepted before the failing flag is.
        pretty = self.agent('run', '--store', str(self.store), '--pretty', '--bot', check=False)
        self.assertEqual((pretty.returncode, pretty.stderr), (2, 'agent: usage: --bot needs a value\n'))
        threading.Timer(.3, self.model.release_headers.set).start()
        self.agent('shutdown', '--store', str(self.store), '--grace', '5s')
        self.assertFalse(self.socket.exists())
        with sqlite3.connect(self.store) as db:
            status, = db.execute('SELECT status FROM turns WHERE id=?', (handle['message'],)).fetchone()
        self.assertEqual(status, 'completed')

    def test_start_creates_the_store_starts_one_daemon_and_prints_its_ready_line(self):
        self.assertFalse(self.store.exists())
        started = json.loads(self.agent('start', *self.common[:4]).stdout)
        self.assertEqual(started['event'], 'ready')
        # The socket it answered on, for a caller that reached `start` over SSH.
        self.assertEqual(Path(started['socket']).resolve(), self.socket.resolve())
        self.assertTrue(self.store.exists())
        self.assertTrue(self.socket.exists())
        # A relative socket is printed as the absolute path a caller elsewhere must name.
        relative = subprocess.run([*self.base, 'start'], env={**clean_env(), 'AGENT_STORE': str(self.store), 'AGENT_SOCKET': 'state.sqlite.sock'},
                                  capture_output=True, text=True, timeout=30, cwd=self.path)
        self.assertEqual(relative.returncode, 0, relative.stderr)
        printed = json.loads(relative.stdout)['socket']
        self.assertTrue(printed.startswith('/'), printed)
        self.assertEqual(Path(printed).resolve(), self.socket.resolve())
        # A path JSON cannot carry is refused before any daemon starts.
        odd = os.fsdecode(bytes(self.path) + b'/odd-\xff.sock')
        refused = subprocess.run([*self.base, 'start'], env={**clean_env(), 'AGENT_STORE': str(self.path/'odd.sqlite'), 'AGENT_SOCKET': odd},
                                 capture_output=True, text=True, timeout=30, cwd=self.path)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn('socket_path_unsupported', refused.stderr)
        self.assertFalse((self.path/'odd.sqlite').exists())
        # A running daemon answers again; nothing new starts.
        again = json.loads(self.agent('start', '--store', str(self.store)).stdout)
        self.assertEqual(again['pid'], started['pid'])
        extra = self.agent('start', '--store', str(self.store), 'now', check=False)
        self.assertEqual(extra.returncode, 2)
        self.assertIn('takes no positional arguments', extra.stderr)

    def test_start_replace_switches_the_running_daemon_to_this_agent(self):
        # `sonny upgrade` switches to a new build that kept the protocol:
        # `start --replace` stops the running daemon at once and starts this
        # agent's own on the same store, which keeps every bot. From inside a
        # bot's turn it keeps the daemon and says so; with none running, it
        # starts one.
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'hello')
        first = json.loads(self.agent('start', *self.common[:4]).stdout)
        kept = subprocess.run(
            [*self.base, 'start', '--replace', *self.common[:4]],
            env={**clean_env(), 'AGENT_BOT_ID': '7'}, capture_output=True, text=True,
            timeout=30, cwd=self.path)
        self.assertEqual(kept.returncode, 1, kept.stderr)
        self.assertIn('daemon_kept', kept.stderr)
        self.assertEqual(json.loads(self.agent('start', '--store', str(self.store)).stdout)['pid'],
                         first['pid'])
        replaced = json.loads(self.agent('start', '--replace', *self.common[:4]).stdout)
        self.assertNotEqual(replaced['pid'], first['pid'])
        self.assertEqual(replaced['version'], first['version'])
        # Gone, or a zombie no init reaped yet.
        try:
            state = Path(f"/proc/{first['pid']}/stat").read_text().rsplit(')', 1)[1].split()[0]
        except (FileNotFoundError, ProcessLookupError):
            state = None
        if sys.platform == 'darwin':
            with self.assertRaises(ProcessLookupError):
                os.kill(first['pid'], 0)
        else:
            self.assertIn(state, (None, 'Z'))
        bots = json.loads(self.agent('ls', '--store', str(self.store)).stdout)
        self.assertIn('Bob', [bot['name'] for bot in bots])
        self.agent('shutdown', '--store', str(self.store))
        started = json.loads(self.agent('start', '--replace', *self.common[:4]).stdout)
        self.assertEqual(started['event'], 'ready')

    def test_a_daemon_opening_its_store_says_it_starts_and_clients_wait_for_it(self):
        # Another process writing the store holds its opening up, as a long
        # upgrade would; the store is the daemon's all the same.
        db = sqlite3.connect(self.store, isolation_level=None)
        self.addCleanup(db.close)
        db.execute('BEGIN EXCLUSIVE')
        first = subprocess.Popen([*self.base, 'start', *self.common[:4]], env=clean_env(), cwd=self.path,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(first.kill)
        deadline = time.monotonic() + 5
        while not self.socket.exists():
            self.assertLess(time.monotonic(), deadline, 'the daemon took no socket while it opened its store')
            time.sleep(.02)
        raw = socket.socket(socket.AF_UNIX)
        self.addCleanup(raw.close)
        raw.connect(str(self.socket))
        raw.settimeout(5)
        lines = raw.makefile('r')
        self.addCleanup(lines.close)
        told = json.loads(lines.readline())
        self.assertEqual((told['event'], told['protocol']), ('starting', PROTOCOL))
        # A command meanwhile waits for this daemon, rather than starting
        # another that could only lose the store to it.
        second = subprocess.Popen([*self.base, 'stats', *self.common[:4]], env=clean_env(), cwd=self.path,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(second.kill)
        # Told again while it still opens, so a client's wait goes on.
        self.assertEqual(json.loads(lines.readline()), told)
        db.execute('ROLLBACK')
        ready = json.loads(lines.readline())
        self.assertEqual((ready['event'], ready['pid']), ('ready', told['pid']))
        out, err = first.communicate(timeout=10)
        self.assertEqual(first.returncode, 0, err)
        self.assertEqual(json.loads(out)['pid'], told['pid'])
        out, err = second.communicate(timeout=10)
        self.assertEqual(second.returncode, 0, err)
        self.assertIn('sessions', json.loads(out))

    def test_stats_and_wait_any_from_the_cli(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        stats = json.loads(self.agent('stats', '--store', str(self.store)).stdout)
        self.assertEqual(stats['active_turns'], 0)
        self.assertIn('store', stats)
        slow = json.loads(self.agent('run', '--store', str(self.store), '--model', 'openai/synthetic-model',
                                     '--new', '--bot', 'Slow', '--detach', 'wait').stdout)['handle']
        quick = json.loads(self.agent('run', '--store', str(self.store), '--model', 'openai/synthetic-model',
                                      '--new', '--bot', 'Quick', '--detach', 'hi').stdout)['handle']
        first = json.loads(self.agent('wait', '--store', str(self.store), '--any', '--timeout', '5s', slow, quick).stdout)
        self.assertEqual(first['pending'], [slow])
        self.assertEqual(first['results'][quick]['text'], 'reply:hi')
        timed = self.agent('wait', '--store', str(self.store), '--any', '--timeout', '0', slow, check=False)
        self.assertEqual((timed.returncode, timed.stderr), (1, ''))
        timed = json.loads(timed.stdout)
        self.assertEqual(timed['pending'], [slow])
        self.assertEqual((timed['results'][slow]['pending'], timed['results'][slow]['status'],
                          timed['results'][slow]['handle']), (True, 'running', slow))
        done = self.agent('wait', '--store', str(self.store), '--timeout=0', quick)
        self.assertEqual(json.loads(done.stdout)['results'][quick]['text'], 'reply:hi')
        mixed = self.agent('wait', '--store', str(self.store), '--any', '--timeout=0', slow, quick)
        self.assertEqual(json.loads(mixed.stdout)['pending'], [slow])
        # A queued message taken back with --turn never runs, and the running
        # turn goes on.
        queued = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Slow', '--detach',
                                       '--delivery', 'queue', 'later').stdout)
        taken = json.loads(self.agent('interrupt', '--store', str(self.store), '--bot', 'Slow',
                                      '--turn', str(queued['message'])).stdout)
        self.assertEqual((taken['handle'], taken['status'], taken['interrupt_requested']),
                         (queued['handle'], 'withdrawn', True))
        still = json.loads(self.agent('wait', '--store', str(self.store), '--timeout=0', slow, check=False).stdout)
        self.assertEqual(still['pending'], [slow])
        # --replaces takes back a message still in line and sends another in
        # its place, in one step; only one sent to the same bot.
        queued = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Slow', '--detach',
                                       '--delivery', 'queue', 'upload as picked').stdout)
        replaced = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Slow', '--detach',
                                         '--delivery', 'queue', '--replaces', queued['handle'],
                                         'reversed order').stdout)
        self.assertEqual((replaced['replaced']['handle'], replaced['replaced']['status']),
                         (queued['handle'], 'withdrawn'))
        elsewhere = self.agent('run', '--store', str(self.store), '--bot', 'Quick', '--detach',
                               '--replaces', replaced['handle'], 'mine', check=False)
        self.assertEqual(elsewhere.returncode, 2, elsewhere.stderr)
        self.agent('interrupt', '--store', str(self.store), '--bot', 'Slow', '--turn', str(replaced['message']))
        # interrupt prints the turn view, as it stood when asked.
        printed = self.agent('interrupt', '--store', str(self.store), '--bot', 'Slow', '--pretty').stdout
        self.assertIn('\n  "handle"', printed)
        view = json.loads(printed)
        self.assertEqual((view['handle'], view['interrupt_requested']), (slow, True))
        failed = self.agent('wait', '--store', str(self.store), '--any', slow, check=False)
        self.assertEqual(failed.returncode, 1)

    def test_inspect_and_wait_on_a_bot_by_name(self):
        store = ['--store', str(self.store)]
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        bob = json.loads(self.agent('inspect', *store, '--bot', 'Bob').stdout)
        # The whole record: an ls row's fields, and its instructions and settings.
        row = json.loads(self.agent('ls', *store, '--name', 'Bob').stdout)[0]
        self.assertEqual({k: bob[k] for k in row}, row)
        self.assertIn('settings', bob)
        self.assertTrue(bob['instructions'])
        self.assertEqual(json.loads(self.agent('inspect', *store, '--bot', 'Bob', '--bot-id', str(bob['bot_id'])).stdout), bob)
        for flags in (('--bot', 'Bob', '--bot-id', str(bob['bot_id'] + 1)), ('--bot', 'Nobody')):
            refused = self.agent('inspect', *store, *flags, check=False)
            self.assertEqual((refused.returncode, json.loads(refused.stderr)['error']), (1, 'bot_not_found'))
        self.assertIn('"name": "Bob"', self.agent('inspect', *store, '--bot', 'Bob', '--pretty').stdout)
        # An idle bot's wait answers with its newest turn.
        last = json.loads(self.agent('turns', *store, '--bot', 'Bob', '--newest', '--limit', '1').stdout)[0]['handle']
        done = json.loads(self.agent('wait', *store, '--bot', 'Bob').stdout)
        self.assertEqual(done['results'][last]['text'], 'reply:p0')
        # A fork has no turns of its own yet. Its answer leaves out the
        # instructions it copied, which inspect shows.
        fresh = json.loads(self.agent('fork', *store, '--source', 'Bob', '--bot', 'Fresh').stdout)
        self.assertEqual((fresh['name'], 'instructions' in fresh), ('Fresh', False))
        self.assertEqual(json.loads(self.agent('inspect', *store, '--bot', 'Fresh').stdout)['instructions'],
                         bob['instructions'])
        none = self.agent('wait', *store, '--bot', 'Fresh', check=False)
        self.assertEqual((none.returncode, json.loads(none.stderr)['error']), (1, 'no_turn'))
        # A running turn is the one waited on, whoever submitted it.
        slow = json.loads(self.agent('run', *store, '--bot', 'Bob', '--detach', 'wait').stdout)['handle']
        polled = self.agent('wait', *store, '--bot', 'Bob', '--timeout', '0', check=False)
        self.assertEqual((polled.returncode, json.loads(polled.stdout)['pending']), (1, [slow]))
        self.agent('interrupt', *store, '--bot', 'Bob')
        ended = self.agent('wait', *store, '--bot', 'Bob', '--bot-id', str(bob['bot_id']), check=False)
        self.assertEqual((ended.returncode, list(json.loads(ended.stdout)['results'])), (1, [slow]))
        for args in (('--bot', 'Bob', slow), ()):
            refused = self.agent('wait', *store, *args, check=False)
            self.assertEqual((refused.returncode, json.loads(refused.stderr)['error']), (2, 'usage'))

    def test_run_delivery_modes_from_the_cli(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        busy = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'slow').stdout)
        self.assertEqual(busy['status'], 'running')
        # Unsaid, a message to a busy bot steers: it waits to join the running turn.
        joined = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'also').stdout)
        self.assertEqual(joined['status'], 'queued')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        sent = control.request('messages', bot='Bob', after=joined['message'] - 1, limit=1)['result']['messages']
        self.assertEqual((sent[0]['message'], sent[0]['delivery']), (joined['message'], 'steer'))
        refused = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', '--delivery', 'reject',
                             'never', check=False)
        self.assertEqual(refused.returncode, 1)
        # A failure is one JSON object on stderr: the daemon's fields, and a
        # hint in flags.
        busy_error = json.loads(refused.stderr)
        self.assertEqual((busy_error['error'], busy_error['running_turn']), ('bot_busy', busy['turn']))
        self.assertIn('hint', busy_error)
        pretty = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', '--pretty',
                            '--delivery=reject', 'never', check=False)
        self.assertRegex(pretty.stderr, r'^agent: bot_busy: turn \d+ is running; resend with --delivery')
        # The refusal gives flags to copy, not a description of them, and the
        # fork it offers works while the turn runs.
        for flags in (f"--delivery steer --turn {busy['turn']}", '--delivery queue'):
            self.assertIn(flags, refused.stderr + refused.stdout)
        self.assertNotIn('expected_turn', refused.stderr + refused.stdout)
        fork = re.search(r"run --detach (--fork=Bob) --bot NEW --allow '' --expires 15m -- QUESTION",
                         refused.stderr + refused.stdout)
        self.assertIsNotNone(fork, refused.stderr + refused.stdout)
        side = self.agent('run', '--store', str(self.store), fork.group(1), '--bot', 'Side', '--allow=',
                          '--expires', '15m', '--', 'aside')
        self.assertEqual(side.returncode, 0)
        queued = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach',
                                       '--delivery', 'queue', 'second').stdout)
        self.assertEqual(queued['status'], 'queued')
        # Queued work keeps the folder it was sent to when a later message moves the bot.
        other = self.path / 'other'
        other.mkdir()
        moving = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', '--delivery', 'queue',
                                       '--workspace', str(other), 'third').stdout)
        steered = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--delivery=steer', '--pretty', 'late')
        self.assertRegex(steered.stderr, r'taken into turn|completed')
        done = json.loads(self.agent('wait', '--store', str(self.store), queued['handle']).stdout)
        self.assertEqual(done['results'][queued['handle']]['text'], 'reply:second')
        self.agent('wait', '--store', str(self.store), moving['handle'])
        turns = {t['turn']: t['workspace'] for t in json.loads(self.agent('turns', '--store', str(self.store), '--bot', 'Bob').stdout)}
        self.assertEqual((turns[queued['message']], turns[moving['message']]), (str(self.path.resolve()), str(other.resolve())))
        busy = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'slow').stdout)
        strict = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach',
                                       '--delivery', 'steer', '--turn', str(busy['turn']), 'now').stdout)
        self.assertEqual(strict['status'], 'queued')
        stale = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach',
                           '--delivery', 'steer', '--turn', str(busy['turn'] + 50), 'never', check=False)
        self.assertEqual(stale.returncode, 1)
        self.assertIn('stale_turn', stale.stderr + stale.stdout)
        self.agent('wait', '--store', str(self.store), busy['handle'])
        usage = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--delivery', 'later', 'x', check=False)
        self.assertEqual(usage.returncode, 1)
        self.assertIn('invalid_delivery', usage.stderr + usage.stdout)
        # An attached note waits only so long, then goes as a steer: on an
        # idle bot, a turn of its own.
        for flags in (['--attach-wait', '1h'], ['--delivery', 'attach', '--attach-wait', '30'],
                      ['--delivery', 'attach', '--attach-wait', '366d']):
            usage = self.agent('run', '--store', str(self.store), '--bot', 'Bob', *flags, 'x', check=False)
            self.assertEqual(usage.returncode, 2, flags)
            self.assertIn('attach-wait', usage.stderr + usage.stdout)
        note = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--delivery', 'attach',
                                     '--attach-wait', '200ms', 'fyi').stdout)
        self.assertEqual(note['status'], 'attached')
        waited = json.loads(self.agent('wait', '--store', str(self.store), '--timeout', '10s', note['handle']).stdout)
        self.assertEqual(waited['results'][note['handle']]['text'], 'reply:fyi')
        # The environment supplies a per-user default; the flag still wins.
        env = dict(clean_env(), AGENT_DELIVERY='queue')
        slow = json.loads(subprocess.run([*self.base, 'run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'slow'],
                                         env=env, capture_output=True, text=True, cwd=self.path).stdout)
        queued = json.loads(subprocess.run([*self.base, 'run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'from-env'],
                                           env=env, capture_output=True, text=True, cwd=self.path).stdout)
        self.assertEqual((slow['status'], queued['status']), ('running', 'queued'))
        overridden = subprocess.run([*self.base, 'run', '--store', str(self.store), '--bot', 'Bob', '--detach',
                                     '--delivery', 'reject', 'flag-wins'], env=env, capture_output=True, text=True, cwd=self.path)
        self.assertEqual(overridden.returncode, 1)
        self.assertIn('bot_busy', overridden.stderr + overridden.stdout)
        self.agent('wait', '--store', str(self.store), queued['handle'])

    def test_tools_are_chosen_per_bot_and_enforced(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        # --tools names a new bot's tools; an existing bot keeps its own.
        kept = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--tools', 'echo', 'hi', check=False)
        self.assertEqual(kept.returncode, 2)
        self.assertIn('keeps its own', kept.stderr)
        only = json.loads(self.agent('run', '--store', str(self.store), '--model', 'openai/synthetic-model',
                                     '--tools', 'echo', '--new', '--bot', 'Only', '--detach', 'shell:true').stdout)
        self.agent('wait', '--store', str(self.store), only['handle'])
        listed = {b['name']: b['tools'] for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)}
        self.assertEqual((listed['Bob'], listed['Only']), (['echo', 'shell'], ['echo']))
        # The model asked for shell; the bot may not call it, and the result says so.
        bad = self.agent('run', '--store', str(self.store), '--model', 'openai/synthetic-model',
                         '--tools', 'nothing', '--new', '--bot', 'Odd', '--detach', 'hi', check=False)
        self.assertEqual(bad.returncode, 1)
        self.assertIn('unsupported_tool_set', bad.stderr + bad.stdout)

    def test_a_new_bot_needs_a_model_from_the_client(self):
        without = self.agent('run', '--store', str(self.store), '--provider', f'openai=responses,{self.url}',
                             '--tools', 'echo', '--new', '--bot', 'Nobody', 'hello', check=False)
        self.assertEqual(without.returncode, 2, without.stderr)
        self.assertIn('AGENT_MODEL', without.stderr)
        env = dict(clean_env(), AGENT_MODEL='openai/synthetic-model')
        with_env = subprocess.run([*self.base, 'run', '--store', str(self.store), '--provider',
                                   f'openai=responses,{self.url}', '--tools', 'echo', '--new', '--bot', 'Env',
                                   '--detach', 'hello'], env=env, capture_output=True, text=True, cwd=self.path)
        self.assertEqual(with_env.returncode, 0, with_env.stderr)
        listed = json.loads(self.agent('ls', '--store', str(self.store)).stdout)
        self.assertEqual([b['model'] for b in listed if b['name'] == 'Env'], ['synthetic-model'])

    def test_a_peer_on_its_creators_model_takes_its_effort(self):
        # Bob's shell sees his level. Alice, on his model, takes it; Carol,
        # given a model, and Dan, given his own level, do not.
        spawn = ' && '.join(f'"$AGENT_BIN" run --detach --no-spawn --new --bot {name} {flags} -- shell:true'
                            for name, flags in (('Alice', ''), ('Carol', '--model openai/synthetic-model'),
                                                ('Dan', '--effort low')))
        bob = self.agent('run', *self.common, '--effort', 'xhigh', '--new', '--bot', 'Bob',
                         f'shell:printf "$AGENT_EFFORT" > effort && {spawn}')
        self.assertEqual(bob.returncode, 0, bob.stderr)
        self.assertEqual((self.path / 'effort').read_text(), 'xhigh')
        self.assertEqual(self.model.requests.get(timeout=5)['reasoning'], {'effort': 'xhigh', 'summary': 'auto'})
        listed = {b['name']: b['effort'] for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)}
        self.assertEqual(listed, {'Bob': 'xhigh', 'Alice': 'xhigh', 'Carol': None, 'Dan': 'low'})
        # Followers learn the level from the creation event, as the list shows it.
        replay = self.agent('follow', '--store', str(self.store), '--bot', 'Alice')
        created = json.loads(replay.stdout.splitlines()[0])
        self.assertEqual((created['event'], created['data']['effort']), ('created', 'xhigh'))
        # A level the model's family does not take is refused before the bot exists.
        refused = self.agent('run', *self.common, '--effort', 'ultra', '--new', '--bot', 'Ultra', 'hi', check=False)
        self.assertEqual(refused.returncode, 1)
        level = json.loads(refused.stderr)
        self.assertEqual(level['error'], 'invalid_effort')
        self.assertIn('max', level['efforts'])
        # On an existing bot a level is that turn's alone, as --model is.
        for name in ('Alice', 'Carol', 'Dan'):
            turn = json.loads(self.agent('turns', '--store', str(self.store), '--bot', name).stdout)[-1]['turn']
            self.agent('wait', '--store', str(self.store), f'{name}/{turn}')
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        again = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--effort', 'low',
                           'shell:printf "$AGENT_EFFORT" > effort')
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual((self.path / 'effort').read_text(), 'low')
        sent = []
        while not self.model.requests.empty():
            sent.append(self.model.requests.get_nowait()['reasoning'])
        self.assertTrue(sent)
        self.assertEqual(sent, [{'effort': 'low', 'summary': 'auto'}] * len(sent))
        turns = json.loads(self.agent('turns', '--store', str(self.store), '--bot', 'Bob').stdout)
        self.assertEqual([t['effort'] for t in turns], ['xhigh', 'low'])
        listed = {b['name']: b['effort'] for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)}
        self.assertEqual(listed['Bob'], 'xhigh')

    def test_a_peer_on_its_creators_model_takes_its_speed(self):
        # As its effort: Bob's shell sees his speed; Alice, on his model,
        # takes it; Carol, given a model, and Dan, given his own, do not.
        spawn = ' && '.join(f'"$AGENT_BIN" run --detach --no-spawn --new --bot {name} {flags} -- shell:true'
                            for name, flags in (('Alice', ''), ('Carol', '--model openai/synthetic-model'),
                                                ('Dan', '--speed standard')))
        bob = self.agent('run', *self.common, '--speed', 'fast', '--new', '--bot', 'Bob',
                         f'shell:printf "$AGENT_SPEED" > speed && {spawn}')
        self.assertEqual(bob.returncode, 0, bob.stderr)
        self.assertEqual((self.path / 'speed').read_text(), 'fast')
        def speeds():
            return {name: json.loads(self.agent('inspect', '--store', str(self.store), '--bot', name).stdout)
                    ['settings']['speed'] for name in ('Bob', 'Alice', 'Carol', 'Dan')}
        self.assertEqual(speeds(), {'Bob': 'fast', 'Alice': 'fast', 'Carol': 'standard', 'Dan': 'standard'})
        for name in ('Alice', 'Carol', 'Dan'):
            turn = json.loads(self.agent('turns', '--store', str(self.store), '--bot', name).stdout)[-1]['turn']
            self.agent('wait', '--store', str(self.store), f'{name}/{turn}')
        # On an existing bot a speed is that turn's alone, as --effort is:
        # standard here, so its shell names none.
        again = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--speed', 'standard',
                           'shell:printf "${AGENT_SPEED:-none}" > speed')
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual((self.path / 'speed').read_text(), 'none')
        self.assertEqual(speeds()['Bob'], 'fast')
        refused = self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--speed', 'warp', 'hi', check=False)
        self.assertEqual((refused.returncode, json.loads(refused.stderr)['error']), (2, 'usage'))

    def test_new_bots_get_the_cli_compaction_text_unless_declined(self):
        env = dict(clean_env(), AGENT_MODEL='openai/synthetic-model')
        for bot, extra in (('Default', ()), ('Declined', ('--no-compaction',)), ('Own', ('--compaction-instructions', 'Keep it short.'))):
            run = subprocess.run([*self.base, 'run', '--store', str(self.store), '--provider',
                                  f'openai=responses,{self.url}', '--tools', 'echo', '--new', '--bot', bot, *extra,
                                  '--detach', 'hello'], env=env, capture_output=True, text=True, cwd=self.path)
            self.assertEqual(run.returncode, 0, run.stderr)
        with sqlite3.connect(self.store) as db:
            rows = dict(db.execute('SELECT name, t.text FROM bots JOIN bot_instructions i USING(id)'
                                   ' LEFT JOIN texts t ON t.id=i.compaction_instructions'))
        self.assertTrue(rows['Default'].startswith('You are summarizing'))
        self.assertIsNone(rows['Declined'])
        self.assertEqual(rows['Own'], 'Keep it short.')

    def test_a_new_bot_s_metadata_rides_its_first_message_too(self):
        # Kept on the bot as it is made, and listed again with the message
        # it was sent with, as a later message's is (protocol 143).
        env = dict(clean_env(), AGENT_MODEL='openai/synthetic-model')
        made = subprocess.run([*self.base, 'run', '--store', str(self.store), '--provider',
                               f'openai=responses,{self.url}', '--tools', 'echo', '--new', '--bot', 'Titled',
                               '--metadata', '{"app.title":"Check the examples"}', '--detach', 'hello'],
                              env=env, capture_output=True, text=True, cwd=self.path)
        self.assertEqual(made.returncode, 0, made.stderr)
        self.agent('wait', '--store', str(self.store), json.loads(made.stdout)['handle'])
        with sqlite3.connect(self.store) as db:
            kept = db.execute('SELECT message IS NOT NULL, changes FROM metadata_changes ORDER BY id').fetchall()
        self.assertEqual(kept, [(0, '{"app.title":"Check the examples"}'),
                                (1, '{"app.title":"Check the examples"}')])

    def test_run_refuses_a_stale_bot_identity(self):
        env = dict(clean_env(), AGENT_MODEL='openai/synthetic-model')
        created = subprocess.run([*self.base, 'run', '--store', str(self.store), '--provider',
                                  f'openai=responses,{self.url}', '--tools', 'echo', '--new', '--bot', 'Ident',
                                  '--detach', 'hello'], env=env, capture_output=True, text=True, cwd=self.path)
        self.assertEqual(created.returncode, 0, created.stderr)
        identity = json.loads(created.stdout)['bot_id']
        # The first turn ends first: a bot still busy refuses the next one.
        self.agent('wait', '--store', str(self.store), json.loads(created.stdout)['handle'])
        stale = self.agent('run', '--store', str(self.store), '--bot', 'Ident', '--bot-id', str(identity + 1),
                           '--detach', 'again', check=False)
        self.assertEqual(stale.returncode, 1, stale.stdout)
        self.assertIn('bot_not_found', stale.stderr + stale.stdout)
        exact = self.agent('run', '--store', str(self.store), '--bot', 'Ident', '--bot-id', str(identity),
                           '--detach', 'again')
        self.assertEqual(json.loads(exact.stdout)['bot_id'], identity)
        self.assertEqual(self.agent('run', '--bot-id', 'x', 'hello', check=False).returncode, 2)

    def test_peer_creation_inherits_a_model_but_continuation_keeps_its_own(self):
        self.agent('run', *self.common, '--provider', f'peer=responses,{self.url}',
                   '--new', '--bot', 'Bob', 'hello')
        self.agent('run', '--store', str(self.store), '--model', 'peer/synthetic-model',
                   '--new', '--bot', 'Alice', 'hello')
        for flags, bot, provider in (
            ('--new --bot Inherited', 'Inherited', 'peer'),
            ('--bot Bob', 'Bob', 'openai'),
            ('--bot Inherited --model openai/synthetic-model', 'Inherited', 'openai'),
        ):
            with self.subTest(flags=flags):
                self.agent('run', '--store', str(self.store), '--bot', 'Alice',
                           f'shell:"$AGENT_BIN" run --detach {flags} -- hello')
                turns = json.loads(self.agent('turns', '--store', str(self.store), '--bot', bot).stdout)
                turn = turns[-1]
                self.agent('wait', '--store', str(self.store), f'{bot}/{turn["turn"]}')
                self.assertEqual(turn['model'], f'{provider}/synthetic-model')
        # A one-turn override does not replace the bot's durable choice.
        listed = json.loads(self.agent('ls', '--store', str(self.store)).stdout)
        providers = {b['name']: b['provider'] for b in listed}
        self.assertEqual((providers['Bob'], providers['Inherited']), ('openai', 'peer'))

    def test_attach_checks_the_account_even_with_one_instance(self):
        def start(account, check=True):
            provider = f'openai{account}=responses,{self.url}'
            return self.agent('start', '--store', str(self.store), '--provider', provider, check=check)
        ready = json.loads(start('@A').stdout)
        self.assertEqual(list(ready['providers']['openai']['instances']), ['openai@A'])
        self.assertEqual(json.loads(start('@A').stdout)['pid'], ready['pid'])
        for account in ('@B', ''):
            refused = start(account, check=False)
            self.assertEqual(json.loads(refused.stderr)['error'], 'daemon_configuration_mismatch')
        self.shutdown()
        start('')
        refused = start('@A', check=False)
        self.assertEqual(json.loads(refused.stderr)['error'], 'daemon_configuration_mismatch')

    def test_invalid_input_never_starts_a_daemon(self):
        large = self.path / 'large.png'
        with large.open('wb') as out:
            out.write(b'\x89PNG\r\n\x1a\n')
            out.truncate(3 << 20)
        invalid = self.path / 'not-a-picture.gif'
        invalid.write_bytes(b'wrong type')
        for flags, code in [
            (['--delivery', 'queue', '--attach-wait', '1s'], 'usage'),
            (['--image', 'missing.png'], 'image_unreadable'),
            (['--image', str(invalid)], 'invalid_image'),
            (['--image', str(large)] * 2, 'image_limit'),
            (['--image', 'missing.png'] * 21, 'image_limit'),
        ]:
            with self.subTest(flags=flags[:2], code=code):
                refused = self.agent('run', *self.common, '--new', '--bot', 'Bob', *flags, 'look', check=False)
                self.assertEqual(json.loads(refused.stderr)['error'], code, refused)
                self.assertFalse(self.store.exists(), 'local validation started a daemon')
        # A multibyte character crosses the byte limit while reading stdin.
        refused = self.agent('run', *self.common, '--new', '--bot', 'Bob', '-', check=False,
                             stdin='x' * ((1 << 20) - 1) + '猫')
        self.assertEqual(json.loads(refused.stderr)['error'], 'prompt_limit')
        self.assertFalse(self.store.exists(), 'an oversized prompt created a bot')

    def test_attach_refuses_a_running_daemon_with_a_different_configuration(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        def attempt(*flags):
            result = self.agent('run', '--store', str(self.store), *flags, '--bot', 'Bob', '--detach', 'hi', check=False)
            if result.returncode == 0:
                # Let the detached turn finish, so the next attempt finds Bob idle
                # on a slow host too rather than answering bot_busy.
                self.agent('wait', '--store', str(self.store), json.loads(result.stdout)['handle'])
            return result
        # Nothing stated, or the same thing stated differently, attaches.
        self.assertEqual(attempt().returncode, 0)
        self.assertEqual(attempt('--provider', f'openai=responses,{self.url}').returncode, 0)
        # A stated value the daemon does not serve fails before any submission.
        for flags, named in ((('--provider', 'openai=responses,http://127.0.0.1:1/v1'), '--provider openai'),
                             (('--provider', 'other=responses,http://127.0.0.1:1/v1'), '--provider other: not registered'),
                             (('--provider', f'openai=responses-ws,{self.url}'), 'over websocket but daemon has'),
                             (('--max-processes', '3'), '--max-processes'),
                             (('--max-lasting', '2'), '--max-lasting'),
                             (('--max-pending', '5'), '--max-pending')):
            refused = attempt(*flags)
            self.assertEqual(refused.returncode, 1, refused.stdout + refused.stderr)
            self.assertIn('daemon_configuration_mismatch', refused.stderr)
            self.assertIn(named, refused.stderr)
        # A bot's settings are its own, chosen when it is made.
        kept = attempt('--note-turns', '5', '--keep-turns', '2')
        self.assertEqual(kept.returncode, 2, kept.stdout + kept.stderr)
        self.assertIn("--note-turns, --keep-turns set a new bot's settings; an existing bot keeps its own",
                      kept.stderr)
        # The daemon has no model of its own: --model belongs to run alone.
        stats = self.agent('stats', '--store', str(self.store), '--model', 'openai/other', check=False)
        self.assertEqual(stats.returncode, 2)
        self.assertIn('does not accept --model', stats.stderr)
        # A fork is an exact copy of its source, so it takes no instructions,
        # and keeps its source's gates, so it takes no approval of its own.
        for flag in ('--instructions', '--instructions-file', '--agents', '--profile', '--approval', '--approve'):
            args = (flag,) if flag == '--agents' else (flag, 'x')
            fork = self.agent('fork', '--store', str(self.store), '--source', 'Bob', '--bot', 'Copy', *args,
                              check=False)
            self.assertEqual(fork.returncode, 2)
            self.assertIn(f'does not accept {flag}', fork.stderr)
        self.assertEqual(attempt('--model', 'openai/synthetic-model').returncode, 0)
        self.assertEqual(json.loads(self.agent('turns', '--store', str(self.store), '--bot', 'Bob').stdout)[0]['status'],
                         'completed')

    def test_daemon_limits_match_on_startup_and_attach_and_bots_keep_their_settings(self):
        flags = ['--idle-exit', '0', '--stall-timeout', '30s', '--durability', 'normal']
        self.agent('run', *self.common, *flags, '--context-bytes', '1024', '--context-items', '3',
                   '--cache-ttl', '1h', '--new', '--bot', 'Bob', 'hi')
        self.agent('run', *self.again, *flags, '--bot', 'Bob', 'again')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        settings = control.request('inspect', bot='Bob')['result']['settings']
        self.assertEqual((settings['context_bytes'], settings['context_items'], settings['compact_at'],
                          settings['cache_ttl'], settings['max_output_tokens']),
                         (1024, 3, 75, '1h', None))
        # The daemon checks each setting's range and creates nothing it refuses.
        small = self.agent('run', *self.common, '--context-bytes', '512', '--new', '--bot', 'Small', 'hi', check=False)
        self.assertEqual(small.returncode, 1)
        self.assertEqual(json.loads(small.stderr), {'error': 'invalid_setting',
                                                    'detail': 'context_bytes is at least 1024'})
        self.assertEqual(control.request('inspect', bot='Small')['error'], 'bot_not_found')
        refused = self.agent('stats', '--store', str(self.store), '--idle-exit', '1s', check=False)
        self.assertIn('daemon_configuration_mismatch', refused.stderr)
        refused = self.agent('stats', '--store', str(self.store), '--stall-timeout', '2m', check=False)
        self.assertIn('--stall-timeout: requested 2m but daemon has 30s', refused.stderr)
        # Durability trades a machine crash's last commits for speed, as asked.
        self.assertEqual(control.ready['durability'], 'sqlite_wal_synchronous_normal')
        refused = self.agent('stats', '--store', str(self.store), '--durability', 'full', check=False)
        self.assertIn('--durability: requested full but daemon has sqlite_wal_synchronous_normal', refused.stderr)
        # How a bot calls its model is chosen when it is made, not by the daemon.
        for flag, value in (('--cache-ttl', '5m'), ('--max-output-tokens', '4096')):
            refused = self.agent('stats', '--store', str(self.store), flag, value, check=False)
            self.assertEqual(refused.returncode, 2)
            self.assertIn(f'does not accept {flag}', refused.stderr)

    def test_help_and_invalid_flags_do_not_start_a_daemon(self):
        for args in [('--help',), ('-h',), ('help', 'run')]+[(c, '--help') for c in
                ('run', 'follow', 'fork', 'interrupt', 'ls', 'inspect', 'turns', 'wait', 'rm', 'close', 'prune', 'models', 'stats', 'shutdown', 'serve')]:
            with self.subTest(args=args):
                result = self.agent(*args)
                self.assertIn('Usage:', result.stdout)
                self.assertEqual(result.stderr, '')
        tool = self.agent('tool', '--help').stdout
        self.assertIn('--workdir DIR', tool)
        self.assertNotIn('--store', tool)
        self.assertNotIn('--socket', tool)
        # One line per command, and a new bot's settings apart from run's everyday flags.
        top = self.agent('--help').stdout
        self.assertRegex(top, r'\n  wait {7}A turn.s or command.s result: status, text, usage; --timeout 0 polls\n')
        run = self.agent('run', '--help').stdout
        everyday, settings = run.split('New bot settings (the defaults are right; rarely needed):')
        self.assertIn('--bot NAME', everyday)
        self.assertNotIn('--approval MODE', everyday)
        self.assertIn('--approval MODE', settings.split('Daemon options')[0])
        invalid = [
            ('follow', '--all', '--bot', 'Bob'),
            ('stats', '--any'), ('ls', 'ignored'), ('ls', '-x'),
            ('wait', '--all', 'proc:1'),
            ('run', '--bot', 'Bob', '--effort', 'low', 'hi'),
            ('run', '--new', '--instructions', 'one', '--instructions-file', 'missing', 'hi'),
            ('wait', '--any=true', 'proc:1'),
            ('run', '--bot', 'Bob', '--bot', 'Alice', 'hi'),
            ('run', '--max-output-tokens', '0', 'hi'),
            ('run', '--stall-timeout', '0', 'hi'),
            ('run', '--stall-timeout', '25h', 'hi'),
            ('run', '--stall-timeout', '30', 'hi'),
            ('wait', '--timeout-ms', '5', 'proc:1'),
            ('run', '--retain-turns', '2', 'hi'),
            ('run', '--cache-ttl', '2h', 'hi'),
            ('run', '--new', '--context-items', '0', 'hi'),
            ('follow', '--after=-1', '--all'),
        ]
        for args in invalid:
            with self.subTest(args=args):
                result = self.agent(args[0], '--store', str(self.store), *args[1:], check=False)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(result.stdout, '')
        self.assertFalse(self.store.exists())
        self.assertFalse(self.socket.exists())

    def test_a_side_question_asks_a_copy_that_is_deleted_once_idle(self):
        store = ['--store', str(self.store)]
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        bob = json.loads(self.agent('inspect', *store, '--bot', 'Bob').stdout)
        asked = json.loads(self.agent('run', *store, '--fork', 'Bob', '--bot', 'Bob.side', '--allow=',
                                      '--expires', '2s', '--detach', '--request-id', 'side', 'where are you?').stdout)
        done = json.loads(self.agent('wait', *store, asked['handle']).stdout)
        self.assertEqual(done['results'][asked['handle']]['text'], 'reply:where are you?')
        # The copy saw Bob's history; Bob saw nothing of the question.
        seen = []
        while not seen or seen[-1]['input'][-1]['content'][0]['text'] != 'where are you?':
            seen.append(self.model.requests.get(timeout=2))
        self.assertIn('p0', json.dumps(seen[-1]['input']))
        self.assertEqual(json.loads(self.agent('inspect', *store, '--bot', 'Bob').stdout)['head'], bob['head'])
        side = json.loads(self.agent('inspect', *store, '--bot', 'Bob.side').stdout)
        self.assertEqual((side['expire_ms'], side['allowed']), (2000, []))
        self.assertGreaterEqual(side['expires_at'], int(time.time() * 1000) + 1000)
        # Resending the command gets the same copy and turn.
        again = json.loads(self.agent('run', *store, '--fork', 'Bob', '--bot', 'Bob.side', '--allow=',
                                      '--expires', '2s', '--detach', '--request-id', 'side', 'where are you?').stdout)
        self.assertEqual(again['message'], asked['message'])
        listed = lambda: [b['name'] for b in json.loads(self.agent('ls', *store).stdout)]
        deadline = time.monotonic() + 15
        while 'Bob.side' in listed() and time.monotonic() < deadline:
            time.sleep(0.2)
        self.assertEqual(listed(), ['Bob'])
        # The time is stored: a copy whose time ran out while no daemon ran
        # is deleted when the next one starts.
        self.agent('fork', *store, '--source', 'Bob', '--bot', 'Bob.later', '--expires', '1s')
        self.shutdown()
        time.sleep(1.2)
        self.agent('inspect', *self.again, '--bot', 'Bob')
        deadline = time.monotonic() + 10
        while 'Bob.later' in listed() and time.monotonic() < deadline:
            time.sleep(0.1)
        self.assertEqual(listed(), ['Bob'])
        # A copy is named, made fresh, and keeps its source's choices.
        for args, says in ((('--fork', 'Bob', 'q'), 'needs --bot'),
                           (('--bot', 'Bob', '--expires', '15m', 'q'), 'is for a copy made with --fork'),
                           (('--bot', 'Bob', '--allow=', 'q'), 'is for a copy made with --fork'),
                           (('--fork', 'Bob', '--bot', 'C', '--new', 'q'), 'conflicts with'),
                           (('--fork', 'Bob', '--bot', 'C', '--instructions', 'x', 'q'), 'is for a new bot'),
                           (('--fork', 'Bob', '--bot', 'C', '--expires', '500ms', 'q'), 'from 1s to 365d')):
            refused = self.agent('run', *store, *args, check=False)
            self.assertEqual(refused.returncode, 2, refused.stderr)
            self.assertIn(says, refused.stderr)

    def test_equals_delimiter_and_json_output_conventions(self):
        run = self.agent('run', *self.common, '--new', '--bot=Bob', '--', '--help')
        self.assertIn('turn_finished', run.stdout)
        # Help after -- is literal prompt text, and = keeps flag-like values literal.
        self.assertEqual(self.model.requests.get(timeout=2)['input'][-1]['content'][0]['text'], '--help')
        first = self.agent('fork', '--store='+str(self.store), '--source=Bob', '--bot=Branch')
        self.assertEqual(len(first.stdout.splitlines()), 1)
        pretty = self.agent('fork', '--store='+str(self.store), '--source=Bob', '--bot=Pretty', '--pretty')
        self.assertGreater(len(pretty.stdout.splitlines()), 1)
        self.assertEqual(json.loads(first.stdout)['head'], json.loads(pretty.stdout)['head'])
        # A fork starts where its source is.
        self.assertEqual(json.loads(first.stdout)['workspace'], str(self.path.resolve()))
        # --allow narrows: no flag inherits, an empty value allows none.
        self.assertNotIn('allowed', json.loads(first.stdout))
        none = self.agent('fork', '--store='+str(self.store), '--source=Bob', '--bot=Answer', '--allow=')
        self.assertEqual(json.loads(none.stdout)['allowed'], [])
        some = self.agent('fork', '--store', str(self.store), '--source', 'Bob', '--bot', 'Echo', '--allow', 'echo,echo')
        self.assertEqual(json.loads(some.stdout)['allowed'], ['echo'])
        wider = self.agent('fork', '--store', str(self.store), '--source', 'Answer', '--bot', 'Wide', '--allow', 'echo',
                           check=False)
        self.assertEqual(wider.returncode, 1)
        self.assertIn('allow_not_in_source', wider.stderr)
        detached = self.agent('run', '--store='+str(self.store), '--bot=Bob', '--detach', '--pretty', 'hi')
        self.assertGreater(len(detached.stdout.splitlines()), 1)
        self.agent('wait', '--store='+str(self.store), json.loads(detached.stdout)['handle'])
        # The file option uses the same value syntax, and the daemon never
        # sees it: the client resolves a new bot's instructions before asking.
        instructions = self.path / 'instructions.txt'
        instructions.write_text('synthetic instructions')
        self.agent('run', *self.common, '--new', '--bot=Told', '--instructions-file='+str(instructions), 'hi')
        seen = []
        while not seen or seen[-1]['instructions'] != 'synthetic instructions':
            seen.append(self.model.requests.get(timeout=2))
        self.assertEqual(seen[-1]['input'][-1]['content'][0]['text'], 'hi')

    def test_rm_and_prune_bound_a_bot_and_remove_it(self):
        for n in range(3):
            self.agent('run', *(self.common + ['--new'] if n == 0 else self.again), '--bot', 'Bob', f'p{n}')
        pruned = json.loads(self.agent('prune', '--store', str(self.store), '--bot', 'Bob', '--keep-turns', '1').stdout)
        self.assertGreater(pruned['events'], 0)
        self.assertIn('usage', self.agent('prune', '--store', str(self.store), '--bot', 'Bob', check=False).stderr)
        freed = json.loads(self.agent('rm', '--store', str(self.store), '--bot', 'Bob').stdout)
        self.assertEqual(freed['turns'], 3)
        self.assertNotIn('Bob', self.agent('ls', '--store', str(self.store), '--pretty').stdout)
        self.assertIn('bot_not_found', self.agent('rm', '--store', str(self.store), '--bot', 'Bob', check=False).stderr)

    def test_close_takes_names_or_a_pattern_of_quiet_bots_and_keeps_their_history(self):
        for name in ('shop.fix', 'shop.look', 'web.lead'):
            self.agent('run', *self.common, '--new', '--bot', name, 'hi')
        store = ['--store', str(self.store)]
        with closing(Connection(self.socket)) as client:
            refused = client.request('close', names=['shop.fix'], bot_id=987)
            self.assertEqual(refused.get('error'), 'invalid_close_selector', refused)
        # A pattern with no turn for an hour: none yet, all ran just now.
        quiet = json.loads(self.agent('close', *store, '--bot', 'shop.*', '--no-turn-since', '1h').stdout)
        self.assertEqual(quiet, {'closed': [], 'refused': []})
        # No turn in the last moment: both of the project's, page by page.
        closed = json.loads(self.agent('close', *store, '--bot', 'shop.*', '--no-turn-since', '1ms').stdout)
        self.assertEqual([c['bot'] for c in closed['closed']], ['shop.fix', 'shop.look'], closed)
        self.assertTrue(all(c['was_open'] for c in closed['closed']))
        # By name: one closed already keeps its time; one not there is refused, exit 1.
        named = self.agent('close', *store, 'shop.fix', 'gone', check=False)
        self.assertEqual(named.returncode, 1, named.stderr)
        named = json.loads(named.stdout)
        self.assertEqual(named['closed'][0]['closed_ms'], closed['closed'][0]['closed_ms'])
        self.assertEqual(named['refused'], [{'bot': 'gone', 'error': 'bot_not_found'}])
        self.assertIn('usage', self.agent('close', *store, '--bot', 'web.lead', 'shop.fix', check=False).stderr)
        inspect = lambda bot: json.loads(self.agent('inspect', *store, '--bot', bot).stdout)
        self.assertTrue(inspect('shop.fix')['closed_ms'])
        self.assertNotIn('closed_ms', inspect('web.lead'))
        # Its history stays whole.
        self.assertEqual(len(json.loads(self.agent('turns', *store, '--bot', 'shop.fix').stdout)), 1)

    def test_consecutive_submissions_preserve_live_completion_order(self):
        client = SocketClient(self.binary, self.store, self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Bob', workspace=str(self.path))
        turns = []
        for n in range(20):
            deadline = time.monotonic() + 5
            while True:
                response = client.request('submit', bot='Bob', request_id=str(n), prompt='fast')
                if 'result' in response:
                    turns.append(response['result']['message'])
                    break
                self.assertEqual(response['error'], 'bot_busy')
                self.assertLess(time.monotonic(), deadline)
        client.finished(turns[-1])
        page = client.request('events', bot='Bob', after=0, limit=256)['result']
        client.verify_followers({'Bob': page})
        self.assertEqual([e['turn'] for e in page['events'] if e['event'] == 'turn_finished'], turns)

    def test_socket_shutdown_parks_the_turn_and_answers_its_waits(self):
        client = SocketClient(self.binary, self.store, self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='shutdown', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        follower = client.followers['Bob']
        handle = f'Bob/{turn}'
        follower.socket.sendall((json.dumps({'id': 'waiter', 'op': 'wait', 'handles': [handle]}) + '\n').encode())
        # This acknowledgment ensures the wait is registered before shutdown
        # arrives on the independent control connection.
        follower.request('inspect', bot='Bob')
        client.request('shutdown')
        # The turn parks for the next start rather than ending, and its wait
        # is answered as its deadline would answer it: still pending.
        follower.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        result = follower.receive(lambda e: e.get('id') == 'waiter')['result']
        self.assertEqual(result['pending'], [handle])
        self.assertEqual(result['results'][handle]['waiting_on'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=2), 0)

    def test_the_same_command_resent_gets_what_it_made(self):
        run = ['run', *self.common, '--new', '--bot', 'Once', '--request-id', 'once', '--detach', 'hello']
        first = json.loads(self.agent(*run).stdout)
        again = json.loads(self.agent(*run).stdout)
        self.assertEqual((again['bot_id'], again['message'], again['duplicate']),
                         (first['bot_id'], first['message'], True))
        changed = self.agent(*run[:-1], 'goodbye', check=False)
        self.assertEqual(json.loads(changed.stderr)['error'], 'idempotency_conflict')
        self.assertEqual(json.loads(changed.stderr)['field'], 'prompt')
        other = self.agent(*run[:-4], '--request-id', 'twice', '--detach', 'hello', check=False)
        self.assertIn('bot_exists', other.stderr)
        self.agent('wait', '--store', str(self.store), first['handle'])
        fork = ['fork', '--store', str(self.store), '--source', 'Once', '--bot', 'Side', '--request-id', 'side']
        forked, refork = (json.loads(self.agent(*fork).stdout) for _ in range(2))
        self.assertEqual((refork['bot_id'], refork['duplicate']), (forked['bot_id'], True))
        # A delete resent once its bot is gone succeeds, and never reaches a
        # later bot of the same name.
        rm = ['rm', '--store', str(self.store), '--bot', 'Side', '--bot-id', str(forked['bot_id'])]
        self.assertFalse(json.loads(self.agent(*rm).stdout)['duplicate'])
        self.agent('fork', '--store', str(self.store), '--source', 'Once', '--bot', 'Side')
        self.assertTrue(json.loads(self.agent(*rm).stdout)['duplicate'])
        self.assertIn('Side', self.agent('ls', '--store', str(self.store), '--pretty').stdout)
        # A keyed fork resent after its source is gone still gets the fork.
        kept = fork[:-4] + ['--bot', 'Kept', '--request-id', 'kept']
        made = json.loads(self.agent(*kept).stdout)
        self.agent('rm', '--store', str(self.store), '--bot', 'Once')
        resent = json.loads(self.agent(*kept).stdout)
        self.assertEqual((resent['bot_id'], resent['duplicate']), (made['bot_id'], True))

    def test_pretty_replays_saved_replies_once_and_leaves_json_as_events(self):
        store = ['--store', str(self.store), '--bot', 'Bob']
        live = self.agent('run', *self.common, '--new', '--bot', 'Bob', '--pretty', 'first')
        self.assertEqual(live.stdout.strip(), 'reply:first')
        second = ['run', *store, '--request-id', 'later', '--pretty', 'second']
        self.assertEqual(self.agent(*second).stdout.strip(), 'reply:second')
        # A retry uses a fresh replay of just the requested turn.
        self.assertEqual(self.agent(*second).stdout.strip(), 'reply:second')
        follow = ['follow', *store]
        self.assertEqual(self.agent(*follow, '--pretty').stdout.splitlines(), ['reply:first', 'reply:second'])
        events = [json.loads(line) for line in self.agent(*follow).stdout.splitlines()]
        self.assertNotIn('text_delta', [event['event'] for event in events])
        messages = [event for event in events if event['event'] == 'message']
        self.assertEqual(len(messages), 2)
        self.assertTrue(all('node' in event['data'] for event in messages))
        later = self.agent(*follow, '--pretty', '--after', str(messages[0]['cursor']))
        self.assertEqual(later.stdout.strip(), 'reply:second')

    def test_retry_of_pruned_turn_exits_and_retained_retry_still_replays(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', '--request-id', 'old', 'first')
        retry = ['run', '--store', str(self.store), '--bot', 'Bob', '--request-id', 'old', 'first']
        self.assertIn('turn_finished', self.agent(*retry, timeout=3).stdout)
        self.agent('run', *self.again, '--bot', 'Bob', '--request-id', 'new', 'second')
        self.agent('prune', '--store', str(self.store), '--bot', 'Bob', '--keep-turns', '1')
        expired = self.agent(*retry, check=False, timeout=3)
        self.assertEqual(expired.returncode, 1)
        self.assertIn('turn_result_pruned', expired.stderr)
        # A gap in earlier history must not reject a retained terminal event.
        kept = self.agent('run', *self.again, '--bot', 'Bob', '--request-id', 'new', 'second', timeout=3)
        self.assertIn('turn_finished', kept.stdout)

    def test_retry_of_a_taken_message_whose_events_were_pruned_returns(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'p0')
        busy = json.loads(self.agent('run', '--store', str(self.store), '--bot', 'Bob', '--detach', 'slow').stdout)
        steer = ['run', '--store', str(self.store), '--bot', 'Bob', '--request-id', 'joined', '--delivery', 'steer', 'also']
        joined = json.loads(self.agent(*steer[:-1], '--detach', 'also').stdout)
        self.agent('wait', '--store', str(self.store), busy['handle'])
        control = Connection(self.socket)
        self.addCleanup(control.close)
        sent = control.request('messages', bot='Bob', after=joined['message'] - 1, limit=1)['result']['messages']
        self.assertEqual((sent[0]['message'], sent[0]['status'], sent[0]['turn']),
                         (joined['message'], 'taken', busy['turn']))
        self.agent('run', *self.again, '--bot', 'Bob', 'later')
        self.agent('prune', '--store', str(self.store), '--bot', 'Bob', '--keep-turns', '1')
        # Its `steered` event is gone with the turn that took it in; the
        # retry still learns that turn took it, and ends.
        retried = self.agent(*steer, timeout=3)
        self.assertEqual(json.loads(retried.stdout.splitlines()[-1])['event'], 'pruned')
        pretty = self.agent(*steer[:1], '--pretty', *steer[1:], timeout=3)
        self.assertIn(f"taken into turn {busy['turn']}", pretty.stderr)

    def test_detached_peer_handle_is_collected_by_wait(self):
        common = [*self.common[:-2], '--tools', 'echo,shell,wait']
        nested = '"$AGENT_BIN" run --detach --no-spawn --new --bot Alice -- hello'
        bob = self.agent('run', *common, '--new', '--bot', 'Bob', f'shell:{nested}')
        events = [json.loads(line) for line in bob.stdout.splitlines()]
        node = next(e['data']['node'] for e in events if e['event'] == 'tool_completed')
        with_socket = ['--store', str(self.store)]
        # The shell tool's stdout is the detach JSON, including the turn handle.
        import socket as sockets
        with sockets.socket(sockets.AF_UNIX) as sock:
            sock.connect(str(self.socket))
            reader = sock.makefile('r')
            reader.readline()
            sock.sendall((json.dumps({'id': 1, 'op': 'history_items', 'bot': 'Bob', 'nodes': [node]}) + '\n').encode())
            shell_result = json.loads(json.loads(reader.readline())['result']['items'][0]['item']['output'])
        handle = json.loads(shell_result['stdout'])['handle']
        self.assertTrue(handle.startswith('Alice/'), handle)
        waited = self.agent('run', *with_socket, '--bot', 'Bob', 'wait:' + handle)
        kinds = [json.loads(line)['event'] for line in waited.stdout.splitlines()]
        self.assertIn('turn_waiting', kinds)
        self.assertIn('turn_resumed', kinds)
        self.assertEqual(kinds[-1], 'turn_finished')
        node = next(json.loads(l)['data']['node'] for l in waited.stdout.splitlines()
                    if json.loads(l)['event'] == 'tool_completed')
        with sockets.socket(sockets.AF_UNIX) as sock:
            sock.connect(str(self.socket))
            reader = sock.makefile('r')
            reader.readline()
            sock.sendall((json.dumps({'id': 1, 'op': 'history_items', 'bot': 'Bob', 'nodes': [node]}) + '\n').encode())
            outcome = json.loads(json.loads(reader.readline())['result']['items'][0]['item']['output'])
        self.assertEqual(outcome['results'][handle]['text'], 'reply:hello')
        self.assertEqual(outcome['results'][handle]['status'], 'completed')

    def test_cli_wait_blocks_outside_tools_and_is_refused_inside_them(self):
        common = [*self.common[:-2], '--tools', 'echo,shell,wait']
        detached = self.agent('run', *common, '--detach', '--new', '--bot', 'Alice', 'slow')
        handle = json.loads(detached.stdout)['handle']
        waited = self.agent('wait', '--store', str(self.store), handle)
        result = json.loads(waited.stdout)
        self.assertEqual(result['pending'], [])
        self.assertEqual(result['results'][handle]['text'], 'reply:slow')
        pending = self.agent('run', '--store', str(self.store), '--detach', '--bot', 'Alice', 'wait')
        again = json.loads(pending.stdout)['handle']
        timed = self.agent('wait', '--store', str(self.store), '--timeout', '200ms', again, check=False)
        self.assertEqual(timed.returncode, 1)
        self.assertEqual(json.loads(timed.stdout)['pending'], [again])
        # A timeout is no failure: `pending` says it, and stderr stays quiet.
        self.assertEqual(timed.stderr, '')
        inside = subprocess.run([*self.base, 'wait', '--store', str(self.store), again],
                                env={**clean_env(), 'AGENT_SHELL_CONTEXT': '1'}, capture_output=True, text=True, timeout=5)
        self.assertNotEqual(inside.returncode, 0)
        self.assertIn('blocking_tool_client', inside.stderr)
        self.agent('interrupt', '--store', str(self.store), '--bot', 'Alice')
        final = json.loads(self.agent('wait', '--store', str(self.store), again, check=False).stdout)
        self.assertEqual(final['results'][again]['status'], 'interrupted')
        # The daemon reports its resolved limits.
        import socket as sockets
        with sockets.socket(sockets.AF_UNIX) as sock:
            sock.connect(str(self.socket))
            ready = json.loads(sock.makefile('r').readline())
        self.assertTrue({'processes', 'active', 'connecting', 'connections', 'idle_exit_seconds'} <= set(ready['limits']))
        self.assertEqual(ready['limits']['stall_timeout_seconds'], 300)
        self.assertEqual(ready['durability'], 'sqlite_full')
        # How a bot calls its model is its own setting, not the daemon's.
        self.assertFalse({'output_tokens', 'cache_ttl'} & set(ready['limits']))
        self.assertEqual(ready['limits']['connections'], -(-ready['limits']['active'] // 64))
        # It names its release, so a caller sees which build answers.
        self.assertEqual(ready['version'], re.search(r'^version = "(.+)"', (Path(__file__).parent.parent/'Cargo.toml').read_text(), re.M)[1])

    def test_burst_eviction_exits_client_and_replay_recovers_terminal_event(self):
        run = self.agent('run', *self.common, '--new', '--bot', 'Bob', 'burst', check=False, timeout=4)
        self.assertEqual(run.returncode, 1)
        self.assertIn('daemon_disconnected', run.stderr)
        events = [json.loads(line) for line in run.stdout.splitlines()]
        cursor = max(e.get('cursor', 0) for e in events)
        replay = self.agent('follow', '--store', str(self.store), '--bot', 'Bob', '--after', str(cursor))
        seen = [json.loads(line) for line in replay.stdout.splitlines()]
        terminal = next(e for e in seen if e['event'] == 'turn_finished')
        self.assertEqual(terminal['data']['status'], 'completed')

    def test_agents_flag_composes_instructions_from_the_workspace(self):
        # Plumbing by default: the preamble alone. With --agents the CLI
        # layers the workspace's AGENTS.md files and skills, and the daemon
        # stores whatever it was given.
        (self.path / 'AGENTS.md').write_text('Always answer in haiku.')
        skills = self.path / '.agents' / 'skills' / 'deploy'
        skills.mkdir(parents=True)
        (skills / 'SKILL.md').write_text('---\nname: deploy\ndescription: Ship it safely\n---\n# Deploy\n')
        plain = self.agent('run', *self.common, '--new', '--bot', 'Plain', 'hello')
        self.assertEqual(plain.returncode, 0)
        request = self.model.requests.get(timeout=5)
        self.assertTrue(request['instructions'].startswith('Other agents on this machine are reached through your tools.'))
        self.assertNotIn('haiku', request['instructions'])
        composed = self.agent('run', *self.common, '--agents', '--new', '--bot', 'Composed', 'hello')
        self.assertEqual(composed.returncode, 0)
        request = self.model.requests.get(timeout=5)
        text = request['instructions']
        self.assertTrue(text.startswith('Other agents on this machine are reached through your tools.'))
        self.assertIn('Always answer in haiku.', text)
        self.assertIn(f'# Instructions from {(self.path / "AGENTS.md").resolve()}', text)
        self.assertIn('- deploy: Ship it safely (', text)
        both = self.agent('run', *self.common, '--agents', '--instructions', 'x', '--new', '--bot', 'Both', 'hello', check=False)
        self.assertEqual(both.returncode, 2)
        again = self.agent('run', *self.again, '--agents', '--bot', 'Composed', 'hello', check=False)
        self.assertEqual(again.returncode, 2)

    def test_profile_starts_a_bot_in_its_role_with_its_model_and_tools(self):
        roles = self.path / '.agents' / 'agents'
        roles.mkdir(parents=True)
        (roles / 'reviewer.md').write_text('---\nname: reviewer\ndescription: Reviews diffs\n'
                                           'model: openai/synthetic-model\ntools: [echo]\ncolor: red\n---\n'
                                           'You review changes and report bugs only.\n')
        # No --model and no --tools: both come from the role.
        started = self.agent('run', *self.again, '--profile', 'reviewer', '--new', '--bot', 'Rev', 'hello')
        self.assertEqual(started.returncode, 0)
        request = self.model.requests.get(timeout=5)
        text = request['instructions']
        self.assertTrue(text.startswith('Other agents on this machine are reached through your tools.'))
        self.assertIn('- reviewer: Reviews diffs (', text)
        self.assertTrue(text.endswith('# Role: reviewer\n\nYou review changes and report bugs only.'), text[-200:])
        self.assertEqual(request['model'], 'synthetic-model')
        self.assertEqual([t.get('name') for t in request['tools']], ['echo'])
        # It keeps the role it was made in, which inspect and ls show.
        store = ['--store', str(self.store)]
        self.assertEqual(json.loads(self.agent('inspect', *store, '--bot', 'Rev').stdout)['profile'], 'reviewer')
        # Instructions its client composed in a role of its own: the role
        # is kept, nothing read for it.
        self.agent('run', *self.common, '--instructions', 'Check it.', '--profile-name', 'checker', '--new',
                   '--bot', 'Check', 'hello')
        self.model.requests.get(timeout=5)
        self.assertEqual(json.loads(self.agent('inspect', *store, '--bot', 'Check').stdout)['profile'], 'checker')
        rows = {row['name']: row for row in json.loads(self.agent('ls', *store).stdout)}
        self.assertEqual((rows['Rev']['profile'], rows['Check']['profile']), ('reviewer', 'checker'))
        both_named = self.agent('run', *self.again, '--profile', 'reviewer', '--profile-name', 'x', '--new',
                                '--bot', 'X', 'hello', check=False)
        self.assertEqual(both_named.returncode, 2)
        missing = self.agent('run', *self.again, '--profile', 'nobody', '--new', '--bot', 'None', 'hello', check=False)
        self.assertEqual(missing.returncode, 1)
        self.assertIn('profile_not_found', missing.stderr)
        both = self.agent('run', *self.common, '--profile', 'reviewer', '--instructions', 'x', '--new', '--bot', 'B',
                          'hello', check=False)
        self.assertEqual(both.returncode, 2)
        again = self.agent('run', *self.again, '--profile', 'reviewer', '--bot', 'Rev', 'hello', check=False)
        self.assertEqual(again.returncode, 2)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_profile_starts_its_bot_in_its_sandbox_and_never_looser_than_its_maker(self):
        roles = self.path / '.agents' / 'agents'
        roles.mkdir(parents=True)
        (roles / 'reviewer.md').write_text('---\nsandbox: read-only\n---\nReview it.\n')
        (roles / 'loose.md').write_text('---\nsandbox: danger-full-access\n---\nDo anything.\n')
        self.agent('run', *self.common, '--new', '--bot', 'p.lead', '--sandbox', 'workspace-write', 'hello')
        self.agent('run', *self.common, '--profile', 'reviewer', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.rev', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        self.assertEqual(control.request('inspect', bot='p.rev')['result']['settings']['sandbox'], 'read-only')
        # Looser than its maker: refused, never given the maker's instead.
        loose = self.agent('run', *self.common, '--profile', 'loose', '--new', '--created-by', 'p.lead',
                           '--bot', 'p.loose', 'hello', check=False)
        self.assertNotEqual(loose.returncode, 0)
        self.assertIn('invalid_setting', loose.stderr)
        self.assertEqual(control.request('inspect', bot='p.loose')['error'], 'bot_not_found')
        # --sandbox stands over the profile's.
        self.agent('run', *self.common, '--profile', 'loose', '--sandbox', 'workspace-write', '--new',
                   '--created-by', 'p.lead', '--bot', 'p.asked', 'hello')
        self.assertEqual(control.request('inspect', bot='p.asked')['result']['settings']['sandbox'],
                         'workspace-write')

    def test_tools_name_which_of_its_makers_declared_tools_a_new_bot_gets(self):
        self.agent('run', *self.common, '--new', '--bot', 'p.first', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        declare = [{'name': 'ask', 'description': 'Ask.', 'parameters': {'type': 'object'}},
                   {'name': 'memory', 'description': 'Notes.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny', 'inherit': 2},
                   {'name': 'mine', 'description': 'Its own.', 'parameters': {'type': 'object'},
                    'inherit': False}]
        made = control.request('create', bot='p.lead', workspace=str(self.path), declare=declare,
                               model='openai/synthetic-model', tools=['echo', 'shell'])
        self.assertIn('result', made, made)
        declared = lambda bot: {tool['name']: tool.get('inherit', True)
                                for tool in control.request('inspect', bot=bot)['result'].get('declared') or []}
        # Without --tools: every one its maker passes on, a generation fewer.
        plain = self.common[:6]
        self.agent('run', *plain, '--new', '--created-by', 'p.lead', '--bot', 'p.every', '--detach', 'hi')
        self.assertEqual(declared('p.every'), {'ask': True, 'memory': 1})
        # --tools names them too: those named, and the daemon's it names.
        self.agent('run', *plain, '--tools', 'echo,memory', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.some', '--detach', 'hi')
        some = control.request('inspect', bot='p.some')['result']
        self.assertEqual((some['tools'], declared('p.some')), (['echo'], {'memory': 1}))
        # A gate asked for holds the ones chosen too, as its own.
        self.agent('run', *plain, '--tools', 'echo,memory', '--approval', 'manual', '--new',
                   '--created-by', 'p.lead', '--bot', 'p.gated', '--detach', 'hi')
        gated = control.request('inspect', bot='p.gated')['result']
        self.assertIn('memory', [tool for gate in gated['gates'] for tool in gate['tools']], gated['gates'])
        self.agent('run', *plain, '--tools', 'echo', '--new', '--created-by', 'p.lead', '--bot', 'p.none',
                   '--detach', 'hi')
        self.assertEqual(declared('p.none'), {})
        # One its maker keeps to itself is no tool it can name.
        kept = self.agent('run', *plain, '--tools', 'echo,mine', '--new', '--created-by', 'p.lead',
                          '--bot', 'p.mine', '--detach', 'hi', check=False)
        self.assertNotEqual(kept.returncode, 0)
        self.assertIn('unsupported_tool_set', kept.stderr + kept.stdout)

    def test_a_profile_takes_away_what_its_disallowed_tools_name(self):
        roles = self.path / '.agents' / 'agents'
        roles.mkdir(parents=True)
        (roles / 'lean.md').write_text('---\ndisallowedTools: [shell, memory]\n---\nLean.\n')
        self.agent('run', *self.common, '--new', '--bot', 'p.first', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        declare = [{'name': 'ask', 'description': 'Ask.', 'parameters': {'type': 'object'}},
                   {'name': 'memory', 'description': 'Notes.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny', 'inherit': 2}]
        made = control.request('create', bot='p.lead', workspace=str(self.path), declare=declare,
                               model='openai/synthetic-model', tools=['echo', 'shell'])
        self.assertIn('result', made, made)
        inspect = lambda bot: control.request('inspect', bot=bot)['result']
        declared = lambda bot: {tool['name']: tool.get('inherit', True) for tool in inspect(bot).get('declared') or []}
        plain = self.common[:6]
        # Without --tools: none the profile names, the daemon's or its maker's.
        self.agent('run', *plain, '--profile', 'lean', '--new', '--created-by', 'p.lead', '--bot', 'p.lean',
                   '--detach', 'hi')
        self.assertNotIn('shell', inspect('p.lean')['tools'])
        self.assertEqual(declared('p.lean'), {'ask': True})
        # With --tools: those named, less those it names.
        self.agent('run', *plain, '--profile', 'lean', '--tools', 'echo,shell,memory', '--new',
                   '--created-by', 'p.lead', '--bot', 'p.named', '--detach', 'hi')
        self.assertEqual((inspect('p.named')['tools'], declared('p.named')), (['echo'], {}))
        # Made by no agent: the daemon's tools alone, less those it names.
        self.agent('run', *self.common, '--profile', 'lean', '--new', '--bot', 'p.alone', '--detach', 'hi')
        self.assertEqual(inspect('p.alone')['tools'], ['echo'])

    def test_a_bot_made_by_one_that_follows_sets_takes_what_its_flags_say(self):
        """The findings the tool sets fix, on the CLI: --tools names exactly
        the tools a bot gets and keeps (B, C); without it a bot copies its
        maker and follows new tools (D); --without keeps every one of its
        maker's but those, with the daemon's tools it names (E)."""
        self.agent('run', *self.common, '--new', '--bot', 'p.first', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        tool = lambda name, text: {'name': name, 'description': text, 'parameters': {'type': 'object'},
                                   'answered_by': 'sonny'}
        declare_set = lambda name, tools, inherit=True: self.assertIn(
            'result', control.request('declare_set', set=name, tools=tools, inherit=inherit))
        declare_set('s.base', [tool('memory', 'Notes.')])
        declare_set('s.tasks', [tool('start_task', 'Start.')])
        declare_set('s.lead', [tool('new_project', 'New.')], inherit=False)
        # The lead also has a tool of its own it passes on.
        made = control.request('create', bot='p.lead', workspace=str(self.path), model='openai/synthetic-model',
                               tools=['echo', 'shell'], sets=['s.base', 's.tasks', 's.lead'],
                               declare=[{'name': 'notes', 'description': 'Its own.',
                                         'parameters': {'type': 'object'}}])
        self.assertIn('result', made, made)
        inspect = lambda bot: control.request('inspect', bot=bot)['result']
        names = lambda bot: sorted(tool['name'] for tool in inspect(bot).get('declared') or [])
        plain = self.common[:6]
        # B: exactly those named, the private one of its maker's not among them.
        self.agent('run', *plain, '--tools', 'echo,memory', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.b', '--detach', 'hi')
        self.assertEqual((inspect('p.b')['tools'], names('p.b')), (['echo'], ['memory']))
        # Kept when the sets are declared again, memory's text following them.
        declare_set('s.base', [tool('memory', 'Notes, newer.'), tool('later', 'Later.')])
        b = inspect('p.b')
        self.assertEqual([t['description'] for t in b['declared']], ['Notes, newer.'])
        # C: naming none of its maker's gives none; a name that is no tool fails.
        self.agent('run', *plain, '--tools', 'echo,shell', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.c', '--detach', 'hi')
        self.assertEqual((inspect('p.c')['tools'], names('p.c')), (['echo', 'shell'], []))
        typo = self.agent('run', *plain, '--tools', 'echo,shlel', '--new', '--created-by', 'p.lead',
                          '--bot', 'p.typo', '--detach', 'hi', check=False)
        self.assertNotEqual(typo.returncode, 0)
        self.assertEqual(control.request('inspect', bot='p.typo')['error'], 'bot_not_found')
        # D: no --tools copies its maker, but the set it keeps, and follows
        # what its sets gain.
        self.agent('run', *plain, '--new', '--created-by', 'p.lead', '--bot', 'p.d', '--detach', 'hi')
        self.assertEqual(inspect('p.d')['sets'], ['s.base', 's.tasks'])
        self.assertEqual(names('p.d'), ['later', 'memory', 'notes', 'start_task'])
        declare_set('s.tasks', [tool('start_task', 'Start.'), tool('remove_task', 'Remove.')])
        self.assertIn('remove_task', names('p.d'))
        # E: --without, with the daemon's tools --tools names: every one of
        # its maker's but those, and the tools named; a gain reaches it.
        self.agent('run', *plain, '--tools', 'echo,shell', '--without', '', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.e', '--detach', 'hi')
        self.assertEqual((inspect('p.e')['tools'], names('p.e')),
                         (['echo', 'shell'], ['later', 'memory', 'notes', 'remove_task', 'start_task']))
        self.agent('run', *plain, '--tools', 'echo', '--without', 'memory,notes', '--new',
                   '--created-by', 'p.lead', '--bot', 'p.e2', '--detach', 'hi')
        self.assertEqual(names('p.e2'), ['later', 'remove_task', 'start_task'])
        self.assertEqual(inspect('p.e2')['select'], {'remove': ['memory', 'notes']})
        # With --without, --tools names the daemon's tools only.
        named = self.agent('run', *plain, '--tools', 'echo,memory', '--without', '', '--new',
                           '--created-by', 'p.lead', '--bot', 'p.e3', '--detach', 'hi', check=False)
        self.assertNotEqual(named.returncode, 0)
        # Only a new bot goes without.
        again = self.agent('run', *self.again, '--without', 'memory', '--bot', 'p.e2', 'more', check=False)
        self.assertEqual(again.returncode, 2)
        # A gate it asks for reaches the sets its maker's gates name, even
        # with --approve naming tools: no list names a tool a set gains later.
        self.assertIn('result', control.request('configure', bot='p.lead', approve_sets=['s.tasks'],
                                                approver='auto'))
        self.agent('run', *plain, '--tools', 'echo', '--approval', 'manual', '--approve', 'echo', '--new',
                   '--created-by', 'p.lead', '--bot', 'p.f', '--detach', 'hi')
        gates = inspect('p.f')['gates']
        own = [gate for gate in gates if gate['tag'] == 'manual']
        self.assertEqual([(gate['tools'], gate.get('sets')) for gate in own], [(['echo'], ['s.tasks'])], gates)
        # So does one whose tools are none it gates now, its maker's gated
        # set empty for now: the tools that set gains wait for it too.
        made = control.request('create', bot='p.lead2', workspace=str(self.path), model='openai/synthetic-model',
                               tools=['echo'], sets=['s.later'], approve_sets=['s.later'], approver='auto')
        self.assertIn('result', made, made)
        self.agent('run', *plain, '--tools', 'echo', '--without', '', '--approval', 'manual', '--new',
                   '--created-by', 'p.lead2', '--bot', 'p.g', '--detach', 'hi')
        gates = inspect('p.g')['gates']
        own = [gate for gate in gates if gate['tag'] == 'manual']
        self.assertEqual([(gate['tools'], gate.get('sets')) for gate in own], [([], ['s.later'])], gates)

    def test_tools_names_its_maker_s_own_tool_where_a_set_it_keeps_has_one_so_named(self):
        """--tools names what its maker passes on as the daemon says: an
        own tool that takes the place of a set's it keeps passes on."""
        self.agent('run', *self.common, '--new', '--bot', 'p.first', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        tool = {'name': 'new_project', 'description': 'New.', 'parameters': {'type': 'object'}}
        self.assertIn('result', control.request('declare_set', set='s.lead', tools=[tool], inherit=False))
        made = control.request('create', bot='p.lead', workspace=str(self.path), model='openai/synthetic-model',
                               tools=['echo'], sets=['s.lead'], declare=[{**tool, 'description': 'Its own.'}])
        self.assertIn('result', made, made)
        self.assertEqual(control.request('inspect', bot='p.lead')['result']['passes'], ['new_project'])
        self.agent('run', *self.common[:6], '--tools', 'echo,new_project', '--new', '--created-by', 'p.lead',
                   '--bot', 'p.own', '--detach', 'hi')
        own = control.request('inspect', bot='p.own')['result']
        self.assertEqual((own['tools'], [t['description'] for t in own['declared']]), (['echo'], ['Its own.']))

    def test_a_client_makes_a_bot_for_another_while_the_prompt_stays_its_own(self):
        # As Sonny's /new starts a task for the lead in its window: the task
        # is the lead's, by its id, and what it was told has no bot author.
        self.agent('run', *self.common, '--new', '--bot', 'p.lead', 'hello')
        self.agent('run', *self.common, '--new', '--created-by', 'p.lead', '--bot', 'p.fix', 'fix it')
        by_name = {b['name']: b for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)}
        self.assertEqual(by_name['p.fix']['created_by'], 'p.lead')
        self.assertEqual(by_name['p.fix']['created_by_id'], by_name['p.lead']['bot_id'])
        events = [json.loads(line) for line in
                  self.agent('follow', '--store', str(self.store), '--bot', 'p.fix').stdout.splitlines()]
        accepted = next(e for e in events if e['event'] == 'accepted')
        self.assertIsNone(accepted['data'].get('from'))
        self.assertEqual(json.loads(self.agent('ls', '--store', str(self.store), '--created-by', 'p.lead').stdout)
                         [0]['name'], 'p.fix')
        # Only a new bot is made by someone.
        again = self.agent('run', *self.again, '--created-by', 'p.lead', '--bot', 'p.fix', 'more', check=False)
        self.assertEqual(again.returncode, 2)
        self.assertIn('--created-by', again.stderr)
        # An unknown maker is an error, and nothing is made.
        nobody = self.agent('run', *self.common, '--new', '--created-by', 'p.gone', '--bot', 'p.x', 'hi', check=False)
        self.assertNotEqual(nobody.returncode, 0)
        self.assertNotIn('p.x', [b['name'] for b in json.loads(self.agent('ls', '--store', str(self.store)).stdout)])

    def test_delegation_through_the_same_daemon_and_follow_replay(self):
        # The daemon exports AGENT_BIN and AGENT_STORE to shell children, so a bot
        # can delegate without knowing where the binary or store lives.
        # Alice's own shell sees who created her (AGENT_PARENT), her own
        # name (AGENT_BOT), and her turn (AGENT_TURN); her record names Bob
        # as her creator, and her prompt names Bob's turn as its author.
        nested = ('"$AGENT_BIN" run --detach --no-spawn --new --bot Alice -- '
                  '\'shell:printf "$AGENT_PARENT/$AGENT_PARENT_ID/$AGENT_BOT/$AGENT_TURN" > lineage\'')

        bob = self.agent('run', *self.common, '--new', '--bot', 'Bob', '--pretty', f'shell:{nested}')
        # Bob's shell tool ran the client, which created Alice on the same daemon.
        self.assertIn('echo:', bob.stdout)
        self.assertIn('turn', bob.stdout)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            state = json.loads(self.agent('ls', '--store', str(self.store)).stdout)
            if all(b['status'] == 'completed' for b in state):
                break
            time.sleep(.02)
        listing = json.loads(self.agent('ls', '--store', str(self.store)).stdout)
        self.assertEqual({b['name'] for b in listing}, {'Alice', 'Bob'})
        self.assertTrue(all(b['status'] == 'completed' for b in listing))
        self.assertEqual({b['name']: b['created_by'] for b in listing}, {'Alice': 'Bob', 'Bob': None})
        by_name = {b['name']: b for b in listing}
        self.assertEqual(by_name['Alice']['created_by_id'], by_name['Bob']['bot_id'])
        replay = self.agent('follow', '--store', str(self.store), '--bot', 'Alice')
        events = [json.loads(line) for line in replay.stdout.splitlines()]
        self.assertEqual([e['event'] for e in events][:2], ['created', 'accepted'])
        self.assertEqual((self.path / 'lineage').read_text(),
                         f"Bob/{by_name['Bob']['bot_id']}/Alice/{events[1]['turn']}")
        bob_turn = json.loads(self.agent('turns', '--store', str(self.store), '--bot', 'Bob').stdout)
        self.assertEqual(events[1]['data']['from'], {'bot': 'Bob', 'turn': bob_turn[0]['turn'],
                                                     'bot_id': by_name['Bob']['bot_id']})
        self.assertEqual(events[-1]['event'], 'follow_live')
        self.assertTrue(all(e['cursor'] < f['cursor'] for e, f in zip(events[:-2], events[1:-1])))
        # A pattern follows whichever bots match, from the store-wide
        # cursor, and stays live.
        pattern = subprocess.Popen([*self.base, 'follow', '--store', str(self.store), '--bot', 'A*'],
                                   env=clean_env(), stdout=subprocess.PIPE, text=True)
        matched = []
        while not matched or matched[-1]['event'] != 'follow_live':
            matched.append(json.loads(pattern.stdout.readline()))
        pattern.kill()
        pattern.wait(timeout=5)
        pattern.stdout.close()
        self.assertEqual({e['bot'] for e in matched[:-1]}, {'Alice'})
        self.assertIn('created', [e['event'] for e in matched])
        # A follower attached while a turn runs replays, then sees live deltas and the end.
        live = subprocess.Popen([*self.base, 'run', '--store', str(self.store), '--bot', 'Alice', 'wait'],
                                env=clean_env(), stdout=subprocess.PIPE, text=True)
        # Earlier delegation requests are still queued. Wait for this specific
        # turn before attaching, so the assertion actually exercises live follow.
        while True:
            request = self.model.requests.get(timeout=5)
            if (request['input'][-1].get('content') or [{}])[0] == {'type': 'input_text', 'text': 'wait'}:
                break
        follower = subprocess.Popen([*self.base, 'follow', '--store', str(self.store), '--bot', 'Alice',
                                     '--after', str(events[-3]['cursor'])], env=clean_env(),
                                    stdout=subprocess.PIPE, text=True)
        out, _ = follower.communicate(timeout=15)
        self.assertEqual(live.wait(timeout=15), 0)
        seen = [json.loads(line) for line in out.splitlines()]
        kinds = [e['event'] for e in seen]
        self.assertEqual(kinds[0], 'turn_finished')  # replayed tail from the requested cursor
        self.assertIn('follow_live', kinds)
        self.assertIn('text_delta', kinds[kinds.index('follow_live'):])
        self.assertEqual(kinds[-1], 'turn_finished')
        self.assertEqual(seen[-1]['turn'], json.loads(live.stdout.read().splitlines()[-1])['turn'])
        live.stdout.close()
        # The stored parent identity remains pinned even after the name is reused.
        control = Connection(self.socket)
        self.addCleanup(control.close)
        self.assertIn('result', control.request('delete', bot='Bob'))
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'replacement')
        replacement = control.request('inspect', bot='Bob')['result']
        self.assertNotEqual(replacement['bot_id'], by_name['Bob']['bot_id'])
        route = ('"$AGENT_BIN" run --detach --bot "$AGENT_PARENT" '
                 '--bot-id "$AGENT_PARENT_ID" -- should-not-deliver > route.out 2> route.err; '
                 'printf "%s" "$?" > route.status')
        self.agent('run', *self.again, '--bot', 'Alice', f'shell:{route}')
        self.assertEqual((self.path / 'route.status').read_text(), '1')
        self.assertIn('bot_not_found', (self.path / 'route.err').read_text())
        self.assertEqual(control.request('inspect', bot='Bob')['result']['head'], replacement['head'])

    def test_a_bot_s_variables_reach_its_shell_and_the_bots_it_makes(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        configured = control.request('configure', bot='Bob', settings={'env': {'SONNY_STATE': '/state/Bob'}})
        self.assertEqual(configured['result']['changed'], ['env'])
        # Its own shell sees it, and so does a bot its shell makes, which
        # takes its creator's whatever it asks for.
        nested = ('"$AGENT_BIN" run --detach --no-spawn --new --bot Alice -- '
                  '\'shell:printf "%s" "$SONNY_STATE" > alice-state\'')
        ran = self.agent('run', *self.again, '--bot', 'Bob', '--pretty',
                         f'shell:printf "%s" "$SONNY_STATE" > bob-state; {nested}')
        deadline = time.monotonic() + 5
        while not (self.path / 'alice-state').exists() and time.monotonic() < deadline:
            time.sleep(.02)
        self.assertEqual((self.path / 'bob-state').read_text(), '/state/Bob')
        self.assertTrue((self.path / 'alice-state').exists(), ran.stdout)
        self.assertEqual((self.path / 'alice-state').read_text(), '/state/Bob')
        alice = control.request('inspect', bot='Alice')['result']
        self.assertEqual(alice['settings']['env'], {'SONNY_STATE': '/state/Bob'})
        # The daemon's own names stay its own.
        refused = control.request('configure', bot='Bob', settings={'env': {'AGENT_BOT': 'x'}})
        self.assertEqual(refused['error'], 'invalid_setting')

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_command_run_as_a_bot_has_its_sandbox_socket_and_variables(self):
        self.agent('run', *self.common, '--new', '--bot', 'Reader', '--sandbox', 'read-only', 'hello')
        self.agent('run', *self.common, '--new', '--bot', 'Free', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        control.request('configure', bot='Reader', settings={'env': {'SONNY_STATE': '/state/Reader'}})
        reader = control.request('inspect', bot='Reader')['result']
        store = ['--store', str(self.store)]
        check = ('printf "%s %s %s\n" "$SONNY_STATE" "$AGENT_BOT" "$AGENT_BOT_ID"; '
                 '"$AGENT_BIN" ls > /dev/null && echo reached; '
                 'touch written 2> /dev/null || echo confined; '
                 '"$AGENT_BIN" sandbox --bot Reader -- true 2> /dev/null; echo "nested $?"; exit 3')
        ran = self.agent('sandbox', *store, '--bot', 'Reader', '--bot-id', str(reader['bot_id']),
                         '--', '/bin/sh', '-c', check, check=False)
        # The command's own status, and what it saw: the bot's variables,
        # the daemon through the bot's own socket, which lends nothing.
        self.assertEqual(ran.returncode, 3, ran.stderr)
        self.assertEqual(ran.stdout.split('\n')[:4],
                         [f'/state/Reader Reader {reader["bot_id"]}', 'reached', 'confined', 'nested 125'])
        self.assertFalse((self.path / 'written').exists())
        # A bot whose commands run unconfined runs this one so too.
        self.agent('sandbox', *store, '--bot', 'Free', '--', '/bin/sh', '-c', 'touch written')
        self.assertTrue((self.path / 'written').exists())
        # Another identity, or a bot that is not there, runs nothing.
        for flags in (('--bot', 'Reader', '--bot-id', str(reader['bot_id'] + 100)), ('--bot', 'Nobody')):
            refused = self.agent('sandbox', *store, *flags, '--', 'touch', 'refused', check=False)
            self.assertEqual((refused.returncode, json.loads(refused.stderr)['error']),
                             (125, 'bot_not_found'))
        self.assertFalse((self.path / 'refused').exists())

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_command_run_as_a_bot_keeps_what_the_daemon_keeps_from_its_commands(self):
        kept = self.path / 'kept'
        kept.mkdir()
        daemon = SocketClient(self.binary, self.store, self.url, 'shell',
                              extra=['--protect-path', str(kept), '--shell-exclude', 'SECRET_*'],
                              env={**clean_env(), 'SECRET_TOKEN': 'daemon'})
        self.addCleanup(daemon.close)
        daemon.request('create', bot='Writer', workspace=str(self.path), settings={'sandbox': 'workspace-write'})
        check = ('touch wrote; touch kept/x 2> /dev/null || echo kept; '
                 'printf "[%s][%s]\n" "$SECRET_TOKEN" "$CALLER_ONLY"')
        ran = subprocess.run([str(self.binary), 'sandbox', '--store', str(self.store), '--socket', str(daemon.socket_path),
                              '--bot', 'Writer', '--', '/bin/sh', '-c', check],
                             env={**clean_env(), 'SECRET_TOKEN': 'caller', 'CALLER_ONLY': 'caller'},
                             capture_output=True, text=True, timeout=30, cwd=self.path)
        self.assertEqual(ran.returncode, 0, ran.stderr)
        # It writes its folder but not what the daemon protects, and has the
        # environment the bot's commands have: none of the daemon's withheld
        # variables, nor the caller's.
        self.assertEqual(ran.stdout.split('\n')[:2], ['kept', '[][]'])
        self.assertTrue((self.path / 'wrote').exists())
        self.assertFalse((kept / 'x').exists())

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_lent_sandbox_s_placeholders_stay_while_any_command_mounts_them(self):
        daemon = SocketClient(self.binary, self.store, self.url, 'shell', extra=['--protect', '.codex'], env=clean_env())
        self.addCleanup(daemon.close)
        daemon.request('create', bot='Writer', workspace=str(self.path), settings={'sandbox': 'workspace-write'})
        sandbox = [str(self.binary), 'sandbox', '--store', str(self.store), '--socket', str(daemon.socket_path),
                   '--bot', 'Writer', '--']
        # A missing .codex is held as an empty placeholder while any command
        # mounts it: the first to start ending first must not remove it from
        # under a later one still running, which could then write there.
        def started(name):
            deadline = time.monotonic() + 15
            while not (self.path / name).exists():
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)
        first = subprocess.Popen([*sandbox, '/bin/sh', '-c',
                                  'touch first; while [ ! -e go ]; do sleep 0.05; done'],
                                 env=clean_env(), cwd=self.path)
        self.addCleanup(first.kill)
        started('first')
        later = subprocess.Popen([*sandbox, '/bin/sh', '-c',
                                  'touch later; while [ ! -e done ]; do sleep 0.05; done; '
                                  'mkdir -p .codex 2> /dev/null; touch .codex/x 2> /dev/null || echo kept'],
                                 env=clean_env(), cwd=self.path, stdout=subprocess.PIPE, text=True)
        self.addCleanup(later.kill)
        started('later')
        (self.path / 'go').touch()
        self.assertEqual(first.wait(timeout=30), 0)
        (self.path / 'done').touch()
        out, _ = later.communicate(timeout=30)
        self.assertEqual(later.returncode, 0)
        self.assertEqual(out.strip(), 'kept')
        self.assertFalse((self.path / '.codex' / 'x').exists())

    def test_creator_identity_is_required_and_survives_daemon_restart(self):
        self.agent('run', *self.common, '--new', '--bot', 'Creator',
                   'shell:printf "%s" "$AGENT_BOT_ID" > own-id')
        creator = json.loads(self.agent('ls', '--store', str(self.store)).stdout)[0]
        self.assertEqual((self.path / 'own-id').read_text(), str(creator['bot_id']))
        # A surviving shell retains this environment even across daemon replacement.
        shell_env = dict(clean_env(), AGENT_BOT='Creator', AGENT_BOT_ID=str(creator['bot_id']))
        self.shutdown()
        self.agent('run', *self.again, '--bot', 'Creator', 'after restart')
        control = Connection(self.socket)
        self.addCleanup(control.close)
        self.assertIn('result', control.request('delete', bot='Creator'))
        self.agent('run', *self.common, '--new', '--bot', 'Creator', 'replacement')
        replacement = control.request('inspect', bot='Creator')['result']
        # A shell also names its turn, which must be the bot's own.
        shell_env['AGENT_TURN'] = str(control.request('turns', bot='Creator')['result']['turns'][-1]['turn'])
        for operation in ('create', 'fork'):
            args = (['run', *self.common, '--new', '--bot', 'Child', 'hello']
                    if operation == 'create' else
                    ['fork', '--store', str(self.store), '--source', 'Creator', '--bot', 'Child'])
            for identity in (str(creator['bot_id']), None, str(replacement['bot_id'])):
                env = dict(shell_env)
                if identity is None:
                    env.pop('AGENT_BOT_ID')
                else:
                    env['AGENT_BOT_ID'] = identity
                result = subprocess.run([*self.base, *args], env=env, cwd=self.path,
                                        capture_output=True, text=True, timeout=15)
                if identity == str(replacement['bot_id']):
                    self.assertEqual(result.returncode, 0, result.stderr)
                    child = control.request('inspect', bot='Child')['result']
                    self.assertEqual(child['created_by_id'], replacement['bot_id'])
                    self.assertIn('result', control.request('delete', bot='Child'))
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertNotIn('result', control.request('inspect', bot='Child'))
        self.assertEqual(control.request('inspect', bot='Creator')['result']['head'], replacement['head'])

    def test_a_bot_s_shell_makes_bots_no_deeper_than_the_daemon_lets_lines_go(self):
        # The CLI starts the daemon with [daemon] depth, 2 unless set.
        self.agent('run', *self.common, '--new', '--bot', 'Lead', 'hello')
        control = Connection(self.socket)
        self.addCleanup(control.close)

        def made_by(maker, name):
            record = control.request('inspect', bot=maker)['result']
            turn = control.request('turns', bot=maker)['result']['turns'][-1]['turn']
            env = dict(clean_env(), AGENT_BOT=maker, AGENT_BOT_ID=str(record['bot_id']),
                       AGENT_TURN=str(turn))
            return subprocess.run([*self.base, 'run', *self.common, '--new', '--bot', name, 'hello'],
                                  env=env, cwd=self.path, capture_output=True, text=True, timeout=15)

        for maker, name, depth in (('Lead', 'Task', 1), ('Task', 'Helper', 2)):
            made = made_by(maker, name)
            self.assertEqual(made.returncode, 0, made.stderr)
            self.assertEqual(control.request('inspect', bot=name)['result']['depth'], depth)
        refused = made_by('Helper', 'Deeper')
        self.assertNotEqual(refused.returncode, 0)
        error = json.loads(refused.stderr.strip().splitlines()[-1])
        self.assertEqual((error['error'], error['depth'], error['max_depth']), ('depth_limit', 3, 2), error)
        self.assertEqual(control.request('inspect', bot='Deeper')['error'], 'bot_not_found')

    def test_the_audit_trail_keeps_each_call_and_only_the_person_trims_it(self):
        self.agent('run', *self.common[:-1], 'echo,shell,history', '--new', '--bot', 'Bob', 'shell:echo hi')
        store = ['--store', str(self.store)]
        audit = lambda *flags: json.loads(self.agent('audit', *store, *flags).stdout)
        rows = audit()
        self.assertEqual([(r['bot'], r['tool'], r['kind'], r['approved'], r['access'], r['outcome']) for r in rows],
                         [('Bob', 'shell', 'shell', 'nobody', 'unknown', 'completed')])
        self.assertEqual(audit('--kind', 'web'), [])
        self.assertEqual(audit('--bot', 'B*', '--since', '1h'), rows)
        # Who approved is a word of its own, read as written, by its index for the person's.
        self.assertEqual(audit('--approved', 'nobody'), rows)
        self.assertEqual(audit('--approved', 'person'), [])
        self.assertIn(' Bob ', self.agent('audit', *store, '--pretty').stdout)
        bad = self.agent('audit', *store, '--kind', 'disk', check=False)
        self.assertEqual(json.loads(bad.stderr)['error'], 'invalid_audit')
        # The agent reads it through its history tool, as the person does.
        read = self.agent('run', *self.again, '--bot', 'Bob', 'calls:[["history", {"audit": {"kind": "shell"}}]]')
        events = [json.loads(line) for line in read.stdout.splitlines()]
        node = next(e for e in events if e['event'] == 'tool_completed')['data']['node']
        control = Connection(self.socket)
        self.addCleanup(control.close)
        item = control.request('history_items', bot='Bob', nodes=[node])['result']['items'][0]['item']
        output = json.loads(item['output'])
        self.assertEqual([r['call_id'] for r in output['rows']], [rows[0]['call_id']])
        # Trimming is the person's: not from an agent's shell.
        refused = self.agent('sandbox', *store, '--bot', 'Bob', '--', '/bin/sh', '-c',
                             '"$AGENT_BIN" audit trim --before 100', check=False)
        self.assertIn('trim_in_tool_shell', refused.stderr)
        self.assertEqual(len(audit()), 2)
        for flags in ((), ('--before', '1', '--older-than', '1d'), ('--before', '1', '--kind', 'shell')):
            usage = self.agent('audit', *store, 'trim', *flags, check=False)
            self.assertEqual((usage.returncode, json.loads(usage.stderr)['error']), (2, 'usage'), flags)
        self.assertEqual(json.loads(self.agent('audit', *store, 'trim', '--older-than', '0s').stdout)['trimmed'], 2)
        self.assertEqual(audit(), [])

    def test_a_store_shrinks_by_hand_from_an_agent_s_shell_too(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'shell:seq 1 2000')
        store = ['--store', str(self.store)]
        # A week passes for Bob, so packing finds him due.
        import sqlite3
        conn = sqlite3.connect(self.store)
        conn.execute('UPDATE bots SET last_finished_ms=last_finished_ms-8*86400000')
        conn.commit()
        conn.close()
        plan = json.loads(self.agent('store', *store, 'shrink', '--dry-run').stdout)
        self.assertEqual(plan['due_bots'], 1)
        self.assertTrue(plan['room'])
        self.assertEqual(sum(need['bytes'] for need in plan['needs']), 2 * plan['used_bytes'])
        # An agent may run it from its own shell; it says first what it will do.
        shrunk = self.agent('sandbox', *store, '--bot', 'Bob', '--', '/bin/sh', '-c',
                            '"$AGENT_BIN" store shrink')
        self.assertIn('agent: shrinking a ', shrunk.stderr)
        result = json.loads(shrunk.stdout)
        self.assertEqual(result['packed_bots'], 1)
        self.assertGreater(result['packed_items'], 0)
        # A new store's pages may all still be in its WAL, which the shrink empties.
        self.assertLessEqual(result['bytes_after'] + result['wal_bytes_after'],
                             result['bytes_before'] + result['wal_bytes_before'])
        self.assertEqual(json.loads(self.agent('store', *store, 'shrink', '--dry-run').stdout)['due_bots'], 0)
        for args in (('store',), ('store', 'pack'), ('store', 'shrink', 'now')):
            usage = self.agent(*args, *store, check=False)
            self.assertEqual((usage.returncode, json.loads(usage.stderr)['error']), (2, 'usage'), args)

    def test_a_build_says_how_long_it_would_take_to_upgrade_a_store(self):
        self.agent('run', *self.common, '--new', '--bot', 'Bob', 'hi')
        store = ['--store', str(self.store)]
        self.agent('shutdown', *store)
        asked = lambda: json.loads(self.agent('store', *store, 'upgrade', '--dry-run').stdout)
        current = asked()
        self.assertEqual((current['from'], current['estimate_ms']), (current['to'], 0))
        import sqlite3
        conn = sqlite3.connect(self.store)
        conn.execute('DROP INDEX events_kind_bot_cursor')
        conn.execute(f"PRAGMA user_version={current['to'] - 1}")
        conn.commit()
        conn.close()
        self.assertEqual(asked()['from'], current['to'] - 1)
        self.assertFalse(self.socket.exists(), 'it asks no daemon and starts none')
        # The upgrade itself is the daemon's, as it starts.
        usage = self.agent('store', *store, 'upgrade', check=False)
        self.assertEqual((usage.returncode, json.loads(usage.stderr)['error']), (2, 'usage'))

    def test_large_shell_output_is_previewed_and_retained_as_an_artifact(self):
        run = self.agent('run', *self.common, '--new', '--bot', 'Bob',
                         'shell:head -c 1048576 /dev/zero | tr "\\0" y')
        events = [json.loads(line) for line in run.stdout.splitlines()]
        completed = next(e for e in events if e['event'] == 'tool_completed')
        self.assertEqual(completed['data']['artifacts'], ['stdout'])
        import socket as sockets
        with sockets.socket(sockets.AF_UNIX) as sock:
            sock.connect(str(self.socket))
            reader = sock.makefile('r')
            self.assertEqual(json.loads(reader.readline())['event'], 'ready')
            offset, parts = 0, []
            while True:
                sock.sendall((json.dumps({'id': 3, 'op': 'artifact', 'bot': 'Bob', 'turn': completed['turn'],
                                         'call_id': completed['data']['call_id'], 'stream': 'stdout',
                                         'offset': offset, 'limit': 65536}) + '\n').encode())
                page = json.loads(reader.readline())['result']
                parts.append(page['text'])
                offset = page['next_offset']
                if page['done']:
                    break
            self.assertEqual(''.join(parts), 'y' * 1048576)
            sock.sendall((json.dumps({'id': 2, 'op': 'history_items', 'bot': 'Bob',
                                      'nodes': [completed['data']['node']]}) + '\n').encode())
            preview = json.loads(json.loads(reader.readline())['result']['items'][0]['item']['output'])
            self.assertIn('bytes omitted', preview['stdout'])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class CliTests(ModelFixture):
    @staticmethod
    def stop_process(process):
        if process.poll() is None:
            process.kill()
        process.wait(timeout=3)
        for pipe in (process.stdin, process.stdout, process.stderr):
            if pipe is not None:
                pipe.close()

    def test_client_disk_policy_is_not_required_by_agent_tool(self):
        home = self.path / '.agent'
        home.mkdir(exist_ok=True)
        for invalid in ('[sonny.disk]\ncritical_bytes=10\nresume_bytes=1', '[sonny]\ndisk=false'):
            (home / 'config.toml').write_text(invalid)
            # The one-call CLI reads the shared settings but refuses background
            # commands before needing any host sandbox or starting a process.
            # Sonny runs it with its own table named, so the agent leaves that alone.
            ran = subprocess.run([str(self.binary), 'tool', 'shell',
                                  json.dumps({'command': 'true', 'background': True})],
                                 env={**clean_env(), 'HOME': str(self.path), 'AGENT_CLIENT_TABLE': 'sonny'},
                                 cwd=self.path,
                                 capture_output=True, text=True, timeout=10)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            self.assertEqual(json.loads(json.loads(ran.stdout)['output'])['error'], 'tool_refused')
            self.assertFalse((home / 'run/volumes.json').exists())

    def test_cli_follow_keeps_the_terminal_event_when_a_turn_finishes_during_attach(self):
        for status, expected_code in [('completed', 0), ('failed', 1)]:
            with self.subTest(status=status), tempfile.TemporaryDirectory(dir='/tmp') as directory:
                path = Path(directory)/'daemon.sock'
                errors = []
                terminal = dict(cursor=3, bot='Bob', turn=8, event='turn_finished', data=dict(status=status))
                replay = [dict(cursor=1, bot='Bob', turn=7, event='turn_finished', data=dict(status='completed')),
                          dict(cursor=2, bot='Bob', turn=8, event='accepted', data=dict(request_id='current'))]
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(path))
                    listener.listen(1)
                    listener.settimeout(3)
                    def serve():
                        try:
                            with listener.accept()[0] as peer:
                                peer.settimeout(3)
                                with peer.makefile('rb') as reader:
                                    def send(*events):
                                        peer.sendall(b''.join((json.dumps(event)+'\n').encode() for event in events))
                                    send(dict(event='ready', protocol=PROTOCOL))
                                    request = json.loads(reader.readline())
                                    if request['op'] == 'inspect':
                                        # Snapshot while active, then finish before subscription.
                                        send(dict(id=request['id'], result=dict(name='Bob', running_turn=8, status='running')))
                                        request = json.loads(reader.readline())
                                        self.assertEqual(request['op'], 'follow')
                                        send(dict(id=request['id'], result=dict(following='Bob', after=0)),
                                             *replay, terminal, dict(event='follow_live', bot='Bob', cursor=3))
                                    else:
                                        # Previous ordering: completion arrives during the idle RPC.
                                        self.assertEqual(request['op'], 'follow')
                                        send(dict(id=request['id'], result=dict(following='Bob', after=0)),
                                             *replay, dict(event='follow_live', bot='Bob', cursor=2))
                                        request = json.loads(reader.readline())
                                        self.assertEqual(request['op'], 'inspect')
                                        send(terminal, dict(id=request['id'], result=dict(name='Bob', running_turn=None, status=status)))
                        except Exception as error:
                            errors.append(error)
                    worker = threading.Thread(target=serve)
                    worker.start()
                    try:
                        result = subprocess.run([str(self.binary), 'follow', '--bot', 'Bob', '--store', str(Path(directory)/'state.db'),
                                                 '--socket', str(path)], env=clean_env(), capture_output=True, text=True, timeout=5)
                    finally:
                        worker.join(timeout=4)
                    self.assertFalse(worker.is_alive())
                    self.assertEqual(errors, [])
                    events = [json.loads(line) for line in result.stdout.splitlines()]
                    self.assertEqual([event for event in events if 'cursor' in event and event['event'] != 'follow_live'],
                                     [*replay, terminal])
                    self.assertEqual(result.returncode, expected_code, result.stderr)

    def test_cli_run_follows_live_before_it_submits_so_a_fast_answer_prints_whole(self):
        # Text deltas reach live followers only (#613). A turn that streams
        # before the submit is answered still prints, whole and once, and
        # what the bot did before the submission does not.
        earlier = [dict(cursor=4, bot='Bob', turn=7, event='turn_finished', data=dict(status='completed')),
                   dict(event='text_delta', bot='Bob', turn=7, durable=False, item=3, text='old')]
        fast = [dict(cursor=5, bot='Bob', turn=8, event='accepted', data=dict(request_id='r')),
                dict(event='text_delta', bot='Bob', turn=8, durable=False, item=1, text='hel'),
                dict(event='text_delta', bot='Bob', turn=8, durable=False, item=1, text='lo'),
                dict(cursor=6, bot='Bob', turn=8, event='message', data=dict(item=1)),
                dict(cursor=7, bot='Bob', turn=8, event='turn_finished', data=dict(status='completed'))]
        live = dict(event='follow_live', bot='Bob', cursor=3)
        for pretty in (False, True):
            with self.subTest(pretty=pretty), tempfile.TemporaryDirectory(dir='/tmp') as directory:
                path = Path(directory)/'daemon.sock'
                errors, ops = [], []
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(path))
                    listener.listen(4)
                    listener.settimeout(3)
                    def serve():
                        try:
                            while 'submit' not in ops:
                                with listener.accept()[0] as peer:
                                    peer.settimeout(3)
                                    with peer.makefile('rb') as reader:
                                        def send(*events):
                                            peer.sendall(b''.join((json.dumps(event)+'\n').encode() for event in events))
                                        send(dict(event='ready', protocol=PROTOCOL))
                                        for line in reader:
                                            request = json.loads(line)
                                            ops.append(request['op'])
                                            if request['op'] == 'inspect':
                                                self.assertEqual(request.get('bot_id'), 42 if pretty else None)
                                                send(dict(id=request['id'], result=dict(name='Bob', bot_id=42, gates=[])))
                                            elif request['op'] == 'follow':
                                                self.assertIn('since_ms', request)
                                                send(dict(id=request['id'], result=dict(following='Bob', after=3)), live)
                                            elif request['op'] == 'submit':
                                                self.assertEqual(request.get('bot_id'), 42)
                                                # The turn ran and ended before its submit's reply.
                                                send(*earlier, *fast,
                                                     dict(id=request['id'], result=dict(message=8, turn=8, cursor=5, status='accepted')))
                                            else:
                                                send(dict(id=request['id'], result={}))
                        except Exception as error:
                            errors.append(error)
                    worker = threading.Thread(target=serve)
                    worker.start()
                    try:
                        result = subprocess.run([str(self.binary), 'run', *(['--pretty', '--bot-id', '42'] if pretty else []),
                                                 '--bot', 'Bob', '--store', str(Path(directory)/'state.db'),
                                                 '--socket', str(path), '--no-spawn', 'hi'],
                                                env=clean_env(), capture_output=True, text=True, timeout=5)
                    finally:
                        worker.join(timeout=4)
                    self.assertFalse(worker.is_alive())
                    self.assertEqual(errors, [])
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertLess(ops.index('follow'), ops.index('submit'))
                    if pretty:
                        self.assertEqual(result.stdout.strip(), 'hello')
                    else:
                        self.assertEqual([json.loads(line) for line in result.stdout.splitlines()], fast)

    def test_concurrent_cli_startup_waits_for_store_recovery(self):
        # Recreate a crash with the maximum admitted number of unfinished
        # turns. They hold no prompt, so none could go on: a limit of one
        # restart ends each as a turn an older daemon left running would be.
        with tempfile.TemporaryDirectory(dir='/tmp') as directory:
            path = Path(directory)/'state.db'
            bootstrap = Client(self.binary, path, self.url)
            bootstrap.close()
            with sqlite3.connect(path) as db:
                for n in range(1, 1025):
                    db.execute("INSERT INTO bots(name,id,head,workspace,status,running_turn,provider,family,model,reasoning)"
                               " VALUES (?,?,NULL,?,'running',?,'openai','responses','synthetic-model',NULL)",
                               (f'old-{n}', n, directory, n))
                    # Instructions are kept once, in `texts`, named by a small id.
                    db.execute("INSERT OR IGNORE INTO texts(id,digest,text) VALUES (1,?,'')", (EMPTY_DIGEST,))
                    db.execute("INSERT INTO bot_instructions(id,instructions) VALUES (?,1)", (n,))
                    db.execute("INSERT INTO messages(id,bot,request_id,delivery,status,turn,text,workspace,model)"
                               " VALUES (?,?,'old','reject','taken',?,'check',?,'openai/synthetic-model')",
                               (n, f'old-{n}', n, directory))
                    db.execute("INSERT INTO turns(id,bot,status,workspace,model,started_ms)"
                               " VALUES (?,?,'running',?,'openai/synthetic-model',0)", (n, f'old-{n}', directory))
                db.execute("UPDATE message_sequence SET last_id=1024 WHERE singleton=1")
                db.execute("UPDATE bot_sequence SET last_id=1024 WHERE singleton=1")
            barrier = threading.Barrier(16)
            common = ['--store', str(path), '--provider', 'openai=responses,'+self.url,
                      '--model', 'openai/synthetic-model', '--tools', 'echo', '--workspace', directory,
                      '--restarts', '1']
            def run(n):
                barrier.wait(timeout=5)
                return subprocess.run([str(self.binary), 'run', '--detach', '--new', '--bot', f'new-{n}',
                                       *common, 'hello'], env=clean_env(), capture_output=True, text=True, timeout=12)
            try:
                with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                    results = list(pool.map(run, range(16)))
                self.assertEqual([r.stderr for r in results if r.returncode], [])
                with sqlite3.connect(path) as db:
                    self.assertEqual(db.execute("SELECT count(*) FROM turns WHERE status='interrupted'").fetchone()[0], 1024)
                    self.assertEqual(db.execute("SELECT count(*) FROM turns WHERE bot LIKE 'new-%'").fetchone()[0], 16)
            finally:
                subprocess.run([str(self.binary), 'shutdown', '--store', str(path)], env=clean_env(),
                               capture_output=True, timeout=3)

    def test_invalid_daemon_configuration_fails_without_waiting_for_a_winner(self):
        start = time.monotonic()
        result = subprocess.run([str(self.binary), 'run', '--detach', '--new', '--bot', 'bad',
                                 '--store', str(self.path/'bad.db'), '--provider', 'fixture=responses,not-a-url',
                                 '--model', 'fixture/model', 'hello'], env=clean_env(),
                                capture_output=True, text=True, timeout=8)
        self.assertNotEqual(result.returncode, 0)
        # The daemon's own refusal, not a wrapper around its text; it names
        # the provider and what is wrong, never the URL, which may hold a secret.
        self.assertEqual(json.loads(result.stderr), {'error': 'invalid_provider_url',
                                                     'detail': 'fixture: the base URL does not parse'})
        # It did not wait out the start deadline for a daemon that never came.
        self.assertLess(time.monotonic()-start, 8)

    def test_concurrent_failed_starts_each_report_their_own_error(self):
        # Every start appends to the store's one log; each launcher reports
        # its own child's failure, never another's.
        store = str(self.path/'shared.db')
        specs = {'invalid_provider_url': 'fixture=responses,not-a-url',
                 'invalid_provider_spec': 'fixture=nonsense,http://127.0.0.1:9/v1'}

        def start(expected):
            result = subprocess.run([str(self.binary), 'run', '--detach', '--new', '--bot', 'bad', '--store', store,
                                     '--provider', specs[expected], '--model', 'fixture/model', 'hello'],
                                    env=clean_env(), capture_output=True, text=True, timeout=5)
            return expected, json.loads(result.stderr)['error']
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            outcomes = list(pool.map(start, list(specs) * 8))
        self.assertEqual([got for want, got in outcomes if got != want], [])

    def test_startup_ownership_conflict_has_a_bounded_wait(self):
        # A stdio owner never publishes the socket the CLI is waiting for.
        with tempfile.TemporaryDirectory(dir='/tmp') as directory:
            path = Path(directory)/'state.db'
            owner = Client(self.binary, path, self.url)
            try:
                start = time.monotonic()
                result = subprocess.run([str(self.binary), 'run', '--detach', '--new', '--bot', 'waiting',
                                         '--store', str(path), '--provider', 'openai=responses,'+self.url,
                                         '--model', 'openai/synthetic-model', '--tools', 'echo', 'hello'],
                                        env=clean_env(), capture_output=True, text=True, timeout=30)
                elapsed = time.monotonic()-start
                self.assertNotEqual(result.returncode, 0)
                # The start deadline ended it, not an early give-up; the
                # subprocess timeout bounds it, with room for a slow machine.
                # What it reports is why its daemon could not start.
                failure = json.loads(result.stderr)
                self.assertEqual((failure['error'], failure['detail']),
                                 ('store_already_owned', 'another process holds this store'))
                self.assertGreaterEqual(elapsed, 9)
                self.assertEqual(owner.request('inspect', bot='waiting')['error'], 'bot_not_found')
            finally:
                owner.close()

    def test_cli_handshake_deadline_covers_silent_and_trickling_listeners(self):
        def check(command, trickle, dated_ahead=False):
            with tempfile.TemporaryDirectory(dir='/tmp') as directory:
                path = Path(directory)/'daemon.sock'
                store = Path(directory)/'state.db'
                if dated_ahead:
                    # A store an hour ahead, as a clock set back leaves it,
                    # and not written meanwhile: no daemon works on it.
                    store.touch()
                    os.utime(store, (time.time() + 3600,) * 2)
                stop = threading.Event()
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(path))
                    listener.listen(1)
                    listener.settimeout(3)
                    args = [str(self.binary), command, '--store', str(store), '--socket', str(path)]
                    if command == 'run':
                        args += ['--detach', '--provider', 'openai=responses,'+self.url,
                                 '--model', 'openai/synthetic-model', 'hello']
                    start = time.monotonic()
                    process = subprocess.Popen(args, env=clean_env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        with listener.accept()[0] as peer:
                            def send_partial_line():
                                while not stop.wait(.1):
                                    try:
                                        peer.sendall(b' ')
                                    except OSError:
                                        return
                            writer = threading.Thread(target=send_partial_line) if trickle else None
                            if writer:
                                writer.start()
                            try:
                                _, stderr = process.communicate(timeout=30)
                                self.assertNotEqual(process.returncode, 0)
                                self.assertIn(b'daemon_start_timeout', stderr)
                                self.assertGreaterEqual(time.monotonic()-start, 9)
                                self.assertLess(time.monotonic()-start, 25)
                                self.assertEqual(store.exists(), dated_ahead)
                                self.assertFalse(Path(str(store)+'.log').exists())
                            finally:
                                stop.set()
                                if writer:
                                    writer.join(timeout=1)
                    finally:
                        self.stop_process(process)
        # Cover automatic startup and a command that only connects. Trickled
        # bytes must not reset the overall deadline like an idle timeout would.
        # One that finds the store dated ahead still gives up at the deadline.
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            list(pool.map(lambda args: check(*args), [('run', False), ('ls', True), ('run', False, True)]))

    def test_cli_refuses_a_daemon_of_another_protocol(self):
        # `start` and `run` would otherwise start a daemon of their own
        # beside the one that answered.
        for command in (['ls'], ['start', '--provider', 'openai=responses,http://127.0.0.1:9/v1']):
            with self.subTest(command=command[0]), tempfile.TemporaryDirectory(dir='/tmp') as directory:
                path = Path(directory)/'daemon.sock'
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(path))
                    listener.listen(1)
                    listener.settimeout(3)
                    process = subprocess.Popen([str(self.binary), *command, '--store', str(Path(directory)/'state.db'),
                                                '--socket', str(path)],
                                               env=clean_env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        with listener.accept()[0] as peer:
                            peer.sendall((json.dumps(dict(event='ready', protocol=PROTOCOL - 1))+'\n').encode())
                            stdout, stderr = process.communicate(timeout=5)
                        self.assertEqual(process.returncode, 1)
                        self.assertIn(b'daemon_protocol_mismatch', stderr)
                        self.assertFalse((Path(directory)/'state.db').exists())
                        if command[0] == 'start':
                            # Which daemon holds the socket, so a caller can tell an older one from a newer.
                            held = json.loads(stdout)
                            self.assertEqual((held['protocol'], held['socket']), (PROTOCOL - 1, str(path)))
                        else:
                            self.assertEqual(stdout, b'')
                    finally:
                        self.stop_process(process)

    def test_shutdown_stops_an_older_daemon_by_its_pid_and_leaves_a_newer_one(self):
        # An upgraded agent on a host replaces the daemon an older one started;
        # one that exited after it greeted is already stopped.
        for protocol, stopped, gone in ((PROTOCOL - 1, True, False), (PROTOCOL - 1, True, True), (PROTOCOL + 1, False, False)):
            with self.subTest(protocol=protocol, gone=gone), tempfile.TemporaryDirectory(dir='/tmp') as directory:
                path = Path(directory)/'daemon.sock'
                daemon = subprocess.Popen(['true' if gone else 'sleep', *([] if gone else ['30'])])
                if gone:
                    daemon.wait(timeout=3)
                self.addCleanup(self.stop_process, daemon)
                with socket.socket(socket.AF_UNIX) as listener:
                    listener.bind(str(path))
                    listener.listen(1)
                    listener.settimeout(3)
                    process = subprocess.Popen([str(self.binary), 'shutdown', '--store', str(Path(directory)/'state.db'),
                                                '--socket', str(path)],
                                               env=clean_env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    try:
                        with listener.accept()[0] as peer:
                            peer.sendall((json.dumps(dict(event='ready', protocol=protocol, pid=daemon.pid))+'\n').encode())
                            stdout, stderr = process.communicate(timeout=10)
                    finally:
                        self.stop_process(process)
                if stopped:
                    self.assertEqual(process.returncode, 0, stderr)
                    self.assertEqual(daemon.wait(timeout=3), 0 if gone else -15)
                    self.assertEqual(json.loads(stdout), {'stopped': True, 'pid': daemon.pid})
                else:
                    self.assertEqual(process.returncode, 1)
                    self.assertIn(b'daemon_protocol_mismatch', stderr)
                    self.assertIsNone(daemon.poll())

    def stop_replaced(self, daemon, server, owned, store, path):
        # The stand-in goes first, its socket and locks with it, so the
        # socket left is the replacement's, if one started. That one is
        # asked to stop (shutdown waits for its process to exit), and the
        # store and socket are let go before the case's folder is removed.
        self.stop_process(daemon)
        if server.is_alive():
            # Wakes its accept, which then sees the stand-in gone.
            with contextlib.suppress(OSError), socket.socket(socket.AF_UNIX) as poke:
                poke.connect(str(path))
        server.join(timeout=10)
        self.assertFalse(server.is_alive())
        for lock in owned:
            lock.close()
        subprocess.run([str(self.binary), 'shutdown', '--store', str(store), '--socket', str(path)],
                       env=clean_env(), capture_output=True, timeout=30)
        for place in (store, path):
            with open(f'{place}.owner-lock', 'a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.assertFalse(path.exists())

    def test_start_replaces_an_older_daemon_once_its_turns_end(self):
        # An upgrade leaves the older daemon running. Starting asks it to
        # stop with a grace for its running turns (SIGTERM when it refuses
        # or does not answer), waits for it to exit, then starts this one on
        # the same socket. One another client already replaced is not asked;
        # an agent asking from inside a turn, or one with no provider to
        # start a daemon with, leaves it running and the error says why,
        # and that nothing was sent. A command on the bots, which never
        # starts a daemon where none runs, replaces it the same way, then
        # goes to the new one.
        provider = ['--provider', 'openai=responses,http://127.0.0.1:9/v1']
        cases = (('ok', False, provider, 'start'), ('refused', False, provider, 'start'),
                 ('silent', False, provider, 'start'), ('replaced', False, provider, 'start'),
                 ('ok', True, provider, 'start'), ('ok', False, [], 'start'),
                 ('ok', False, provider, 'ls'), ('ok', True, provider, 'ls'),
                 ('ok', False, provider, 'ls --no-spawn'), ('ok', False, provider, 'ls elsewhere'))
        for answer, inside, flags, command in cases:
            # The stack closes inside the folder: each case's daemons are
            # gone before its folder is, whether the case passed or failed.
            with self.subTest(answer=answer, inside=inside, provider=bool(flags), command=command), \
                    tempfile.TemporaryDirectory(dir='/tmp') as directory, contextlib.ExitStack() as stack:
                store = Path(directory)/'state.db'
                # The older daemon's store, which `ls` never creates.
                store.touch()
                command, *extra = command.split()
                # A command on the bots replaces only the daemon on its
                # store's own socket, which is the one it serves.
                own = command == 'ls' and extra != ['elsewhere']
                path = Path(directory)/('state.db.sock' if own else 'daemon.sock')
                extra = [flag for flag in extra if flag.startswith('--')]
                daemon = subprocess.Popen(['sleep', '30'])
                stack.callback(self.stop_process, daemon)
                env = {**clean_env(), **({'AGENT_BOT_ID': '7'} if inside else {})}
                if command == 'ls':
                    # A command on the bots takes its provider as a default,
                    # as the shells of agents do.
                    env['AGENT_PROVIDER'] = ' '.join(flags[1:])
                    flags = []
                asked = []
                listener = socket.socket(socket.AF_UNIX)
                listener.bind(str(path))
                listener.listen(4)
                listener.settimeout(5)
                # It owns the store and the socket as a daemon does, until it
                # exits: the new daemon, started at once, waits on them.
                owned = [open(f'{place}.owner-lock', 'a') for place in (store, path)]
                for lock in owned:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                def older():
                    greeting = (json.dumps(dict(event='ready', protocol=PROTOCOL - 1, pid=daemon.pid))+'\n').encode()
                    try:
                        with listener:
                            first = True
                            while daemon.poll() is None:
                                peer = listener.accept()[0]
                                with peer:
                                    if answer == 'replaced' and not first:
                                        # The older one is gone and a stand-in greets: it must not be asked.
                                        daemon.terminate()
                                        peer.sendall((json.dumps(dict(event='ready', protocol=PROTOCOL - 1, pid=1234567))+'\n').encode())
                                        asked.append(peer.makefile().readline() or None)
                                        return
                                    first = False
                                    peer.sendall(greeting)
                                    line = peer.makefile().readline()
                                    if not line:
                                        continue
                                    request = json.loads(line)
                                    asked.append(request)
                                    if answer == 'ok':
                                        peer.sendall((json.dumps(dict(id=request['id'], result={}))+'\n').encode())
                                        daemon.terminate()
                                    elif answer == 'refused':
                                        peer.sendall((json.dumps(dict(id=request['id'], error='invalid_request'))+'\n').encode())
                                    else:
                                        # Holds the connection without answering until SIGTERM ends it.
                                        daemon.wait(timeout=20)
                                    # Its socket goes with it.
                                    return
                    except (socket.timeout, OSError):
                        pass
                    finally:
                        # As a daemon exits: its socket goes, then its locks.
                        path.unlink(missing_ok=True)
                        for lock in owned:
                            lock.close()
                server = threading.Thread(target=older, daemon=True)
                server.start()
                stack.callback(self.stop_replaced, daemon, server, owned, store, path)
                result = subprocess.run([str(self.binary), command, '--store', str(store), '--socket', str(path), *flags, *extra],
                                        env=env, capture_output=True, timeout=40)
                if inside or extra or not own and command == 'ls' or not (flags or command == 'ls'):
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(b'daemon_protocol_mismatch', result.stderr)
                    self.assertIn(b'nothing was sent', result.stderr.lower())
                    self.assertIsNone(daemon.poll())
                    self.assertEqual(asked, [])
                    continue
                self.assertEqual(result.returncode, 0, result.stderr)
                server.join(timeout=5)
                if answer == 'replaced':
                    self.assertEqual(asked, [None])
                else:
                    self.assertEqual([(r['op'], r['grace_ms']) for r in asked], [('shutdown', 0)])
                self.assertEqual(daemon.wait(timeout=3), -15)
                if command == 'ls':
                    # Its listing came from the new daemon.
                    self.assertEqual(json.loads(result.stdout), [])
                else:
                    self.assertEqual(json.loads(result.stdout)['protocol'], PROTOCOL)

    def test_a_replacing_daemon_waits_on_the_store_and_no_other_start_takes_it(self):
        # An upgrade's new daemon starts while the older one stops and
        # waits on the store and socket it holds, so a daemon another start
        # brings up meanwhile (an open window of the older build) is refused
        # and names who holds the store; the new one takes both the moment
        # they are let go, the store first as a daemon lets them go.
        store, path = self.path/'held.db', self.path/'held.sock'
        owned = {name: open(f'{place}.owner-lock', 'a') for name, place in (('store', store), ('socket', path))}
        for lock in owned.values():
            fcntl.flock(lock, fcntl.LOCK_EX)
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(path))
        listener.listen(8)
        def older():
            while True:
                try:
                    peer = listener.accept()[0]
                except OSError:
                    return
                with peer:
                    peer.sendall((json.dumps(dict(event='ready', protocol=PROTOCOL - 1, pid=4242))+'\n').encode())
        threading.Thread(target=older, daemon=True).start()
        serve = [str(self.binary), 'serve', '--store', str(store), '--socket', str(path),
                 '--provider', f'openai=responses,{self.url}']
        waiting = subprocess.Popen([*serve, '--await-owner', '30s'], env=clean_env(),
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(self.stop_process, waiting)
        refused = subprocess.run(serve, env=clean_env(), capture_output=True, text=True, timeout=10)
        self.assertEqual(refused.returncode, 75, refused.stderr)
        said = json.loads(refused.stderr.strip().splitlines()[-1])
        self.assertEqual(said['error'], 'store_already_owned')
        self.assertEqual(said['detail'], f'an older daemon (protocol {PROTOCOL - 1}, pid 4242) holds this store')
        # One that waits only so long gives up, saying so.
        brief = subprocess.run([*serve, '--await-owner', '1s'], env=clean_env(), capture_output=True, text=True, timeout=10)
        self.assertEqual(brief.returncode, 75, brief.stderr)
        self.assertIn('store_already_owned', brief.stderr)
        self.assertIsNone(waiting.poll())
        # The older daemon lets the store go, then its socket.
        owned['store'].close()
        time.sleep(.5)
        self.assertIsNone(waiting.poll())
        listener.close()
        path.unlink()
        owned['socket'].close()
        ready = json.loads(waiting.stdout.readline())
        self.assertEqual((ready['event'], ready['protocol'], ready['pid']), ('ready', PROTOCOL, waiting.pid))
        self.assertTrue(path.is_socket())

    def test_agent_home_holds_what_the_agent_keeps_and_its_bots_shells_reach_it(self):
        # AGENT_HOME, as CODEX_HOME: the store, keys, settings, rules and
        # run folder are there, ~/.agent is never made, and a bot's shell
        # is handed the home and client table whatever the policy leaves out.
        home = self.path/'home'
        own = home/'apps'/'.sonny'
        (own/'keys').mkdir(parents=True)
        (own/'keys'/'env').write_text('EXTRA_SETTING=from-file\nKEPT_SETTING=from-file\n')
        (own/'keys'/'env').chmod(0o600)
        (own/'config.toml').write_text('[shell_environment_policy]\nexclude = ["KEPT_*", "AGENT_*"]\n')
        env = {**clean_env(), 'HOME': str(home), 'AGENT_HOME': '~/apps/.sonny',
               'AGENT_CLIENT_TABLE': 'sonny'}
        run = lambda *args: subprocess.run([str(self.binary), *args], env=env, capture_output=True,
                                           text=True, timeout=30, cwd=self.path)
        self.addCleanup(run, 'shutdown')
        said = 'shell:printf "%s|%s|%s|%s" "$AGENT_HOME" "$AGENT_CLIENT_TABLE" "$EXTRA_SETTING" "$KEPT_SETTING" > seen'
        ran = run('run', '--provider', f'openai=responses,{self.url}', '--model', 'openai/synthetic-model',
                  '--tools', 'shell', '--new', '--bot', 'homed', said)
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual((self.path/'seen').read_text(), f'{own}|sonny|from-file|')
        self.assertTrue((own/'state.sqlite').is_file())
        self.assertFalse((home/'.agent').exists())
        # And the daemon walls and keeps that home, not ~/.agent.
        pid = json.loads(run('start').stdout)['pid']
        cmdline = Path(f'/proc/{pid}/cmdline')
        if cmdline.exists():
            args = cmdline.read_text().split('\0')
            given = lambda flag: [args[i + 1] for i, arg in enumerate(args) if arg == flag]
            self.assertEqual(given('--store'), [str(own/'state.sqlite')])
            self.assertEqual(given('--protect-path'), [str(own/'rules'), str(own)])
            self.assertEqual(given('--wall'), [str(own/'run')])
            self.assertIn(str(own/'keys'), given('--unreadable'))

    def test_a_daemon_the_cli_starts_gets_the_env_file_s_keys_but_not_agent_s_own_names(self):
        # Every starter of a daemon goes through the CLI, so the keys there
        # reach it however it is started: their providers count, an empty
        # value unsets one, and names starting AGENT_ are passed over.
        home = self.path/'home'
        (home/'.agent'/'keys').mkdir(parents=True)
        env_file = home/'.agent'/'keys'/'env'
        env_file.write_text('OPENAI_API_KEY=from-file\nEXTRA_SETTING=from-file\nUNSET_ME=\n'
                            'ANTHROPIC_API_KEY=\n'
                            'export AGENT_SOCKET=/nowhere\nagent_store=/nowhere\n')
        env_file.chmod(0o600)
        # The caller's own key names a provider too, until the file unsets it.
        env = {**clean_env(), 'HOME': str(home), 'UNSET_ME': 'caller', 'ANTHROPIC_API_KEY': 'caller'}
        store = self.path/'keys.db'
        started = subprocess.run([str(self.binary), 'start', '--store', str(store)], env=env,
                                 capture_output=True, text=True, timeout=20, cwd=self.path)
        self.addCleanup(subprocess.run, [str(self.binary), 'shutdown', '--store', str(store)], env=env,
                        capture_output=True, timeout=30)
        self.assertEqual(started.returncode, 0, started.stderr)
        ready = json.loads(started.stdout)
        # The key in the file named its provider.
        self.assertEqual(list(ready['providers']), ['openai'])
        if Path(f'/proc/{ready["pid"]}/environ').exists():
            daemon = dict(entry.split('=', 1) for entry in
                          Path(f'/proc/{ready["pid"]}/environ').read_text().split('\0') if '=' in entry)
            self.assertEqual((daemon.get('EXTRA_SETTING'), daemon.get('UNSET_ME')), ('from-file', None))
            self.assertNotIn('AGENT_SOCKET', daemon)
            self.assertNotIn('agent_store', daemon)
        # A command the daemon answers reads no file: one it cannot read
        # changes nothing for it.
        env_file.chmod(0o644)
        listed = subprocess.run([str(self.binary), 'ls', '--store', str(store)], env=env,
                                capture_output=True, text=True, timeout=10, cwd=self.path)
        self.assertEqual(listed.returncode, 0, listed.stderr)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_the_folders_the_config_lists_as_unreadable_are_closed_to_sandboxed_commands(self):
        # None by default: a sandboxed command reads what the person keeps
        # at home, as an agent using their session cookies does.
        home = self.path/'home'
        jar = home/'cookies'/'jar'
        jar.parent.mkdir(parents=True)
        jar.write_text('SESSION=secret\n')
        env = {**clean_env(), 'HOME': str(home)}
        run = lambda *args: subprocess.run([str(self.binary), *args], env=env, capture_output=True,
                                           text=True, timeout=20, cwd=self.path)
        read = ['sandbox', '--', '/bin/cat', str(jar)]
        self.assertEqual(run(*read).stdout, 'SESSION=secret\n')
        # Listed, it is closed, and one not there yet is made, private.
        config = home/'.agent'/'config.toml'
        config.parent.mkdir(exist_ok=True)
        config.write_text('[sandbox]\nunreadable = ["~/cookies", "~/later/keys"]\n')
        hidden = run(*read)
        self.assertNotEqual(hidden.returncode, 0)
        self.assertNotIn('SESSION', hidden.stdout)
        self.assertEqual((home/'later'/'keys').stat().st_mode & 0o777, 0o700)
        # A daemon the CLI starts hides them too, beside the keys.
        store = self.path/'listed.db'
        started = run('start', '--store', str(store), '--provider', 'openai=responses,http://127.0.0.1:9/v1')
        self.addCleanup(run, 'shutdown', '--store', str(store))
        self.assertEqual(started.returncode, 0, started.stderr)
        cmdline = Path(f'/proc/{json.loads(started.stdout)["pid"]}/cmdline')
        if cmdline.exists():
            args = cmdline.read_text().split('\0')
            self.assertEqual([args[i + 1] for i, arg in enumerate(args) if arg == '--unreadable'],
                             [str(home/'.agent'/'keys'), str(home/'.agent'/'sonny'/'programs'),
                              str(home/'.agent'/'sonny'/'secrets'), str(home/'cookies'),
                              str(home/'later'/'keys')])
        # A folder named from neither / nor ~/ is refused by name.
        config.write_text('[sandbox]\nunreadable = ["cookies"]\n')
        refused = run(*read)
        self.assertEqual(refused.returncode, 125, refused.stderr)
        self.assertIn('sandbox.unreadable', refused.stderr)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_sonny_s_programs_are_kept_from_a_sandbox_given_them_by_name(self):
        # The programs Sonny's tool host runs as the person: a command given
        # their folder, or Sonny's above it, neither reads nor replaces one.
        home = self.path/'home'
        programs = home/'.agent'/'sonny'/'programs'
        program = programs/'agent-browser'/'bin'/'agent-browser-linux-x64'
        program.parent.mkdir(parents=True)
        program.write_text('#!/bin/sh\necho pinned\n')
        env = {**clean_env(), 'HOME': str(home)}
        for given in (programs, programs/'agent-browser', programs.parent):
            replaced = subprocess.run(
                [str(self.binary), 'sandbox', '--writable', str(given), '--',
                 '/bin/sh', '-c', f'cat {program}; echo swapped > {program}'],
                env=env, capture_output=True, text=True, timeout=20, cwd=self.path)
            self.assertNotEqual(replaced.returncode, 0, given)
            self.assertNotIn('pinned', replaced.stdout)
            self.assertEqual(program.read_text(), '#!/bin/sh\necho pinned\n')

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_tool_runs_one_call_of_a_bot_s_shell_or_files_here_in_a_sandbox(self):
        # What a machine lends another's agents: the daemon's own shell and
        # file tools, writing only the folders named, the rest read-only.
        home, work = self.path/'tool-home', self.path/'tool-work'
        lent, kept = work/'lent', work/'kept'
        for folder in (home, lent, kept):
            folder.mkdir(parents=True)
        (kept/'notes.txt').write_text('kept\n')
        env = {**clean_env(), 'HOME': str(home)}

        def call(*args):
            ran = subprocess.run([str(self.binary), 'tool', *args[:-2], args[-2], json.dumps(args[-1])],
                                 env=env, capture_output=True, text=True, timeout=30, cwd=work)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            return json.loads(ran.stdout)

        def ran(reply):
            return json.loads(reply['output'])

        writing = ('--writable', str(lent), '--workdir', str(lent))
        shell = call(*writing, 'shell', {'command': 'echo hi > made; cat made; touch ../kept/no'})
        self.assertEqual(ran(shell)['stdout'], 'hi\n')
        self.assertTrue((lent/'made').exists())
        self.assertFalse((kept/'no').exists())
        self.assertEqual(call(*writing, 'write', {'path': 'a.txt', 'content': 'one'}),
                         {'output': 'wrote 3 bytes to a.txt', 'failed': False})
        self.assertFalse(call(*writing, 'edit', {'path': 'a.txt', 'old': 'one', 'new': 'two'})['failed'])
        patched = call(*writing, 'apply_patch', {'input': '*** Begin Patch\n*** Add File: b.txt\n+three\n*** End Patch\n'})
        self.assertFalse(patched['failed'], patched)
        self.assertEqual(((lent/'a.txt').read_text(), (lent/'b.txt').read_text()), ('two', 'three\n'))
        # Named nowhere, a folder is read and never written.
        self.assertIn('kept', call('--workdir', str(kept), 'read', {'path': 'notes.txt'})['output'])
        refused = call('--workdir', str(kept), 'write', {'path': 'notes.txt', 'content': 'x'})
        self.assertEqual((refused['failed'], ran(refused)['error']), (True, 'write_denied'))
        self.assertEqual((kept/'notes.txt').read_text(), 'kept\n')
        # Nothing leaves the sandbox or outlives the call; a tool's own
        # refusal is a result, as the model reads it.
        self.assertEqual(ran(call(*writing, 'shell', {'command': 'ls', 'sandbox_permissions': 'require_escalated'}))['error'],
                         'escalation_refused')
        self.assertEqual(ran(call(*writing, 'shell', {'command': 'sleep 1', 'background': True}))['error'], 'tool_refused')
        self.assertEqual(ran(call('shell', {'nope': 1}))['error'], 'invalid_tool_arguments')
        other = subprocess.run([str(self.binary), 'tool', 'spawn_agent', '{}'], env=env,
                               capture_output=True, text=True, timeout=30, cwd=work)
        self.assertEqual((other.returncode, json.loads(other.stderr)['error']), (2, 'usage'))
        # The network goes with folders to write, as a sandbox's does.
        alone = subprocess.run([str(self.binary), 'tool', '--network', 'shell', '{"command":"true"}'], env=env,
                               capture_output=True, text=True, timeout=30, cwd=work)
        self.assertEqual((alone.returncode, json.loads(alone.stderr)['error']), (2, 'usage'))
        # What a command printed past what it shows is kept whole in a file
        # of the agent's own, named in its result, as there is no store.
        long = ran(call(*writing, 'shell', {'command': 'seq 1 40000'}))
        (kept_file,) = long['files']
        self.assertTrue(kept_file.startswith(str(home/'.agent'/'outputs'/'tool')))
        self.assertEqual(Path(kept_file).read_text(), ''.join(f'{n}\n' for n in range(1, 40001)))
        self.assertEqual(Path(kept_file).stat().st_mode & 0o777, 0o600)
        # Held, its stdin closing stops the call and every command it
        # started, as the daemon stops a call.
        stopped = subprocess.Popen([str(self.binary), 'tool', '--held', *writing, 'shell', json.dumps(
            {'command': '(sleep 3; touch late) & sleep 3; touch later'})], env=env, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, cwd=work)
        time.sleep(1)
        stopped.stdin.close()
        stopped.wait(timeout=30)
        err = stopped.stderr.read()
        stopped.stdout.close()
        stopped.stderr.close()
        self.assertEqual((stopped.returncode, json.loads(err)['error']), (1, 'stopped'))
        time.sleep(3)
        self.assertFalse((lent/'late').exists() or (lent/'later').exists())
        # Nor are the variables the person keeps from shells given to one.
        (home/'.agent').mkdir(exist_ok=True)
        (home/'.agent'/'config.toml').write_text('[shell_environment_policy]\nexclude = ["SECRET_*"]\n')
        env['SECRET_TOKEN'] = 'hidden-value'
        self.assertEqual(ran(call(*writing, 'shell', {'command': 'echo "[$SECRET_TOKEN]"'}))['stdout'], '[]\n')
        # Nor a provider's key, whatever the policy says. What the call
        # prints comes back as printed, as Codex shows it.
        (home/'.agent'/'config.toml').write_text('')
        env['OPENAI_API_KEY'] = 'sk-lent-machine-key-0123456789'
        shown = ran(call(*writing, 'shell', {'command': 'echo "[$OPENAI_API_KEY]"; echo sk-lent-machine-key-0123456789'}))
        self.assertEqual(shown['stdout'], '[]\nsk-lent-machine-key-0123456789\n')
        # Arguments past what one argument of a command holds come on stdin.
        content = 'x' * (300 << 10)
        big = subprocess.run([str(self.binary), 'tool', *writing, 'write', '-'], env=env, cwd=work, timeout=30,
                             input=json.dumps({'path': 'big.txt', 'content': content}) + '\n',
                             capture_output=True, text=True)
        self.assertEqual(big.returncode, 0, big.stderr)
        self.assertFalse(json.loads(big.stdout)['failed'], big.stdout)
        self.assertEqual((lent/'big.txt').read_text(), content)

    @unittest.skipUnless(shutil.which('bwrap') and shutil.which('curl'), 'needs bubblewrap and curl')
    def test_a_command_reaches_only_the_domains_named_through_the_proxy(self):
        # Its own network off, a command reaches the hosts --domain lets
        # through by the proxy its HTTP_PROXY names, and no other, as
        # Codex's network proxy lets them; a write still runs.
        work = self.path/'domains-work'
        served = self.path/'domains-served'
        for folder in (work, served):
            folder.mkdir()
        (served/'page').write_text('through the proxy\n')
        server = http.server.ThreadingHTTPServer(
            ('127.0.0.1', 0), functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(served)))
        server.RequestHandlerClass.log_message = lambda *_: None
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        url = f'http://127.0.0.1:{server.server_port}/page'

        def shell(command, *domains):
            flags = [arg for domain in domains for arg in ('--domain', domain)]
            ran = subprocess.run([str(self.binary), 'tool', '--writable', str(work), '--network', *flags,
                                  '--workdir', str(work), 'shell', json.dumps({'command': command})],
                                 env=clean_env(), capture_output=True, text=True, timeout=60)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            return json.loads(json.loads(ran.stdout)['output'])

        # Loopback inside is the sandbox's own: through the proxy, the
        # machine's, here by its allowed literal.
        through = f"curl -s -m 5 --noproxy '' {url}"
        self.assertEqual(shell(through, '127.0.0.1')['stdout'], 'through the proxy\n')
        refused = shell(f"curl -s -i -m 5 --noproxy '' http://example.com/", '127.0.0.1', '**.example.org')
        self.assertIn('403 Forbidden', refused['stdout'])
        self.assertIn('x-proxy-error: blocked-by-allowlist', refused['stdout'])
        denied = shell(f"curl -s -i -m 5 --noproxy '' {url}", '127.0.0.1', '127.0.0.1=deny')
        self.assertIn('x-proxy-error: blocked-by-denylist', denied['stdout'])
        # Past the proxy, nothing: its own network is off.
        direct = shell(f"curl -s -m 5 --noproxy '*' {url}; echo $?", '127.0.0.1')
        self.assertEqual(direct['stdout'].strip(), '7')
        self.assertIn('HTTP_PROXY=http://127.0.0.1:', shell('env', '127.0.0.1')['stdout'])
        self.assertEqual(shell('echo kept > made; cat made', '127.0.0.1')['stdout'], 'kept\n')
        bad = subprocess.run([str(self.binary), 'tool', '--writable', str(work), '--domain', 'x.com',
                              'shell', '{"command":"true"}'], env=clean_env(), capture_output=True, text=True)
        self.assertEqual((bad.returncode, json.loads(bad.stderr)['error']), (2, 'usage'))
        # A lone `*` lets every host through, but a local address only by
        # its own name, as Codex's allowlist; denied, it is refused.
        self.assertIn('x-proxy-error: blocked-by-local-network',
                      shell(f"curl -s -i -m 5 --noproxy '' {url}", '*')['stdout'])
        self.assertEqual(shell(through, '*', '127.0.0.1')['stdout'], 'through the proxy\n')
        every = subprocess.run([str(self.binary), 'tool', '--writable', str(work), '--network', '--domain', '*=deny',
                                'shell', '{"command":"true"}'], env=clean_env(), capture_output=True, text=True)
        self.assertEqual(every.returncode, 2, every.stderr)
        # Other TCP goes by the same port as SOCKS5, under the same list.
        self.assertIn('ALL_PROXY=socks5h://127.0.0.1:', shell('env', '127.0.0.1')['stdout'])
        socks = f"curl -s -m 5 --noproxy '' --proxy \"$ALL_PROXY\" {url}"
        self.assertEqual(shell(socks, '127.0.0.1')['stdout'], 'through the proxy\n')
        self.assertNotEqual(shell(socks + '; echo " $?"', '**.example.org')['stdout'].split()[-1], '0')

    @unittest.skipUnless(shutil.which('bwrap') and shutil.which('curl'), 'needs bubblewrap and curl')
    def test_the_hosts_a_sandboxed_call_reached_are_kept_with_it_in_the_audit_trail(self):
        # A Python script's curl reaches one host and is refused another:
        # the trail shows the script's call, and with it both hosts. The
        # machine's loopback is reached through the proxy, by its literal.
        served = self.path/'reached-served'
        served.mkdir()
        (served/'page').write_text('reached\n')
        server = http.server.ThreadingHTTPServer(
            ('127.0.0.1', 0), functools.partial(http.server.SimpleHTTPRequestHandler, directory=str(served)))
        server.RequestHandlerClass.log_message = lambda *_: None
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        port = server.server_port
        work = self.path/'reached-work'
        work.mkdir()
        store = self.path/'reached.db'
        env = {**clean_env(), 'AGENT_BIN': str(self.binary)}
        run = lambda *args: subprocess.run([str(self.binary), *args], env=env, capture_output=True,
                                           text=True, timeout=60, cwd=work)
        started = run('start', '--store', str(store), '--provider', f'openai=responses,{self.url}')
        self.addCleanup(run, 'shutdown', '--store', str(store))
        self.assertEqual(started.returncode, 0, started.stderr)
        script = ("import subprocess\n"
                  f"subprocess.run(['curl', '-s', '-m', '5', '--noproxy', '', 'http://127.0.0.1:{port}/page'])\n"
                  "subprocess.run(['curl', '-s', '-m', '5', 'https://blocked.example/'])\n")
        ran = run('run', '--store', str(store), '--new', '--bot', 'r', '--model', 'openai/synthetic-model',
                  '--tools', 'shell', '--sandbox', 'workspace-write', '--network', '--domain', '127.0.0.1',
                  'calls:' + json.dumps([['shell', {'command': 'python3 -c ' + shlex.quote(script)}]]))
        self.assertEqual(ran.returncode, 0, ran.stderr)
        # Kept by a daemon task after the call: read until it is there.
        for _ in range(50):
            rows = json.loads(run('audit', '--store', str(store), '--bot', 'r').stdout)
            shells = [row for row in rows if row['tool'] == 'shell']
            if shells and len(shells[0].get('hosts', [])) == 2:
                break
            time.sleep(0.1)
        hosts = [(h['host'], h['port'], h['protocol'], h['decision'], h['reason']) for h in shells[0]['hosts']]
        self.assertEqual(hosts, [('127.0.0.1', port, 'http', 'allow', 'allow'),
                                 ('blocked.example', 443, 'https_connect', 'deny', 'not_allowed')])
        pretty = run('audit', '--store', str(store), '--bot', 'r', '--pretty').stdout
        self.assertIn(f'reached 127.0.0.1:{port} refused blocked.example:443 (not_allowed)', pretty)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_daemon_started_by_a_name_in_sonny_s_programs_still_writes_for_a_sandboxed_bot(self):
        # Sonny starts the daemon by a name in its programs folder, kept
        # from every sandbox: a sandboxed bot's write runs Agent by the
        # path its starter named, not by that name.
        home = self.path/'named-home'
        names = home/'.agent'/'sonny'/'programs'/'names'
        names.mkdir(parents=True)
        daemon = names/'sonny-daemon'
        try:
            os.link(self.binary, daemon)
        except OSError:
            shutil.copy2(self.binary, daemon)
        work = self.path/'named-work'
        work.mkdir()
        store = self.path/'named.db'
        env = {**clean_env(), 'HOME': str(home), 'AGENT_BIN': str(self.binary)}
        run = lambda binary, *args: subprocess.run([str(binary), *args], env=env, capture_output=True,
                                                   text=True, timeout=30, cwd=work)
        started = run(daemon, 'start', '--store', str(store), '--provider', f'openai=responses,{self.url}')
        self.addCleanup(run, self.binary, 'shutdown', '--store', str(store))
        self.assertEqual(started.returncode, 0, started.stderr)
        wrote = run(self.binary, 'run', '--store', str(store), '--new', '--bot', 'w',
                    '--model', 'openai/synthetic-model', '--tools', 'write', '--sandbox', 'workspace-write',
                    'calls:' + json.dumps([['write', {'path': 'out.txt', 'content': 'hi'}]]))
        self.assertEqual(wrote.returncode, 0, wrote.stderr)
        self.assertEqual((work/'out.txt').read_text(), 'hi')

    def test_explicit_store_overrides_inherited_socket(self):
        client = SocketClient(self.binary, self.path/'first.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.control.request('create', bot='first')
        env = {**clean_env(), 'AGENT_SOCKET':str(client.socket_path)}
        base = [str(self.binary), 'ls', '--store', str(self.path/'other.db')]
        result = subprocess.run(base, env=env, capture_output=True, text=True, timeout=3)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('daemon_unavailable', result.stderr)
        result = subprocess.run([*base, '--socket', str(client.socket_path)], env=env, capture_output=True, text=True, timeout=3)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)[0]['name'], 'first')

    def test_inside_a_bot_s_turn_no_daemon_starts_on_the_turn_s_store(self):
        # A bot's shell inherits its daemon's store. With that daemon down,
        # an agent there, a build of the bot's own included, starts none in
        # its place, named or inherited; on a store of the bot's own it
        # starts one as anyone would.
        provider = ['--provider', 'openai=responses,http://127.0.0.1:9/v1']
        live, own = self.path/'live.sqlite', self.path/'own.sqlite'
        live.touch()
        turn = {**clean_env(), 'AGENT_BOT': 'Bob', 'AGENT_BOT_ID': '7', 'AGENT_STORE': str(live),
                'AGENT_SOCKET': str(self.path/'live.sqlite.sock')}
        for flags in ([], ['--store', str(live)], ['--store', 'live.sqlite']):
            with self.subTest(flags=flags):
                refused = subprocess.run([str(self.binary), 'start', *flags, *provider], env=turn,
                                         capture_output=True, text=True, timeout=10, cwd=self.path)
                self.assertEqual(refused.returncode, 1, refused.stderr)
                self.assertEqual(json.loads(refused.stderr)['error'], 'daemon_unavailable')
                self.assertIn("inside a bot's turn", refused.stderr)
                self.assertFalse((self.path/'live.sqlite.sock').exists())
        # As a bot's own command does, `sandbox --bot` with --no-spawn asks
        # for a running daemon anywhere.
        lent = subprocess.run([str(self.binary), 'sandbox', '--store', str(own), '--no-spawn', '--bot', 'Bob',
                               '--', 'true'], env=clean_env(), capture_output=True, text=True,
                              timeout=10, cwd=self.path)
        self.assertEqual((lent.returncode, json.loads(lent.stderr)['error']), (125, 'daemon_unavailable'))
        self.assertFalse(own.exists())
        started = subprocess.run([str(self.binary), 'start', '--store', str(own), *provider], env=turn,
                                 capture_output=True, text=True, timeout=30, cwd=self.path)
        self.addCleanup(subprocess.run, [str(self.binary), 'shutdown', '--store', str(own)],
                        env=clean_env(), capture_output=True, timeout=35)
        self.assertEqual(started.returncode, 0, started.stderr)

    def test_cli_starts_and_reconnects_with_a_deep_store_path(self):
        store = self.path/('snapshot-'*18)/'state.db'
        env = clean_env()
        common = ['--store', str(store)]
        def cli(*args):
            return subprocess.run([str(self.binary), *args, *common], env=env,
                                  capture_output=True, text=True, timeout=12)
        self.addCleanup(lambda: cli('shutdown'))
        result = cli('run', '--detach', '--new', '--bot', 'deep', '--provider',
                     'openai=responses,'+self.url, '--tools', 'echo',
                     '--model', 'openai/synthetic-model', 'hello')
        self.assertEqual(result.returncode, 0, result.stderr)
        result = cli('ls')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)[0]['name'], 'deep')
        self.assertTrue(store.exists())
        self.assertEqual(cli('shutdown').returncode, 0)

    def test_listing_pages_metadata_and_cli_lists_every_bot(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo,shell')
        self.addCleanup(client.close)
        expected = [f'bot-{n:03}' for n in range(70)]
        for bot in expected:
            self.assertIn('result', client.control.request('create', bot=bot,
                workspace=str(self.path), instructions='x'*65536))
        names, after = [], None
        while True:
            page = client.control.request('bots', after=after, limit=7)['result']
            self.assertLessEqual(len(page['bots']), 7)
            self.assertTrue(all('instructions' not in b for b in page['bots']))
            names.extend(b['name'] for b in page['bots'])
            after = page['next_after']
            if after is None:
                break
        self.assertEqual(names, expected)
        listing = subprocess.run([str(self.binary), 'ls', '--store', str(self.path/'state.db'), '--socket', str(client.socket_path)],
                                 env=clean_env(), capture_output=True, text=True, timeout=5)
        self.assertEqual(listing.returncode, 0, listing.stderr)
        self.assertEqual([b['name'] for b in json.loads(listing.stdout)], expected)
        self.assertEqual(client.control.request('bots', limit=0)['error'], 'invalid_bot_page')

    def test_peer_submissions_detach_and_blocking_tool_clients_fail_fast(self):
        client = SocketClient(self.binary, self.path/'peers.db', self.url, 'echo,shell')
        self.addCleanup(client.close)
        turns = []
        for n in range(16):
            client.request('create', bot=f'caller-{n}', workspace=str(self.path))
            command = f'"$AGENT_BIN" run --detach --new --bot peer-{n} -- "shell:sleep .3; touch leaf-{n}"'
            turns.append(client.request('submit', bot=f'caller-{n}', request_id='r', prompt='shell:'+command)['result']['message'])
        for turn in turns:
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        deadline = time.monotonic()+5
        while len(list(self.path.glob('leaf-*')))<16 and time.monotonic()<deadline:
            time.sleep(.02)
        self.assertEqual(len(list(self.path.glob('leaf-*'))), 16)
        env = {**clean_env(), 'AGENT_SHELL_CONTEXT':'1'}
        for args in [('run','--new','--bot','blocked','hello'), ('follow','--bot','peer-0')]:
            result = subprocess.run([str(self.binary), *args, '--store', str(self.path/'peers.db'), '--socket', str(client.socket_path)],
                                    env=env, capture_output=True, text=True, timeout=2)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('blocking_tool_client', result.stderr)
            # It names the reads that list how turns and calls ended, and
            # those return at once from the same shell.
            self.assertIn('turns and audit', result.stderr)
        for args in [('turns','--bot','peer-0','--newest','--limit','20'), ('audit','--bot','peer-0','--limit','20')]:
            result = subprocess.run([str(self.binary), *args, '--store', str(self.path/'peers.db'), '--socket', str(client.socket_path)],
                                    env=env, capture_output=True, text=True, timeout=2)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(json.loads(result.stdout))
        self.assertEqual(client.control.request('inspect', bot='blocked')['error'], 'bot_not_found')


class ListingModel(Model):
    """The synthetic model, also answering the provider's model listing."""

    def do_GET(self):
        self.server.listings = getattr(self.server, 'listings', 0) + 1
        self.server.paths = getattr(self.server, 'paths', []) + [self.path]
        if self.path == '/invalid/v1/models':
            data = [{'id': 'bad model id'}]
        elif self.path == '/huge/v1/models':
            # Parses under the listing limit but alone overflows one reply.
            data = [{'id': f'model-{i:04d}-' + 'x' * 120} for i in range(9000)]
        elif self.path.startswith('/big'):
            # About 800 KB each: two fit the listings the daemon keeps, three do not.
            data = [{'id': f'model-{i:05}-' + 'x' * 50} for i in range(11500)]
        elif self.path.startswith('/paged/v1/models?'):
            # Anthropic's paging: has_more with last_id, answered by after_id.
            if 'after_id=first-model' in self.path:
                data, more = [{'id': 'second-model'}], {'has_more': False}
            else:
                data, more = [{'id': 'first-model'}], {'has_more': True, 'last_id': 'first-model'}
            body = json.dumps({'data': data, **more}).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        elif self.path == '/v1/models':
            data = [{'id': 'synthetic-model', 'display_name': 'Synthetic', 'max_input_tokens': 4096},
                    {'id': 'other-model'}]
        else:
            self.send_error(404)
            return
        body = json.dumps({'object': 'list', 'data': data}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class ModelListTests(ModelFixture):
    """What clients offer: discovery's catalog, rewritten by every start and --discover, under the person's own list; the daemon reads neither."""
    handler = ListingModel

    def setUp(self):
        super().setUp()
        # These tests connect to the store's sibling socket directly.
        # Its address must fit even when the checkout has a long path.
        home = tempfile.TemporaryDirectory(dir='/tmp')
        self.addCleanup(home.cleanup)
        self.home = Path(home.name).resolve()
        self.list = self.home / '.agent' / 'models'
        self.catalog = self.home / '.agent' / 'models.discovered'
        # The daemon of the store beside the list keeps it current.
        self.state = self.home / '.agent' / 'state.sqlite'
        self.store = ['--store', str(self.state)]
        self.providers = ['--provider', f'openai=responses,{self.url}',
                          '--provider', 'gone=responses,http://127.0.0.1:1/v1',
                          '--provider', f'huge=responses,{self.url.removesuffix("/v1")}/huge/v1',
                          '--provider', f'paged=anthropic,{self.url.removesuffix("/v1")}/paged/v1']
        self.addCleanup(lambda: self.agent('shutdown', *self.store, check=False))

    def agent(self, *args, check=True, env=None):
        result = subprocess.run([str(self.binary), *args], env=dict(clean_env(), HOME=str(self.home), **(env or {})),
                                capture_output=True, text=True, timeout=30, cwd=self.path)
        if check:
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return result

    def wait_for_listings(self, count):
        deadline = time.monotonic() + 20
        while len(getattr(self.model, 'paths', [])) < count:
            self.assertLess(time.monotonic(), deadline, getattr(self.model, 'paths', []))
            time.sleep(0.05)

    def test_listings_kept_share_one_budget(self):
        base = self.url.removesuffix('/v1')
        big = [arg for i in (1, 2, 3) for arg in ('--provider', f'big{i}=responses,{base}/big{i}/v1')]
        # The start itself asks each provider once, after it is ready.
        self.agent('stats', *self.store, *big)
        self.wait_for_listings(3)
        time.sleep(0.5)
        self.assertEqual(len(self.model.paths), 3)
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            lines = s.makefile('rw')
            lines.readline()
            lines.write(json.dumps({'id': 1, 'op': 'provider_models'}) + '\n')
            lines.flush()
            next(m for m in map(json.loads, lines) if m.get('id') == 1)
        # Two listings fill what the daemon keeps; the third is asked again.
        self.assertEqual(len(self.model.paths), 4)

    def test_the_daemon_starts_with_the_config_file_s_limits(self):
        (self.home / '.agent').mkdir(exist_ok=True)
        (self.home / '.agent' / 'config.toml').write_text(
            '[daemon]\nprocesses = 7\nreaders = "min(cpus, 1) + 1"\nload = 1.5\n')
        # The command line's own wins over the file's.
        self.agent('stats', *self.store, *self.providers[:2], '--max-processes', '9')
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            limits = json.loads(s.makefile('r').readline())['limits']
        self.assertEqual((limits['processes'], limits['readers'], limits['load']), (9, 2, 1.5))
        # A mistake in the file is refused by name, before any daemon starts.
        self.agent('shutdown', *self.store)
        (self.home / '.agent' / 'config.toml').write_text('[daemon]\nprocesses = "lots"\n')
        refused = self.agent('stats', *self.store, *self.providers[:2], check=False)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn('daemon.processes', refused.stderr)

    def test_every_start_rewrites_the_catalog_and_never_the_person_s_list(self):
        providers = ['--provider', f'openai=responses,{self.url}']
        self.agent('stats', *self.store, *providers)
        deadline = time.monotonic() + 20
        while not self.catalog.exists():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        self.assertIn('openai/synthetic-model  # Synthetic, 4096 context\nopenai/other-model\n',
                      self.catalog.read_text())
        self.assertFalse(self.list.exists())
        # The person hides one model, notes another and adds one of their own.
        mine = 'openai/synthetic-model  # mine\n-openai/other-model\nopenai/by-hand\n'
        self.list.write_text(mine)
        self.agent('shutdown', *self.store)
        self.agent('stats', *self.store, *providers)
        self.assertEqual(self.agent('models', '--discover', *self.store).stderr.strip().splitlines()[-1],
                         f'{self.catalog} is up to date')
        self.assertEqual(self.list.read_text(), mine)
        self.assertEqual(json.loads(self.agent('models').stdout),
                         [{'id': 'openai/synthetic-model', 'note': 'mine'}, {'id': 'openai/by-hand'}])

    def test_a_daemon_on_another_store_leaves_the_list_alone(self):
        other = ['--store', str(self.path / 'side.sqlite')]
        self.addCleanup(lambda: self.agent('shutdown', *other, check=False))
        self.agent('stats', *other, '--provider', f'openai=responses,{self.url}')
        # Nor does one on another store in the home store's own folder.
        beside = ['--store', str(self.state.with_name('side.sqlite'))]
        self.addCleanup(lambda: self.agent('shutdown', *beside, check=False))
        self.agent('stats', *beside, '--provider', f'openai=responses,{self.url}')
        time.sleep(1)
        self.assertFalse(self.catalog.exists())
        self.assertEqual(getattr(self.model, 'listings', 0), 0)
        # Nor does --discover through one: it refuses and writes nothing.
        refused = self.agent('models', '--discover', *other, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('another one', refused.stderr)
        self.assertFalse(self.catalog.exists())

    def test_the_config_s_speeds_and_windows_reach_a_bot_at_each_run(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        provider = f'provider = "fixture=responses,{self.url}"\n'
        config.write_text(provider + '[speeds]\n"fixture/*" = ["ultrafast", "fast"]\n')

        def settings():
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'inspect', 'bot': 'Bob'}) + '\n')
                lines.flush()
                record = next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']
                return record['settings']['speeds'], record['settings']['context_windows']

        self.agent('run', *self.store, '--model', 'fixture/synthetic-model', '--new', '--bot', 'Bob', 'hello')
        self.assertEqual(settings(), ({'fixture/*': ['fast', 'ultrafast']}, {}))
        # Edited with the daemon up: the next run sends the file as it is
        # now, for that turn, with no restart.
        config.write_text(provider + '[context_windows]\n"fixture/*" = 40000\n')
        self.agent('run', *self.store, '--bot', 'Bob', 'again')
        self.assertEqual(settings(), ({}, {'fixture/*': 40000}))

    def test_a_provider_whose_key_is_not_set_does_not_stop_the_daemon(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        # As 0.10.0 met it: the config names openai, whose key is in no
        # environment and not in ~/.agent/keys/env.
        config.write_text(f'provider = "openai fixture=responses,{self.url}"\n')
        stats = json.loads(self.agent('stats', *self.store).stdout)
        self.assertEqual(sorted(stats['providers']), ['fixture', 'openai'])
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            ready = json.loads(s.makefile('r').readline())
        unresolved = ready['providers']['openai']['unresolved']
        self.assertEqual(unresolved['error'], 'provider_key_unavailable')
        self.assertTrue(unresolved['detail'].startswith('OPENAI_API_KEY (provider openai)'))
        self.assertIn(str(self.home / '.agent' / 'keys' / 'env'), unresolved['detail'])
        self.assertNotIn('unresolved', ready['providers']['fixture'])
        # The other provider serves.
        self.agent('run', *self.store, '--model', 'fixture/synthetic-model', '--new', '--bot', 'Bob', 'hello')

    def test_the_client_s_table_is_left_to_it_and_the_rest_still_checked(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        # Values only Sonny reads, one of them a mistake to Sonny.
        sonny_part = '[sonny]\nchime = "loud"\n[sonny.projects.calc]\ncolor = "blue"\n'
        config.write_text(f'provider = "openai=responses,{self.url}"\n{sonny_part}')
        # With no client named, [sonny] is a table agent does not know.
        refused = self.agent('ls', *self.store, '--no-spawn', check=False)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn('unknown table [sonny]', refused.stderr)
        client = {'AGENT_CLIENT_TABLE': 'sonny'}
        self.agent('stats', *self.store, env=client)
        self.agent('ls', *self.store, '--no-spawn', env=client)

        def providers():
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'stats'}) + '\n')
                lines.flush()
                return next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']['providers']

        # The daemon, started with the client named, reloads an edit beside
        # the client's table.
        config.write_text(f'provider = "openai=responses,{self.url} second=responses,{self.url}"\n{sonny_part}')
        deadline = time.monotonic() + 20
        while 'second' not in providers():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        # A mistake in agent's own part is still refused by name.
        config.write_text(f'{sonny_part}[sandbx]\nunreadable = []\n')
        refused = self.agent('ls', *self.store, '--no-spawn', check=False, env=client)
        self.assertEqual(refused.returncode, 1, refused.stderr)
        self.assertIn('unknown table [sandbx]', refused.stderr)

    def test_an_edit_to_the_config_s_providers_applies_without_a_restart(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        base = self.url.removesuffix('/v1')
        config.write_text(f'provider = "openai=responses,{self.url}"\n')

        def stats():
            # Over the socket: the CLI itself refuses a config that does not parse.
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'stats'}) + '\n')
                lines.flush()
                return next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']

        self.agent('stats', *self.store)

        def settled(check):
            deadline = time.monotonic() + 20
            while True:
                current = stats()
                if check(current):
                    return current
                self.assertLess(time.monotonic(), deadline, current.get('provider_reload'))
                time.sleep(0.05)

        before = stats()
        self.assertEqual(sorted(before['providers']), ['openai'])
        self.assertIsNone(before['provider_reload'])
        # A bot runs on openai.
        self.agent('run', *self.store, '--model', 'openai/synthetic-model', '--new', '--bot', 'Bob', 'hello')

        # Adding a provider binds it for the next turns; openai is kept as it was.
        config.write_text(f'provider = "openai=responses,{self.url} second=responses,{self.url}"\n')
        after = settled(lambda s: 'second' in s['providers'])
        self.assertEqual(after['provider_reload']['status'], 'applied')
        self.assertEqual(after['provider_reload']['added'], ['second'])
        self.assertEqual(after['provider_reload']['changed'], [])
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            ready = json.loads(s.makefile('r').readline())
        self.assertEqual(sorted(ready['providers']), ['openai', 'second'], 'a new session is told the new set')
        self.agent('run', *self.store, '--model', 'second/synthetic-model', '--new', '--bot', 'Ann', 'hello')

        # Removing the provider Bob runs on is refused, naming him; the set stays.
        config.write_text(f'provider = "second=responses,{self.url}"\n')
        refused = settled(lambda s: (s['provider_reload'] or {}).get('status') == 'refused')
        self.assertEqual(refused['provider_reload']['error'], 'provider_in_use')
        self.assertIn('Bob', refused['provider_reload']['detail'])
        self.assertNotIn('Ann', refused['provider_reload']['detail'])
        self.assertEqual(sorted(refused['providers']), ['openai', 'second'])

        # A file that does not parse is refused too, and nothing changes.
        config.write_text('provider = \n')
        broken = settled(lambda s: s['provider_reload']['error'] != 'provider_in_use')
        self.assertEqual(broken['provider_reload']['status'], 'refused')
        self.assertEqual(sorted(broken['providers']), ['openai', 'second'])

        # Binding Bob's provider to another API family is refused like a removal.
        config.write_text(f'provider = "openai=anthropic,{base} second=responses,{self.url}"\n')
        retyped = settled(lambda s: s['provider_reload']['error'] == 'provider_in_use')
        self.assertIn('Bob', retyped['provider_reload']['detail'])
        self.assertEqual(retyped['provider_reload']['facts']['providers'], ['openai'])

        # A changed spec binds that provider again; the turn after uses it.
        config.write_text(f'provider = "openai=responses,{self.url} second=responses,{base}/elsewhere/v1"\n')
        changed = settled(lambda s: s['provider_reload']['status'] == 'applied')
        self.assertEqual(changed['provider_reload']['changed'], ['second'])
        self.assertEqual(changed['provider_reload']['added'], [])

    def test_a_provider_the_daemon_s_fallbacks_name_stays_through_an_edit(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        fallbacks = '[fallbacks]\n"openai/*" = "second/synthetic-model"\n'
        config.write_text(f'provider = "openai=responses,{self.url} second=responses,{self.url}"\n{fallbacks}')
        self.agent('stats', *self.store)

        def stats():
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'stats'}) + '\n')
                lines.flush()
                return next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']

        # No agent runs on second, but the daemon's [fallbacks] send to it.
        config.write_text(f'provider = "openai=responses,{self.url}"\n{fallbacks}')
        deadline = time.monotonic() + 20
        while (stats()['provider_reload'] or {}).get('status') != 'refused':
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        refused = stats()
        self.assertEqual(refused['provider_reload']['error'], 'provider_in_use')
        self.assertEqual(refused['provider_reload']['facts'],
                         {'providers': ['second'], 'fallbacks': {'openai/*': 'second/synthetic-model'}})
        self.assertEqual(sorted(refused['providers']), ['openai', 'second'])
        # The same edit with the fallbacks moved off second applies whole.
        moved = '[fallbacks]\n"openai/*" = "openai/synthetic-backup"\n'
        config.write_text(f'provider = "openai=responses,{self.url}"\n{moved}')
        while (stats()['provider_reload'] or {}).get('status') != 'applied':
            self.assertLess(time.monotonic(), deadline + 20)
            time.sleep(0.05)
        applied = stats()
        self.assertEqual(applied['provider_reload']['removed'], ['second'])
        self.assertEqual(applied['provider_reload']['fallbacks'], {'openai/*': 'openai/synthetic-backup'})
        self.assertEqual(sorted(applied['providers']), ['openai'])

    def test_an_account_dropped_from_the_config_is_reported_and_the_rest_kept(self):
        # Two accounts of one provider, keyed from the keys file.
        keys = self.home / '.agent' / 'keys' / 'env'
        keys.parent.mkdir(parents=True)
        keys.write_text('KEY_A=a\nKEY_B=b\n')
        keys.chmod(0o600)
        config = self.home / '.agent' / 'config.toml'
        both = f'openai@KEY_A=responses,{self.url} openai@KEY_B=responses,{self.url}'
        config.write_text(f'provider = "{both}"\n')

        def stats():
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'stats'}) + '\n')
                lines.flush()
                return next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']

        self.agent('run', *self.store, '--model', 'openai/synthetic-model', '--new', '--bot', 'Bob', 'hello')
        self.assertEqual(sorted(stats()['providers']['openai']['instances']), ['openai@KEY_A', 'openai@KEY_B'])
        # One account goes: reported as removed, so held turns are tried
        # again, and the provider stays for its agents on the other.
        config.write_text(f'provider = "openai@KEY_A=responses,{self.url}"\n')
        deadline = time.monotonic() + 20
        while (stats()['provider_reload'] or {}).get('status') != 'applied':
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        reload = stats()['provider_reload']
        self.assertEqual((reload['added'], reload['removed'], reload['changed']), ([], ['openai@KEY_B'], []))
        self.assertNotIn('instances', stats()['providers']['openai'])
        self.agent('run', *self.store, '--bot', 'Bob', 'hello again')

    def test_an_edit_to_the_config_s_fallbacks_applies_without_a_restart(self):
        self.model.models = ('synthetic-model', 'synthetic-backup')
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        provider = f'provider = "openai=responses,{self.url}"\n'
        config.write_text(provider)

        def stats():
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(self.state) + '.sock')
                lines = s.makefile('rw')
                lines.readline()
                lines.write(json.dumps({'id': 1, 'op': 'stats'}) + '\n')
                lines.flush()
                return next(m for m in map(json.loads, lines) if m.get('id') == 1)['result']

        # The content filter stops Bob's model, and no fallback is set: the
        # turn ends on a refusal with the filter's category.
        run = ('run', *self.store, '--model', 'openai/synthetic-model', '--new', '--bot', 'Bob', 'filtered: hello')
        declined = self.agent(*run, check=False)
        self.assertNotEqual(declined.returncode, 0)
        self.assertIn('provider_refusal', declined.stdout + declined.stderr)
        self.assertIn('content_filter', declined.stdout + declined.stderr)
        self.assertIsNone(stats()['provider_reload'])

        # Only [fallbacks] change: applied live, no provider bound again,
        # and the next turn's declined request goes to the fallback.
        config.write_text(provider + '[fallbacks]\n"openai/synthetic-model" = "openai/synthetic-backup"\n')
        deadline = time.monotonic() + 20
        while (stats()['provider_reload'] or {}).get('status') != 'applied':
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        reload = stats()['provider_reload']
        self.assertEqual((reload['added'], reload['removed'], reload['changed']), ([], [], []))
        self.assertEqual(reload['fallbacks'], {'openai/synthetic-model': 'openai/synthetic-backup'})
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            ready = json.loads(s.makefile('r').readline())
        self.assertEqual(ready['fallbacks'], {'openai/synthetic-model': 'openai/synthetic-backup'})
        answered = self.agent('run', *self.store, '--model', 'openai/synthetic-model', '--new', '--bot', 'Ann',
                              'filtered: hello')
        events = [json.loads(line) for line in answered.stdout.splitlines()]
        retry = next(e['data'] for e in events if e['event'] == 'retry')
        self.assertEqual((retry['error'], retry['detail'], retry['fallback']),
                         ('provider_refusal', 'category content_filter', 'openai/synthetic-backup'))
        self.assertIn({'event': 'model_fallback', 'from': 'synthetic-model', 'to': 'synthetic-backup'},
                      [{k: e.get(k) for k in ('event', 'from', 'to')} for e in events])
        self.assertEqual(events[-1]['data']['status'], 'completed')

    def test_providers_given_on_the_command_line_are_not_reloaded(self):
        config = self.home / '.agent' / 'config.toml'
        config.parent.mkdir(exist_ok=True)
        config.write_text(f'provider = "openai=responses,{self.url}"\n')
        self.agent('stats', *self.store, '--provider', f'given=responses,{self.url}')
        config.write_text(f'provider = "other=responses,{self.url}"\n')
        time.sleep(1)
        current = json.loads(self.agent('stats', *self.store).stdout)
        self.assertEqual(sorted(current['providers']), ['given'])
        self.assertIsNone(current['provider_reload'])

    def test_discover_writes_nothing_when_no_provider_lists(self):
        refused = self.agent('models', '--discover', *self.store,
                             '--provider', 'gone=responses,http://127.0.0.1:1/v1', check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn('models_none_listed', refused.stderr)
        self.assertIn('gone: provider_', refused.stderr)
        self.assertFalse(self.catalog.exists(), 'a catalog of refusals is not installed')

    def test_a_fresh_install_names_the_missing_provider_and_stats_starts_its_daemon(self):
        refused = self.agent('stats', *self.store, check=False)
        self.assertEqual(refused.returncode, 2)
        self.assertEqual(json.loads(refused.stderr)['error'], 'provider_required')
        self.assertFalse(self.state.exists())
        stats = json.loads(self.agent('stats', *self.store, '--provider', f'openai=responses,{self.url}').stdout)
        self.assertEqual(stats['active_turns'], 0)
        self.assertTrue(self.state.exists())
        # A command on a bot still never makes a store of its own.
        other = ['--store', str(self.path / 'other.sqlite')]
        missing = self.agent('inspect', *other, '--bot', 'Bob', check=False)
        self.assertEqual(json.loads(missing.stderr)['error'], 'store_not_found')

    def test_discover_writes_nothing_when_rendering_discards_every_model(self):
        url = self.url.removesuffix('/v1') + '/invalid/v1'
        refused = self.agent('models', '--discover', *self.store,
                             '--provider', f'custom=responses,{url}', check=False)
        self.assertEqual(refused.returncode, 1)
        self.assertIn('models_none_listed', refused.stderr)
        self.assertFalse(self.catalog.exists())

    def test_discover_writes_a_first_list_that_clients_and_bots_read(self):
        bare = self.agent('models')
        self.assertEqual(json.loads(bare.stdout), [])
        self.assertIn('agent models --discover', bare.stderr)
        self.assertIn('agent models --discover', self.agent('models', '--pretty').stderr)
        self.assertFalse(self.state.exists(), 'reading the list starts no daemon')

        self.agent('models', '--discover', *self.store, *self.providers)
        text = self.catalog.read_text()
        self.assertIn('openai/synthetic-model  # Synthetic, 4096 context\nopenai/other-model\n', text)
        self.assertRegex(text, r'# gone: provider_\w+')
        # A listing too large for the reply is refused by name; the rest still arrive.
        self.assertIn('# huge: provider_models_limit: ', text)
        self.assertIn('paged/first-model\npaged/second-model\n', text)
        listed = json.loads(self.agent('models').stdout)
        self.assertEqual(listed, [{'id': 'openai/synthetic-model', 'note': 'Synthetic, 4096 context'},
                                  {'id': 'openai/other-model'}, {'id': 'paged/first-model'},
                                  {'id': 'paged/second-model'}])
        # Asked again, nothing changed: the file stays as it is.
        again = self.agent('models', '--discover', *self.store)
        self.assertIn(f'{self.catalog} is up to date', again.stderr)
        self.assertIn('gone: provider_', again.stderr)
        self.assertEqual(self.catalog.read_text(), text)

        # The daemon asked each provider once and keeps the answers, the refused one too.
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(str(self.state) + '.sock')
            lines = s.makefile('rw')
            lines.readline()
            lines.write(json.dumps({'id': 1, 'op': 'provider_models'}) + '\n')
            lines.flush()
            answer = next(m for m in map(json.loads, lines) if m.get('id') == 1)
        self.assertEqual([m['id'] for m in answer['result']['providers']['openai']['models']],
                         ['synthetic-model', 'other-model'])
        self.assertEqual(self.model.listings, 4)

        # A bot reads the same list, and a model nobody listed still runs.
        self.model.models = ('synthetic-model', 'unlisted')
        self.agent('run', *self.store, '--model', 'openai/unlisted', '--new', '--bot', 'Bob',
                   'shell:"$AGENT_BIN" models > seen')
        self.assertEqual(json.loads((self.path / 'seen').read_text()), listed)

        # A terminal is shown what a note says, not what it would do.
        self.list.write_text('openai/synthetic-model  # \x1b[2Jcleared\n')
        self.assertIn('\\u{1b}[2Jcleared', self.agent('models', '--pretty').stdout)
        self.list.unlink()
        os.mkfifo(self.list)
        fifo = self.agent('models', check=False)
        self.assertIn('not a regular file', fifo.stderr)
        self.list.unlink()

        self.list.write_text('openai/synthetic-model\nnot a model\n')
        broken = self.agent('models', check=False)
        self.assertEqual(broken.returncode, 1)
        self.assertIn('models_invalid', broken.stderr)
        self.assertIn('models:2', broken.stderr)
