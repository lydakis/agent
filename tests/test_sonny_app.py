"""Native Sonny bridge. A private store, a loopback model and no personal config."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

from bench.socket_client import SocketClient
from bench.targets import clean_env
from tests.test_runtime import ModelFixture


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Agent and Sonny')
class AppTests(ModelFixture):
    def setUp(self):
        super().setUp()
        binary = Path(os.environ.get('SONNY_TEST_BIN_DIR', self.binary.parent)).resolve()
        self.sonny = binary / 'sonny'
        store = self.path / 'state.sqlite'
        self.env = {**clean_env(), 'HOME': str(self.path), 'AGENT_STORE': str(store)}
        self.client = SocketClient(binary / 'agent', store, self.url, 'echo', env=self.env)
        self.addCleanup(self.client.close)
        self.env['AGENT_SOCKET'] = str(self.client.socket_path)
        self.env['PATH'] = f'{binary}:/usr/bin:/bin'
        self.env['AGENT_BIN'] = str(binary / 'agent')

    def app(self, op, *, refused=False, **fields):
        p = subprocess.run([self.sonny, 'app'], input=json.dumps(dict(id=1, request=dict(op=op, **fields)))+"\n",
                           text=True, capture_output=True, env=self.env, timeout=10)
        self.assertEqual(p.returncode, 0, p.stderr)
        frames = [json.loads(line) for line in p.stdout.splitlines()]
        self.assertEqual(frames[0]['event'], 'ready')
        reply, = [frame for frame in frames if frame.get('id') == 1]
        if refused:
            self.assertIn('error', reply)
            return reply['error']
        self.assertIn('reply', reply, reply.get('error'))
        return reply['reply']

    def test_host_choices_only_return_connection_fields(self):
        settings = self.path / '.sonny/config.toml'
        settings.parent.mkdir(exist_ok=True)
        settings.write_text('[sonny.links.test]\nhost = "example"\ncommand = "/fixture/bin/sonny"\nmachine = "other"\n')
        page = subprocess.check_output([self.sonny, 'app', 'hosts'], env=self.env, timeout=10)
        self.assertEqual(json.loads(page), {'hosts': [
            {'host': 'example', 'name': 'test', 'command': '/fixture/bin/sonny'}]})

    def test_attach_to_lead_and_steer_its_own_child(self):
        def create(name, **opts):
            reply = self.client.request('create', bot=name, workspace=str(self.path), **opts)
            self.assertIn('result', reply)
            return reply['result']['bot_id']

        owner = create('atlas.lead')
        child = create('atlas.check', created_by='atlas.lead', created_by_id=owner)
        create('atlas.deeper', created_by='atlas.check', created_by_id=child)
        page = self.app('leads')
        self.assertEqual([a['name'] for a in page['agents']], ['atlas.lead'])
        lead = dict(store=page['store'], name='atlas.lead', id=owner)
        task = dict(store=page['store'], name='atlas.check', id=child)
        listed, deeper = self.app('tasks', target=lead)['agents']
        # A task's own task is listed under the lead, as the terminal lists it.
        self.assertEqual((deeper['name'], deeper['project']), ('atlas.deeper', 'atlas'))
        self.assertEqual(listed['id'], child)
        self.assertEqual(listed['questions'], 0)
        self.assertFalse(self.app('details', target=task)['details']['questions'])
        self.assertEqual(self.app('commons')['threads'], [])
        for wrong in [dict(task, store='elsewhere'), dict(task, id=owner)]:
            self.app('send', target=wrong, key='test', text='wrong', refused=True)
        for _ in range(2):
            sent = self.app('send', target=task, key='one', text='check')
            self.assertTrue(sent['accepted'])
            self.assertFalse(self.app('wait', target=task, handle=sent['handle'])['pending'])
        deadline = time.monotonic() + 5
        while True:
            read = self.app('read', target=task)
            if any(m['role'] == 'assistant' for m in read['messages']):
                break
            self.assertLess(time.monotonic(), deadline, read)
            time.sleep(.05)
        self.assertEqual([m['text'] for m in read['messages'] if m['role'] == 'user'], ['check'])
        self.assertEqual(self.app('read', target=lead)['messages'], [])
        unchanged = self.app('read', target=task, since=read['head'])
        self.assertTrue(unchanged['delta'])
        self.assertEqual(unchanged['messages'], [])
        self.assertFalse(self.app('read', target=task, since=-1)['delta'])

    def test_accepted_submission_can_still_fail(self):
        self.model.refused_prompts = {'refuse'}
        self.client.request('create', bot='atlas.lead', workspace=str(self.path))
        page = self.app('leads')
        target = dict(store=page['store'], name='atlas.lead', id=page['agents'][0]['id'])
        sent = self.app('send', target=target, text='refuse', key='fail')
        self.assertTrue(sent['accepted'])
        result = self.app('wait', target=target, handle=sent['handle'])
        self.assertFalse(result['pending'])
        self.assertEqual(result['status'], 'failed')

    def test_agent_authored_margin(self):
        bot = 'atlas.lead'
        note = dict(id='map', title='Field test', markdown='North {{ 1 + 1 }}', live=True, kind='pinned')
        tool = dict(name='margin', description='Note', parameters={'type': 'object'}, answered_by='sonny')
        c = self.client
        c.request('create', bot=bot, workspace=str(self.path), declare=[tool])
        self.model.call_script = [('margin', note)]
        turn = c.request('submit', bot=bot, request_id='t', prompt='script')['result']['message']
        c.followers[bot].receive(lambda m: m.get('event') == 'tool_started')
        answer = c.request('tool_result', bot=bot, turn=turn, call_id='script-0', output='posted',
                           relates_to={'kind': 'sonny.margin', 'body': note})
        self.assertIn('result', answer)
        c.finished(turn)
        node = c.request('history_nodes', bot=bot, limit=1)['result']['nodes'][0]['node']
        ready = c.request('relate', bot=bot, at=node, request_id='ready', kind='sonny.margin.ready',
                          target={'node': node})
        self.assertIn('result', ready)
        page = self.app('leads')
        target = dict(store=page['store'], name=bot, id=page['agents'][0]['id'])
        details = self.app('details', target=target)['details']
        self.assertTrue(details['ready'])
        self.assertEqual(details['notes'][0]['body'], 'North 2')
        self.assertTrue(details['notes'][0]['live'])
        tools = [m for m in self.app('read', target=target)['messages'] if m['role'] == 'tool']
        self.assertTrue(tools)
        self.assertIn('margin', self.app('tool', target=target, node=tools[0]['node'])['tool'])

    def test_human_approval_is_scoped_to_the_pending_request(self):
        bot = 'atlas.lead'
        c = self.client
        owner = c.request('create', bot=bot, workspace=str(self.path),
                          approve=['echo'], approver='manual')['result']['bot_id']
        turn = c.request('submit', bot=bot, request_id='a', prompt='tool:silent')['result']['message']
        c.followers[bot].receive(lambda m: m.get('event') == 'turn_waiting' and m['data'].get('approval'))
        target = dict(store=self.app('leads')['store'], name=bot, id=owner)
        card, = self.app('details', target=target)['details']['approvals']
        self.assertEqual(card['turn'], turn)
        self.assertEqual(card['tool'], 'echo')
        args = dict(target=target, call=card['call'], turn=turn, decision='allow')
        self.app('decide', token=card['token']+1, refused=True, **args)
        self.assertTrue(self.app('decide', token=card['token'], **args)['accepted'])
        self.assertEqual(c.finished(turn)['data']['status'], 'completed')
        self.app('decide', token=card['token'], refused=True, **args)

    def test_post_and_reply_as_person(self):
        store = self.app('commons')['store']
        self.app('post', store='other', thread='test', title='Title', text='wrong', refused=True)
        self.app('post', store=store, thread='test', title='Title', text='First')
        self.app('post', store=store, thread='test', text='Second')
        self.assertEqual(self.app('commons')['threads'][0]['posts'], 2)
        posts = self.app('commons', thread='test')['posts']
        self.assertEqual([(p['by'], p['text']) for p in posts], [('person', 'First'), ('person', 'Second')])

    def test_start_lead(self):
        folder = self.path / 'atlas'
        folder.mkdir()
        owner = self.client.request('create', bot='atlas.lead', workspace=str(folder))['result']['bot_id']
        target = dict(store=self.app('leads')['store'], name='atlas.lead', id=owner)
        created = self.app('start', target=target, name='review')['agent']
        self.assertEqual(created['name'], 'atlas.lead.review')
        self.assertTrue(created['lead'])
        self.app('start', target=target, name='review', refused=True)

    def test_start_task(self):
        # ModelFixture lives in the source checkout. A task in that folder
        # would create a real worktree and branch in the outer repository.
        folder = tempfile.TemporaryDirectory(dir='/tmp')
        self.addCleanup(folder.cleanup)
        owner = self.client.request('create', bot='atlas.lead', workspace=folder.name)['result']['bot_id']
        target = dict(store=self.app('leads')['store'], name='atlas.lead', id=owner)
        self.app('start', target=target, name='walk', brief=' ', refused=True)
        started = self.app('start', target=target, name='walk', brief='Check route')['agent']
        self.assertEqual(started['name'], 'atlas.walk')
        self.assertEqual(started['parent'], owner)


    def test_child_question_and_answer(self):
        c = self.client
        bot = 'atlas.cache'
        lead = c.request('create', bot='atlas.lead', workspace=str(self.path))['result']['bot_id']
        tool = dict(name='ask', description='Question', parameters={'type': 'object'}, answered_by='sonny')
        child = c.request('create', bot=bot, workspace=str(self.path), declare=[tool],
                          created_by='atlas.lead', created_by_id=lead)['result']['bot_id']
        self.model.call_script = [('ask', dict(question='Which route?', why='Test route'))]
        turn = c.request('submit', bot=bot, request_id='t', prompt='script')['result']['message']
        c.followers[bot].receive(lambda m: m.get('event') == 'tool_started')
        answer = c.request('tool_result', bot=bot, turn=turn, call_id='script-0', output='posted',
                           relates_to={'kind': 'opened', 'raise': 'sonny.ask'})
        self.assertIn('result', answer)
        c.finished(turn)
        store = self.app('leads')['store']
        owner = dict(store=store, name='atlas.lead', id=lead)
        target = dict(store=store, name=bot, id=child)
        self.assertEqual(self.app('tasks', target=owner)['agents'][0]['questions'], 1)
        question, = self.app('details', target=target)['details']['questions']
        self.assertEqual(question['title'], 'Which route?')
        self.assertTrue(self.app('answer', target=target, ask=question['id'], text='North')['accepted'])
        self.app('answer', target=target, ask=question['id'], text='South', refused=True)

    def test_pins_are_shared_and_keep_unavailable_and_done_agents(self):
        c = self.client
        owner = c.request('create', bot='atlas.lead', workspace=str(self.path))['result']['bot_id']
        child = c.request('create', bot='atlas.done', workspace=str(self.path),
                          created_by='atlas.lead', created_by_id=owner)['result']['bot_id']
        file = Path(self.env['AGENT_STORE'] + '.pinned')
        file.write_text('atlas.missing\n')
        page = self.app('leads')
        self.assertEqual(page['pins'], ['atlas.missing'])
        self.assertEqual(page['pinnedAgents'], [])
        task = dict(name='atlas.done', id=child, store=page['store'])
        self.assertIn('result', c.request('close', bot='atlas.done'))
        for _ in range(2):
            response = self.app('pin', target=task)
            self.assertEqual(response['pins'], ['atlas.missing', 'atlas.done'])
            self.assertTrue(response['pinnedAgents'][0]['closed'])
        self.assertEqual(file.read_text(), 'atlas.missing\natlas.done\n')
        self.app('unpin', store='other', name='atlas.done', refused=True)
        self.app('unpin', store=page['store'], name='atlas.missing')
        self.assertEqual(file.read_text(), 'atlas.done\n')
        self.assertEqual(self.app('leads')['pins'], ['atlas.done'])

    def test_a_change_reads_only_the_agents_it_names(self):
        c = self.client
        c.request('create', bot='atlas.lead', workspace=str(self.path))
        p = subprocess.Popen([self.sonny, 'app'], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             text=True, env=self.env)
        # Cleanups run last first: kill, wait, then close the pipes.
        self.addCleanup(p.stdout.close)
        self.addCleanup(p.stdin.close)
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)

        def leads(id, **fields):
            p.stdin.write(json.dumps(dict(id=id, request=dict(op='leads', **fields))) + '\n')
            p.stdin.flush()
            for line in p.stdout:
                frame = json.loads(line)
                if frame.get('id') == id:
                    self.assertIn('reply', frame, frame.get('error'))
                    return [a['name'] for a in frame['reply']['agents']]
            self.fail('no reply')

        self.assertEqual(leads(1), ['atlas.lead'])
        c.request('create', bot='borealis.lead', workspace=str(self.path))
        c.request('create', bot='comet.lead', workspace=str(self.path))
        # Only what a change names is read again; the rest stays as read.
        self.assertEqual(leads(2, bots=['borealis.lead']), ['atlas.lead', 'borealis.lead'])
        self.assertEqual(leads(3), ['atlas.lead', 'borealis.lead', 'comet.lead'])
