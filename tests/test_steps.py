"""Daemon steps: a script's calls of its bot's own tools, which the daemon
decides as the same call from the model, runs, records and answers with
what the model would have read (`run_step`)."""
import hashlib
import json
import os
import shutil
import sqlite3
import sys
import tempfile
import time
import unittest
from pathlib import Path

from bench.runtime_client import node_item
from bench.socket_client import Connection, SocketClient
from tests.test_runtime import ModelFixture, alive

ROOT = Path(__file__).resolve().parent.parent
AGENT_TOOLS = ['send_message', 'list_agents', 'pause_agents', 'spawn_agent', 'close_agent']

# A script tool whose daemon steps the bot's own gates judge, each by its
# own tool.
EXEC = {'name': 'exec', 'description': 'Run a script.',
        'parameters': {'type': 'object', 'properties': {'code': {'type': 'string'}},
                       'required': ['code'], 'additionalProperties': False},
        'answered_by': 'sonny', 'steps': True}


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class DaemonStepTests(ModelFixture):
    def script(self, tools='echo,shell', tool=EXEC, settings=None, client=None, bot_tools=None,
               bot_settings=None, **create):
        client = client or self.client(tools, settings=settings)
        if bot_tools is not None:
            create['tools'] = bot_tools
        if bot_settings is not None:
            create['settings'] = bot_settings
        created = client.request('create', bot='Lead', workspace=str(self.path), declare=[tool], **create)
        self.assertIn('result', created, created)
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        return client, turn

    def step(self, client, turn, step='1', name='echo', arguments=None, call_id='script-0'):
        return client.request('run_step', bot='Lead', turn=turn, call_id=call_id, step=step, name=name,
                              arguments={'text': 'hi'} if arguments is None else arguments)

    def ask(self, client, turn, step='1', name='shell', arguments=None, bot='Lead'):
        """Send a run_step without waiting for it; its id, to receive the reply by."""
        client.next_id += 1
        request = dict(id=client.next_id, op='run_step', bot=bot, turn=turn, call_id='script-0',
                       step=step, name=name, arguments=arguments or {'command': 'sleep 30'})
        client.process.stdin.write(json.dumps(request) + '\n')
        client.process.stdin.flush()
        return client.next_id

    def reply(self, client, request, timeout=5):
        return client.receive(lambda m: m.get('id') == request, timeout)

    def answer(self, client, turn, output='done'):
        return client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output=output)

    def events(self, client, turn, kind):
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        return [e['data'] for e in events if e.get('turn') == turn and e['event'] == kind]

    def ended(self, client, turn, call_id, timeout=5):
        deadline = time.monotonic() + timeout
        while True:
            done = [d for d in self.events(client, turn, 'step_completed') if d['call_id'] == call_id]
            if done:
                return done[0]
            self.assertLess(time.monotonic(), deadline, f'{call_id} never ended')
            time.sleep(.02)

    def running(self, client, timeout=5):
        deadline = time.monotonic() + timeout
        while client.request('stats')['result']['steps']['commands'] == 0:
            self.assertLess(time.monotonic(), deadline, 'no step command started')
            time.sleep(.01)

    def test_an_echo_step_runs_at_once_and_answers_what_the_model_would_read(self):
        client, turn = self.script()
        step = self.step(client, turn)
        self.assertEqual(step['result'], {'call_id': 'script-0/1', 'output': 'hi', 'failed': False})
        # Decided and ended as events a judge reads, and a row in the trail.
        [decided] = self.events(client, turn, 'step_decided')
        self.assertEqual({k: decided[k] for k in ('call_id', 'step_of', 'name', 'decision', 'daemon', 'arguments')},
                         {'call_id': 'script-0/1', 'step_of': 'script-0', 'name': 'echo', 'decision': 'allow',
                          'daemon': True, 'arguments': '{"text":"hi"}'})
        [done] = self.events(client, turn, 'step_completed')
        self.assertEqual((done['call_id'], done['step_of'], done.get('failed')), ('script-0/1', 'script-0', None))
        rows = client.request('audit', bot='Lead')['result']['rows']
        [row] = [r for r in rows if r['step'] == '1']
        self.assertEqual((row['tool'], row['approved'], row['outcome'], row['call_id']),
                         ('echo', 'nobody', 'completed', 'script-0'))
        # Steps one after another, each its own.
        self.assertEqual(self.step(client, turn, step='2', arguments={'text': 'again'})['result']['output'], 'again')
        self.assertEqual(self.step(client, turn, step='1')['error'], 'step_exists')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_script_s_steps_are_kept_in_history_with_the_call_they_are_steps_of(self):
        client, turn = self.script()
        self.step(client, turn, arguments={'text': 'one'})
        self.step(client, turn, step='2', name='shell', arguments={'command': 'exit 3'})
        # A step its client runs, kept with what its client says came of it.
        ask = dict(bot='Lead', turn=turn, call_id='script-0', step='3')
        decided = client.request('approve_step', **ask, name='mcp__chat__send', arguments={'text': 'hey'})
        self.assertEqual(decided['result']['decision'], 'allow')
        # Read while the call runs, from the turn: its client's step, with
        # no outcome yet; the daemon's are held till the call ends.
        running = client.request('step_calls', bot='Lead', turn=turn, call_id='script-0')['result']
        self.assertEqual([(s['call_id'], s['name'], 'output' in s) for s in running['steps']],
                         [('script-0/3', 'mcp__chat__send', False)])
        held = client.request('stats')['result']['steps']['held']
        self.assertEqual(held['steps'], 2)
        self.assertGreater(held['bytes'], 0)
        client.request('step_result', **ask, failed=False, output='sent')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['steps']['held'], {'steps': 0, 'bytes': 0})
        # The call's answer in history says it ran steps, which a read of
        # that node gives back in the order they were allowed.
        nodes = client.request('history_nodes', bot='Lead', limit=64)['result']['nodes']
        items = client.request('history_items', bot='Lead', nodes=[n['node'] for n in nodes])['result']['items']
        stepped = [entry for entry in items if 'stepped' in entry]
        self.assertEqual([entry['stepped'] for entry in stepped], [['script-0']])
        node = stepped[0]['node']
        kept = client.request('step_calls', bot='Lead', node=node, call_id='script-0')['result']
        self.assertIsNone(kept['next_after'])
        steps = kept['steps']
        self.assertEqual([(s['call_id'], s['name'], json.loads(s['arguments'])) for s in steps],
                         [('script-0/1', 'echo', {'text': 'one'}), ('script-0/2', 'shell', {'command': 'exit 3'}),
                          ('script-0/3', 'mcp__chat__send', {'text': 'hey'})])
        self.assertEqual((steps[0]['output'], steps[0]['failed']), ('one', False))
        self.assertTrue(steps[1]['failed'])
        self.assertEqual((steps[2]['output'], steps[2]['failed']), ('sent', False))
        # Paged, each page after the last one's step.
        first = client.request('step_calls', bot='Lead', node=node, call_id='script-0', limit=2)['result']
        self.assertEqual([s['call_id'] for s in first['steps']], ['script-0/1', 'script-0/2'])
        rest = client.request('step_calls', bot='Lead', node=node, call_id='script-0',
                              after=first['next_after'])['result']
        self.assertEqual([s['call_id'] for s in rest['steps']], ['script-0/3'])
        # Only the steps of the tools named, paged past those of others.
        named = client.request('step_calls', bot='Lead', node=node, call_id='script-0', limit=1,
                               names=['mcp__chat__send'])['result']
        self.assertEqual(([s['call_id'] for s in named['steps']], named['next_after']), (['script-0/3'], None))
        # The call's answer was told as one that ran steps.
        [completed] = [d for d in self.events(client, turn, 'tool_completed') if d['call_id'] == 'script-0']
        self.assertTrue(completed['stepped'])
        # The model read only the script's answer: no step is an item.
        self.assertFalse(any(entry.get('item', {}).get('call_id', '').startswith('script-0/') for entry in items))
        # Another bot's turn, or a node outside the bot's history, is not
        # its to read.
        client.request('create', bot='Other', workspace=str(self.path))
        for asked, error in [(dict(turn=turn), 'turn_not_found'), (dict(node=node), 'item_not_in_bot_history')]:
            self.assertEqual(client.request('step_calls', bot='Other', call_id='script-0', **asked)['error'], error)
        self.assertEqual(client.request('step_calls', bot='Lead', call_id='script-0')['error'], 'invalid_step_calls')
        # A fork's history holds the node, so the steps go with the node,
        # not the bot: deleting the bot that ran them leaves them to the fork.
        [checkpoint] = [d['checkpoint'] for d in self.events(client, turn, 'turn_finished')]
        client.request('fork', source='Lead', checkpoint=checkpoint, bot='Copy')
        self.assertIn('result', client.request('delete', bot='Lead'))
        items = client.request('history_items', bot='Copy', nodes=[node])['result']['items']
        self.assertEqual([entry['stepped'] for entry in items if 'stepped' in entry], [['script-0']])
        kept = client.request('step_calls', bot='Copy', node=node, call_id='script-0')['result']
        self.assertEqual([s['call_id'] for s in kept['steps']], ['script-0/1', 'script-0/2', 'script-0/3'])
        # Deleting the last bot that holds the node takes them too.
        self.assertIn('result', client.request('delete', bot='Copy'))
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            left = [db.execute(f'SELECT count(*) FROM {table}').fetchone()[0] for table in ('step_calls', 'stepped_calls')]
        self.assertEqual(left, [0, 0])

    def test_wait_and_history_run_as_steps_as_their_direct_calls(self):
        client, turn = self.script(tools='echo,shell,wait,history')
        started = self.step(client, turn, name='shell',
                            arguments={'command': 'sleep 0.3; echo later', 'background': True})['result']
        handle = json.loads(started['output'])['handle']
        # A wait parks until the command ends, holding no task, then reads
        # what a turn's wait would.
        waited = self.step(client, turn, step='2', name='wait', arguments={'handles': [handle]})['result']
        self.assertFalse(waited['failed'], waited)
        said = json.loads(waited['output'])
        self.assertEqual((said['pending'], said['results'][handle]['stdout']), ([], 'later\n'), said)
        # Collected, as a turn's wait collects it: its end is not told to
        # the bot later.
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            told = db.execute('SELECT told FROM processes WHERE id=?', (int(handle.split(':')[1]),)).fetchone()
        self.assertEqual(told, (0,))
        # Out of time, what is still running is pending, the handle good
        # for another wait; and a wait on its own turn is refused.
        long = json.loads(self.step(client, turn, step='3', name='shell',
                                    arguments={'command': 'sleep 30', 'background': True})['result']['output'])
        polled = self.step(client, turn, step='4', name='wait',
                           arguments={'handles': [long['handle']], 'timeout_ms': 0})['result']
        self.assertEqual(json.loads(polled['output'])['pending'], [long['handle']], polled)
        own = self.step(client, turn, step='5', name='wait', arguments={'handles': [f'Lead/{turn}']})['result']
        self.assertTrue(own['failed'])
        self.assertEqual(json.loads(own['output'])['error'], 'invalid_handle')
        stopped = self.step(client, turn, step='6', name='wait',
                            arguments={'handles': [long['handle']], 'terminate': True})['result']
        self.assertIn(long['handle'], json.loads(stopped['output'])['results'], stopped)
        # History reads as the bot, whole pages: its turns listed.
        listed = self.step(client, turn, step='8', name='history', arguments={'bot': 'Lead'})
        self.assertNotIn('error', listed, listed)
        listed = listed['result']
        self.assertFalse(listed['failed'], listed)
        self.assertIn(f'Lead/{turn}', listed['output'])
        found = self.step(client, turn, step='9', name='history', arguments={'query': 'script'})['result']
        self.assertFalse(found['failed'], found)
        decided = [d['name'] for d in self.events(client, turn, 'step_decided')]
        self.assertEqual(decided.count('wait'), 4)
        self.assertEqual(decided.count('history'), 2)
        # A wait still parked when its call is answered ends with it.
        parked = self.ask(client, turn, step='7', name='wait', arguments={'handles': ['Lead/999999']})
        self.answer(client, turn)
        self.assertEqual(self.reply(client, parked)['error'], 'step_stopped')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_shell_step_runs_in_the_turn_s_folder_with_its_environment(self):
        client, turn = self.script()
        step = self.step(client, turn, name='shell',
                         arguments={'command': 'pwd; echo "$AGENT_BOT $AGENT_TURN"; exit 3'})['result']
        self.assertEqual(step['call_id'], 'script-0/1')
        self.assertTrue(step['failed'])
        output = json.loads(step['output'])
        self.assertEqual(output['stdout'].split('\n')[:2], [str(self.path.resolve()), f'Lead {turn}'])
        self.assertEqual((output['exit_code'], output['success']), (3, False))
        self.assertTrue(self.ended(client, turn, 'script-0/1')['failed'])
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_file_steps_read_write_edit_and_patch_in_the_turn_s_folder(self):
        client, turn = self.script(tools='echo,shell,read,write,edit,apply_patch')
        wrote = self.step(client, turn, step='w', name='write',
                          arguments={'path': 'notes.md', 'content': 'one\ntwo\n'})['result']
        self.assertEqual((wrote['output'], wrote['failed']), ('wrote 8 bytes to notes.md', False))
        self.assertEqual((self.path / 'notes.md').read_text(), 'one\ntwo\n')
        edited = self.step(client, turn, step='e', name='edit',
                           arguments={'path': 'notes.md', 'old': 'two', 'new': 'three'})['result']
        self.assertFalse(edited['failed'], edited)
        patch = '*** Begin Patch\n*** Add File: more.md\n+four\n*** End Patch'
        patched = self.step(client, turn, step='p', name='apply_patch', arguments={'input': patch})['result']
        self.assertFalse(patched['failed'], patched)
        self.assertEqual((self.path / 'more.md').read_text(), 'four\n')
        read = self.step(client, turn, step='r', name='read', arguments={'path': 'notes.md'})['result']
        self.assertFalse(read['failed'])
        self.assertIn('three', read['output'])
        self.assertNotIn('two', read['output'])
        # A file the edit cannot find fails as the direct call does.
        missed = self.step(client, turn, step='m', name='edit',
                           arguments={'path': 'notes.md', 'old': 'nowhere', 'new': 'x'})['result']
        self.assertTrue(missed['failed'])
        # Each is decided and ended as its direct call, by its own name.
        decided = [(d['call_id'], d['name']) for d in self.events(client, turn, 'step_decided')]
        self.assertEqual(decided, [('script-0/w', 'write'), ('script-0/e', 'edit'), ('script-0/p', 'apply_patch'),
                                   ('script-0/r', 'read'), ('script-0/m', 'edit')])
        self.assertEqual(len(self.events(client, turn, 'step_completed')), 5)
        # A recorded result is not a step's to read.
        self.assertEqual(self.step(client, turn, step='a', name='read',
                                   arguments={'artifact': 'result/1'})['error'], 'invalid_step')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_read_step_of_a_picture_answers_with_the_picture(self):
        from tests.test_images import png
        (self.path / 'shot.png').write_bytes(png(4, 4))
        client, turn = self.script(tools='echo,read', bot_tools=['read'])
        ran = self.step(client, turn, name='read', arguments={'path': 'shot.png'})['result']
        self.assertTrue(ran['output'].startswith('shot.png: a PNG image, 4×4'), ran)
        [picture] = ran['parts']
        self.assertEqual((picture['type'], picture['media_type']), ('image', 'image/png'))

    def test_a_picture_too_large_for_one_reply_is_kept_whole_under_the_step(self):
        import base64
        from tests.test_images import noise
        heavy = noise(512)
        self.assertLess(len(heavy), 1024 * 1024)
        self.assertGreater(len(heavy) * 4 // 3, 1024 * 1024)
        (self.path / 'noise.png').write_bytes(heavy)
        client, turn = self.script(tools='echo,read', bot_tools=['read'])
        ran = self.step(client, turn, name='read', arguments={'path': 'noise.png'})['result']
        self.assertIn(f'too large for the reply kept as {turn}/script-0/1/picture-1', ran['output'])
        self.assertNotIn('parts', ran)
        data, offset = '', 0
        while True:
            page = client.request('artifact', bot='Lead', turn=turn, call_id='script-0/1',
                                  stream='picture-1', offset=offset)['result']
            data += page['text']
            offset = page['next_offset']
            if page['done']:
                break
        # The very bytes the direct call reads: nothing encoded again.
        self.assertEqual(base64.b64decode(data), heavy)

    def test_a_picture_that_fits_only_beside_a_short_request_id_is_kept_for_a_long_one(self):
        # A picture sized to fit a reply with a short id, not one beside a
        # request id of 128 control characters (six JSON bytes each): its
        # step still answers, the picture kept under the step.
        import struct
        import zlib
        from tests.test_images import png

        def chunk(kind, data):
            return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
        small = png(4, 4)
        encoded = 1024 * 1024 - 900
        size = encoded // 4 * 3
        filler = size - len(small) - 12
        picture = small[:-12] + chunk(b'tEXt', b'k\x00' + b'x' * (filler - 2)) + small[-12:]
        self.assertEqual(len(picture), size)
        (self.path / 'wide.png').write_bytes(picture)
        client, turn = self.script(tools='echo,read', bot_tools=['read'])
        request = '\u0001' * 128
        line = dict(id=request, op='run_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                    name='read', arguments={'path': 'wide.png'})
        client.process.stdin.write(json.dumps(line) + '\n')
        client.process.stdin.flush()
        replied = self.reply(client, request, timeout=10)
        self.assertIn('result', replied, replied)
        ran = replied['result']
        self.assertIn(f'too large for the reply kept as {turn}/script-0/1/picture-1', ran['output'])
        self.assertNotIn('parts', ran)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_sandboxed_bot_s_file_steps_stay_in_its_sandbox(self):
        client, turn = self.script(tools='echo,shell,read,write,web_fetch',
                                   settings={'sandbox': 'workspace-write'})
        inside = self.step(client, turn, step='1', name='write',
                           arguments={'path': 'in.txt', 'content': 'ok'})['result']
        self.assertFalse(inside['failed'], inside)
        outside = self.path.parent / f'{self.path.name}-outside.txt'
        escaped = self.step(client, turn, step='2', name='write',
                            arguments={'path': str(outside), 'content': 'no'})['result']
        self.assertTrue(escaped['failed'], escaped)
        self.assertFalse(outside.exists())
        # Off the network, its web tool is not one it may call.
        fetched = self.step(client, turn, step='3', name='web_fetch', arguments={'url': 'https://example.test/'})
        self.assertEqual(fetched['error'], 'tool_not_available')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_web_fetch_step_reaches_only_the_domains_its_bot_names(self):
        client, turn = self.script(tools='echo,shell,web_fetch',
                                   settings={'sandbox': 'workspace-write', 'network': True,
                                             'domains': {'allowed.test': 'allow'}})
        fetched = self.step(client, turn, name='web_fetch', arguments={'url': 'https://example.test/'})
        self.assertIn('domain_blocked', json.dumps(fetched), fetched)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_sandboxed_turn_s_steps_keep_writing_its_own_folder_after_a_steer_moves_the_bot(self):
        client, turn = self.script(tools='echo,shell,write', settings={'sandbox': 'workspace-write'})
        elsewhere = self.path.parent / f'{self.path.name}-elsewhere'
        elsewhere.mkdir()
        self.addCleanup(shutil.rmtree, elsewhere, True)
        steered = client.request('submit', bot='Lead', request_id='s', prompt='over there',
                                 delivery='steer', expected_turn=turn, workspace=str(elsewhere))
        self.assertEqual(steered['result']['status'], 'queued', steered)
        ran = self.step(client, turn, name='write', arguments={'path': 'here.txt', 'content': 'ok'})['result']
        self.assertFalse(ran['failed'], ran)
        self.assertEqual((self.path / 'here.txt').read_text(), 'ok')
        ran = self.step(client, turn, step='2', name='shell', arguments={'command': 'touch made'})['result']
        self.assertFalse(ran['failed'], ran)
        self.assertTrue((self.path / 'made').exists())
        self.assertFalse((elsewhere / 'here.txt').exists())
        self.answer(client, turn)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_file_step_through_a_link_into_the_workspace_is_judged_where_it_leads(self):
        outside = self.path.parent / f'{self.path.name}-links'
        outside.mkdir()
        self.addCleanup(shutil.rmtree, outside, True)
        (outside / 'ws').symlink_to(self.path)
        client, turn = self.script(tools='echo,write', bot_tools=['write'], approve=['write'],
                                   approver='manual', settings={'sandbox': 'workspace-write'})
        # Spelled outside, it leads into the workspace: confined, no gate asked.
        ran = self.step(client, turn, name='write',
                        arguments={'path': str(outside / 'ws' / 'via.txt'), 'content': 'ok'})['result']
        self.assertFalse(ran['failed'], ran)
        self.assertEqual((self.path / 'via.txt').read_text(), 'ok')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_tool_the_bot_lacks_is_not_a_step_it_may_run(self):
        client, turn = self.script(tools='echo,shell,write', bot_tools=['echo', 'shell'])
        refused = self.step(client, turn, name='write', arguments={'path': 'x', 'content': 'y'})
        self.assertEqual(refused['error'], 'tool_not_available')
        self.assertFalse((self.path / 'x').exists())
        self.answer(client, turn)

    def test_a_step_is_refused_at_once_for_what_it_cannot_be(self):
        client, turn = self.script()
        ask = dict(bot='Lead', turn=turn, call_id='script-0', step='1', name='echo', arguments={'text': 'hi'})
        for change, error in [({'step': 'a b'}, 'invalid_step'), ({'name': 'web_search'}, 'invalid_step'), ({'name': 'read'}, 'invalid_tool_arguments'),
                              ({'name': 'mcp__x__y'}, 'invalid_step'), ({'arguments': []}, 'invalid_step'),
                              ({'arguments': {'nope': 1}}, 'invalid_tool_arguments'),
                              ({'arguments': {'text': 'x' * (768 * 1024)}}, 'step_arguments_limit'),
                              ({'call_id': 'nope'}, 'no_pending_call'), ({'bot': 'Other'}, 'turn_not_found'),
                              ({'call_id': ''}, 'invalid_call_id')]:
            self.assertEqual(client.request('run_step', **(ask | change))['error'], error, change)
        # Siblings have distinct IDs. The same ID cannot be in flight twice.
        request = self.ask(client, turn)
        self.running(client)
        self.assertEqual(client.request('run_step', **ask)['error'], 'step_in_flight')
        self.answer(client, turn)
        self.assertEqual(self.reply(client, request)['error'], 'step_stopped')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('run_step', **ask)['error'], 'stale_turn')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)
        # Nothing was recorded for a step refused at once.
        self.assertEqual([d['call_id'] for d in self.events(client, turn, 'step_decided')], ['script-0/1'])

    def test_outstanding_foreground_steps_overlap_and_a_writer_cannot_be_bypassed(self):
        # Neither shell can succeed unless the other handler has entered.
        # The wire has no flag and the host need not be Sonny.
        client = self.client('echo,shell,write,read', extra=('--max-processes', '4'))
        client, turn = self.script(client=client, tool=EXEC | {'answered_by': 'independent'})
        def barrier(me, other):
            command = (f'touch {me}; i=0; while [ ! -f {other} ]; do '
                       'i=$((i+1)); [ "$i" -lt 150 ] || exit 42; sleep .02; done; '
                       f'echo {me}')
            return self.ask(client, turn, step=me, arguments={'command': command})
        a, b = barrier('a', 'b'), barrier('b', 'a')
        write = self.ask(client, turn, step='writer', name='write', arguments={'path': 'value', 'content': 'now'})
        readers = [self.ask(client, turn, step=f'r{i}', name='read', arguments={'path': 'value'})
                   for i in range(20)]
        for who, request in [('a', a), ('b', b)]:
            ran = self.reply(client, request, timeout=8)['result']
            self.assertFalse(ran['failed'], ran)
            self.assertEqual(json.loads(ran['output'])['stdout'].strip(), who)
        self.assertFalse(self.reply(client, write)['result']['failed'])
        for request in readers:
            self.assertIn('now', self.reply(client, request)['result']['output'])
        completed = [e['call_id'] for e in self.events(client, turn, 'step_completed')]
        self.assertCountEqual(completed[:2], ['script-0/a', 'script-0/b'])
        self.assertEqual(completed[2], 'script-0/writer')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_rejoin_takes_only_the_requested_running_child(self):
        daemon, turn = self.script_for_others('echo,shell')
        asker = Connection(daemon.socket_path)
        self.addCleanup(asker.close)
        for n in (1, 2):
            command = (f'echo {n} >> once; i=0; while [ ! -f release ]; do '
                       'i=$((i+1)); [ "$i" -lt 300 ] || exit 42; sleep .02; done; '
                       f'echo {n}')
            asker.socket.sendall((json.dumps(dict(op='run_step', id=n, bot='Lead', turn=turn,
                                                  call_id='script-0', step=str(n), name='shell',
                                                  arguments={'command': command})) + '\n').encode())
        deadline = time.monotonic() + 4
        while daemon.request('stats')['result']['steps']['commands'] != 2:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        taker = Connection(daemon.socket_path)
        self.addCleanup(taker.close)
        rejoin = dict(op='rejoin_step', bot='Lead', turn=turn, call_id='script-0', step='2')
        taker.socket.sendall((json.dumps(dict(id=3, **rejoin)) + '\n').encode())
        self.assertEqual(asker.receive(lambda m: m.get('id') == 2)['error'], 'step_rejoined')
        (self.path / 'release').touch()
        for socket, request, expected in [(asker, 1, '1'), (taker, 3, '2')]:
            result = socket.receive(lambda m: m.get('id') == request)['result']
            self.assertEqual(json.loads(result['output'])['stdout'].strip(), expected)
        self.assertCountEqual((self.path / 'once').read_text().splitlines(), ['1', '2'])
        self.assertEqual(daemon.request('stats')['result']['steps']['in_flight'], 0)
        self.answer(daemon, turn)
        self.assertEqual(daemon.finished(turn)['data']['status'], 'completed')

    def test_a_pending_write_fences_file_reads_but_not_history(self):
        # A third-party answerer using only the daemon's steps protocol.
        client, turn = self.script(tools='echo,write,read,history', approve=['write'], approver='manual')
        path = self.path / 'target'
        path.write_text('before')
        write = self.ask(client, turn, step='w', name='write', arguments={'path': 'target', 'content': 'after'})
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested')['data']['calls']
        self.assertEqual(call['call_id'], 'script-0/w')
        reads = [self.ask(client, turn, step=f'r{i}', name='read', arguments={'path': 'target'})
                 for i in range(12)]
        history = self.step(client, turn, step='h', name='history', arguments={'bot': 'Lead'})
        self.assertIn(f'Lead/{turn}', history['result']['output'])
        self.assertEqual(path.read_text(), 'before')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], len(reads) + 1)
        self.assertEqual([e['call_id'] for e in self.events(client, turn, 'step_completed')], ['script-0/h'])
        # Rejoining the completed sibling cannot take the gate or any of the readers.
        kept = client.request('rejoin_step', bot='Lead', turn=turn, call_id='script-0', step='h')
        self.assertEqual(kept['result'], history['result'])
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/w', request=1,
                       decision='allow', by='test')
        self.assertFalse(self.reply(client, write)['result']['failed'])
        for i, r in enumerate(reads):
            result = self.reply(client, r)['result']
            self.assertEqual(result['call_id'], f'script-0/r{i}')
            self.assertIn('after', result['output'])
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_answering_a_parent_cancels_every_child_including_queued_siblings(self):
        client, turn = self.script(tools='echo,shell,write,read')
        running = self.ask(client, turn, step='busy')
        self.running(client)
        write = self.ask(client, turn, step='blocked', name='write', arguments={'path': 'never', 'content': 'late'})
        read = self.ask(client, turn, step='next', name='read', arguments={'path': 'never'})
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 3)
        self.assertIn('result', self.answer(client, turn))
        for request in (running, write, read):
            self.assertEqual(self.reply(client, request, timeout=10)['error'], 'step_stopped')
        self.assertFalse((self.path / 'never').exists())
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)

    def test_denied_writer_releases_conflicting_reads_without_permitting_another_writer(self):
        client, turn = self.script(tools='echo,read,write', approve=['write'], approver='manual')
        path = self.path / 'target'
        path.write_text('original')
        one = self.ask(client, turn, step='one', name='write', arguments={'path': 'target', 'content': 'no'})
        client.receive(lambda m: m.get('event') == 'approval_requested')
        read = self.ask(client, turn, step='r', name='read', arguments={'path': 'target'})
        two = self.ask(client, turn, step='two', name='write', arguments={'path': 'target', 'content': 'yes'})
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/one', request=1,
                       decision='deny', reason='no', by='test')
        self.assertEqual(self.reply(client, one)['result']['decision'], 'deny')
        self.assertIn('original', self.reply(client, read)['result']['output'])
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested')['data']['calls']
        self.assertEqual(call['call_id'], 'script-0/two')
        self.assertEqual(path.read_text(), 'original')
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/two', request=1,
                       decision='allow', by='test')
        self.assertFalse(self.reply(client, two)['result']['failed'])
        self.assertEqual(path.read_text(), 'yes')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_step_needs_a_tool_the_bot_may_call_and_a_call_that_takes_steps(self):
        client, turn = self.script(tools='echo')
        self.assertEqual(self.step(client, turn, name='shell', arguments={'command': 'true'})['error'],
                         'tool_not_available')
        self.answer(client, turn)
        client.finished(turn)
        self.setUp()
        client, turn = self.script(tool={k: v for k, v in EXEC.items() if k != 'steps'})
        self.assertEqual(self.step(client, turn)['error'], 'invalid_step')

    def test_a_step_is_decided_as_its_direct_call_would_be(self):
        rules = {'prefix_rules': [{'pattern': ['rm'], 'decision': 'forbidden', 'source': 'default.rules:1'}]}
        client, turn = self.script(settings={'rules': rules})
        refused = self.step(client, turn, name='shell', arguments={'command': 'rm -rf x'})['result']
        self.assertEqual((refused['decision'], refused['failed']), ('deny', True))
        self.assertEqual(json.loads(refused['output'])['error'], 'command_forbidden')
        [decided] = self.events(client, turn, 'step_decided')
        self.assertEqual((decided['decision'], decided['error'], decided.get('denied')),
                         ('deny', 'command_forbidden', None))
        self.assertEqual(self.events(client, turn, 'step_completed'), [])
        # A refused step's name is spent too: one name, one step, while its call lives.
        self.assertEqual(self.step(client, turn, name='shell', arguments={'command': 'ls'})['error'], 'step_exists')
        # A gate that names shell holds a shell step, as it holds the call.
        self.answer(client, turn)
        client.finished(turn)
        self.setUp()
        client, turn = self.script(approve=['shell'], approver='manual')
        request = self.ask(client, turn, arguments={'command': 'echo allowed'})
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested')['data']['calls']
        self.assertEqual((call['call_id'], call['step_of'], call['name'], call['gates']),
                         ('script-0/1', 'script-0', 'shell', ['manual']))
        [listed] = client.request('approvals', bot='Lead')['result']['approvals']
        self.assertTrue(listed['daemon'])
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/1', request=1, decision='allow', by='test')
        ran = self.reply(client, request)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'allowed\n')
        request = self.ask(client, turn, step='2', arguments={'command': 'echo denied'})
        client.receive(lambda m: m.get('event') == 'approval_requested')
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/2', request=1, decision='deny',
                       reason='not now', by='test')
        denied = self.reply(client, request)['result']
        self.assertEqual((denied['decision'], denied['reason'], denied['failed']), ('deny', 'not now', True))
        self.assertEqual(json.loads(denied['output'])['error'], 'approval_denied')
        self.assertEqual([(d['call_id'], d['decision'], d.get('daemon')) for d in self.events(client, turn, 'step_decided')],
                         [('script-0/1', 'allow', True), ('script-0/2', 'deny', True)])
        self.assertEqual([d['call_id'] for d in self.events(client, turn, 'step_completed')], ['script-0/1'])
        self.assertEqual(self.step(client, turn, step='2')['error'], 'step_exists')
        # An echo step no gate names runs at once beside them.
        self.assertEqual(self.step(client, turn, step='3')['result']['output'], 'hi')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_bot_that_never_asks_has_a_held_step_refused(self):
        client, turn = self.script(approve=['shell'], approver='manual', settings={'approval_policy': 'never'})
        refused = self.step(client, turn, name='shell', arguments={'command': 'true'})['result']
        self.assertEqual(json.loads(refused['output'])['error'], 'approval_refused')
        [decided] = self.events(client, turn, 'step_decided')
        self.assertTrue(decided['denied'])
        self.answer(client, turn)
        client.finished(turn)

    def test_the_script_tool_s_gate_judges_its_daemon_steps_only_when_it_says_so(self):
        client, turn = self.script(approve=['exec'], approver='manual')
        self.assertEqual(self.step(client, turn)['result']['output'], 'hi')
        self.answer(client, turn)
        client.finished(turn)
        self.setUp()
        client, turn = self.script(tool=dict(EXEC, gate_daemon_steps=True), approve=['exec'], approver='manual')
        request = self.ask(client, turn, name='echo', arguments={'text': 'judged'})
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested')['data']['calls']
        self.assertEqual((call['call_id'], call['name'], call['gates']), ('script-0/1', 'echo', ['manual']))
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/1', request=1, decision='allow', by='test')
        self.assertEqual(self.reply(client, request)['result']['output'], 'judged')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_the_call_answered_stops_its_step_first(self):
        client, turn = self.script()
        request = self.ask(client, turn)
        self.running(client)
        self.assertIn('result', self.answer(client, turn))
        stopped = self.reply(client, request)
        self.assertEqual((stopped['error'], stopped['detail']), ('step_stopped', 'the call was answered'))
        done = self.ended(client, turn, 'script-0/1')
        self.assertEqual((done['failed'], done['error']), (True, 'step_stopped'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Cut off before its end, its row says so, with the time it ran.
        rows = client.request('audit', bot='Lead')['result']['rows']
        [row] = [r for r in rows if r['step'] == '1']
        self.assertEqual(row['outcome'], 'interrupted')
        self.assertGreaterEqual(row['ms'], 0)

    def test_a_command_step_stops_its_call_s_time_until_it_ends(self):
        # The script's clock stops while its command runs, and so does its
        # call's: a command outlives the call's own time, and no clock
        # kills it. Once it ends the time runs again, and the call, never
        # answered, runs out of it.
        client, turn = self.script(tool=dict(EXEC, expire_ms=1500), settings={'approval_hold_ms': 0})
        request = self.ask(client, turn, arguments={'command': 'sleep 2.5; echo outlived'})
        self.running(client)
        ran = self.reply(client, request, timeout=10)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'outlived\n', ran)
        done = self.ended(client, turn, 'script-0/1')
        self.assertNotIn('error', done)
        self.assertEqual(client.finished(turn, timeout=10)['data']['status'], 'completed')
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        [completed] = [e['data'] for e in events if e.get('turn') == turn and e['event'] == 'tool_completed']
        output = node_item(client, 'Lead', completed['node'])['result']['output']
        self.assertIn('in time', output)

    def test_a_background_command_step_hands_back_a_handle_that_outlives_its_call(self):
        # As a turn's background command: the step answers at once with
        # its handle, the command is the bot's, not the call's, so it runs
        # on past the call's answer, and a wait on the handle reads it.
        client, turn = self.script()
        ran = self.step(client, turn, name='shell',
                        arguments={'command': 'sleep 1; echo apart', 'background': True})['result']
        said = json.loads(ran['output'])
        self.assertEqual(said['background'], True, said)
        handle = said['handle']
        self.assertTrue(handle.startswith('proc:'), said)
        self.ended(client, turn, 'script-0/1')
        self.answer(client, turn, output=handle)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        ended = client.request('wait', handles=[handle], timeout_ms=10_000)['result']['results'][handle]
        self.assertEqual((ended['exit_code'], ended['stdout']), (0, 'apart\n'), ended)
        # Its end is told to the bot, as a direct background command's is.
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')

    def test_a_terminal_step_is_the_bot_s_and_takes_input_from_later_steps_as_its_direct_call(self):
        # Started by one step, typed into by the next, ended on its handle:
        # each decided and recorded as its direct call, by its own name.
        client, turn = self.script(tools='echo,shell,write_stdin,wait')
        started = self.step(client, turn, name='shell',
                            arguments={'command': "read -p 'name? ' n; echo \"hi $n\"", 'tty': True,
                                       'yield_time_ms': 1000})['result']
        said = json.loads(started['output'])
        self.assertEqual((said['running'], said['output']), (True, 'name? '), said)
        handle = said['handle']
        typed = self.step(client, turn, step='2', name='write_stdin',
                          arguments={'handle': handle, 'chars': 'bob\n', 'yield_time_ms': 5000})['result']
        said = json.loads(typed['output'])
        self.assertEqual((said['output'], said['exit_code']), ('bob\nhi bob\n', 0), said)
        decided = [(d['call_id'], d['name'], d['decision']) for d in self.events(client, turn, 'step_decided')]
        self.assertEqual(decided, [('script-0/1', 'shell', 'allow'), ('script-0/2', 'write_stdin', 'allow')])
        self.ended(client, turn, 'script-0/2')
        rows = client.request('audit', bot='Lead')['result']['rows']
        self.assertEqual(sorted((r['step'], r['tool'], r['outcome']) for r in rows if r['step']),
                         [('1', 'shell', 'completed'), ('2', 'write_stdin', 'completed')])
        # Its end was seen in the step's result: a wait reads it, and the
        # bot is told nothing more of it.
        ended = client.request('wait', handles=[handle], timeout_ms=5000)['result']['results'][handle]
        self.assertEqual(ended['exit_code'], 0, ended)
        # One still running is killed by a later step as by a direct call.
        long = json.loads(self.step(client, turn, step='3', name='shell',
                                    arguments={'command': 'sleep 600', 'tty': True,
                                               'yield_time_ms': 0})['result']['output'])
        self.assertTrue(long['running'], long)
        killed = json.loads(self.step(client, turn, step='4', name='write_stdin',
                                      arguments={'handle': long['handle'], 'kill': True})['result']['output'])
        self.assertIn('exit_code', killed)
        # A background command has no terminal: a step says so as the
        # direct call does, and kills it all the same.
        background = json.loads(self.step(client, turn, step='5', name='shell',
                                          arguments={'command': 'sleep 600', 'background': True})
                                ['result']['output'])['handle']
        refused = self.step(client, turn, step='6', name='write_stdin', arguments={'handle': background})['result']
        self.assertIn('not_a_terminal', refused['output'])
        stopped = self.step(client, turn, step='7', name='write_stdin',
                            arguments={'handle': background, 'kill': True})['result']
        self.assertIn('"stopped":true', stopped['output'])
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('processes', bot='Lead')['result']['processes'], [])

    def test_a_terminal_poll_step_past_the_hold_parks_until_the_terminal_ends_or_its_time_runs_out(self):
        # As a turn's poll: past the bot's hold it holds no task and no
        # timer, only a waiter on the handles' schedule, and is answered
        # by the terminal's end or the poll's time.
        client, turn = self.script(tools='echo,shell,write_stdin', settings={'approval_hold_ms': 100})
        started = json.loads(self.step(client, turn, name='shell', arguments={
            'command': 'printf ready; while [ ! -f release ]; do sleep .01; done; printf done',
            'tty': True, 'yield_time_ms': 1000})['result']['output'])
        self.assertEqual((started['output'], started['running']), ('ready', True), started)
        handle = started['handle']
        request = self.ask(client, turn, step='2', name='write_stdin',
                           arguments={'handle': handle, 'yield_time_ms': 30000})
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['handles']['waiters'] == 0:
            self.assertLess(time.monotonic(), deadline, 'the poll never parked')
            time.sleep(.01)
        # Parked, it holds no process slot.
        self.assertEqual(client.request('stats')['result']['steps']['commands'], 0)
        (self.path / 'release').touch()
        ended = json.loads(self.reply(client, request, timeout=10)['result']['output'])
        self.assertEqual((ended['output'], ended['exit_code'], ended['handle']), ('done', 0, handle), ended)
        self.assertEqual(client.request('stats')['result']['handles']['waiters'], 0)
        # One whose time runs out reports the terminal still running.
        handle = json.loads(self.step(client, turn, step='3', name='shell', arguments={
            'command': 'sleep 600', 'tty': True, 'yield_time_ms': 0})['result']['output'])['handle']
        lapsed = json.loads(self.step(client, turn, step='4', name='write_stdin',
                                      arguments={'handle': handle, 'yield_time_ms': 400})['result']['output'])
        self.assertEqual((lapsed['output'], lapsed['running'], lapsed['handle']), ('', True, handle), lapsed)
        # A parked one is stopped with its call, its waiter let go.
        request = self.ask(client, turn, step='5', name='write_stdin',
                           arguments={'handle': handle, 'yield_time_ms': 30000})
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['handles']['waiters'] == 0:
            self.assertLess(time.monotonic(), deadline, 'the poll never parked')
            time.sleep(.01)
        self.answer(client, turn)
        self.assertEqual(self.reply(client, request)['error'], 'step_stopped')
        self.assertEqual(client.request('stats')['result']['handles']['waiters'], 0)
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)

    def test_a_detached_step_outlives_its_call_on_a_handle_of_the_bot_s(self):
        client, turn = self.script()
        ran = self.step(client, turn, name='shell',
                        arguments={'command': 'exec sleep 30', 'detach': True})['result']
        said = json.loads(ran['output'])
        self.assertEqual(said['detached'], True, said)
        self.addCleanup(lambda: os.kill(said['pid'], 9) if alive(said['pid']) else None)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Listed as the bot's, under its own name, past its call's answer.
        [listed] = client.request('processes', bot='Lead')['result']['processes']
        self.assertEqual((listed['handle'], listed['kind'], listed['command'], listed['pid']),
                         (said['handle'], 'detached', 'exec sleep 30', said['pid']))
        self.assertTrue(alive(said['pid']))
        stopped = client.request('stop_process', bot='Lead', handle=said['handle'])['result']
        self.assertEqual(stopped['stopped'], True)
        waited = client.request('wait', handles=[said['handle']], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][said['handle']]['error'], 'stopped')

    def test_the_tools_op_marks_every_tool_a_step_but_those_kept_direct(self):
        client = self.client('echo,shell')
        listed = {t['name']: t['step'] for t in client.request('tools')['result']['tools']}
        # Only the provider's own: wait and history are steps too.
        self.assertEqual({name for name, step in listed.items() if not step}, {'web_search'})
        self.assertLessEqual({'write_stdin', 'wait', 'history', *AGENT_TOOLS},
                             {name for name, step in listed.items() if step})
        client.close()

    def test_agent_tools_run_as_steps_made_as_the_calling_bot_and_turn(self):
        daemon = 'echo,shell,' + ','.join(AGENT_TOOLS)
        client = self.client(daemon)
        client.request('create', bot='Peer', workspace=str(self.path), tools=['echo'])
        client, turn = self.script(client=client, bot_tools=['echo', 'shell', *AGENT_TOOLS])
        # A message sent from a script reads as the turn whose script sent it,
        # and steers, as the same call made directly does.
        sent = self.step(client, turn, step='m', name='send_message',
                         arguments={'to': 'Peer', 'message': 'from a script'})['result']
        self.assertFalse(sent['failed'], sent)
        handle = json.loads(sent['output'])['handle']
        self.assertTrue(handle.startswith('Peer/'), handle)
        client.finished(int(handle.rsplit('/', 1)[1]))
        [message] = client.request('messages', bot='Peer', after=0)['result']['messages']
        self.assertEqual((message['from'], message['delivery']), ({'bot': 'Lead', 'turn': turn}, 'steer'))
        # Keyed by the step, so the same step made again sends nothing new.
        key = hashlib.sha256(b'script-0/m').hexdigest()[:32]
        again = client.request('submit', bot='Peer', request_id=f'tool-{turn}-{key}', prompt='from a script',
                               delivery='steer', **{'from': {'bot': 'Lead', 'turn': turn}})
        self.assertTrue(again['result']['duplicate'], again)
        listed = json.loads(self.step(client, turn, step='l', name='list_agents', arguments={})['result']['output'])
        self.assertLessEqual({'Lead', 'Peer'}, {bot['name'] for bot in listed['bots']})
        # An agent a script makes is the calling bot's, in its folder.
        made = self.step(client, turn, step='s', name='spawn_agent',
                         arguments={'name': 'Helper', 'message': 'start'})['result']
        self.assertFalse(made['failed'], made)
        self.assertEqual(json.loads(made['output'])['name'], 'Helper')
        helper = client.request('inspect', bot='Helper')['result']
        self.assertEqual((helper['created_by'], helper['workspace']), ('Lead', str(self.path)))
        [first] = client.request('messages', bot='Helper', after=0)['result']['messages']
        self.assertEqual(first['from'], {'bot': 'Lead', 'turn': turn})
        closed = self.step(client, turn, step='c', name='close_agent', arguments={'name': 'Helper'})['result']
        self.assertFalse(closed['failed'], closed)
        self.assertIsNotNone(client.request('inspect', bot='Helper')['result']['closed_ms'])
        # One it did not make is refused it, as the direct call is.
        refused = self.step(client, turn, step='x', name='close_agent', arguments={'name': 'Peer'})['result']
        self.assertTrue(refused['failed'])
        self.assertEqual(json.loads(refused['output'])['error'], 'not_permitted')
        # Each decided and ended as a step, by its own name.
        self.assertEqual([(d['call_id'], d['name']) for d in self.events(client, turn, 'step_decided')],
                         [('script-0/m', 'send_message'), ('script-0/l', 'list_agents'),
                          ('script-0/s', 'spawn_agent'), ('script-0/c', 'close_agent'),
                          ('script-0/x', 'close_agent')])
        rows = client.request('audit', bot='Lead')['result']['rows']
        self.assertEqual(sorted((r['step'], r['tool']) for r in rows if r['step']),
                         [('c', 'close_agent'), ('l', 'list_agents'), ('m', 'send_message'),
                          ('s', 'spawn_agent'), ('x', 'close_agent')])
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_an_agent_tool_step_waits_on_its_gate_as_its_direct_call(self):
        daemon = 'echo,shell,' + ','.join(AGENT_TOOLS)
        client = self.client(daemon)
        client.request('create', bot='Peer', workspace=str(self.path), tools=['echo'])
        client, turn = self.script(client=client, bot_tools=['echo', *AGENT_TOOLS],
                                   approve=['send_message'], approver='manual')
        request = self.ask(client, turn, name='send_message', arguments={'to': 'Peer', 'message': 'held'})
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested')['data']['calls']
        self.assertEqual((call['call_id'], call['name'], call['gates']), ('script-0/1', 'send_message', ['manual']))
        client.request('answer', bot='Lead', turn=turn, call_id='script-0/1', request=1, decision='deny',
                       reason='not now', by='test')
        denied = self.reply(client, request)['result']
        self.assertEqual((denied['decision'], denied['failed']), ('deny', True))
        self.assertEqual(client.request('messages', bot='Peer', after=0)['result']['messages'], [])
        self.answer(client, turn)
        client.finished(turn)

    def test_pause_agents_as_a_step_pulls_the_cord_and_stops_its_own_script(self):
        daemon = 'echo,shell,' + ','.join(AGENT_TOOLS)
        client = self.client(daemon)
        client, turn = self.script(client=client, bot_tools=['echo', *AGENT_TOOLS])
        stopped = self.step(client, turn, name='pause_agents', arguments={'reason': 'look first'})
        # The pause it pulled stops every running step, its own too.
        self.assertEqual((stopped['error'], stopped['detail']), ('step_stopped', 'the pause stopped it'))
        [pause] = client.request('pauses')['result']['pauses']
        self.assertEqual((pause['reason'], pause['by']), ('look first', 'Lead'))
        self.assertEqual(self.step(client, turn, step='2')['error'], 'daemon_paused')
        client.request('resume')

    def test_a_command_step_that_names_a_timeout_ends_at_it(self):
        # A step cannot be handed back as a handle, so a timeout its
        # script names ends the command, with what it wrote so far.
        client, turn = self.script()
        ran = self.step(client, turn, name='shell',
                        arguments={'command': 'echo early; sleep 30', 'timeout_ms': 300})['result']
        said = json.loads(ran['output'])
        self.assertEqual((said['timed_out'], said['stdout']), (True, 'early\n'), said)

    def test_a_step_naming_no_valid_bot_is_refused_before_it_is_held(self):
        client, turn = self.script()
        refused = client.request('run_step', bot='x' * 200, turn=turn, call_id='script-0', step='1',
                                 name='echo', arguments={'text': 'hi'})
        self.assertEqual(refused['error'], 'invalid_name')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)

    def test_an_interrupt_stops_the_step_with_its_call(self):
        client, turn = self.script()
        request = self.ask(client, turn)
        self.running(client)
        client.request('interrupt', bot='Lead', turn=turn)
        self.assertEqual(self.reply(client, request, timeout=10)['error'], 'step_stopped')
        self.ended(client, turn, 'script-0/1')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)

    def test_an_interrupt_of_a_parked_turn_stops_its_steps(self):
        client, turn = self.script(settings={'approval_hold_ms': 0})
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['active_turns']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        request = self.ask(client, turn)
        self.running(client)
        self.assertIn('result', client.request('interrupt', bot='Lead', turn=turn))
        self.assertEqual(self.reply(client, request, timeout=10)['error'], 'step_stopped')
        self.ended(client, turn, 'script-0/1')
        self.assertEqual(client.request('stats')['result']['steps']['in_flight'], 0)

    def test_a_pause_stops_a_running_step_and_refuses_new_ones(self):
        client, turn = self.script()
        request = self.ask(client, turn)
        self.running(client)
        client.request('pause', reason='look first')
        stopped = self.reply(client, request, timeout=10)
        self.assertEqual((stopped['error'], stopped['detail']), ('step_stopped', 'the pause stopped it'))
        done = self.ended(client, turn, 'script-0/1')
        self.assertEqual((done['failed'], done['error']), (True, 'step_stopped'))
        self.assertEqual(self.step(client, turn, step='2')['error'], 'daemon_paused')
        # The step was cut off; the call its client answers waits on, open.
        rows = client.request('audit', bot='Lead')['result']['rows']
        self.assertEqual(sorted((r['step'] or '', r['outcome']) for r in rows),
                         [('', 'unknown'), ('1', 'interrupted')])
        client.request('resume')

    def script_for_others(self, tools):
        """A daemon whose bot `Lead` waits on its script call `script-0`,
        which the test answers as a tool host would, and the turn."""
        daemon = SocketClient(self.binary, self.path / 'state.sqlite', self.url, tools)
        self.addCleanup(daemon.close)
        daemon.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC])
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = daemon.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        deadline = time.monotonic() + 5
        while not daemon.request('tool_calls', tag='sonny')['result']['calls']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        return daemon, turn

    def left(self, daemon, turn, step, arguments, started=None):
        """Step `step` of `script-0` asked on a session of its own, which
        closes once it has `started`, as a tool host that restarts leaves
        its steps."""
        asker = Connection(daemon.socket_path)
        asker.socket.sendall((json.dumps(dict(id=1, op='run_step', bot='Lead', turn=turn, call_id='script-0',
                                              step=step, name='shell', arguments=arguments)) + '\n').encode())
        started = started or (lambda: daemon.request('stats')['result']['steps']['commands'])
        deadline = time.monotonic() + 5
        while not started():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        asker.close()

    def test_a_step_outlives_the_session_that_asked_until_its_call_ends(self):
        daemon, turn = self.script_for_others('echo,shell')
        self.left(daemon, turn, '1', {'command': 'sleep 1; echo ran'})
        # It runs on, and a client that rejoins it is told how it ended.
        rejoin = dict(bot='Lead', turn=turn, call_id='script-0', step='1')
        rejoined = daemon.request('rejoin_step', **rejoin)['result']
        self.assertEqual(json.loads(rejoined['output'])['stdout'], 'ran\n')
        # Ended, it is told as its call keeps it; one never asked is not.
        self.assertEqual(daemon.request('rejoin_step', **rejoin)['result']['output'], rejoined['output'])
        self.assertEqual(daemon.request('rejoin_step', **{**rejoin, 'step': '9'})['error'], 'step_not_started')
        # One no client rejoins goes with its call.
        self.left(daemon, turn, '2', {'command': 'sleep 30'})
        self.assertIn('result', daemon.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='ok'))
        self.assertEqual(self.ended(daemon, turn, 'script-0/2')['error'], 'step_stopped')
        self.assertEqual(daemon.request('stats')['result']['steps']['in_flight'], 0)
        self.assertEqual(daemon.finished(turn)['data']['status'], 'completed')

    def test_a_step_rejoined_while_its_asker_waits_is_taken_from_it_and_read_as_its_script_reads_it(self):
        daemon, turn = self.script_for_others('echo,shell')
        asker = Connection(daemon.socket_path)
        self.addCleanup(asker.close)
        asker.socket.sendall((json.dumps(dict(id=1, op='run_step', bot='Lead', turn=turn, call_id='script-0',
                                              step='1', name='shell',
                                              arguments={'command': 'sleep 1; seq 1 60000'})) + '\n').encode())
        deadline = time.monotonic() + 5
        while not daemon.request('stats')['result']['steps']['commands']:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        rejoin = dict(bot='Lead', turn=turn, call_id='script-0', step='1')
        rejoined = daemon.request('rejoin_step', **rejoin)['result']
        # The asker still there is told another took it up.
        self.assertEqual(asker.receive(lambda m: m.get('id') == 1)['error'], 'step_rejoined')
        # Its reply is its script's, its stdout whole.
        whole = ''.join(f'{n}\n' for n in range(1, 60001))
        self.assertTrue(json.loads(rejoined['output'])['stdout'] == whole)
        # Rejoined once ended, the stream kept apart reads null and named,
        # never cut as the history shows it.
        read = json.loads(daemon.request('rejoin_step', **rejoin)['result']['output'])
        self.assertIsNone(read['stdout'], read.keys())
        self.assertTrue(read.get('stdout_artifact') or read.get('stdout_file'), read.keys())
        self.assertIn('result', daemon.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='ok'))
        self.assertEqual(daemon.finished(turn)['data']['status'], 'completed')

    def test_a_terminal_step_its_asker_left_in_its_yield_is_read_by_the_client_that_rejoins_it(self):
        daemon, turn = self.script_for_others('echo,shell,write_stdin')
        def listed():
            return daemon.request('processes', bot='Lead')['result']['processes']
        self.left(daemon, turn, '1', {'command': 'printf ready; exec sleep 600', 'tty': True, 'yield_time_ms': 1500},
                  started=listed)
        [terminal] = listed()
        read = daemon.request('rejoin_step', bot='Lead', turn=turn, call_id='script-0', step='1')['result']
        said = json.loads(read['output'])
        self.assertEqual((said['output'], said['running']), ('ready', True), said)
        killed = daemon.request('run_step', bot='Lead', turn=turn, call_id='script-0', step='2', name='write_stdin',
                                arguments={'handle': terminal['handle'], 'kill': True})['result']
        self.assertIn('exit_code', json.loads(killed['output']))
        self.assertIn('result', daemon.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='ok'))
        self.assertEqual(daemon.finished(turn)['data']['status'], 'completed')

    def test_a_step_command_waits_in_line_while_a_turn_s_command_holds_the_slot(self):
        client = self.client('echo,shell', extra=('--max-processes', '1'))

        def respond(request, user):
            if user != 'hold':
                return None
            answered = any(i.get('type') == 'function_call_output' for i in request['input'])
            return 'held' if answered else [['shell', {'command': 'sleep 2'}]]
        self.model.respond = respond
        client.request('create', bot='Other', workspace=str(self.path), tools=['shell'])
        held = client.request('submit', bot='Other', request_id='h', prompt='hold')['result']['message']
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['running_processes'] == 0:
            self.assertLess(time.monotonic(), deadline, "the turn's command never started")
            time.sleep(.01)
        client, turn = self.script(client=client)
        request = self.ask(client, turn, arguments={'command': 'echo ran'})
        while client.request('stats')['result']['steps']['in_line'] == 0:
            self.assertLess(time.monotonic(), deadline, 'the step never lined up')
            time.sleep(.01)
        # It waits as an entry in the line, not as a started command.
        self.assertEqual(client.request('stats')['result']['steps']['commands'], 0)
        replied = self.reply(client, request, timeout=10)
        self.assertIn('result', replied, replied)
        ran = replied['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'ran\n')
        self.assertEqual(client.finished(held)['data']['status'], 'completed')

    def test_a_step_that_takes_no_process_never_waits_behind_a_command_in_line(self):
        client = self.client('echo,shell,read', extra=('--max-processes', '1'))
        self.model.call_script = [('exec', {'code': 'run()'})]
        turns = {}
        for bot in ('Lead', 'Second'):
            client.request('create', bot=bot, workspace=str(self.path), declare=[EXEC])
            turns[bot] = client.request('submit', bot=bot, request_id='t', prompt='script')['result']['message']
        deadline = time.monotonic() + 5
        while len(client.request('tool_calls', tag='sonny')['result']['calls']) < 2:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        # Lead's command holds the one slot; Second's waits in line for it.
        slow = self.ask(client, turns['Lead'], arguments={'command': 'sleep 30'})
        self.running(client)
        lined = self.ask(client, turns['Second'], arguments={'command': 'echo later'}, bot='Second')
        while client.request('stats')['result']['steps']['in_line'] == 0:
            self.assertLess(time.monotonic(), deadline, 'the command never lined up')
            time.sleep(.01)
        # A read and an echo of a third call run at once regardless.
        client.request('create', bot='Third', workspace=str(self.path), declare=[EXEC])
        third = client.request('submit', bot='Third', request_id='t', prompt='script')['result']['message']
        while len(client.request('tool_calls', tag='sonny')['result']['calls']) < 3:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        (self.path / 'note.txt').write_text('hello\n')
        for step, (name, arguments) in enumerate([('echo', {'text': 'hi'}), ('read', {'path': 'note.txt'})], 1):
            started = time.monotonic()
            ran = client.request('run_step', bot='Third', turn=third, call_id='script-0', step=str(step),
                                 name=name, arguments=arguments)
            self.assertIn('result', ran, ran)
            self.assertLess(time.monotonic() - started, 2)
        self.assertEqual(client.request('stats')['result']['steps']['in_line'], 1)
        client.request('interrupt', bot='Lead', turn=turns['Lead'])
        self.assertEqual(self.reply(client, slow, timeout=10)['error'], 'step_stopped')
        ran = self.reply(client, lined, timeout=10)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'later\n')

    def test_no_process_bound_lets_every_call_s_command_step_run_at_once(self):
        client = self.client('echo,shell', extra=('--max-processes', '0'))
        self.model.call_script = [('exec', {'code': 'run()'})]
        turns = {}
        for bot in ('Lead', 'Second'):
            client.request('create', bot=bot, workspace=str(self.path), declare=[EXEC])
            turns[bot] = client.request('submit', bot=bot, request_id='t', prompt='script')['result']['message']
        deadline = time.monotonic() + 5
        while len(client.request('tool_calls', tag='sonny')['result']['calls']) < 2:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        slow = self.ask(client, turns['Lead'], arguments={'command': 'sleep 30'})
        self.running(client)
        quick = self.ask(client, turns['Second'], arguments={'command': 'echo quick'}, bot='Second')
        ran = self.reply(client, quick, timeout=5)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'quick\n')
        client.request('interrupt', bot='Lead', turn=turns['Lead'])
        self.assertEqual(self.reply(client, slow, timeout=10)['error'], 'step_stopped')

    def test_another_bot_s_answer_to_the_call_stops_nothing(self):
        client, turn = self.script()
        client.request('create', bot='Other', workspace=str(self.path))
        request = self.ask(client, turn)
        self.running(client)
        wrong = client.request('tool_result', bot='Other', turn=turn, call_id='script-0', output='no')
        self.assertEqual(wrong['error'], 'turn_not_found')
        self.assertEqual(client.request('stats')['result']['steps']['commands'], 1)
        self.assertEqual(self.events(client, turn, 'step_completed'), [])
        self.answer(client, turn)
        self.assertEqual(self.reply(client, request, timeout=10)['error'], 'step_stopped')

    def test_an_interrupted_call_s_steps_leave_no_rows_or_outputs(self):
        client, turn = self.script()
        self.assertIn('result', self.step(client, turn))
        long = self.step(client, turn, step='2', name='shell',
                         arguments={'command': 'head -c 200000 /dev/zero | tr "\\0" a'})
        self.assertEqual(json.loads(long['result']['output'])['artifacts'], [f'{turn}/script-0/2/stdout'])
        client.request('interrupt', bot='Lead', turn=turn)
        self.assertEqual(client.finished(turn, timeout=10)['data']['status'], 'interrupted')
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            self.assertEqual(db.execute('SELECT count(*) FROM steps').fetchone()[0], 0)
            self.assertEqual(db.execute('SELECT count(*) FROM artifacts').fetchone()[0], 0)
        gone = client.request('artifact', bot='Lead', turn=turn, call_id='script-0/2', stream='stdout')
        self.assertIn('error', gone)

    def test_a_step_asked_once_its_call_s_answer_is_held_is_refused(self):
        client, turn = self.script(settings={'approval_hold_ms': 250})
        # Sent together: the answer is held for the running turn, or taken
        # by it, before anything stores it, when the step is decided.
        client.next_id += 1
        answer = dict(id=client.next_id, op='tool_result', bot='Lead', turn=turn, call_id='script-0',
                      output='done')
        client.next_id += 1
        step = dict(id=client.next_id, op='run_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                    name='echo', arguments={'text': 'hi'})
        client.process.stdin.write(json.dumps(answer) + '\n' + json.dumps(step) + '\n')
        client.process.stdin.flush()
        self.assertIn('result', self.reply(client, answer['id']))
        refused = self.reply(client, step['id'])
        self.assertIn(refused.get('error'), ('call_already_answered', 'no_pending_call'), refused)
        self.assertEqual(self.events(client, turn, 'step_decided'), [])
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_step_cut_off_by_a_restart_ends_of_unknown_outcome(self):
        client, turn = self.script()
        self.ask(client, turn)
        self.running(client)
        client.close(kill=True)
        client = self.client('echo,shell')
        done = self.ended(client, turn, 'script-0/1')
        self.assertEqual((done['failed'], done['error']), (True, 'tool_outcome_unknown'))

    def test_a_step_s_long_output_is_kept_under_its_id_until_its_call_is_answered(self):
        client, turn = self.script(tools='echo,shell,read')
        step = self.step(client, turn, name='shell', arguments={'command': 'head -c 200000 /dev/zero | tr "\\0" a'})
        output = json.loads(step['result']['output'])
        self.assertEqual(output['artifacts'], [f'{turn}/script-0/1/stdout'])
        page = client.request('artifact', bot='Lead', turn=turn, call_id='script-0/1', stream='stdout', limit=10)
        self.assertEqual(page['result']['text'], 'a' * 10)
        # A later step of the script pages it as the model's own read would.
        lines = self.step(client, turn, step='2', name='shell', arguments={'command': 'seq 1 60000'})
        [kept] = json.loads(lines['result']['output'])['artifacts']
        self.assertEqual(kept, f'{turn}/script-0/2/stdout')
        read = self.step(client, turn, step='3', name='read',
                         arguments={'artifact': kept, 'offset': 30000, 'limit': 2})['result']
        self.assertFalse(read.get('failed'), read)
        self.assertIn('30000', read['output'])
        self.assertIn('30001', read['output'])
        self.assertNotIn('30002', read['output'])
        self.answer(client, turn)
        client.finished(turn)
        gone = client.request('artifact', bot='Lead', turn=turn, call_id='script-0/1', stream='stdout')
        self.assertIn('error', gone)

    def outputs(self):
        """An outputs folder outside the temporary directories, which a sandbox may write."""
        (ROOT / '.local').mkdir(exist_ok=True)
        parent = Path(tempfile.mkdtemp(dir=ROOT / '.local'))
        self.addCleanup(shutil.rmtree, parent)
        return parent / 'outputs'

    def test_a_command_step_hands_its_script_each_stream_whole(self):
        client, turn = self.script()
        step = self.step(client, turn, name='shell', arguments={'command': 'seq 1 60000; seq 1 30000 >&2'})
        output = json.loads(step['result']['output'])
        self.assertEqual(output['stdout'], ''.join(f'{i}\n' for i in range(1, 60001)))
        self.assertEqual(output['stderr'], ''.join(f'{i}\n' for i in range(1, 30001)))
        self.assertEqual(output['exit_code'], 0)
        self.assertEqual(output['artifacts'], [f'{turn}/script-0/1/stdout', f'{turn}/script-0/1/stderr'])
        self.assertFalse(any(key.startswith(('stdout_', 'stderr_')) for key in output), output)
        # What is kept is as for the model's own call: its whole, apart.
        page = client.request('artifact', bot='Lead', turn=turn, call_id='script-0/1', stream='stdout',
                              offset=300000, limit=100)['result']
        self.assertEqual(page['text'], output['stdout'][300000:300100])
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_stream_past_its_step_s_reply_is_named_never_cut(self):
        outputs = self.outputs()
        client, turn = self.script(bot_settings={'outputs': str(outputs)})
        # Past the 1 MiB a stream keeps in memory, written to its file as it runs.
        big = self.step(client, turn, name='shell',
                        arguments={'command': 'head -c 3000000 /dev/zero | tr "\\0" a; echo done >&2'})
        output = json.loads(big['result']['output'])
        self.assertEqual((output['stdout'], output['stderr']), (None, 'done\n'))
        self.assertEqual(output['stdout_file'], str(outputs / f'{turn}-script-0_1-stdout'))
        self.assertNotIn('stdout_dropped', output)
        self.assertEqual(Path(output['stdout_file']).read_text(), 'a' * 3000000)
        # Within it, each stream goes whole while the reply has room, in order;
        # the one past that is named where it is kept whole.
        both = self.step(client, turn, step='2', name='shell',
                         arguments={'command': 'head -c 700000 /dev/zero | tr "\\0" a; '
                                               'head -c 700000 /dev/zero | tr "\\0" b >&2'})
        output = json.loads(both['result']['output'])
        self.assertEqual((output['stdout'], output['stderr']), ('a' * 700000, None))
        self.assertEqual(Path(output['stderr_file']).read_text(), 'b' * 700000)
        self.assertFalse(any(key.startswith('stdout_') for key in output), output)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_stream_no_copy_holds_whole_says_how_much_is_lost(self):
        client, turn = self.script()
        # No outputs folder: past 1 MiB only its first and last 512 KiB are kept.
        step = self.step(client, turn, name='shell',
                         arguments={'command': 'head -c 3000000 /dev/zero | tr "\\0" a'})
        output = json.loads(step['result']['output'])
        self.assertIsNone(output['stdout'])
        self.assertEqual(output['stdout_artifact'], f'{turn}/script-0/1/stdout')
        self.assertEqual(output['stdout_dropped'], 3000000 - 2 * ((1024 * 1024 - 256) // 2))
        # Within it, kept whole in the store, read with read's artifact.
        both = self.step(client, turn, step='2', name='shell',
                         arguments={'command': 'head -c 700000 /dev/zero | tr "\\0" a; '
                                               'head -c 700000 /dev/zero | tr "\\0" b >&2'})
        output = json.loads(both['result']['output'])
        self.assertEqual((output['stdout'], output['stderr']), ('a' * 700000, None))
        self.assertEqual(output['stderr_artifact'], f'{turn}/script-0/2/stderr')
        self.assertNotIn('stderr_dropped', output)
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_yielded_call_keeps_its_step_past_its_turn(self):
        client, turn = self.script(tool=dict(EXEC, yields=True), settings={'approval_hold_ms': 0})
        request = self.ask(client, turn, arguments={'command': 'sleep 1; echo lifted'})
        self.running(client)
        yielded = client.request('yield_call', bot='Lead', turn=turn, call_id='script-0', output='so far')
        self.assertIn('result', yielded)
        ran = self.reply(client, request, timeout=15)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'lifted\n')

    def test_a_yielded_script_spawns_and_messages_past_its_turn(self):
        # A script yielded past its turn still makes agents, at the model and
        # effort its call captured, and sends as the turn it ran in.
        daemon = 'echo,shell,' + ','.join(AGENT_TOOLS)
        client = self.client(daemon, settings={'approval_hold_ms': 0})
        client.request('create', bot='Peer', workspace=str(self.path), tools=['echo'])
        client, turn = self.script(client=client, tool=dict(EXEC, yields=True),
                                   bot_tools=['echo', 'shell', *AGENT_TOOLS])
        lead = client.request('inspect', bot='Lead')['result']
        self.assertIn('result', client.request('yield_call', bot='Lead', turn=turn, call_id='script-0',
                                               output='so far'))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        made = self.step(client, turn, step='s', name='spawn_agent',
                         arguments={'name': 'Helper', 'message': 'start'})['result']
        self.assertFalse(made['failed'], made)
        helper = client.request('inspect', bot='Helper')['result']
        self.assertEqual((helper['created_by'], helper['provider'], helper['model'], helper['effort']),
                         ('Lead', lead['provider'], lead['model'], lead['effort']))
        sent = self.step(client, turn, step='m', name='send_message',
                         arguments={'to': 'Peer', 'message': 'after the turn'})['result']
        self.assertFalse(sent['failed'], sent)
        [message] = client.request('messages', bot='Peer', after=0)['result']['messages']
        self.assertEqual(message['from'], {'bot': 'Lead', 'turn': turn})

    def test_a_step_of_a_call_a_message_lifted_waits_past_its_turn(self):
        # A message lifts the call while its step waits on a gate; the turn
        # then ends. The step waits on, as the lifted call does and as a
        # yielded call's steps do, still listed for whoever decides it, and
        # runs once allowed.
        client, turn = self.script(settings={'approval_hold_ms': 0}, approve=['shell'], approver='auto')
        request = self.ask(client, turn, arguments={'command': 'echo after'})
        [call] = client.receive(lambda m: m.get('event') == 'approval_requested'
                                and m.get('turn') == turn)['data']['calls']
        client.request('answer', bot='Lead', turn=turn, call_id=call['call_id'], request=call['request'],
                       tag='auto', decision='ask', reason='only the person may allow', by='approver')
        client.request('submit', bot='Lead', request_id='s', prompt='steer:look', delivery='steer')
        lifted = client.receive(lambda m: m.get('event') == 'call_lifted' and m.get('turn') == turn)['data']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        [listed] = client.request('approvals', bot='Lead')['result']['approvals']
        self.assertEqual((listed['call_id'], listed['handle'], listed['asked'][0]['tag']),
                         (call['call_id'], lifted['handle'], 'auto'))
        self.assertEqual(self.events(client, turn, 'step_decided'), [])
        client.request('answer', bot='Lead', turn=turn, call_id=call['call_id'], request=call['request'],
                       tag='auto', decision='allow', by='person')
        ran = self.reply(client, request, timeout=10)['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'after\n', ran)

    def offered(self):
        return [t['name'] for t in self.model.requests.get(timeout=3)['tools']]

    def drain(self):
        while not self.model.requests.empty():
            self.model.requests.get_nowait()

    def test_steps_only_star_shows_the_model_the_script_tool_and_keeps_the_rest_for_steps(self):
        client, turn = self.script(tools='echo,shell,read', bot_tools=['echo', 'shell', 'read'],
                                   bot_settings={'steps_only': ['*']})
        self.assertEqual(self.offered(), ['exec'])
        # Hidden from the model, still a step.
        self.assertEqual(self.step(client, turn)['result']['output'], 'hi')
        ran = self.step(client, turn, step='2', name='shell', arguments={'command': 'echo ok'})['result']
        self.assertEqual(json.loads(ran['output'])['stdout'], 'ok\n')
        self.answer(client, turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # A direct call of a hidden tool is refused, with no one asked.
        self.drain()
        prompt = 'calls:' + json.dumps([['shell', {'command': 'echo direct > direct'}]])
        direct = client.request('submit', bot='Lead', request_id='d', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(direct)['data']['status'], 'completed')
        self.assertFalse((self.path / 'direct').exists())
        [done] = self.events(client, direct, 'tool_completed')
        output = node_item(client, 'Lead', done['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')
        record = client.request('inspect', bot='Lead')['result']
        self.assertEqual(record['settings']['steps_only'], ['*'])

    def test_steps_only_star_keeps_the_agent_tools_shown_and_steps_too(self):
        client = self.client('echo,shell,send_message,list_agents')
        client.request('create', bot='Lead', workspace=str(self.path),
                       tools=['echo', 'shell', 'send_message', 'list_agents'],
                       declare=[EXEC], settings={'steps_only': ['*']})
        turn = client.request('submit', bot='Lead', request_id='l', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['send_message', 'list_agents', 'exec'])

    def test_a_direct_call_of_a_gated_hidden_tool_asks_no_one(self):
        client = self.client('echo,shell')
        client.request('create', bot='Kept', workspace=str(self.path), tools=['echo', 'shell'],
                       declare=[EXEC], approve=['shell'], approver='person',
                       settings={'steps_only': ['shell']})
        prompt = 'calls:' + json.dumps([['shell', {'command': 'echo asked > asked'}]])
        turn = client.request('submit', bot='Kept', request_id='k', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Kept', after=0, limit=256)['result']['events']
        self.assertFalse([e for e in events if e['event'] == 'approval_requested'])
        self.assertFalse((self.path / 'asked').exists())

    def test_steps_only_star_hides_nothing_without_a_script_tool(self):
        client = self.client('echo,shell')
        client.request('create', bot='Plain', workspace=str(self.path), tools=['echo', 'shell'],
                       settings={'steps_only': ['*']})
        turn = client.request('submit', bot='Plain', request_id='p', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['echo', 'shell'])

    def test_steps_only_by_name_hides_a_daemon_tool_and_a_client_tool(self):
        lookup = {'name': 'lookup', 'description': 'Look up.', 'answered_by': 'sonny',
                  'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': False}}
        client = self.client('echo,shell')
        client.request('create', bot='Named', workspace=str(self.path), tools=['echo', 'shell'],
                       declare=[EXEC, lookup], settings={'steps_only': ['shell', 'lookup']})
        turn = client.request('submit', bot='Named', request_id='n', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['echo', 'exec'])
        # Shown again from the next turn once the setting is cleared.
        self.assertIn('result', client.request('configure', bot='Named', settings={'steps_only': []}))
        self.drain()
        turn = client.request('submit', bot='Named', request_id='m', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['echo', 'shell', 'exec', 'lookup'])

    def test_a_bot_made_by_another_takes_its_steps_only_unless_its_client_sets_one(self):
        client = self.client('echo,shell')
        maker = client.request('create', bot='Maker', workspace=str(self.path), tools=['echo', 'shell'],
                               declare=[EXEC], settings={'steps_only': ['*']})['result']['bot_id']
        made = client.request('create', bot='Made', workspace=str(self.path), tools=['echo'],
                              created_by='Maker', created_by_id=maker)['result']
        self.assertEqual(made['settings']['steps_only'], ['*'])
        own = client.request('create', bot='Own', workspace=str(self.path), tools=['echo'],
                             created_by='Maker', created_by_id=maker, settings={'steps_only': []})['result']
        self.assertEqual(own['settings']['steps_only'], [])
        fork = client.request('fork', source='Maker', bot='Copy')['result']
        self.assertEqual(fork['settings']['steps_only'], ['*'])
        refused = client.request('configure', bot='Maker', settings={'steps_only': ['shell', 'shell']})
        self.assertEqual(refused['error'], 'invalid_setting')

    def test_a_fork_that_allows_nothing_is_shown_what_its_source_is_shown(self):
        client = self.client('echo,shell')
        client.request('create', bot='Lead', workspace=str(self.path), tools=['echo', 'shell'],
                       declare=[EXEC], settings={'steps_only': ['*']})
        turn = client.request('submit', bot='Lead', request_id='l', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['exec'])
        client.request('fork', source='Lead', bot='Guess', allow=[])
        turn = client.request('submit', bot='Guess', request_id='g', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(self.offered(), ['exec'])

    def test_a_direct_call_of_a_hidden_client_tool_never_reaches_its_client(self):
        lookup = {'name': 'lookup', 'description': 'Look up.', 'answered_by': 'sonny',
                  'parameters': {'type': 'object', 'properties': {}, 'additionalProperties': False}}
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), tools=['echo'],
                       declare=[EXEC, lookup], settings={'steps_only': ['lookup']})
        prompt = 'calls:' + json.dumps([['lookup', {}]])
        turn = client.request('submit', bot='Lead', request_id='h', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        [started] = self.events(client, turn, 'tool_started')
        self.assertNotIn('answered_by', started)
        self.assertEqual(client.request('tool_calls', tag='sonny')['result']['calls'], [])
        [done] = self.events(client, turn, 'tool_completed')
        output = node_item(client, 'Lead', done['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')

    def test_tools_lists_each_tool_s_schema_and_whether_it_runs_as_a_step(self):
        client = self.client('echo,shell,read,history')
        tools = {t['name']: t for t in client.request('tools')['result']['tools']}
        self.assertLessEqual({'echo', 'history', 'read', 'shell'}, set(tools))
        self.assertTrue(all(tools[name]['step'] for name in ('shell', 'read', 'echo', 'history')))
        self.assertIn('command', tools['shell']['parameters']['properties'])
        self.assertTrue(tools['echo']['description'])


if __name__ == '__main__':
    unittest.main()
