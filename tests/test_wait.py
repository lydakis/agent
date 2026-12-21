"""Deferred tool results: background commands, peer turn handles, and parked turns."""
import json
import os
import psutil
import queue
import sqlite3
import subprocess
import threading
import time
import unittest
from pathlib import Path

from bench.runtime_client import Client, node_item, poll, serve_args
from bench.socket_client import SocketClient
from bench.targets import clean_env
from tests.test_runtime import ModelFixture, UNTOLD


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class WaitTests(ModelFixture):
    def test_zero_timeout_tool_returns_ready_and_pending_handles(self):
        client = self.client('echo,wait')
        for bot in ('Alice', 'Bob', 'Carol'):
            client.request('create', bot=bot, workspace=str(self.path))
        slow = client.request('submit', bot='Alice', request_id='slow', prompt='wait')['result']
        quick = client.request('submit', bot='Carol', request_id='quick', prompt='hi')['result']
        client.finished(quick['message'])
        turn = client.request('submit', bot='Bob', request_id='poll',
                              prompt=f"waitt:0:{slow['handle']},{quick['handle']}")['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        outcome = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual(outcome['pending'], [slow['handle']])
        self.assertEqual(outcome['results'][quick['handle']]['text'], 'reply:hi')
        self.assertEqual(self.metrics(client, 'Bob', 'wait-1'), {'procs': 0, 'messages': 2, 'ended': 'timeout'})
        self.assertEqual(client.request('stats')['result']['handles'], {'waiters': 0, 'retained': 0})
        client.request('interrupt', bot='Alice', turn=slow['message'])

    def test_retention_applies_when_parked_turns_are_interrupted(self):
        client = self.client('wait', settings={'keep_turns': 1})
        for bot in ('Alice', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='wait')['result']['message']
        for n in range(3):
            turn = client.request('submit', bot='Bob', request_id=str(n),
                                  prompt=f'wait:Alice/{alice}')['result']['message']
            client.receive(lambda e: e.get('event') == 'turn_waiting' and e.get('turn') == turn)
            time.sleep(.03)  # Let the parked task retire; exercise the direct interrupt path.
            interrupted = client.request('interrupt', bot='Bob', turn=turn)['result']
            # Ended in place, not by a task: the view already shows the end.
            self.assertEqual(interrupted['status'], 'interrupted', interrupted)
            self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        page = client.request('events', bot='Bob', after=0, limit=256)['result']
        self.assertEqual([e['turn'] for e in page['events'] if e['event'] == 'turn_finished'], [turn])
        self.assertIn('pruned_before', page)
        self.assertEqual(poll(client, 'Bob', turn)['result']['error'], 'cancelled')
        client.request('interrupt', bot='Alice', turn=alice)

    def test_slow_stdio_wait_reader_gets_disconnect_without_stdin_eof(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='output',
                              prompt="bg:printf '%065536d' 0; printf '%065536d' 0 >&2")['result']['message']
        client.finished(turn)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        client.request('wait', handles=[handle])
        client.close()
        process = subprocess.Popen(
            [str(self.binary), *serve_args(self.path / 'state.sqlite', self.url)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, env=clean_env())
        try:
            self.assertEqual(json.loads(process.stdout.readline())['event'], 'ready')
            # Each response is 128 KiB: stop reading until the 2 MiB queue fills.
            # Keep stdin open, so only the failed delivery can close the session.
            for n in range(64):
                process.stdin.write(json.dumps({'id': n, 'op': 'wait', 'handles': [handle]}) + '\n')
            process.stdin.flush()
            self.assertEqual(process.wait(timeout=2), 1)
            process.stdout.read()  # EOF, even with the input side still open.
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=2)
            process.stdin.close()
            process.stdout.close()

    def test_waiters_share_output_before_and_after_process_completion(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        def background(request, command):
            turn = client.request('submit', bot='Bob', request_id=request, prompt='bg:' + command)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return self.tool_output(client, 'Bob', 'bg-1')['handle']
        output = background('output', "while [ ! -f release ]; do sleep .01; done; printf '%065536d' 0; printf '%065536d' 0 >&2")
        pending = background('pending', 'while [ ! -f finish ]; do sleep .01; done')
        process = psutil.Process(client.process.pid)
        baseline = process.memory_info().rss
        for phase in ('before', 'after'):
            for n in range(128):
                client.process.stdin.write(json.dumps({'id': f'{phase}-{n}', 'op': 'wait',
                                                       'handles': [output, pending]}) + '\n')
            client.process.stdin.flush()
            client.request('bots')  # Dispatch barrier: every wait is registered.
            if phase == 'before':
                (self.path / 'release').touch()
                result = client.request('wait', handles=[output])['result']['results'][output]
                self.assertEqual((len(result['stdout']), len(result['stderr'])), (65536, 65536))
            # Copying the 128 KiB output into each waiter costs 16 MiB per phase.
            # Allow ample allocator noise while rejecting that linear growth.
            self.assertLess(process.memory_info().rss - baseline, 8 * 1024 * 1024, phase)
        self.assertEqual(client.request('wait', handles=[pending], timeout_ms=0)['result']['pending'], [pending])

    def test_a_clean_stop_ends_a_running_background_command_with_what_it_wrote(self):
        client = self.client('echo,shell,wait')
        outputs = self.path / 'outputs'
        client.request('create', bot='Bob', workspace=str(self.path), settings={'outputs': str(outputs)})
        turn = client.request('submit', bot='Bob', request_id='bg',
                              prompt='bg:for i in $(seq 20); do echo line $i; sleep .1; done')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        time.sleep(1.5)
        # The stop ends the command and records its end itself, with what it
        # wrote, instead of leaving the row running for the next start.
        client.close()
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            rows = db.execute('SELECT status,result FROM processes').fetchall()
        self.assertEqual([(status, json.loads(result)['error']) for status, result in rows],
                         [('finished', 'daemon_shutdown')])
        again = self.client('echo,shell,wait')
        result = again.request('wait', handles=[handle])['result']['results'][handle]
        self.assertEqual((result['error'], result['exit_code'], result['success']), ('daemon_shutdown', None, False))
        lines = result['stdout'].splitlines()
        # About 1.5 s of a line each 0.1 s, the last a whole line.
        self.assertGreaterEqual(len(lines), 10, result)
        self.assertLess(len(lines), 20, result)
        self.assertEqual(lines, [f'line {n}' for n in range(1, len(lines) + 1)])
        # Shown whole, as a stream within a preview is: no file is kept.
        self.assertEqual((list(outputs.iterdir()), 'files' in result), ([], False))

    def told_after_restart(self, client, bot):
        """The words of the turn that told `bot` of commands that ended,
        as the model read them, once that turn has finished."""
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        told = [e for e in events if e['event'] == 'accepted' and e['data'].get('origin') == 'background']
        if not told:
            told = [client.receive(lambda m: m.get('event') == 'accepted' and m.get('bot') == bot
                                   and m['data'].get('origin') == 'background', 15)]
        [told] = told
        self.assertEqual(client.finished(told['turn'], timeout=10)['data']['status'], 'completed')
        # Each note the turn took in, as the model read them.
        finished = {}
        while not self.model.requests.empty():
            request = self.model.requests.get_nowait()
            texts = [i['content'][0]['text'] for i in request['input'] if i.get('role') == 'user']
            for text in texts:
                if text.startswith('{"finished"'):
                    finished.update(json.loads(text)['finished'])
        return finished

    def test_an_idle_agent_hears_of_background_commands_a_stop_for_an_upgrade_ended(self):
        # An upgrade stops the older daemon with no grace: each background
        # command still running ends `daemon_shutdown`. No wait was ever
        # going to collect them, so the agent hears in a turn of its own
        # once the daemon is back.
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        handles = []
        for n in range(3):
            turn = client.request('submit', bot='Bob', request_id=f'bg{n}', prompt='bg:sleep 30')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            handles.append(self.tool_output(client, 'Bob', 'bg-1')['handle'])
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        self.assertTrue(client.request('shutdown', grace_ms=0)['result']['shutting_down'])
        self.assertEqual(client.process.wait(timeout=10), 0)
        again = self.client('echo,shell,wait')
        finished = self.told_after_restart(again, 'Bob')
        self.assertEqual(sorted(finished), sorted(handles))
        for handle in handles:
            self.assertEqual(finished[handle]['error'], 'daemon_shutdown', finished)
        # Told once: nothing more comes after another restart.
        again.close()
        third = self.client('echo,shell,wait')
        events = third.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual(sum(e['event'] == 'accepted' and e['data'].get('origin') == 'background'
                             for e in events), 1)

    def test_an_idle_agent_hears_of_background_commands_a_killed_daemon_lost(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 30')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        client.close(kill=True)
        again = self.client('echo,shell,wait')
        finished = self.told_after_restart(again, 'Bob')
        self.assertEqual(list(finished), [handle])
        self.assertEqual(finished[handle]['error'], 'process_lost')

    def test_a_busy_agent_hears_of_background_commands_a_stop_ended_once_its_turn_goes_on_and_ends(self):
        # The agent's turn was waiting on its model when the stop came: it
        # parks, goes on at the next start, and the commands are told at
        # its end, as they are when one ends during a turn.
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 30')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        busy = client.request('submit', bot='Bob', request_id='busy', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.assertTrue(client.request('shutdown', grace_ms=0)['result']['shutting_down'])
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == busy)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        again = self.client('echo,shell,wait')
        self.assertEqual(again.finished(busy, timeout=15)['data']['status'], 'completed')
        finished = self.told_after_restart(again, 'Bob')
        self.assertEqual(list(finished), [handle])
        self.assertEqual(finished[handle]['error'], 'daemon_shutdown')

    def test_a_foreground_command_a_stop_for_an_upgrade_cut_is_answered_when_its_turn_goes_on(self):
        # The command the model is waiting on ends with the daemon: the next
        # start goes on with the turn, and the model reads that the stop cut
        # it, in the call's own result.
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='fg',
                              prompt='shell:echo started > fg-marker; sleep 30')['result']['message']
        deadline = time.monotonic() + 3
        while not (self.path / 'fg-marker').exists() and time.monotonic() < deadline:
            time.sleep(.01)
        self.model.requests.get(timeout=1)
        self.assertTrue(client.request('shutdown', grace_ms=0)['result']['shutting_down'])
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        (self.path / 'fg-marker').unlink()
        again = self.client('echo,shell,wait')
        self.assertEqual(again.finished(turn, timeout=15)['data']['status'], 'completed')
        # Never run again.
        self.assertFalse((self.path / 'fg-marker').exists())
        history = self.model.requests.get(timeout=1)['input']
        [result] = [i for i in history if i.get('type') == 'function_call_output']
        answered = json.loads(result['output'])
        self.assertEqual(answered['error'], 'daemon_shutdown', answered)
        self.assertIn('may have had effects', answered['detail'])
        # A foreground call is answered in its turn, so nothing is told.
        events = again.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertFalse(any(e['event'] == 'accepted' and e['data'].get('origin') == 'background'
                             for e in events))

    def test_a_killed_daemon_leaves_what_a_running_background_command_wrote(self):
        client = self.client('echo,shell,wait')
        outputs = self.path / 'outputs'
        client.request('create', bot='Bob', workspace=str(self.path), settings={'outputs': str(outputs)})
        # 100,000 bytes at once, then a line each 0.1 s.
        command = 'head -c 100000 /dev/zero | tr "\\0" a; echo; for i in $(seq 30); do echo line $i; sleep .1; done'
        turn = client.request('submit', bot='Bob', request_id='bg', prompt='bg:' + command)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        time.sleep(1.5)
        client.close(kill=True)
        again = self.client('echo,shell,wait')
        result = again.request('wait', handles=[handle])['result']['results'][handle]
        self.assertEqual(result['error'], 'process_lost')
        # What went to the file by the kill: at least the first second's,
        # written at once when the command passed its first second.
        [file] = result['files']
        written = Path(file).read_text()
        self.assertTrue(written.startswith('a' * 100000 + '\nline 1\n'), written[100000:])
        lines = written[100001:].splitlines()
        self.assertGreaterEqual(len(lines), 8, written[100000:])
        self.assertEqual(lines, [f'line {n}' for n in range(1, len(lines) + 1)])
        # Past a preview, its ends are shown and the file named, as a
        # finished command's are.
        self.assertTrue(result['stdout'].startswith('a' * 32768 + '\n[... '), result['stdout'][32760:33000])
        self.assertIn('what the daemon read of it before it ended is retained', result['stdout'])
        self.assertTrue(result['stdout'].endswith(f'line {len(lines)}\n'), result['stdout'][-200:])
        self.assertEqual((result['stderr'], result['artifacts']), ('', [f'{turn}/bg-1/stdout']))
        self.assertEqual(Path(file).parent, outputs)

    def test_a_killed_daemon_shows_a_short_lost_output_whole(self):
        client = self.client('echo,shell,wait')
        outputs = self.path / 'outputs'
        client.request('create', bot='Bob', workspace=str(self.path), settings={'outputs': str(outputs)})
        turn = client.request('submit', bot='Bob', request_id='bg', prompt='bg:echo first; sleep 10')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        time.sleep(1.5)
        self.assertEqual((outputs / f'{turn}-bg-1-stdout').read_text(), 'first\n')
        client.close(kill=True)
        again = self.client('echo,shell,wait')
        result = again.request('wait', handles=[handle])['result']['results'][handle]
        # Within a preview it is shown whole and names no file, as a
        # finished command's is, and its file is gone.
        self.assertEqual((result['error'], result['stdout'], result['stderr']), ('process_lost', 'first\n', ''))
        self.assertNotIn('files', result)
        self.assertEqual(list(outputs.iterdir()), [])

    def test_a_turn_parked_on_a_lost_command_gets_what_it_wrote(self):
        client = self.client('echo,shell,wait')
        outputs = self.path / 'outputs'
        client.request('create', bot='Dave', workspace=str(self.path), settings={'outputs': str(outputs)})
        dave = client.request('submit', bot='Dave', request_id='d',
                              prompt='bgwait:echo early; sleep 10')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == dave)
        time.sleep(1.5)
        client.close(kill=True)
        client = self.client('echo,shell,wait')
        # The wait restored at start reads the result with the output its
        # file kept, not the bare loss.
        self.assertEqual(client.finished(dave, timeout=15)['data']['status'], 'completed')
        [result] = self.tool_output(client, 'Dave', 'wait-1')['results'].values()
        self.assertEqual((result['error'], result['stdout']), ('process_lost', 'early\n'))

    def test_a_command_ending_within_its_first_second_never_touches_the_disk(self):
        client = self.client('echo,shell,wait')
        outputs = self.path / 'outputs'
        # Each read by a wait: none is told in a turn of its own.
        client.request('create', bot='Bob', workspace=str(self.path),
                       settings={'outputs': str(outputs), 'quiet_background': True})
        def ran(request, command):
            turn = client.request('submit', bot='Bob', request_id=request, prompt='bg:' + command)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
            return turn, client.request('wait', handles=[handle])['result']['results'][handle]
        _, quick = ran('quick', 'echo hi; sleep .2')
        self.assertEqual((quick['stdout'], quick['exit_code']), ('hi\n', 0))
        self.assertFalse(outputs.exists() and list(outputs.iterdir()))
        # Past its first second with a preview's worth or less: shown whole,
        # its file gone once it ends.
        _, slow = ran('slow', 'echo hi; sleep 1.3; echo there')
        self.assertEqual((slow['stdout'], 'files' in slow), ('hi\nthere\n', False))
        self.assertEqual(list(outputs.iterdir()), [])
        # More than a preview: its file is the one a finished command's
        # output is kept in, whole.
        turn, kept = ran('kept', 'sleep 1.2; head -c 100000 /dev/zero | tr "\\0" b')
        self.assertEqual(kept['files'], [str(outputs / f'{turn}-bg-1-stdout')])
        self.assertEqual(Path(kept['files'][0]).read_text(), 'b' * 100000)
        self.assertIn('the full output is retained', kept['stdout'])

    def test_old_turn_outcomes_use_indexed_event_lookups(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='old', prompt='hello')['result']
        client.finished(turn['message'])
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            for kind in ('turn_finished', 'message'):
                plan = db.execute("EXPLAIN QUERY PLAN SELECT data FROM events WHERE turn=? AND kind=? ORDER BY id DESC LIMIT 1",
                                  (turn['message'], kind)).fetchall()
                self.assertTrue(any('SEARCH events' in row[3] for row in plan), plan)
                self.assertFalse(any('SCAN events' in row[3] for row in plan), plan)
        outcome = client.request('wait', handles=[turn['handle']])['result']['results'][turn['handle']]
        self.assertEqual((outcome['status'], outcome['text']), ('completed', 'reply:hello'))
        # A client's result is the whole turn view: identity, usage and timing.
        self.assertEqual((outcome['handle'], outcome['request_id'], outcome['waiting_on']),
                         (turn['handle'], turn['request_id'], None))
        self.assertGreater(outcome['input_tokens'], 0)
        self.assertGreaterEqual(outcome['finished_ms'], outcome['started_ms'])

    def tool_output(self, client, bot, call_id):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        node = [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == call_id][-1]['data']['node']
        output = node_item(client, bot, node)['result']['output']
        try:
            return json.loads(output)
        except ValueError:
            return output

    def metrics(self, client, bot, call_id):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        return [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == call_id][-1]['data']['metrics']

    def kinds(self, client, bot, turn):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        return [e['event'] for e in events if e.get('turn') == turn]

    def test_background_admission_is_bounded_by_the_process_budget(self):
        client = self.client('echo,shell,wait', extra=('--max-processes', '1'))
        for bot in ('Run', 'Queue', 'Over', 'Later'):
            client.request('create', bot=bot, workspace=str(self.path))
        # One command runs, one may wait behind it, the next is refused as a
        # tool result the model can act on; the turn itself completes.
        running = client.request('submit', bot='Run', request_id='r', prompt='bg:sleep 1.5')['result']['message']
        self.assertEqual(client.finished(running)['data']['status'], 'completed')
        queued = client.request('submit', bot='Queue', request_id='q', prompt='bg:sleep .1')['result']['message']
        self.assertEqual(client.finished(queued)['data']['status'], 'completed')
        # The store counts accepted, unfinished commands; the queue is the
        # subset still waiting for a slot.
        stats = client.request('stats')['result']
        self.assertEqual((stats['running_processes'], stats['queued_processes'], stats['process_limit']), (2, 1, 1))
        over = client.request('submit', bot='Over', request_id='o', prompt='bg:sleep .1')['result']['message']
        self.assertEqual(client.finished(over)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Over', 'bg-1')['error'], 'capacity_exhausted')
        # No process record was made for the refusal; the accepted ones resolve in order.
        handles = [self.tool_output(client, bot, 'bg-1')['handle'] for bot in ('Run', 'Queue')]
        self.assertEqual(handles, ['proc:1', 'proc:2'])
        done = client.request('wait', handles=handles, timeout_ms=10000)['result']
        self.assertEqual(done['pending'], [])
        self.assertEqual([done['results'][h]['exit_code'] for h in handles], [0, 0])
        # The line is free again.
        later = client.request('submit', bot='Later', request_id='l', prompt='bg:true')['result']['message']
        self.assertEqual(client.finished(later)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Later', 'bg-1')['handle'], 'proc:3')
        self.assertEqual(client.request('stats')['result']['queued_processes'], 0)

    def test_background_command_is_collected_by_a_parked_turn(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep .3; printf out; printf err >&2; exit 3')['result']['message']
        self.assertEqual(client.finished(started)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        self.assertTrue(handle.startswith('proc:'))
        waited = client.request('submit', bot='Bob', request_id='w', prompt='wait:' + handle)['result']['message']
        self.assertEqual(client.finished(waited)['data']['status'], 'completed')
        kinds = self.kinds(client, 'Bob', waited)
        self.assertEqual(kinds.index('turn_waiting') + 1, kinds.index('turn_resumed'))
        result = self.tool_output(client, 'Bob', 'wait-1')['results'][handle]
        self.assertEqual((result['stdout'], result['stderr'], result['exit_code']), ('out', 'err', 3))
        # Process results are durable: a second wait returns the same outcome.
        again = client.request('submit', bot='Bob', request_id='w2', prompt='wait:' + handle)['result']['message']
        self.assertEqual(client.finished(again)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-1')['results'][handle]['exit_code'], 3)
        unknown = client.request('submit', bot='Bob', request_id='w3', prompt='wait:proc:999')['result']['message']
        self.assertEqual(client.finished(unknown)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-1')['error'], 'unknown_handle')

    def test_a_fork_cannot_collect_its_sources_background_command(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:printf out')['result']['message']
        self.assertEqual(client.finished(started)['data']['status'], 'completed')
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        client.request('fork', source='Bob', bot='Twin', workspace=str(self.path))
        # The handle is in Twin's history, but the command is Bob's.
        waited = client.request('submit', bot='Twin', request_id='w', prompt='wait:' + handle)['result']['message']
        self.assertEqual(client.finished(waited)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Twin', 'wait-1')['error'], 'handle_unavailable')
        mine = client.request('submit', bot='Bob', request_id='w', prompt='wait:' + handle)['result']['message']
        self.assertEqual(client.finished(mine)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-1')['results'][handle]['stdout'], 'out')
        # A program holding the handle still resolves it.
        self.assertEqual(client.request('wait', handles=[handle])['result']['results'][handle]['stdout'], 'out')

    def test_peer_turn_handles_resolve_with_status_and_text(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='slow')['result']
        self.assertEqual(alice['handle'], f"Alice/{alice['message']}")
        bob = client.request('submit', bot='Bob', request_id='b', prompt='wait:' + alice['handle'])['result']['message']
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'] in ('running', 'waiting'), True)
        self.assertEqual(client.finished(alice['message'])['data']['status'], 'completed')
        self.assertEqual(client.finished(bob)['data']['status'], 'completed')
        result = self.tool_output(client, 'Bob', 'wait-1')['results'][alice['handle']]
        self.assertEqual((result['status'], result['text'], result['turn']), ('completed', 'reply:slow', alice['message']))
        self.assertIsNotNone(result['checkpoint'])
        # The model's copy is the outcome alone; accounting stays out of its context.
        self.assertFalse({'input_tokens', 'bot_id', 'started_ms', 'waiting_on'} & result.keys(), result)
        # Waiting on an already finished turn resolves without parking.
        done = client.request('submit', bot='Bob', request_id='b2', prompt='wait:' + alice['handle'])['result']['message']
        self.assertEqual(client.finished(done)['data']['status'], 'completed')
        self.assertIn('turn_resumed', self.kinds(client, 'Bob', done))
        # A turn cannot wait on itself, and unknown peers are errors, not hangs.
        bad = client.request('submit', bot='Bob', request_id='b3', prompt='wait:Nobody/1')['result']['message']
        self.assertEqual(client.finished(bad)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-1')['results']['Nobody/1']['error'], 'turn_not_found')

    def test_a_turn_handle_keeps_the_answer_a_steer_came_after(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Alice', workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='sayslow:the review')['result']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == alice['message'])
        client.request('submit', bot='Alice', request_id='s', prompt='steer:pause', delivery='steer')
        self.assertEqual(client.finished(alice['message'])['data']['status'], 'completed')
        result = client.request('wait', handles=[alice['handle']])['result']['results'][alice['handle']]
        self.assertEqual((result['text'], result['before_steer']), ('heard', 'the review'))
        # A turn no steer reached has its final text alone.
        plain = client.request('submit', bot='Alice', request_id='p', prompt='hello')['result']
        client.finished(plain['message'])
        result = client.request('wait', handles=[plain['handle']])['result']['results'][plain['handle']]
        self.assertNotIn('before_steer', result)

    def test_timeout_reports_pending_handles_and_interrupt_ends_a_parked_turn(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice', 'Carol'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='wait')['result']
        bob = client.request('submit', bot='Bob', request_id='b', prompt='waitt:300:' + alice['handle'])['result']['message']
        self.assertEqual(client.finished(bob)['data']['status'], 'completed')
        outcome = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual(outcome['pending'], [alice['handle']])
        self.assertTrue(outcome['results'][alice['handle']]['pending'])
        self.assertEqual(self.metrics(client, 'Bob', 'wait-1'), {'procs': 0, 'messages': 1, 'ended': 'timeout'})
        carol = client.request('submit', bot='Carol', request_id='c', prompt='wait:' + alice['handle'])['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == carol)
        self.assertEqual(client.request('inspect', bot='Carol')['result']['status'], 'waiting')
        # A pending turn is shown as it stands, with what it waits for.
        handle = f'Carol/{carol}'
        polled = client.request('wait', handles=[handle, alice['handle']], timeout_ms=0)['result']['results']
        self.assertEqual((polled[handle]['pending'], polled[handle]['status'], polled[handle]['waiting_on']['handles']),
                         (True, 'waiting', [alice['handle']]))
        self.assertEqual((polled[alice['handle']]['status'], polled[alice['handle']]['waiting_on']), ('running', None))
        self.assertEqual(client.request('interrupt', bot='Carol', turn=carol + 1)['error'], 'turn_not_found')
        self.assertEqual(client.request('interrupt', bot='Carol', turn=carol)['result']['status'], 'interrupted')
        self.assertEqual(client.finished(carol)['data']['status'], 'interrupted')
        self.assertEqual(client.request('inspect', bot='Carol')['result']['status'], 'interrupted')
        # The abandoned wait received a cancellation result, so the history stays valid.
        cancelled = self.tool_output(client, 'Carol', 'wait-1')
        self.assertEqual(cancelled['error'], 'cancelled')
        client.request('interrupt', bot='Alice', turn=alice['message'])
        self.assertEqual(client.finished(alice['message'])['data']['status'], 'interrupted')
        # The interrupted parked turn left no uncertain tool; Carol can work again.
        again = client.request('submit', bot='Carol', request_id='c2', prompt='hi')['result']['message']
        self.assertEqual(client.finished(again)['data']['status'], 'completed')

    def test_parked_turns_survive_restart_and_lost_processes_are_reported(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice', 'Dave'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='wait')['result']
        bob = client.request('submit', bot='Bob', request_id='b', prompt='wait:' + alice['handle'])['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == bob)
        # The command keeps running after only the daemon is killed: its write lands later.
        survivor = self.path / 'survived'
        dave = client.request('submit', bot='Dave', request_id='d',
                              prompt='bgwait:sleep 1; printf written > survived')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == dave)
        client.close(kill=True)
        self.assertFalse(survivor.exists())
        client = self.client('echo,shell,wait')
        # Alice's turn was running: the restart continues it, and Bob's wait
        # gets its end.
        self.assertEqual(client.finished(bob, timeout=15)['data']['status'], 'completed')
        self.assertEqual(client.request('inspect', bot='Alice')['result']['status'], 'completed')
        result = self.tool_output(client, 'Bob', 'wait-1')['results'][alice['handle']]
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(client.finished(dave)['data']['status'], 'completed')
        outcome = self.tool_output(client, 'Dave', 'wait-1')
        lost = list(outcome['results'].keys())[0]
        self.assertEqual(outcome['results'][lost]['error'], 'process_lost')
        # process_lost reports ended supervision, not a stopped process.
        deadline = time.monotonic() + 10
        while not survivor.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(survivor.read_text(), 'written')
        # Process ids are store-wide: a new background command never reuses the lost handle.
        fresh = client.request('submit', bot='Dave', request_id='d2', prompt='bg:printf fresh')['result']['message']
        self.assertEqual(client.finished(fresh)['data']['status'], 'completed')
        self.assertNotEqual(self.tool_output(client, 'Dave', 'bg-1')['handle'], lost)
        # No wait collected the fresh command, so Dave is told of its end
        # in a turn of his own before he takes the next.
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')
        relook = client.request('submit', bot='Dave', request_id='d3', prompt='wait:' + lost)['result']['message']
        self.assertEqual(client.finished(relook)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Dave', 'wait-1')['results'][lost]['error'], 'process_lost')

    def model_inputs(self):
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        return requests

    def test_a_steer_wakes_a_parked_wait_and_its_handles_stay_valid(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 1.5; printf done')['result']['message']
        client.finished(started)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        turn = client.request('submit', bot='Bob', request_id='w', prompt='rewait:' + handle)['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')['result']
        self.assertEqual(steer['status'], 'queued')
        done = client.finished(steer['message'])['data']
        self.assertEqual((done['status'], done['turn']), ('taken', turn))
        # The steer says why it was not taken at once: the bot was parked.
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        queued = [e for e in events if e['event'] == 'queued' and e['data'].get('request_id') == 's']
        self.assertEqual(queued[-1]['data']['behind'], 'waiting', queued)
        # The steer reached the bot before the command ended: the wait
        # returned with its handle still pending.
        early = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual((early['pending'], early['steered']), ([handle], True))
        # The bot read the steer after the early result, and waited again.
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        later = self.tool_output(client, 'Bob', 'wait-2')
        self.assertEqual((later['pending'], later['results'][handle]['stdout']), ([], 'done'))
        self.assertNotIn('steered', later)
        self.assertEqual(self.metrics(client, 'Bob', 'wait-1'), {'procs': 1, 'messages': 0, 'ended': 'steer'})
        self.assertEqual(self.metrics(client, 'Bob', 'wait-2'), {'procs': 1, 'messages': 0, 'ended': 'resolved'})
        woken = [r for r in self.model_inputs() if any(i.get('call_id') == 'wait-2' for i in r['input'])][0]
        tail = [i for i in woken['input'] if i.get('call_id') == 'wait-1' or i.get('role') == 'user'][-2:]
        self.assertEqual(tail[0]['type'], 'function_call_output')
        self.assertEqual(tail[1]['content'][0]['text'], 'steer:look')

    def test_steers_taken_together_do_not_wake_the_next_wait(self):
        client = self.client('wait', extra=('--max-active', '2'))
        for bot in ('Alice', 'Bob', 'Carol'):
            client.request('create', bot=bot, workspace=str(self.path))
        gates = {}

        def respond(request, user):
            if user in gates:
                entered, release = gates[user]
                entered.set()
                release.wait(timeout=10)
                return 'done'

        self.model.respond = respond

        def hold(bot):
            entered, release = gates[bot] = threading.Event(), threading.Event()
            self.addCleanup(release.set)
            sent = client.request('submit', bot=bot, request_id='run', prompt=bot, delivery='queue')
            self.assertTrue(entered.wait(timeout=5))
            return sent['result']['handle'], release

        anchor, alice = hold('Alice')
        bob = client.request('submit', bot='Bob', request_id='wait', prompt='rewait:' + anchor)['result']['turn']

        def parked(call):
            client.receive(lambda e: e.get('event') == 'turn_waiting' and e.get('turn') == bob
                           and e['data']['call_id'] == call)

        def steer(key):
            return client.request('submit', bot='Bob', request_id=key,
                                  prompt='steer:' + key, delivery='steer')['result']['message']

        parked('wait-1')
        # Alice and Carol occupy both slots. Neither steer can wake Bob
        # before both arrive, so both are taken at the same boundary.
        _, carol = hold('Carol')
        first, second = steer('one'), steer('two')
        carol.set()
        for message in (first, second):
            self.assertEqual(client.finished(message)['data']['turn'], bob)
        parked('wait-2')
        # A poll's resume queues behind any stray wake still in the line.
        poll = client.request('submit', bot='Carol', request_id='poll', delivery='queue',
                              prompt='waitt:0:' + anchor)['result']['message']
        self.assertEqual(client.finished(poll)['data']['status'], 'completed')
        view = client.request('inspect', bot='Bob')['result']
        self.assertEqual(view['waiting_on']['call_id'], 'wait-2')
        # A fresh steer must still wake the second wait.
        self.assertEqual(client.finished(steer('three'))['data']['turn'], bob)
        parked('wait-3')
        alice.set()
        self.assertEqual(client.finished(bob)['data']['status'], 'completed')
        for call in ('wait-1', 'wait-2'):
            self.assertTrue(self.tool_output(client, 'Bob', call)['steered'])
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-3')['pending'], [])

    def test_an_attached_note_leaves_a_parked_wait_and_a_running_command_alone(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 1; printf done')['result']['message']
        client.finished(started)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        turn = client.request('submit', bot='Bob', request_id='w', prompt='rewait:' + handle)['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        note = client.request('submit', bot='Bob', request_id='n', prompt='fyi', delivery='attach')['result']
        self.assertEqual(note['status'], 'attached')
        # The wait ran to its end, and the note joined the call after it.
        self.assertEqual((client.finished(note['message'])['data']['turn']), turn)
        result = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual((result['pending'], result['results'][handle]['stdout']), ([], 'done'))
        self.assertNotIn('steered', result)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        lifting = client.request('submit', bot='Bob', request_id='l', prompt='liftwait:sleep .8; printf done')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == lifting)
        client.request('submit', bot='Bob', request_id='n2', prompt='fyi', delivery='attach')
        self.assertEqual(client.finished(lifting)['data']['status'], 'completed')
        ran = self.tool_output(client, 'Bob', 'lift-1')
        self.assertEqual(ran['stdout'], 'done')
        self.assertNotIn('steered', ran)

    def test_a_steer_passes_every_wait_in_the_same_response(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 1.5; printf done')['result']['message']
        client.finished(started)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        turn = client.request('submit', bot='Bob', request_id='w', prompt='rewait2:' + handle)['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')['result']
        self.assertEqual(client.finished(steer['message'])['data']['status'], 'taken')
        for call in ('wait-1', 'wait-2'):
            early = self.tool_output(client, 'Bob', call)
            self.assertEqual((early['pending'], early['steered']), ([handle], True))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-3')['results'][handle]['stdout'], 'done')

    def test_a_steer_never_moves_a_running_command(self):
        """As Codex takes a message once the running tool returns: the
        command's own result, then the steer, at the next model request."""
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='l', prompt='liftwait:sleep 1.5; printf done')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        sent = time.monotonic()
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')['result']
        done = client.finished(steer['message'])['data']
        self.assertEqual((done['status'], done['turn']), ('taken', turn))
        # Waited out, not moved to the background.
        self.assertGreater(time.monotonic() - sent, 1.0)
        ran = self.tool_output(client, 'Bob', 'lift-1')
        self.assertEqual((ran['stdout'], ran['exit_code']), ('done', 0))
        self.assertNotIn('steered', ran)
        self.assertNotIn('background', ran)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        took = [r for r in self.model_inputs() if any(i.get('role') == 'user' and i['content'][0]['text'] == 'steer:look'
                                                       for i in r['input'])][0]
        tail = [i for i in took['input'] if i.get('call_id') == 'lift-1' or i.get('role') == 'user'][-2:]
        self.assertEqual(tail[0]['type'], 'function_call_output')
        self.assertEqual(tail[1]['content'][0]['text'], 'steer:look')

    def test_commands_in_one_response_run_together_and_record_in_order(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        # The first ends last: results still go in call order.
        commands = ['sleep .9; printf 1'] + [f'sleep .6; printf {n}' for n in range(2, 7)]
        started = time.monotonic()
        submitted = client.request('submit', bot='Bob', request_id='p', prompt='para:' + '|'.join(commands))['result']
        turn = submitted['message']
        finished = client.finished(turn)['data']
        elapsed = time.monotonic() - started
        self.assertEqual(finished['status'], 'completed')
        # Four at a time: two waves, not six commands in a row.
        self.assertGreater(elapsed, 1.2)
        self.assertLess(elapsed, 3.0)
        ids = [f'para-{n}' for n in range(1, 7)]
        result = client.request('wait', handles=[submitted['handle']])['result']['results'][submitted['handle']]
        self.assertEqual(result['text'], 'echo:' + json.dumps(ids))
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual([e['data']['call_id'] for e in events if e['event'] == 'tool_completed'], ids)
        for n, call in enumerate(ids, 1):
            self.assertEqual(self.tool_output(client, 'Bob', call)['stdout'], str(n))

    def test_a_command_holds_its_turn_30_s_at_most(self):
        # However long its timeout_ms, as Codex's exec_command clamps its
        # yield time: a client's note waits no longer behind it.
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        prompt = 'calls:' + json.dumps([['shell', {'command': 'sleep 35; printf done', 'timeout_ms': 600000}]])
        turn = client.request('submit', bot='Bob', request_id='l', prompt=prompt)['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        note = client.request('submit', bot='Bob', request_id='n', prompt='steer:look', delivery='steer',
                              origin='lookout')['result']['message']
        self.assertEqual(client.finished(note, 40)['data']['status'], 'taken')
        # It moved to the background before its 35 s were up.
        yielded = self.tool_output(client, 'Bob', 'shell-1')
        self.assertEqual((yielded['background'], yielded['yielded']), (True, True))

    def test_a_steered_command_still_yields_on_its_own_time(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='l', prompt='liftyield:sleep 2; printf done')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        yielded = self.tool_output(client, 'Bob', 'lift-1')
        self.assertEqual((yielded['background'], yielded['yielded']), (True, True))
        self.assertNotIn('steered', yielded)
        result = self.tool_output(client, 'Bob', 'wait-2')['results'][yielded['handle']]
        self.assertEqual((result['stdout'], result['exit_code']), ('done', 0))

    def test_a_steer_never_moves_commands_running_together(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='p',
                              prompt='para:sleep 1.5; printf a|sleep 1.5; printf b|printf c')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn
                       and m['data']['call_id'] == 'para-3')
        time.sleep(.2)
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')['result']
        done = client.finished(steer['message'])['data']
        self.assertEqual((done['status'], done['turn']), ('taken', turn))
        for call, said in (('para-1', 'a'), ('para-2', 'b'), ('para-3', 'c')):
            ran = self.tool_output(client, 'Bob', call)
            self.assertEqual(ran['stdout'], said)
            self.assertNotIn('steered', ran)

    def test_a_command_that_ends_soon_after_a_steer_returns_as_usual(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='l', prompt='liftwait:sleep .1; printf quick')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')['result']
        self.assertEqual(client.finished(steer['message'])['data']['status'], 'taken')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'lift-1')['stdout'], 'quick')

    def test_a_steer_for_another_folder_waits_for_the_command_too(self):
        other = self.path / 'other'
        other.mkdir()
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='l', prompt='liftwait:sleep 1; printf done')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:look',
                               workspace=str(other), delivery='steer')['result']['message']
        # It joins the turn as any steer does, once the command ends.
        done = client.finished(steer)['data']
        self.assertEqual((done['status'], done['turn']), ('taken', turn))
        ran = self.tool_output(client, 'Bob', 'lift-1')
        self.assertEqual(ran['stdout'], 'done')
        self.assertNotIn('steered', ran)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_steer_leaves_a_command_waiting_for_a_slot_in_line(self):
        client = self.client('echo,shell,wait', extra=('--max-processes', '1'))
        for bot in ('Hold', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        held = client.request('submit', bot='Hold', request_id='h', prompt='bg:sleep .8')['result']['message']
        client.finished(held)
        turn = client.request('submit', bot='Bob', request_id='l', prompt='liftwait:printf ran')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')
        # It ran once the slot freed, and too quickly to be moved.
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'lift-1')['stdout'], 'ran')
        self.assertEqual(client.request('stats')['result']['queued_processes'], 0)

    def test_a_queued_message_leaves_a_parked_wait_alone(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep .6')['result']['message']
        client.finished(started)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        turn = client.request('submit', bot='Bob', request_id='w', prompt='rewait:' + handle)['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        client.request('submit', bot='Bob', request_id='q', prompt='later', delivery='queue')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        waited = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual((waited['pending'], 'steered' in waited), ([], False))

    def test_calls_after_a_wait_in_the_same_response_run_on_resume(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='slow')['result']
        bob = client.request('submit', bot='Bob', request_id='b', prompt='waitthen:' + alice['handle'])['result']['message']
        self.assertEqual(client.finished(bob)['data']['status'], 'completed')
        kinds = self.kinds(client, 'Bob', bob)
        # The echo planned after the wait completes after the resume, before the next model call.
        self.assertLess(kinds.index('turn_resumed'), len(kinds) - 1)
        self.assertEqual(kinds.count('tool_completed'), 2)
        echoed = self.tool_output(client, 'Bob', 'after-1')
        self.assertEqual(echoed, 'after-the-wait')
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'completed')

    def test_protocol_wait_answers_clients_without_a_turn(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='slow')['result']
        answer = client.request('wait', handles=[alice['handle'], 'proc:12345'], timeout_ms=5000)['result']
        self.assertEqual(answer['pending'], [])
        self.assertEqual(answer['results'][alice['handle']]['text'], 'reply:slow')
        self.assertEqual(answer['results']['proc:12345']['error'], 'unknown_handle')
        again = client.request('submit', bot='Alice', request_id='a2', prompt='wait')['result']
        timed = client.request('wait', handles=[again['handle']], timeout_ms=200)['result']
        self.assertEqual(timed['pending'], [again['handle']])
        client.request('interrupt', bot='Alice', turn=again['message'])
        client.finished(again['message'])

    def test_any_mode_returns_the_first_result_and_keeps_the_rest_valid(self):
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Alice', 'Carol'):
            client.request('create', bot=bot, workspace=str(self.path))
        slow = client.request('submit', bot='Alice', request_id='a', prompt='wait')['result']
        quick = client.request('submit', bot='Carol', request_id='c', prompt='hi')['result']
        # The protocol op answers as soon as one handle resolves.
        first = client.request('wait', handles=[slow['handle'], quick['handle']], any=True, timeout_ms=5000)['result']
        self.assertEqual(first['results'][quick['handle']]['text'], 'reply:hi')
        self.assertEqual(first['pending'], [slow['handle']])
        # The tool does the same and the turn continues with what it got.
        bob = client.request('submit', bot='Bob', request_id='b',
                             prompt=f"waitany:{slow['handle']},{quick['handle']}")['result']['message']
        self.assertEqual(client.finished(bob)['data']['status'], 'completed')
        outcome = self.tool_output(client, 'Bob', 'wait-1')
        self.assertEqual(outcome['pending'], [slow['handle']])
        self.assertEqual(outcome['results'][quick['handle']]['text'], 'reply:hi')
        self.assertEqual(self.metrics(client, 'Bob', 'wait-1'), {'procs': 0, 'messages': 2, 'ended': 'first'})
        # The pending handle stays valid: an all-mode wait still gets it. The
        # fixture holds this turn for five seconds, so read past the helper's
        # default deadline.
        client.process.stdin.write(json.dumps({'id': 'later', 'op': 'wait', 'handles': [slow['handle']],
                                               'timeout_ms': 10000}) + '\n')
        client.process.stdin.flush()
        later = client.receive(lambda m: m.get('id') == 'later', timeout=15)['result']
        self.assertEqual((later['pending'], later['results'][slow['handle']]['text']), ([], 'reply:wait'))

    def test_rejected_wait_preserves_the_rest_of_the_tool_batch(self):
        client = self.client('echo,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='invalid',
                              prompt='waitthen:bad-handle')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.tool_output(client, 'Bob', 'wait-1')['error'], 'invalid_handle')
        self.assertEqual(self.tool_output(client, 'Bob', 'after-1'), 'after-the-wait')

    def test_protocol_wait_rejects_malformed_handles_without_hanging(self):
        client = self.client('echo,wait')
        for handle in ('bad-handle', 'proc:01', 'Bob/+1'):
            with self.subTest(handle=handle):
                result = client.request('wait', handles=[handle], timeout_ms=20)
                self.assertEqual(result['error'], 'invalid_handle')
        self.assertIn('result', client.request('wait', handles=['proc:999']))

    def test_large_wait_response_returns_an_error_and_keeps_connection_usable(self):
        client = self.client('echo,shell,wait')
        handles = []
        for n in range(9):
            bot = f'output-{n}'
            client.request('create', bot=bot, workspace=str(self.path))
            turn = client.request('submit', bot=bot, request_id='output',
                                  prompt="bg:printf '%065536d' 0; printf '%065536d' 0 >&2")['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            handle = self.tool_output(client, bot, 'bg-1')['handle']
            handles.append(handle)
            result = client.request('wait', handles=[handle])['result']['results'][handle]
            self.assertEqual((len(result['stdout']), len(result['stderr'])), (65536, 65536))
        self.assertEqual(client.request('wait', handles=handles)['error'], 'response_size_limit')
        self.assertEqual(client.request('wait', handles=[handles[0]])['result']['pending'], [])

    def test_cancelled_batch_results_match_live_socket_events_and_replay(self):
        client = SocketClient(self.binary, self.path / 'state.sqlite', self.url, 'echo,wait')
        self.addCleanup(client.close)
        for bot in ('Alice', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        alice = client.request('submit', bot='Alice', request_id='a', prompt='wait')['result']
        bob = client.request('submit', bot='Bob', request_id='b',
                             prompt='waitthen:' + alice['handle'])['result']['message']
        client.followers['Bob'].receive(lambda e: e.get('event') == 'turn_waiting')
        client.request('interrupt', bot='Bob', turn=bob)
        self.assertEqual(client.finished(bob)['data']['status'], 'interrupted')
        replay = client.request('events', bot='Bob', after=0, limit=256)['result']
        client.verify_followers({'Bob': replay})
        completed = [e for e in replay['events'] if e['event'] == 'tool_completed']
        self.assertEqual([e['data']['call_id'] for e in completed], ['wait-1', 'after-1'])
        self.assertTrue(all(e['data']['cancelled'] for e in completed))

    def test_fan_out_with_a_tiny_process_budget_never_deadlocks(self):
        # Eight jobs against four slots: four take slots at admission, four
        # fill the line exactly, so nothing is refused and nothing waits forever.
        client = Client(self.binary, self.path / 'state.sqlite', self.url, 'echo,shell,wait', extra=('--max-processes', '4'))
        self.addCleanup(client.close)
        turns = []
        for n in range(8):
            client.request('create', bot=f'parent-{n}', workspace=str(self.path))
            turns.append(client.request('submit', bot=f'parent-{n}', request_id='r',
                                        prompt=f'bgwait:sleep .2; printf done-{n}')['result']['message'])
        deadline = time.monotonic() + 10
        for turn in turns:
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertLess(time.monotonic(), deadline)
        for n in range(8):
            outcome = self.tool_output(client, f'parent-{n}', 'wait-1')
            self.assertEqual(list(outcome['results'].values())[0]['stdout'], f'done-{n}')

    def test_shutdown_releases_pending_protocol_waits_without_stdin_eof(self):
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='bg', prompt='bg:sleep 1')['result']['message']
        client.finished(turn)
        handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
        client.process.stdin.write(json.dumps({'id': 'pending', 'op': 'wait', 'handles': [handle],
                                              'timeout_ms': 60000}) + '\n')
        client.process.stdin.flush()
        try:
            self.assertTrue(client.request('shutdown')['result']['shutting_down'])
            self.assertEqual(client.process.wait(timeout=2), 0)
        finally:
            client.close(kill=True)

    def test_resumptions_obey_capacity_and_stale_queued_turns_are_skipped(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = threading.Event()
        self.model.all_streaming.set()
        self.model.wait_resumed = queue.Queue()
        self.model.release_waiters = threading.Event()
        client = Client(self.binary, self.path / 'state.sqlite', self.url, 'wait', extra=('--max-active', '2'))
        self.addCleanup(client.close)
        self.addCleanup(self.model.release_waiters.set)
        self.addCleanup(self.model.release_headers.set)
        client.request('create', bot='Anchor', workspace=str(self.path))
        anchor = client.request('submit', bot='Anchor', request_id='a', prompt='gate')['result']
        turns = {}
        for n in range(4):
            bot = f'Waiter{n}'
            client.request('create', bot=bot, workspace=str(self.path), instructions=bot)
            deadline = time.monotonic() + 2
            while True:
                result = client.request('submit', bot=bot, request_id='w', prompt='waitgate:' + anchor['handle'])
                if 'result' in result:
                    break
                self.assertEqual(result['error'], 'active_agent_limit')
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.01)
            turn = turns[bot] = result['result']['turn']
            client.receive(lambda e: e.get('event') == 'turn_waiting' and e.get('turn') == turn)
        self.model.release_headers.set()
        live = {self.model.wait_resumed.get(timeout=2) for _ in range(2)}
        with self.assertRaises(queue.Empty):
            self.model.wait_resumed.get(timeout=.2)
        cancelled = next(bot for bot in turns if bot not in live)
        client.request('interrupt', bot=cancelled, turn=turns[cancelled])
        self.assertEqual(client.finished(turns[cancelled])['data']['status'], 'interrupted')
        deleted = next(bot for bot in turns if bot not in live and bot != cancelled)
        client.request('interrupt', bot=deleted, turn=turns[deleted])
        self.assertEqual(client.finished(turns[deleted])['data']['status'], 'interrupted')
        self.assertIn('result', client.request('delete', bot=deleted))
        self.model.release_waiters.set()
        for bot, turn in turns.items():
            if bot not in (cancelled, deleted):
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('inspect', bot=deleted)['error'], 'bot_not_found')
        answer = client.request('submit', bot=cancelled, request_id='fresh', prompt='hello')
        self.assertIn('result', answer, answer)
        fresh = answer['result']['turn']
        self.assertEqual(client.finished(fresh)['data']['status'], 'completed')

    def test_round_budget_survives_parking_and_daemon_restart(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = threading.Event()
        self.model.all_streaming.set()
        self.addCleanup(self.model.release_headers.set)
        client = self.client('wait')
        # The bound is the bot's own setting.
        client.request('create', bot='Anchor', workspace=str(self.path))
        client.request('create', bot='Loop', workspace=str(self.path), settings={**UNTOLD, 'max_rounds': 200})
        anchor = client.request('submit', bot='Anchor', request_id='a', prompt='gate')['result']
        prompt = 'budget:' + anchor['handle']
        turn = client.request('submit', bot='Loop', request_id='loop', prompt=prompt)['result']['message']
        client.receive(lambda e: e.get('event') == 'turn_waiting' and e.get('turn') == turn
                       and e['data']['handles'] == [anchor['handle']], timeout=10)
        client.close(kill=True)
        self.model.release_headers.set()
        client = self.client('wait')
        end = client.receive(lambda e: e.get('event') == 'turn_finished' and e.get('turn') == turn, timeout=10)
        # The limit's last call allows no tool call, so the turn ends on it.
        self.assertEqual(end['data']['status'], 'completed', end)
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get_nowait())
        loop_calls = [r for r in requests if r['input'][0]['content'][0]['text'] == prompt]
        self.assertEqual(len(loop_calls), 200)
        self.assertEqual([r.get('tool_choice') for r in loop_calls][-2:], [None, 'none'])

    def test_background_persistence_failure_disconnects_and_recovers_without_reexecution(self):
        for stage, trigger in (
            ('result', 'BEFORE UPDATE OF result ON processes'),
            ('artifact', 'BEFORE INSERT ON artifacts'),
        ):
            with self.subTest(stage=stage):
                workspace = self.path / stage
                workspace.mkdir()
                database = workspace / 'state.sqlite'
                client = Client(self.binary, database, self.url, 'echo,shell,wait')
                self.addCleanup(lambda c=client: c.close(kill=True))
                client.request('create', bot='Bob', workspace=str(workspace))
                with sqlite3.connect(database) as db:
                    db.execute(f"CREATE TRIGGER reject_completion {trigger} BEGIN "
                               "SELECT RAISE(ABORT, 'synthetic write failure'); END")
                command = "while [ ! -f release ]; do sleep .01; done; printf done >> marker; printf '%070000d' 0"
                started = client.request('submit', bot='Bob', request_id='bg', prompt='bg:' + command)['result']['message']
                self.assertEqual(client.finished(started)['data']['status'], 'completed')
                handle = self.tool_output(client, 'Bob', 'bg-1')['handle']
                waiting = client.request('submit', bot='Bob', request_id='w', prompt='wait:' + handle)['result']['message']
                client.receive(lambda e: e.get('event') == 'turn_waiting' and e.get('turn') == waiting)
                client.process.stdin.write(json.dumps({'id': 'pending', 'op': 'wait', 'handles': [handle]}) + '\n')
                client.process.stdin.flush()
                (workspace / 'release').touch()
                try:
                    self.assertEqual(client.process.wait(timeout=2), 1)
                    with self.assertRaisesRegex(AssertionError, 'runtime exited'):
                        client.receive(lambda e: e.get('id') == 'pending')
                finally:
                    client.close(kill=True)
                with sqlite3.connect(database) as db:
                    self.assertEqual(db.execute('SELECT status,result FROM processes').fetchall(), [('running', None)])
                    self.assertEqual(db.execute('SELECT count(*) FROM artifacts').fetchone()[0], 0)
                    db.execute('DROP TRIGGER reject_completion')
                recovered = Client(self.binary, database, self.url, 'echo,shell,wait')
                self.addCleanup(recovered.close)
                self.assertEqual(recovered.finished(waiting)['data']['status'], 'completed')
                outcome = self.tool_output(recovered, 'Bob', 'wait-1')['results'][handle]
                self.assertEqual(outcome['error'], 'process_lost')
                self.assertEqual((workspace / 'marker').read_text(), 'done')
                # Repaired storage accepts both a fresh result and its overflow.
                fresh = recovered.request('submit', bot='Bob', request_id='fresh',
                                          prompt="bg:printf '%070000d' 0")['result']['message']
                self.assertEqual(recovered.finished(fresh)['data']['status'], 'completed')
                fresh_handle = self.tool_output(recovered, 'Bob', 'bg-1')['handle']
                result = recovered.request('wait', handles=[fresh_handle])['result']['results'][fresh_handle]
                self.assertEqual(result['exit_code'], 0)
                page = recovered.request('artifact', bot='Bob', turn=fresh, call_id='bg-1',
                                         stream='stdout', offset=69996, limit=4)['result']
                self.assertEqual((page['text'], page['total_bytes'], page['done']), ('0000', 70000, True))

    def test_a_fatal_storage_failure_still_answers_admissions_queued_before_it(self):
        database = self.path / 'state.sqlite'
        client = self.client('echo,shell,wait')
        for bot in ('Bob', 'Carol'):
            client.request('create', bot=bot, workspace=str(self.path))
        # The service looks for ready turns once as it starts, and after an
        # end only when the end left a message ready, on its own loop and
        # through the store. A look still to come when the lock below is
        # taken would hold that loop, so it would read the admissions only
        # after the failure: wait for the first.
        def looks(at_least):
            deadline = time.monotonic() + 10
            while True:
                operations = client.request('stats')['result']['store']['operations']
                count = operations.get('next_ready', {}).get('count', 0)
                if count >= at_least:
                    return count
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.01)
        before = looks(1)
        started = client.request('submit', bot='Bob', request_id='bg',
                                 prompt="bg:while [ ! -f release ]; do sleep .01; done; printf done > marker")['result']['message']
        self.assertEqual(client.finished(started)['data']['status'], 'completed')
        # Its end left nothing ready, so no look follows it.
        self.assertEqual(looks(before), before)
        with sqlite3.connect(database) as db:
            db.execute("CREATE TRIGGER reject_completion BEFORE UPDATE OF result ON processes BEGIN "
                       "SELECT RAISE(ABORT, 'synthetic write failure'); END")
        # Hold the write lock: the failing result queues first and the
        # admissions behind it, all before the failure is known. They must
        # all fit the stdio session's output queue together, or the rest
        # wait until after the failure, when nothing admits them:
        # each creation counts its worst-case reply against that queue, so
        # about 17 fit, and eight leave room.
        lock = sqlite3.connect(database, isolation_level=None)
        lock.execute('BEGIN IMMEDIATE')
        try:
            (self.path / 'release').touch()
            deadline = time.monotonic() + 5
            while not (self.path / 'marker').exists():
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.01)
            # Time for the result to queue, then for the daemon to read every
            # admission behind it; both stay well inside SQLite's 5 s busy
            # timeout, so the lock alone decides the order.
            time.sleep(.5)
            lines = [{'id': f'create-{n}', 'op': 'create', 'bot': f'New{n}', 'workspace': str(self.path),
                      'model': client.model, 'instructions': client.instructions, 'tools': client.tools}
                     for n in range(8)]
            lines.append({'id': 'submit', 'op': 'submit', 'bot': 'Carol', 'request_id': 'late', 'prompt': 'hi', 'delivery': 'reject'})
            client.process.stdin.write(''.join(json.dumps(line) + '\n' for line in lines))
            client.process.stdin.flush()
            time.sleep(1)
        finally:
            lock.execute('ROLLBACK')
            lock.close()
        self.assertEqual(client.process.wait(timeout=10), 1)
        replies = {}
        for line in lines:
            reply = client.receive(lambda m, id=line['id']: m.get('id') == id)
            self.assertIn('result', reply)
            replies[line['id']] = reply['result']
        # The submission's turn started, and the failure left it as a crash
        # would, writing nothing more for it: the next start continues it.
        with sqlite3.connect(database) as db:
            status = db.execute("SELECT t.status FROM messages m JOIN turns t ON t.id=m.turn"
                                " WHERE m.request_id='late'").fetchone()[0]
            self.assertEqual(status, 'running')
            self.assertEqual(db.execute("SELECT count(*) FROM bots WHERE name LIKE 'New%'").fetchone()[0], 8)
        with sqlite3.connect(database) as db:
            db.execute("DROP TRIGGER reject_completion")
        client = self.client('echo,shell,wait')
        late = replies['submit']['message']
        self.assertEqual(client.finished(late)['data']['status'], 'completed')
