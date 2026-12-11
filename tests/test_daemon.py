"""Daemon sessions: slow readers, replay lifecycle, shutdown, socket and file ownership."""
import json
import http.server
import threading
import os
import signal
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest

from bench.runtime_client import Client, node_item, serve_args
from bench.socket_client import Connection, SocketClient
from bench.targets import clean_env
from tests.test_runtime import ModelFixture


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class DaemonTests(ModelFixture):
    @staticmethod
    def stop_process(process):
        if process.poll() is None:
            process.kill()
        process.wait(timeout=3)
        for pipe in (process.stdin, process.stdout, process.stderr):
            if pipe is not None:
                pipe.close()

    def test_file_tools_reject_fifos_and_leave_shutdown_responsive(self):
        calls = []
        for path in ('pipe', 'alias', '/dev/null'):
            for tool, args in [('read', {}), ('edit', dict(old='old', new='new')), ('write', dict(content='data'))]:
                calls.append(dict(type='function_call', name=tool, call_id=f'{path}-{tool}',
                                  arguments=json.dumps(dict(path=path, **args))))
        class FilesModel(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                output = calls if request['input'][-1].get('type') != 'function_call_output' else [
                    dict(type='message', role='assistant', content=[dict(type='output_text', text='')])]
                event = dict(type='response.completed', response=dict(status='completed', output=output))
                body = ('data: '+json.dumps(event)+'\n\n').encode()
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        model = http.server.ThreadingHTTPServer(('127.0.0.1', 0), FilesModel)
        worker = threading.Thread(target=model.serve_forever, daemon=True)
        worker.start()
        with tempfile.TemporaryDirectory(dir='/tmp') as directory:
            root = Path(directory)
            os.mkfifo(root/'pipe')
            (root/'alias').symlink_to('pipe')
            client = None
            try:
                client = Client(self.binary, root/'state.db', f'http://127.0.0.1:{model.server_port}/v1', 'read,write,edit')
                client.request('create', bot='Bob', workspace=str(root))
                turn = client.request('submit', bot='Bob', request_id='fifo', prompt='inspect the files')['result']['message']
                terminal = client.finished(turn)
                self.assertEqual(terminal['data']['status'], 'completed')
                events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
                completed = [event for event in events if event['event'] == 'tool_completed']
                self.assertEqual(len(completed), len(calls))
                for event in completed:
                    item = node_item(client, 'Bob', event['data']['node'])['result']
                    self.assertEqual(json.loads(item['output'])['error'], 'file_not_regular')
                self.assertTrue((root/'alias').is_symlink())
                self.assertIn('result', client.request('shutdown'))
                self.assertEqual(client.process.wait(timeout=2), 0)
            finally:
                if client is not None:
                    client.close(kill=True)
                model.shutdown()
                model.server_close()
                worker.join(timeout=2)

    def test_a_provider_without_search_says_so_and_refuses_the_tool(self):
        client = self.client()
        self.assertIs(client.ready['providers']['openai']['web_search'], False)
        refused = client.request('create', bot='Bob', workspace=str(self.path), tools=['echo', 'web_search'])
        self.assertEqual(refused['error'], 'web_search_unavailable')
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), tools=['echo']))

    def test_a_patch_is_a_function_off_openai_and_a_custom_call_is_answered_in_kind(self):
        patch = ('*** Begin Patch\n*** Add File: notes.md\n+# Notes\n'
                 '*** Update File: calc.py\n@@\n-x = 1\n+x = 2\n*** End Patch')
        call = dict(type='custom_tool_call', id='ctc_1', call_id='p1', name='apply_patch', input=patch)
        requests = []
        class PatchModel(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                requests.append(request)
                output = [call] if len(requests) == 1 else [
                    dict(type='message', role='assistant', content=[dict(type='output_text', text='')])]
                event = dict(type='response.completed', response=dict(status='completed', output=output))
                body = ('data: '+json.dumps(event)+'\n\n').encode()
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        model = http.server.ThreadingHTTPServer(('127.0.0.1', 0), PatchModel)
        worker = threading.Thread(target=model.serve_forever, daemon=True)
        worker.start()
        with tempfile.TemporaryDirectory(dir='/tmp') as directory:
            root = Path(directory)
            (root/'calc.py').write_text('x = 1\n')
            client = None
            try:
                client = Client(self.binary, root/'state.db', f'http://127.0.0.1:{model.server_port}/v1', 'apply_patch')
                client.request('create', bot='Bob', workspace=str(root))
                turn = client.request('submit', bot='Bob', request_id='patch', prompt='patch it')['result']['message']
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                # Off OpenAI's own API, declared as a function taking the
                # patch: other endpoints refuse custom tools.
                tool, = requests[0]['tools']
                self.assertEqual((tool['type'], tool['name'], tool['parameters']['required']),
                                 ('function', 'apply_patch', ['input']))
                # A custom call still goes back as the model made it,
                # answered by a custom tool call output.
                *_, sent, answer = requests[1]['input']
                self.assertEqual(sent, call)
                self.assertEqual(answer, dict(type='custom_tool_call_output', call_id='p1',
                                              output='Success. Updated the following files:\nA notes.md\nM calc.py\n'))
                self.assertEqual((root/'notes.md').read_text(), '# Notes\n')
                self.assertEqual((root/'calc.py').read_text(), 'x = 2\n')
            finally:
                if client is not None:
                    client.close(kill=True)
                model.shutdown()
                model.server_close()
                worker.join(timeout=2)

    def test_one_socket_follows_every_bot_and_stats_report_the_fleet(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        for bot in ('Alice', 'Bob'):
            client.request('create', bot=bot, workspace=str(self.path))
        first = client.request('submit', bot='Alice', request_id='a', prompt='hi')['result']['message']
        client.finished(first)
        # A controller follows `*` from a store-wide cursor: replay covers
        # both bots in cursor order, then live events for any bot arrive.
        everyone = Connection(client.socket_path)
        self.addCleanup(everyone.close)
        self.assertEqual(everyone.request('follow', bot='*', after=0)['result']['following'], '*')
        live = everyone.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual([e['bot'] for e in everyone.durable if e['event'] == 'created'], ['Alice', 'Bob'])
        self.assertTrue(any(e['event'] == 'turn_finished' and e['bot'] == 'Alice' for e in everyone.durable))
        self.assertEqual(live['bot'], '*')
        second = client.request('submit', bot='Bob', request_id='b', prompt='hi')['result']['message']
        finished = everyone.receive(lambda e: e.get('event') == 'turn_finished' and e.get('turn') == second)
        self.assertEqual(finished['bot'], 'Bob')
        # Cursors are store-wide, so a reconnect resumes from the last one seen.
        again = Connection(client.socket_path)
        self.addCleanup(again.close)
        again.request('follow', bot='*', after=finished['cursor'])
        again.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual(again.durable, [])
        # Identities created after the replay/live boundary must also arrive.
        client.control.request('create', bot='New')
        created = everyone.receive(lambda e: e.get('event') == 'created' and e.get('bot') == 'New')
        client.control.request('fork', source='Alice', bot='Branch')
        forked = everyone.receive(lambda e: e.get('event') == 'forked' and e.get('bot') == 'Branch')
        for event in (created, forked):
            replay = client.control.request('events', bot=event['bot'], after=0, limit=1)['result']['events']
            self.assertEqual(replay, [event])
        stats = client.request('stats')['result']
        # control, one follower per bot, and the two `*` followers
        self.assertEqual(stats['sessions'], 5)
        self.assertEqual((stats['active_turns'], stats['waiting_turns'], stats['running_processes']), (0, 0, 0))
        provider = stats['providers']['openai']
        loads = stats['transport']['in_flight_by_shard']
        self.assertEqual(loads, [0] * len(loads))
        self.assertEqual(provider['pools'], {'synthetic-model': provider['pools']['synthetic-model']})
        self.assertIsNone(provider['pools']['synthetic-model']['tokens_per_minute'])
        self.assertGreater(stats['store']['jobs'], 0)
        self.assertGreater(stats['store']['bytes'], 0)
        # Every job is counted under the store method it ran, with a
        # latency histogram whose buckets sum to the count.
        operations = stats['store']['operations']
        self.assertEqual(len(stats['store']['buckets_us']), 13)
        for label in ('create', 'begin', 'append', 'finish'):
            self.assertIn(label, operations, sorted(operations))
            self.assertEqual(sum(operations[label]['ran']), operations[label]['count'])
            self.assertEqual(sum(operations[label]['queued']), operations[label]['count'])
            self.assertEqual(sum(operations[label]['answered']), operations[label]['count'])
            self.assertGreaterEqual(operations[label]['slowest_answered_ms'], operations[label]['slowest_ms'])
        self.assertEqual(sum(o['count'] for o in operations.values()), stats['store']['jobs'])
        self.assertEqual(stats['store']['storage_errors'], 0)
        # Every write group is counted once, by size and by its oldest job's
        # wait from queueing to its answer.
        groups = stats['store']['groups']
        self.assertEqual(groups['size_bounds'], [1, 2, 4, 8, 16, 32])
        self.assertEqual(sum(groups['sizes']), groups['count'])
        self.assertEqual(sum(groups['oldest']), groups['count'])
        self.assertGreaterEqual(groups['count'], operations['commit']['count'])
        self.assertGreaterEqual(groups['jobs'], groups['count'])
        self.assertEqual(stats['handles'], {'waiters': 0, 'retained': 0})

    def test_a_follow_that_names_kinds_gets_only_those(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Alice', workspace=str(self.path))
        first = client.request('submit', bot='Alice', request_id='a', prompt='hi')['result']['message']
        client.finished(first)
        # A controller that reads only how turns end leaves the rest, the
        # streamed text most of all, out of its queue, in replay and live.
        ends = Connection(client.socket_path)
        self.addCleanup(ends.close)
        following = ends.request('follow', bot='*', after=0, kinds=['turn_finished'])['result']
        self.assertEqual(following['kinds'], ['turn_finished'])
        ends.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual([(e['event'], e['turn']) for e in ends.durable], [('turn_finished', first)])
        second = client.request('submit', bot='Alice', request_id='b', prompt='hi')['result']['message']
        ends.receive(lambda e: e.get('event') == 'turn_finished' and e.get('turn') == second)
        kinds = {e.get('event') for e in ends.saved + ends.durable if 'bot' in e}
        self.assertEqual(kinds - {'follow_live'}, {'turn_finished'})
        refused = ends.request('follow', bot='*', after=0, kinds=[])
        self.assertEqual(refused['error'], 'invalid_follow_kinds')

    def test_a_follow_that_names_tools_gets_only_their_calls_starting(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Alice', workspace=str(self.path), tools=['echo', 'shell'])
        first = client.request('submit', bot='Alice', request_id='a', prompt='shellecho:true|hi')['result']['message']
        client.finished(first)
        # One call of each tool starts and ends: only the echo's start comes,
        # every end still does, in replay and live.
        calls = Connection(client.socket_path)
        self.addCleanup(calls.close)
        kinds = ['tool_started', 'tool_completed']
        following = calls.request('follow', bot='*', after=0, kinds=kinds, tools=['echo'])['result']
        self.assertEqual(following['tools'], ['echo'])
        calls.receive(lambda e: e.get('event') == 'follow_live')
        said = lambda turn: [(e['event'], e['data'].get('name'), e['data']['call_id'])
                             for e in calls.durable if e.get('turn') == turn]
        ended = [('tool_completed', None, 'shell-1'), ('tool_completed', None, 'echo-1')]
        self.assertEqual(said(first), [('tool_started', 'echo', 'echo-1'), *ended])
        second = client.request('submit', bot='Alice', request_id='b', prompt='shellecho:true|hi')['result']['message']
        calls.receive(lambda e: e.get('event') == 'tool_completed' and e.get('turn') == second
                      and e['data']['call_id'] == 'echo-1')
        self.assertEqual(said(second), [('tool_started', 'echo', 'echo-1'), *ended])
        refused = calls.request('follow', bot='*', after=0, tools=[])
        self.assertEqual(refused['error'], 'invalid_follow_tools')

    def test_a_follow_widened_from_where_a_narrow_replay_ended_repeats_nothing(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Alice', workspace=str(self.path))
        first = client.request('submit', bot='Alice', request_id='a', prompt='hi')['result']['message']
        client.finished(first)
        history = client.request('events', bot='Alice', after=0, limit=256)['result']['events']
        # A rare kind, written first: everything the turn wrote follows it.
        sky = Connection(client.socket_path)
        self.addCleanup(sky.close)
        sky.request('follow', bot='*', after=0, kinds=['created'])
        live = sky.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual([e['event'] for e in sky.durable], ['created'])
        self.assertGreaterEqual(live['cursor'], history[-1]['cursor'])
        # Widened from where the past ended, as a client does once it has
        # drawn it: nothing written before the boundary comes back.
        sky.request('follow', bot='*', after=live['cursor'], kinds=['created', 'turn_started', 'turn_finished'])
        sky.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual([e['event'] for e in sky.durable], ['created'])
        second = client.request('submit', bot='Alice', request_id='b', prompt='hi')['result']['message']
        sky.receive(lambda e: e.get('event') == 'turn_finished' and e.get('turn') == second)
        self.assertEqual({e['turn'] for e in sky.durable if e['event'] != 'created'}, {second})

    def test_a_follow_from_a_time_replays_what_was_written_since(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Alice', workspace=str(self.path))
        first = client.request('submit', bot='Alice', request_id='a', prompt='hi')['result']['message']
        client.finished(first)
        everything = Connection(client.socket_path)
        self.addCleanup(everything.close)
        everything.request('follow', bot='Alice', after=0)
        everything.receive(lambda e: e.get('event') == 'follow_live')
        times = [e['written_ms'] for e in everything.durable]
        self.assertEqual(times, sorted(times))
        # Every event from the second turn's first on, and none before it.
        time.sleep(0.01)
        second = client.request('submit', bot='Alice', request_id='b', prompt='hi')['result']['message']
        client.finished(second)
        later = client.request('events', bot='Alice', after=0, limit=256)['result']['events']
        since = next(e['written_ms'] for e in later if e['turn'] == second)
        recent = Connection(client.socket_path)
        self.addCleanup(recent.close)
        recent.request('follow', bot='Alice', since_ms=since)
        recent.receive(lambda e: e.get('event') == 'follow_live')
        self.assertEqual([e['cursor'] for e in recent.durable],
                         [e['cursor'] for e in later if e['written_ms'] >= since])
        refused = recent.request('follow', bot='Alice', after=1, since_ms=since)
        self.assertEqual(refused['error'], 'invalid_event_page')

    def test_configure_changes_a_bot_and_tells_its_followers(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Ann', workspace=str(self.path), tools=['echo'])
        watcher = Connection(client.socket_path)
        self.addCleanup(watcher.close)
        watcher.request('follow', bot='Ann', after=0)
        watcher.receive(lambda e: e.get('event') == 'follow_live')
        answer = client.request('configure', bot='Ann', instructions='new', model='openai/other',
                                effort='high', approve=['echo'], approver='auto')['result']
        self.assertEqual(answer['changed'], ['gates', 'model', 'instructions'])
        told = watcher.receive(lambda e: e.get('event') == 'configured')
        self.assertEqual((told['bot'], told['changed'], told['durable']), ('Ann', answer['changed'], False))
        ann = client.request('inspect', bot='Ann')['result']
        self.assertEqual((ann['model'], ann['effort'], ann['instructions']), ('other', 'high', 'new'))
        self.assertEqual([g['tag'] for g in ann['gates']], ['auto'])
        # The same request again changes nothing and tells nobody.
        again = client.request('configure', bot='Ann', instructions='new', model='openai/other',
                               effort='high', approve=['echo'], approver='auto')['result']
        self.assertEqual(again['changed'], [])
        self.assertEqual(client.request('configure', bot='Ann', approve=[])['result']['changed'], ['gates'])
        refused = client.request('configure', bot='Ann', effort='low')
        self.assertEqual(refused['error'], 'invalid_effort')
        ann_id = client.request('inspect', bot='Ann')['result']['bot_id']
        client.request('configure', bot='Ann', approve=['echo'], approver='auto')
        bob = client.request('create', bot='Bob', workspace=str(self.path), tools=['echo'],
                             created_by='Ann', created_by_id=ann_id)
        self.assertIn('result', bob, bob)
        # A bot another bot made takes its gate, and configuring it still
        # replaces it: the person overriding decides.
        self.assertEqual([g['tag'] for g in client.request('inspect', bot='Bob')['result']['gates']], ['auto'])
        self.assertEqual(client.request('configure', bot='Bob', approve=[])['result']['changed'], ['gates'])
        self.assertEqual(client.request('inspect', bot='Bob')['result']['gates'], [])

    def test_configure_while_a_turn_runs_is_kept_and_taken_when_it_ends(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        self.addCleanup(self.model.release_headers.set)
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Ann', workspace=str(self.path), tools=['echo'])
        ann_id = client.request('inspect', bot='Ann')['result']['bot_id']
        watcher = Connection(client.socket_path)
        self.addCleanup(watcher.close)
        watcher.request('follow', bot='Ann', after=0)
        watcher.receive(lambda e: e.get('event') == 'follow_live')
        first = client.request('submit', bot='Ann', request_id='one', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        # Accepted while the turn runs: kept, said, and nothing changes yet.
        kept = client.request('configure', bot='Ann', instructions='new', model='openai/other',
                              settings={'cache_ttl': '1h'})
        self.assertEqual(kept['result'], {
            'bot': 'Ann', 'bot_id': ann_id, 'running_turn': first, 'changed': [],
            'configure_pending': {'instructions': 'new', 'model': 'openai/other',
                                  'settings': {'cache_ttl': '1h'}}}, kept)
        # A later one merges over it: newer fields win, settings by name,
        # and a model without an effort drops the effort an older one gave.
        later = client.request('configure', bot='Ann', model='openai/synthetic-model', effort='high',
                               settings={'speed': None})['result']
        self.assertEqual(later['configure_pending'], {
            'instructions': 'new', 'model': 'openai/synthetic-model', 'effort': 'high',
            'settings': {'cache_ttl': '1h', 'speed': None}})
        told = watcher.receive(lambda e: e.get('event') == 'configure_pending')
        # Kept, it is said durably, so a client that attaches later reads it.
        self.assertIn('cursor', told)
        self.assertEqual(told['data'], {'bot_id': ann_id, 'running_turn': first,
                                        'configure_pending': kept['result']['configure_pending']})
        ann = client.request('inspect', bot='Ann')['result']
        self.assertEqual((ann['instructions'], ann['configure_pending']), ('Test agent.', later['configure_pending']))
        # Invalid input is refused at once, not kept.
        self.assertEqual(client.request('configure', bot='Ann', effort='low')['error'], 'invalid_effort')
        # Rules that would reach the turn at once go with the rest: refused
        # with it, they reach nothing.
        rules = {'prefix_rules': [{'pattern': ['mkdir'], 'decision': 'forbidden', 'source': 'test.rules:1'}]}
        refused = client.request('configure', bot='Ann', model='nowhere/model', settings={'rules': rules})
        self.assertEqual(refused['error'], 'provider_unavailable', refused)
        ann = client.request('inspect', bot='Ann')['result']
        self.assertEqual((ann['settings'].get('rules'), ann['configure_pending']), (None, later['configure_pending']))
        queued = client.request('submit', bot='Ann', request_id='two', prompt='again',
                                delivery='queue')['result']['message']
        self.model.release_headers.set()
        client.finished(first)
        # The turn queued behind it starts on what was kept.
        client.finished(queued)
        ann = client.request('inspect', bot='Ann')['result']
        self.assertEqual((ann['instructions'], ann['effort'], ann['settings']['cache_ttl']), ('new', 'high', '1h'))
        self.assertNotIn('configure_pending', ann)
        sent = [self.model.requests.get(timeout=3) for _ in range(self.model.requests.qsize())]
        self.assertEqual(sent[-1]['instructions'], 'new')

    def test_admissions_sent_together_answer_in_order_and_start_once(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        bots = [f'b{n}' for n in range(8)]
        requests = [dict(op='create', bot=bot, workspace=str(self.path), model='openai/synthetic-model',
                         instructions='Test agent.', tools=['echo']) for bot in bots]
        requests += [dict(op='submit', bot=bot, request_id='r1', prompt='hi', delivery='reject') for bot in bots]
        requests += [dict(op='submit', bot='b0', request_id='r1', prompt='hi', delivery='reject'), dict(op='stats')]
        # One write carries every request: each submission sees the creation
        # queued before it, and the replies keep request order.
        together = Connection(client.socket_path)
        self.addCleanup(together.close)
        together.socket.sendall(''.join(json.dumps(dict(id=n, **r)) + '\n' for n, r in enumerate(requests)).encode())
        replies = [together.receive(lambda e: 'id' in e and 'event' not in e) for _ in requests]
        self.assertEqual([r['id'] for r in replies], list(range(len(requests))))
        for reply in replies[:8]:
            self.assertIn('result', reply, reply)
        started = [r['result'] for r in replies[8:16]]
        self.assertEqual([s['duplicate'] for s in started], [False] * 8)
        self.assertEqual(replies[16]['result']['duplicate'], True)
        self.assertEqual(replies[16]['result']['message'], started[0]['message'])
        self.assertEqual(replies[17]['result']['store']['operations']['begin']['count'], 9)
        # The same submission from several clients at once runs once.
        clients = [Connection(client.socket_path) for _ in range(4)]
        for connection in clients:
            self.addCleanup(connection.close)
        line = json.dumps(dict(id=1, op='submit', bot='b7', request_id='r2', prompt='hi', delivery='queue')) + '\n'
        for connection in clients:
            connection.socket.sendall(line.encode())
        answers = [c.receive(lambda e: e.get('id') == 1)['result'] for c in clients]
        self.assertEqual(sorted(a['duplicate'] for a in answers), [False, True, True, True])
        self.assertEqual({a['message'] for a in answers}, {answers[0]['message']})
        everyone = Connection(client.socket_path)
        self.addCleanup(everyone.close)
        everyone.request('follow', bot='*', after=0)
        for turn in {s['message'] for s in started} | {answers[0]['message']}:
            self.assertEqual(everyone.finished(turn)['data']['status'], 'completed')
        self.assertEqual(len([e for e in everyone.durable if e['event'] == 'turn_finished']), 9)

    def slow_sync(self):
        source = Path(__file__).resolve().parents[1] / 'bench/held/slow_sync.c'
        if sys.platform == 'darwin':
            shim = self.path / 'slow_sync.dylib'
            subprocess.run(['cc', '-O2', '-dynamiclib', '-o', shim, source], check=True)
            preload = 'DYLD_INSERT_LIBRARIES'
        elif sys.platform == 'linux':
            shim = self.path / 'slow_sync.so'
            subprocess.run(['cc', '-O2', '-shared', '-fPIC', '-o', shim, source, '-ldl'], check=True)
            preload = 'LD_PRELOAD'
        else:
            self.skipTest('the slow-sync fixture requires Linux or macOS')
        held = self.path / 'sync-ms'
        held.write_text('0')
        return held, {**clean_env(), preload: str(shim), 'SLOW_SYNC_FILE': str(held)}

    def test_a_request_waiting_for_admissions_holds_only_its_own_session(self):
        held, env = self.slow_sync()
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo',
                              env=env)
        self.addCleanup(client.close)
        for bot in ('Ann', 'Bob'):
            self.assertIn('result', client.request('create', bot=bot, workspace=str(self.path), tools=['echo']))
        admitting, waiting, reading = (Connection(client.socket_path) for _ in range(3))
        for connection in (admitting, waiting, reading):
            self.addCleanup(connection.close)
        held.write_text('1500')
        line = lambda n, **request: json.dumps(dict(id=n, **request)) + '\n'
        # A submission is queued until its commit lands; `stats` waits for
        # every admission queued before it, and the session's next request
        # waits for `stats`.
        admitting.socket.sendall(line(1, op='submit', bot='Ann', request_id='r1', prompt='hi', delivery='reject').encode())
        time.sleep(.2)
        waiting.socket.sendall((line(1, op='stats') + line(2, op='inspect', bot='Bob')).encode())
        time.sleep(.2)
        # Another session is served meanwhile.
        began = time.monotonic()
        self.assertIn('result', reading.request('inspect', bot='Bob'))
        self.assertLess(time.monotonic() - began, .75)
        answered = admitting.receive(lambda e: e.get('id') == 1)
        replies = [waiting.receive(lambda e: 'id' in e and 'event' not in e) for _ in range(2)]
        held.write_text('0')
        self.assertIn('result', answered, answered)
        self.assertEqual([r['id'] for r in replies], [1, 2])
        for reply in replies:
            self.assertIn('result', reply, reply)

    def test_a_claim_on_a_slow_disk_holds_only_the_requests_that_look_at_its_turn(self):
        held, env = self.slow_sync()
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo',
                              env=env)
        self.addCleanup(client.close)
        # Bob's call waits for a person's verdict, so his turn parks.
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'],
                                               approve=['shell'], approver='manual',
                                               settings={'approval_hold_ms': 100}))
        self.assertIn('result', client.request('create', bot='Ann', workspace=str(self.path), tools=['echo']))
        turn = client.request('submit', bot='Bob', request_id='t', prompt='shell:printf late')['result']['message']
        deadline = time.monotonic() + 5
        while (stats := client.request('stats')['result'])['active_turns'] or not stats['waiting_turns']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        [approval] = client.request('approvals')['result']['approvals']
        answering, stopping, behind, reading = (Connection(client.socket_path) for _ in range(4))
        for connection in (answering, stopping, behind, reading):
            self.addCleanup(connection.close)
        sync_ms = 2000
        held.write_text(str(sync_ms))
        line = lambda n, **request: json.dumps(dict(id=n, **request)) + '\n'
        # The verdict commits; the turn's claim, a commit as long, goes on
        # once it lands.
        self.assertIn('result', answering.request('answer', bot='Bob', turn=turn, call_id=approval['call_id'],
                                                  request=approval['request'], decision='allow', by='test'))
        time.sleep(.2)
        # An interrupt looks at every running turn: it waits for the claim,
        # and so does the read its session sent behind it, and `stats`,
        # which also looks at every turn, from a session sent after it.
        sent = time.monotonic()
        stopping.socket.sendall((line(1, op='interrupt', bot='Bob', turn=turn)
                                 + line(2, op='inspect', bot='Bob')).encode())
        time.sleep(.1)
        behind.socket.sendall(line(1, op='stats').encode())
        time.sleep(.1)
        # Every other session is answered meanwhile.
        began = time.monotonic()
        self.assertIn('result', reading.request('inspect', bot='Ann'))
        self.assertIn('result', reading.request('turns', bot='Bob'))
        self.assertLess(time.monotonic() - began, sync_ms / 2000)
        replies = []
        for n, (connection, ids) in enumerate(((stopping, 2), (behind, 1))):
            for _ in range(ids):
                reply = connection.receive(lambda e: 'id' in e and 'event' not in e, timeout=4 * sync_ms / 1000)
                replies.append((connection, reply['id'], reply, time.monotonic()))
        held.write_text('0')
        [(_, _, interrupted, _), (_, _, inspected, _), (_, _, counted, _)] = replies
        self.assertEqual([r[1] for r in replies], [1, 2, 1])
        # The interrupt found the claimed turn running, as when the claim
        # held the loop: it stopped it, and the read behind it saw that.
        self.assertIn('result', interrupted, interrupted)
        self.assertGreaterEqual(replies[0][3] - sent, sync_ms / 1000 * .5)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual(len([e for e in events if e['event'] == 'turn_resumed' and e['turn'] == turn]), 1)
        self.assertIn('result', inspected, inspected)
        self.assertNotEqual(inspected['result']['status'], 'waiting')
        # `stats` came after the interrupt and was answered after it.
        self.assertIn('result', counted, counted)
        self.assertLessEqual(replies[0][3], replies[2][3])
        self.assertEqual(counted['result']['waiting_turns'], 0)

    def test_work_set_aside_for_a_claim_never_strands_behind_the_admissions_it_waited_on(self):
        held, env = self.slow_sync()
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo',
                              env=env)
        self.addCleanup(client.close)
        # Bob's call waits for a person's verdict, so his turn parks.
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'],
                                               approve=['shell'], approver='manual',
                                               settings={'approval_hold_ms': 100}))
        self.assertIn('result', client.request('create', bot='Ann', workspace=str(self.path), tools=['echo']))
        turn = client.request('submit', bot='Bob', request_id='t', prompt='shell:printf late')['result']['message']
        deadline = time.monotonic() + 5
        while (stats := client.request('stats')['result'])['active_turns'] or not stats['waiting_turns']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        [approval] = client.request('approvals')['result']['approvals']
        answering, filling, admitting, waiting, late, reading = (Connection(client.socket_path) for _ in range(6))
        following = [Connection(client.socket_path) for _ in range(6)]
        for connection in (answering, filling, admitting, waiting, late, reading, *following):
            self.addCleanup(connection.close)
        sync_ms = 1000
        held.write_text(str(sync_ms))
        line = lambda n, **request: json.dumps(dict(id=n, **request)) + '\n'
        is_reply = lambda e: 'id' in e and 'event' not in e
        # The verdict commits; a creation queued while it syncs takes the
        # next commit, so Bob's claim, made once the verdict lands, queues
        # behind it.
        answering.socket.sendall(line(1, op='answer', bot='Bob', turn=turn, call_id=approval['call_id'],
                                      request=approval['request'], decision='allow', by='test').encode())
        time.sleep(sync_ms / 3000)
        filling.socket.sendall(line(1, op='create', bot='Filler', workspace=str(self.path), model='openai/synthetic-model',
                                    instructions='Test agent.', tools=['echo']).encode())
        self.assertIn('result', answering.receive(is_reply, timeout=4 * sync_ms / 1000))
        # Ann's message commits with the claim. A message for Bob waits
        # for the claim, set aside; follows of Ann wait for the admissions
        # queued before them.
        admitting.socket.sendall(line(1, op='submit', bot='Ann', request_id='a', prompt='hi', delivery='queue').encode())
        waiting.socket.sendall(line(1, op='submit', bot='Bob', request_id='w', prompt='after', delivery='queue').encode())
        for connection in following:
            connection.socket.sendall(line(1, op='follow', bot='Ann').encode())
        for connection in (filling, admitting, *following):
            self.assertIn('result', connection.receive(is_reply, timeout=4 * sync_ms / 1000))
        # The message for Bob is answered once the claim lands, and so is
        # every request after it.
        self.assertIn('result', waiting.receive(is_reply, timeout=4 * sync_ms / 1000))
        held.write_text('0')
        late.socket.sendall(line(1, op='stats').encode())
        self.assertIn('result', late.receive(is_reply, timeout=2))

    def test_a_stdio_daemon_stopped_while_a_request_waits_for_a_claim_exits(self):
        held, env = self.slow_sync()
        client = Client(self.binary, self.path/'state.db', self.url, 'shell',
                        env=env)
        self.addCleanup(lambda: client.close(kill=True))
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path), approve=['shell'],
                                               approver='manual', settings={'approval_hold_ms': 100}))
        turn = client.request('submit', bot='Bob', request_id='t', prompt='shell:printf late')['result']['message']
        deadline = time.monotonic() + 5
        while (stats := client.request('stats')['result'])['active_turns'] or not stats['waiting_turns']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        [approval] = client.request('approvals')['result']['approvals']
        held.write_text('1000')
        # The verdict commits, then the turn's claim; the interrupt behind
        # them is set aside until the claim lands.
        answer = dict(id=100, op='answer', bot='Bob', turn=turn, call_id=approval['call_id'],
                      request=approval['request'], decision='allow', by='test')
        client.process.stdin.write(json.dumps(answer) + '\n'
                                   + json.dumps(dict(id=101, op='interrupt', bot='Bob', turn=turn)) + '\n')
        client.process.stdin.flush()
        self.assertIn('result', client.receive(lambda m: m.get('id') == 100))
        time.sleep(.2)
        client.process.send_signal(signal.SIGTERM)
        # Its output is let go with the rest, so the stdout worker ends.
        self.assertEqual(client.process.wait(timeout=15), 0)
        held.write_text('0')

    def test_large_creations_sent_together_all_answer(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        # Each reply repeats both texts, so 32 replies are twice what one
        # session's output queue holds at once.
        text = 'x' * (64 * 1024)
        creates = [dict(op='create', bot=f'big{n}', workspace=str(self.path), model='openai/synthetic-model',
                        instructions=text, compaction_instructions=text, tools=['echo']) for n in range(32)]
        lines = [dict(id=n, **r) for n, r in enumerate(creates)] + [dict(id=len(creates), op='stats')]
        # A bad id is refused after the admission queued before it.
        lines.insert(1, dict(id=dict(bad=True), op='submit', bot='big0', request_id='r1', prompt='hi', delivery='reject'))
        together = Connection(client.socket_path)
        self.addCleanup(together.close)
        together.socket.sendall(''.join(json.dumps(line) + '\n' for line in lines).encode())
        replies = [together.receive(lambda e: 'id' in e and 'event' not in e) for _ in lines]
        self.assertEqual([r['id'] for r in replies], [0, None, *range(1, len(creates) + 1)])
        self.assertEqual(replies[1]['error'], 'invalid_request_id')
        for reply in replies[:1] + replies[2:-1]:
            self.assertEqual(reply['result']['instructions'], text)
        self.assertIn('result', replies[-1])

    def test_stats_count_shared_transport_once_across_providers(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = threading.Barrier(2)
        self.addCleanup(self.model.release_headers.set)
        client = self.client(extra=('--provider', f'other=responses,{self.url}'))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='one', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        stats = client.request('stats')['result']
        self.assertEqual(sum(stats['transport']['in_flight_by_shard']), 1)
        self.assertEqual(stats['sessions'], 1)
        self.assertEqual(stats['providers']['other'], {'pools': {}})
        self.assertEqual(set(stats['providers']['openai']), {'pools'})
        self.assertIn('synthetic-model', stats['providers']['openai']['pools'])
        self.assertEqual(stats['providers']['openai']['pools']['synthetic-model']['reserved_requests'], 1)
        self.model.release_headers.set()
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            stats = client.request('stats')['result']
            if stats['providers']['openai']['pools']['synthetic-model']['reserved_requests'] == 0:
                break
            time.sleep(.01)
        pool = stats['providers']['openai']['pools']['synthetic-model']
        self.assertEqual(pool['reserved_requests'], 0)
        self.assertNotIn('in_flight', pool)
        self.assertEqual(sum(stats['transport']['in_flight_by_shard']), 1)
        self.model.all_streaming.wait(timeout=3)
        client.finished(turn)
        self.assertEqual(sum(client.request('stats')['result']['transport']['in_flight_by_shard']), 0)

    def test_stats_use_the_opened_database_path_after_alias_changes(self):
        path = self.path/'real.sqlite'
        seed = Client(self.binary, path, self.url, 'echo')
        seed.close()
        alias = self.path/'alias.sqlite'
        alias.symlink_to(path)
        client = Client(self.binary, alias, self.url, 'echo')
        self.addCleanup(client.close)
        client.request('create', bot='Bob')
        wal = Path(str(path)+'-wal')
        self.assertGreater(wal.stat().st_size, 0)
        for remove_alias in (False, True):
            if remove_alias:
                alias.unlink()
            stats = client.request('stats')['result']['store']
            self.assertEqual(stats['bytes'], path.stat().st_size)
            self.assertEqual(stats['wal_bytes'], wal.stat().st_size)

    def test_a_client_that_connects_later_is_greeted_with_the_pause_as_it_holds(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        def greeting():
            with socket.socket(socket.AF_UNIX) as peer:
                peer.settimeout(3)
                peer.connect(str(client.socket_path))
                with peer.makefile('rb') as reader:
                    return json.loads(reader.readline())
        self.assertIsNone(greeting()['paused'])
        pause = client.control.request('pause', reason='look at this', by='calc.a')['result']['pause']
        self.assertEqual(greeting()['paused'], pause)
        client.control.request('resume')
        self.assertIsNone(greeting()['paused'])

    def test_slow_rpc_reader_does_not_delay_other_clients(self):
        client = SocketClient(self.binary, self.path/'state.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.control.request('create', bot='Bob', instructions='x'*65536)
        with socket.socket(socket.AF_UNIX) as slow:
            slow.settimeout(2)
            slow.connect(str(client.socket_path))
            with slow.makefile('rb') as reader:
                self.assertEqual(json.loads(reader.readline())['event'], 'ready')
                slow.sendall(b''.join((json.dumps(dict(id=n, op='inspect', bot='Bob'))+'\n').encode()
                                     for n in range(100)))
                time.sleep(.2)
                start = time.monotonic()
                self.assertIn('result', client.control.request('inspect', bot='Bob'))
                self.assertLess(time.monotonic()-start, 1)
                # Saturation closes the writer even while the peer keeps its read side open.
                while reader.readline():
                    pass

    def test_replacement_follow_stops_old_replay(self):
        path = self.path/'state.db'
        bootstrap = Client(self.binary, path, self.url)
        bootstrap.request('create', bot='Bob')
        bootstrap.close()
        with sqlite3.connect(path) as db:
            db.executemany("INSERT INTO events(bot,turn,kind,data) VALUES ('Bob',NULL,'fixture',?)",
                           [(json.dumps({'text':'x'*1024}),)]*4000)
            last = db.execute('SELECT MAX(id) FROM events').fetchone()[0]
        client = SocketClient(self.binary, path, self.url, 'echo')
        self.addCleanup(client.close)
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(3); peer.connect(str(client.socket_path))
            with peer.makefile('rb') as reader:
                json.loads(reader.readline())
                requests = [dict(id=1, op='follow', bot='Bob', after=0), dict(id=2, op='follow', bot='Bob', after=last),
                            dict(id=3, op='inspect', bot='Bob')]
                peer.sendall(b''.join((json.dumps(r)+'\n').encode() for r in requests))
                acknowledged = False
                while True:
                    event = json.loads(reader.readline())
                    if event.get('id') == 2: acknowledged = True
                    elif acknowledged:
                        self.assertNotEqual(event.get('event'), 'fixture')
                    if event.get('id') == 3: break
                # Drain any scheduled replay, then establish a second response barrier.
                time.sleep(.1)
                peer.sendall(b'{"id":4,"op":"inspect","bot":"Bob"}\n')
                while True:
                    event = json.loads(reader.readline())
                    self.assertNotEqual(event.get('event'), 'fixture')
                    if event.get('id') == 4: break

    def test_stdio_shutdown_releases_an_active_replay(self):
        path = self.path/'state.db'
        client = Client(self.binary, path, self.url)
        client.request('create', bot='Bob', workspace=str(self.path))
        client.close()
        with sqlite3.connect(path) as db:
            db.executemany("INSERT INTO events(bot,turn,kind,data) VALUES ('Bob',NULL,'fixture',?)",
                           [(json.dumps({'text':'x'*1024}),)]*4000)
        client = Client(self.binary, path, self.url)
        self.addCleanup(lambda: client.close(kill=True))
        client.process.stdin.write('{"id":1,"op":"follow","bot":"Bob"}\n{"id":2,"op":"shutdown"}\n')
        client.process.stdin.flush()
        self.assertIn('result', client.receive(lambda m: m.get('id') == 2))
        self.assertEqual(client.process.wait(timeout=3), 0)
        # The process and its database ownership are both released.
        reopened = Client(self.binary, path, self.url)
        self.addCleanup(reopened.close)
        self.assertIn('result', reopened.request('inspect', bot='Bob'))

    def test_a_fresh_daemon_keeps_its_socket_and_store_to_its_owner(self):
        # Whoever connects has every bot, and the store holds every
        # conversation in the clear: the daemon sets the modes itself,
        # whatever umask it was started with.
        mode = lambda path: os.stat(path).st_mode & 0o777
        given = mode(self.path)
        folder = self.path/'fresh'
        loose = os.umask(0o000)
        try:
            client = SocketClient(self.binary, folder/'state.db', self.url, 'echo')
        finally:
            os.umask(loose)
        self.addCleanup(client.close)
        client.control.request('create', bot='first', workspace=str(self.path))
        self.assertEqual(mode(client.socket_path), 0o600)
        self.assertEqual(mode(folder), 0o700)
        for name in ('state.db', 'state.db-wal', 'state.db-shm', 'state.db.owner-lock'):
            self.assertEqual(mode(folder/name), 0o600, name)
        # The folder the daemon was given keeps the mode its maker gave it.
        self.assertEqual(mode(self.path), given)

    def test_a_daemon_that_cannot_list_itself_refuses_to_start(self):
        # As one started inside a sandbox, which can't write ~/.agent: no
        # other daemon's sandbox would keep its store and socket.
        home = self.path/'home'
        (home/'.agent').mkdir(parents=True)
        (home/'.agent/run').write_text('not a folder')
        result = subprocess.run([str(self.binary), *serve_args(self.path/'unlisted.db', self.url)],
                                env={**clean_env(), 'HOME': str(home)}, capture_output=True, text=True, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('daemon_not_listed', result.stderr)
        self.assertIn(str(home/'.agent/run/daemons'), result.stderr)

    def test_socket_collision_preserves_live_owner_and_regular_files(self):
        client = SocketClient(self.binary, self.path/'first.db', self.url, 'echo')
        self.addCleanup(client.close)
        client.control.request('create', bot='first', workspace=str(self.path))
        args = [str(self.binary), *serve_args(self.path/'second.db', self.url), '--socket', str(client.socket_path)]
        second = subprocess.Popen(args, env=clean_env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(self.stop_process, second)
        _, error = second.communicate(timeout=3)
        self.assertNotEqual(second.returncode, 0)
        self.assertIn('socket_already_owned', error)
        connection = Connection(client.socket_path)
        self.addCleanup(connection.close)
        self.assertIn('result', connection.request('inspect', bot='first'))
        # Unrelated files at a configured socket path must never be deleted.
        with tempfile.TemporaryDirectory(dir='/tmp') as td:
            target = Path(td)/'socket'
            target.write_text('keep')
            result = subprocess.run([*args[:-1], str(target)], env=clean_env(), capture_output=True, timeout=3)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(target.read_text(), 'keep')
            target.unlink()
            stale = socket.socket(socket.AF_UNIX)
            stale.bind(str(target)); stale.close()
            process = subprocess.Popen([*args[:-1], str(target)], env=clean_env(), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.addCleanup(self.stop_process, process)
            deadline = time.monotonic()+3
            while True:
                try:
                    with socket.socket(socket.AF_UNIX) as probe:
                        probe.connect(str(target))
                    connection = Connection(target)
                    break
                except (ConnectionRefusedError, FileNotFoundError):
                    if time.monotonic()>deadline: raise
                    time.sleep(.01)
            connection.request('shutdown'); connection.close()
            self.assertEqual(process.wait(timeout=3), 0)
            self.assertFalse(target.exists())
