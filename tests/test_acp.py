"""`sonny acp`, as T3 Code runs it: a thread is a lead of its folder, its turns
and calls are the thread's updates, a call waiting for the person is asked
in the thread, and a task the lead starts opens as a thread of its own,
through T3 Code's tools, which that thread then follows."""
import http.server
import json
import re
import os
import queue
import subprocess
import threading
import time
import unittest

from bench.runtime_client import node_item
from bench.socket_client import SocketClient
from bench.targets import clean_env
from tests.test_runtime import ModelFixture

# The daemon's line after a message Sonny's agents read: who wrote it, then
# when it was sent.
# As Sonny makes its agents.
SONNY_MADE = {'trailer': ['sender', 'time']}
# Sonny's sets a lead follows, and those its gate names, as Sonny makes one.
LEAD = ['sonny', 'sonny.exec', 'sonny.acts', 'sonny.agent', 'sonny.tasks', 'sonny.lead']
GATED = ['sonny.exec', 'sonny.acts', 'sonny.tasks', 'sonny.lead']
SENT = r' Sent [A-Z][a-z]{2} \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}, UTC[+-]\d{2}:\d{2}\.'
from tests.test_served import declared


class T3Tools(http.server.BaseHTTPRequestHandler):
    """T3 Code's MCP endpoint, as small as `delegate_task` and
    `t3_thread_launch` need. `delegate_task` fails, as when the lead's
    thread has no run on, while `server.delegating` is false."""

    def log_message(self, *_):
        pass

    def reply(self, status, body=None, session=None):
        data = json.dumps(body).encode() if body is not None else b''
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        if session:
            self.send_header('mcp-session-id', session)
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.headers.append(dict(self.headers))
        if message['method'] == 'initialize':
            return self.reply(200, {'jsonrpc': '2.0', 'id': message['id'],
                                    'result': {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}},
                                               'serverInfo': {'name': 't3'}}}, session='s1')
        if 'id' not in message:
            return self.reply(202)
        self.server.calls.put(message['params'])
        if message['params']['name'] == 'delegate_task' and not self.server.delegating:
            refused = {'content': [{'type': 'text', 'text': 'parent_not_active'}], 'isError': True}
            return self.reply(200, {'jsonrpc': '2.0', 'id': message['id'], 'result': refused})
        result = {'threadId': 'thread-2', 'link': 't3://thread/thread-2', 'status': 'started'}
        if message['params']['name'] == 'delegate_task':
            result = {'taskId': 'node-1', 'childThreadId': 'thread-2', 'status': 'running'}
        self.reply(200, {'jsonrpc': '2.0', 'id': message['id'],
                         'result': {'content': [{'type': 'text', 'text': json.dumps(result)}],
                                    'structuredContent': result}})

    def do_DELETE(self):
        self.reply(200)


class Thread:
    """One `sonny acp` process, as T3 Code drives it over stdio."""

    # Seconds within which a `running` after a turn's end is the session
    # running on to a prompt in line, which Sonny writes right behind it.
    RUNS_ON = .5

    def __init__(self, test, env, cwd):
        self.process = subprocess.Popen(
            [str(test.sonny), 'acp', '--store', str(test.store), '--socket', str(test.daemon.socket_path)],
            env=env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        test.addCleanup(self.close)
        self.daemon = test.daemon
        self.messages = queue.Queue()
        # Every message read so far, in order, and when each came, those
        # still to be read among them.
        self.log, self.came = [], []
        # Where the log stood when each request went.
        self.sent_at = {}
        self.next = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            self.came.append(time.monotonic())
            self.messages.put(json.loads(line))

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait(timeout=5)
        self.process.stdin.close()
        self.process.stdout.close()

    def send(self, message):
        self.process.stdin.write(json.dumps({'jsonrpc': '2.0', **message}) + '\n')
        self.process.stdin.flush()

    def ask(self, method, params):
        self.next += 1
        self.sent_at[self.next] = len(self.log)
        self.send({'id': self.next, 'method': method, 'params': params})
        return self.next

    def until(self, done, timeout=30):
        """Every message up to and including the first `done` takes."""
        seen = []
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise AssertionError(f'timed out after {seen}')
            try:
                message = self.messages.get(timeout=left)
            except queue.Empty:
                continue
            seen.append(message)
            self.log.append(message)
            if done(message):
                return seen

    @staticmethod
    def resumed(test, env, cwd, session):
        """A new process reopening `session`: its answer."""
        thread = Thread(test, env, cwd)
        thread.init()
        answered = thread.answer_of(thread.ask('session/resume', {'sessionId': session, 'cwd': str(cwd),
                                                                   'mcpServers': []}))
        thread.close()
        return answered

    def init(self, capabilities=None, name=None):
        """The handshake, on version 2: its answer."""
        params = {'protocolVersion': 2, 'capabilities': capabilities or {}}
        if name:
            params['info'] = {'name': name, 'version': '1'}
        answered, _ = self.answer_of(self.ask('initialize', params))
        return answered

    def answer_of(self, request):
        seen = self.until(lambda m: m.get('id') == request and 'method' not in m)
        return seen[-1], [m['params']['update'] for m in seen if m.get('method') == 'session/update']

    def updates(self, session):
        """The updates read so far on `session`."""
        return [m['params']['update'] for m in self.log
                if m.get('method') == 'session/update' and m['params']['sessionId'] == session]

    def runs_on(self, end, session):
        """Whether `session` ran straight on from the end at `end` in the
        log, as it does from a turn's end to a prompt in line."""
        while True:
            late = time.monotonic() - self.came[end] >= self.RUNS_ON
            with self.messages.mutex:
                after = self.log[end + 1:] + list(self.messages.queue)
            for n, m in enumerate(after, end + 1):
                if m.get('method') == 'session/update' and m['params']['sessionId'] == session \
                        and m['params']['update']['sessionUpdate'] == 'state_update':
                    return m['params']['update']['state'] == 'running' and self.came[n] - self.came[end] < self.RUNS_ON
            if late:
                return False
            time.sleep(.02)

    def ended(self, request, session):
        """A prompt answered once its message is in, then the work it
        joined, on `session`, to its end: the answer, the session's updates
        from when it was sent through that end, and the state that says how
        the work ended, the first end after the session showed the prompt's
        message (which a command Sonny answers itself ends before its
        answer) that the session did not run straight on from."""
        start = self.sent_at.get(request, len(self.log))
        seen = self.log[start:]

        def finished():
            answers = [m for m in seen if m.get('id') == request and 'method' not in m]
            if not answers:
                return None
            if 'error' in answers[0]:
                return answers[0], None
            at, mine = [], []
            for n, m in enumerate(seen, start):
                if m.get('method') == 'session/update' and m['params']['sessionId'] == session:
                    at.append(n)
                    mine.append(m['params']['update'])
            shown = [i for i, u in enumerate(mine) if u['sessionUpdate'] in ('user_message', 'session_message')
                     and u.get('messageId') == answers[0]['result']['messageId']]
            ends = [n for n, u in enumerate(mine) if n >= shown[0] and u['sessionUpdate'] == 'state_update'
                    and 'stopReason' in u] if shown else []
            # Through the end only: the daemon can answer the prompt after
            # its work ended and what came next began.
            end = next((n for n in ends if not self.runs_on(at[n], session)), None)
            return None if end is None else (answers[0], mine[end], mine[:end + 1])

        got = finished()
        while got is None:
            seen += self.until(lambda _: True)
            got = finished()
        if got[1] is None:
            updates = [m['params']['update'] for m in seen
                       if m.get('method') == 'session/update' and m['params']['sessionId'] == session]
            return got[0], updates, None
        return got[0], got[2], got[1]


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class AcpTests(ModelFixture):
    def setUp(self):
        super().setUp()
        self.sonny = self.binary.parent / 'sonny'
        self.store = self.path / 'state.sqlite'
        # Its companions, Sonny's lookout among them, have its environment:
        # Sonny's home, as a daemon Sonny starts has it.
        self.daemon = SocketClient(self.binary, self.store, self.url, 'echo',
                                   env={**clean_env(), 'HOME': str(self.path),
                                        'AGENT_HOME': str(self.path / '.sonny'),
                                        'AGENT_CLIENT_TABLE': 'sonny'})
        self.addCleanup(self.daemon.close)
        self.t3 = http.server.ThreadingHTTPServer(('127.0.0.1', 0), T3Tools)
        self.t3.calls, self.t3.headers, self.t3.delegating = queue.Queue(), [], True
        threading.Thread(target=self.t3.serve_forever, daemon=True).start()
        self.addCleanup(self.t3.server_close)
        self.addCleanup(self.t3.shutdown)
        self.env = {**clean_env(), 'HOME': str(self.path), 'AGENT_BIN': str(self.binary),
                    'GIT_AUTHOR_NAME': 't', 'GIT_AUTHOR_EMAIL': 't@example.com',
                    'GIT_COMMITTER_NAME': 't', 'GIT_COMMITTER_EMAIL': 't@example.com',
                    'T3_ACP_MCP_ENDPOINT': f'http://127.0.0.1:{self.t3.server_port}/mcp',
                    'T3_ACP_MCP_AUTHORIZATION': 'Bearer thread-1'}

    def repo(self):
        repo = self.path / 'calc'
        repo.mkdir()
        for args in (['init', '-q', '-b', 'main'], ['commit', '-q', '--allow-empty', '-m', 'one']):
            subprocess.run(['git', *args], cwd=repo, env=self.env, check=True, capture_output=True)
        return repo

    def open(self, cwd):
        thread = Thread(self, self.env, cwd)
        initialized = thread.init(name='t3-code')
        self.assertEqual(initialized['result']['protocolVersion'], 2)
        self.assertEqual(initialized['result']['info']['name'], 'sonny')
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(cwd), 'mcpServers': []}))
        self.opened = opened
        return thread, opened['result']['sessionId']

    def adopt(self, thread, session, name='lead'):
        """The thread's first words, `/switch NAME`: it is that lead of the
        folder, which starts no turn."""
        answered, updates, end = thread.ended(thread.ask('session/prompt', {
            'sessionId': session, 'prompt': self.wrapped(f'/switch {name}')}), session)
        self.assertEqual(list(answered['result']), ['messageId'])
        self.assertEqual(end['stopReason'], 'end_turn')
        bot = 'calc.lead' if name == 'lead' else f'calc.lead.{name}'
        self.assertEqual([u['content']['text'] for u in updates if u['sessionUpdate'] == 'agent_message_chunk'],
                         [f'This thread is {bot}.'])

    def lead_turns(self):
        """calc.lead's turns but those its lookout's notes started."""
        return [t for t in self.daemon.request('turns', bot='calc.lead')['result']['turns']
                if not t['request_id'].startswith('lookout-')]

    @staticmethod
    def wrapped(text):
        """A prompt as T3 Code sends it: in its own instructions, then its
        note as a block of its own."""
        return [{'type': 'text', 'text': '<t3_code_instructions>\nUse delegate_task.\n</t3_code_instructions>\n\n'
                                         f'<user_request>\n{text}\n</user_request>'},
                {'type': 'text', 'text': "<runtime_info>In case you're asked: you are running in T3 Code.</runtime_info>"
                                         '\n\n<pull_request_linking>Link pull requests.</pull_request_linking>'}]

    def test_a_thread_is_its_folders_lead_and_a_task_it_starts_opens_as_a_thread_of_its_own(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        prompt = thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('script')})
        # The call waits for the person, who is asked in the thread.
        [asked] = [m for m in thread.until(lambda m: m.get('method') == 'session/request_permission')
                   if m.get('method') == 'session/request_permission']
        # Its subject is the call, as the session shows it.
        self.assertEqual(asked['params']['subject']['type'], 'tool_call')
        self.assertEqual(asked['params']['subject']['toolCall']['name'], 'start_task')
        self.assertEqual([o['kind'] for o in asked['params']['options']], ['allow_once', 'reject_once'])
        thread.send({'id': asked['id'], 'result': {'outcome': {'outcome': 'selected', 'optionId': 'allow'}}})
        answered, updates, end = thread.ended(prompt, session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        # Answered once its message was in, by that message.
        self.assertRegex(answered['result']['messageId'], r'^calc\.lead/\d+$')
        self.assertIn(answered['result']['messageId'],
                      [u['messageId'] for u in updates if u['sessionUpdate'] == 'user_message'])
        # The tool host that answered it is the daemon's, not the thread's,
        # as is the lookout.
        companions = self.daemon.request('companions')['result']['companions']
        # Each runs by a name of its own, which is Sonny's program.
        names = self.path / '.sonny/programs/names'
        self.assertEqual(sorted((c['name'], c['command'], c['args'][0]) for c in companions),
                         [('sonny-lookout', str(names / 'sonny-lookout'), 'lookout'),
                          ('sonny-tool-host', str(names / 'sonny-tool-host'), 'tool-host')])
        for companion in companions:
            self.assertTrue(os.path.samefile(companion['command'], self.sonny.resolve()))
            self.assertEqual(companion['env']['SONNY_PROGRAM'], str(self.sonny.resolve()))
        # The task was T3 Code's child of this work before it ended.
        delegated = self.t3.calls.get_nowait()
        kinds = [u['sessionUpdate'] for u in updates]
        self.assertEqual(kinds[-1], 'state_update')
        self.assertEqual(updates[-1]['state'], 'idle')
        calls = [u for u in updates if u['sessionUpdate'] == 'tool_call_update']
        started = calls[0]
        self.assertEqual((started['title'], started['kind']), ('start_task', 'other'))
        [ended] = [u for u in calls if u.get('status') == 'completed']
        self.assertIn('Started calc.fix', ended['content'][0]['content']['text'])
        # The lead's words after the call reach the client: its own, or its
        # answer to the lookout note that joins the turn when the task ends.
        self.assertTrue(''.join(u['content']['text'] for u in updates
                                if u['sessionUpdate'] == 'agent_message_chunk'))
        # The thread was the lead it asked for, which T3 Code's words never
        # reached: Sonny took the person's out of them. The lookout's note
        # of the task's end starts a turn of its own if this one ended first.
        [turn] = self.lead_turns()
        # The client knows the call by its turn too, from start to end: a
        # later turn may use the same call id.
        self.assertRegex(started['toolCallId'], rf"^{turn['turn']}/.+")
        self.assertEqual(ended['toolCallId'], started['toolCallId'])
        prompts = self.daemon.request('prompts', bot='calc.lead', turn=turn['turn'])['result']['prompts']
        # The words as written: the daemon's line after them says when.
        self.assertEqual(prompts[0]['text'], 'script')

        # The task opens as the lead thread's child, with its brief as the
        # first message, through this thread's own tools.
        self.assertEqual(delegated['name'], 'delegate_task')
        turns = self.daemon.request('turns', bot='calc.fix')['result']['turns']
        brief = self.daemon.request('prompts', bot='calc.fix', turn=turns[0]['turn'])['result']['prompts'][0]['text']
        self.assertEqual(delegated['arguments'], {'task': brief, 'title': 'fix', 'clientRequestId': 'calc.fix'})
        self.assertTrue(all(h.get('authorization') == 'Bearer thread-1'
                            or h.get('Authorization') == 'Bearer thread-1' for h in self.t3.headers))

        # That thread, which T3 Code opens in the lead's folder, is the
        # task's, not the folder's lead: it answers with the task's work.
        child, child_session = self.open(repo)
        answered, updates, end = child.ended(child.ask('session/prompt', {
            'sessionId': child_session, 'prompt': self.wrapped(brief)}), child_session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        said = [u for u in updates if u['sessionUpdate'] == 'agent_message_chunk']
        self.assertTrue(said)
        # Its answer, shown whether the task ended before the thread came or
        # after, is a reply a client reacts to.
        reacted, _ = child.answer_of(child.ask('_sonny/react', {
            'sessionId': child_session, 'messageId': said[-1]['messageId'], 'emoji': '👍'}))
        self.assertEqual(reacted.get('result'), {}, reacted)
        kept = self.path / '.sonny/t3/sessions' / child_session
        fix = self.daemon.request('inspect', bot='calc.fix')['result']
        # The thread is the task by its identity and store, not its name alone.
        pinned = json.loads(kept.read_text())
        self.assertEqual((pinned['bot'], pinned['bot_id']), ('calc.fix', fix['bot_id']))
        self.assertRegex(pinned['store'], '^[0-9a-f]{16}$')
        self.assertEqual([b['name'] for b in self.daemon.request('bots')['result']['bots']],
                         ['calc.fix', 'calc.lead'])
        # T3 Code tells the lead's thread its child ended; the lead hears of
        # its task from the lookout, so that message starts no turn.
        answered, _, end = thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped(
            'Delegated task node-1 reached a terminal state. Use task_status with taskId node-1 to read the result.')}),
            session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual(len(self.lead_turns()), 1)

    def test_a_prompt_that_steers_is_answered_once_it_is_in_and_the_work_ends_once(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        self.t3.delegating = False
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        first = thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('script')})
        seen = thread.until(lambda m: m.get('method') == 'session/request_permission')
        [asked] = [m for m in seen if m.get('method') == 'session/request_permission']
        # The first prompt was answered once its words were in, and the
        # work waits on the person.
        [answered] = [m for m in seen if m.get('id') == first and 'method' not in m]
        opener = answered['result']['messageId']
        states = [m['params']['update']['state'] for m in seen if m.get('method') == 'session/update'
                  and m['params']['update']['sessionUpdate'] == 'state_update']
        self.assertEqual(states[-1], 'requires_action')
        # A second prompt while the turn runs steers it: it too is answered
        # once it is in, and the work the two are in ends once.
        second = thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('and the tests')})
        answered, updates, end = thread.ended(second, session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertNotEqual(answered['result']['messageId'], opener)
        # The steer lifted the call's wait out of the turn, which ended: the
        # call waits on as the session's background work, and the person
        # allows it after, as a person does.
        call = asked['params']['subject']['toolCall']['toolCallId']
        self.assertEqual(end['background'], [{'type': 'tool_call', 'toolCallId': call}])
        thread.send({'id': asked['id'], 'result': {'outcome': {'outcome': 'selected', 'optionId': 'allow'}}})
        # One turn ran; the second prompt was taken into it.
        turns = self.daemon.request('turns', bot='calc.lead')['result']['turns']
        self.assertEqual([t['status'] for t in turns], ['completed'])
        sent = self.daemon.request('messages', bot='calc.lead')['result']['messages']
        # The opener reads as its turn; the steer as taken into it. The
        # lookout's note of the task's end may join the turn too, at once.
        sent = [m for m in sent if m.get('origin') != 'lookout']
        self.assertEqual([(m['status'], m['turn']) for m in sent],
                         [('completed', turns[0]['turn']), ('taken', turns[0]['turn'])])
        # The task's start, lifted and allowed, still opens its thread once
        # it ends. T3 Code would not take the task as a child: it opens as a
        # thread of its own, in its worktree.
        self.assertEqual(self.t3.calls.get(timeout=30)['name'], 'delegate_task')
        launch = self.t3.calls.get(timeout=30)
        self.assertEqual(launch['name'], 't3_thread_launch')
        self.assertEqual(launch['arguments']['workspaceStrategy'],
                         {'type': 'existing_worktree', 'worktreePath': str(self.path / '.sonny/worktrees/calc.fix')})

    def test_a_task_allowed_long_after_a_message_lifted_its_start_opens_its_thread(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('script')})
        [asked] = [m for m in thread.until(lambda m: m.get('method') == 'session/request_permission')
                   if m.get('method') == 'session/request_permission']
        # A message lifts the start's wait out of its turn; the lead works
        # on through more history than one page of it before the person
        # allows the start.
        self.daemon.request('submit', bot='calc.lead', request_id='m', prompt='look', delivery='steer')
        for n in range(40):
            deadline = time.monotonic() + 30
            while self.daemon.request('inspect', bot='calc.lead')['result'].get('running_turn') is not None:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.02)
            self.daemon.request('submit', bot='calc.lead', request_id=f'more-{n}', prompt=f'more {n}',
                                delivery='queue')
        nodes = self.daemon.request('history_nodes', bot='calc.lead', limit=64)['result']['nodes']
        self.assertNotIn(1, [node['turn'] for node in nodes])
        thread.send({'id': asked['id'], 'result': {'outcome': {'outcome': 'selected', 'optionId': 'allow'}}})
        self.assertEqual(self.t3.calls.get(timeout=30)['name'], 'delegate_task')

    def test_a_prompt_cancelled_while_it_waits_in_line_is_answered(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        # Paused, the daemon starts nothing: the prompt waits in line.
        self.assertIn('result', self.daemon.request('pause', reason='rehearsal'))
        prompt = thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('hello')})
        deadline = time.monotonic() + 10
        while not self.daemon.request('messages', bot='calc.lead')['result']['messages']:
            self.assertLess(time.monotonic(), deadline, 'the prompt never reached the daemon')
            time.sleep(.05)
        thread.send({'method': 'session/cancel', 'params': {'sessionId': session}})
        answered, _, end = thread.ended(prompt, session)
        self.assertIn('messageId', answered['result'])
        self.assertEqual(end['stopReason'], 'cancelled')
        [sent] = self.daemon.request('messages', bot='calc.lead')['result']['messages']
        self.assertEqual((sent['status'], sent['turn']), ('withdrawn', None))
        self.assertEqual(self.daemon.request('turns', bot='calc.lead')['result']['turns'], [])

    def test_a_turn_stopped_with_a_prompt_in_line_says_so_and_the_session_runs_on(self):
        """On a thread that watched the turn from its start, and on one that
        came back partway, whose first state is where it stands, no end."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        waits = lambda m: m.get('method') == 'session/request_permission'
        thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('script')})
        thread.until(waits)
        turn = self.daemon.request('inspect', bot='calc.lead')['result']['running_turn']
        self.daemon.request('submit', bot='calc.lead', request_id='next', prompt='hello', delivery='queue')
        back = Thread(self, self.env, repo)
        back.init()
        back.ask('session/resume', {'sessionId': session, 'cwd': str(repo), 'mcpServers': []})
        back.until(waits)
        self.daemon.request('interrupt', bot='calc.lead', turn=turn)
        for client in (thread, back):
            client.until(lambda m: m.get('params', {}).get('update', {}).get('stopReason') == 'end_turn')
            states = [(u['state'], u.get('stopReason')) for u in client.updates(session)
                      if u['sessionUpdate'] == 'state_update']
            stopped = states.index(('idle', 'cancelled'))
            self.assertEqual(states[stopped + 1:], [('running', None), ('idle', 'end_turn')])
        self.assertEqual([state for state in states[:stopped] if state[1]], [])

    def test_a_call_a_message_lifted_is_put_to_a_thread_that_comes_back(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        first = thread.ask('session/prompt', {'sessionId': session, 'prompt': self.wrapped('script')})
        [asked] = [m for m in thread.until(lambda m: m.get('method') == 'session/request_permission')
                   if m.get('method') == 'session/request_permission']
        thread.close()
        # A message lifts the wait out of its turn, which ends; the call
        # still waits for the person.
        self.daemon.request('submit', bot='calc.lead', request_id='m', prompt='look', delivery='steer')
        deadline = time.monotonic() + 30
        while self.daemon.request('inspect', bot='calc.lead')['result'].get('running_turn') is not None:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        # A thread that comes back, with no turn running, puts it again.
        back = Thread(self, self.env, repo)
        back.init()
        back.ask('session/resume', {'sessionId': session, 'cwd': str(repo), 'mcpServers': []})
        [again] = [m for m in back.until(lambda m: m.get('method') == 'session/request_permission')
                   if m.get('method') == 'session/request_permission']
        self.assertEqual(again['params']['subject']['toolCall']['toolCallId'],
                         asked['params']['subject']['toolCall']['toolCallId'])

    def test_a_standing_loop_the_lead_left_running_does_not_set_where_a_thread_replays_from(self):
        """A lead keeps a detached loop running through many turns, as an
        hourly measure loop does. A thread that comes replays from its
        running turn or from now, not from the loop's turn; the loop's end
        still reaches the thread as the turn the lead takes on hearing it."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', tools=['echo', 'shell'])

        def run(request_id, prompt):
            self.daemon.request('submit', bot='calc.lead', request_id=request_id, prompt=prompt,
                                delivery='queue')
            deadline = time.monotonic() + 30
            while self.daemon.request('inspect', bot='calc.lead')['result'].get('running_turn') is not None or \
                    self.daemon.request('messages', bot='calc.lead', waiting=True, limit=1)['result']['messages']:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.02)

        run('loop', 'detach:while [ ! -f stop ]; do sleep 0.1; done')
        [loop] = self.daemon.request('processes', bot='calc.lead')['result']['processes']
        self.assertEqual(loop['kind'], 'detached')
        for n in range(30):
            run(f'more-{n}', f'more {n}')
        # The events from the loop's turn on, which a replay from there
        # would deliver.
        since_loop, after = 0, 0
        while True:
            page = self.daemon.request('events', bot='calc.lead', after=after, limit=256)['result']
            since_loop += sum(1 for e in page['events'] if (e.get('turn') or 0) >= loop['turn'])
            if not page['events']:
                break
            after = page['next_cursor']
        self.assertGreater(since_loop, 100)
        before = {row['session'] for row in self.daemon.request('stats')['result']['connections']}
        thread, session = self.open(repo)
        self.adopt(thread, session)
        delivered = sum(row['delivered'] for row in self.daemon.request('stats')['result']['connections']
                        if row['session'] not in before and row['program'] == 'unnamed')
        # The thread's own words make two turns' worth at most.
        self.assertLess(delivered, 20, since_loop)
        # The loop ends: the lead is told and takes a turn on it, which the
        # thread shows.
        (repo / 'stop').write_text('')
        seen = thread.until(lambda m: m.get('params', {}).get('update', {}).get('state') == 'idle', timeout=60)
        updates = [m['params']['update'] for m in seen]
        [said] = [u for u in updates if u['sessionUpdate'] == 'user_message']
        self.assertIn(loop['handle'], json.dumps(said['content']))
        self.assertEqual(updates[-1]['stopReason'], 'end_turn')
        self.assertEqual(self.daemon.request('processes', bot='calc.lead')['result']['processes'], [])

    def test_a_thread_that_opens_leaves_the_tool_host_another_build_runs_and_its_scripts(self):
        """Row 29 of code mode: a client of a newer build started the tool
        host; a thread opening on this build adds what is missing and
        replaces nothing, so the script the host runs goes on to its end."""
        tool = json.loads(subprocess.run([str(self.sonny), 'mcp', 'tool'], env=self.env, check=True,
                                         capture_output=True, text=True).stdout)
        made = dict(workspace=str(self.path), model='openai/synthetic-model', instructions='Task.',
                    tools=['echo', 'shell'], declare=[tool], settings={'steps_only': ['*']})
        self.daemon.request('create', bot='calc.task', **made)
        # As a window of a later release kept it: a window replaces only
        # what an older release started.
        other = {'HOME': str(self.path), 'AGENT_BIN': str(self.binary), 'SONNY_BUILD': '999.0.0 1',
                 'SONNY_PROGRAM': str(self.sonny)}
        self.daemon.request('companions', add={'name': 'sonny-tool-host', 'command': str(self.sonny),
                                               'args': ['tool-host'], 'env': other})
        log = self.store.parent / f'{self.store.name}.companions' / 'sonny-tool-host.log'
        deadline = time.monotonic() + 15
        # The host's first start moves the agent onto Sonny's tool sets:
        # back to these.
        while not (log.exists() and '"moved_onto_sets"' in log.read_text()):
            self.assertLess(time.monotonic(), deadline, 'the tool host never looked')
            time.sleep(.05)
        self.daemon.request('configure', bot='calc.task', sets=None, select=None,
                            **{k: v for k, v in made.items() if k != 'workspace'})
        self.model.call_script = [('exec', 'const r = await tools.shell({command: "sleep 3; echo ran"});\n'
                                           'text(r.stdout.trim());')]
        turn = self.daemon.request('submit', bot='calc.task', request_id='s', prompt='script')['result']['message']
        while not [c for c in self.daemon.request('tool_calls', tag='sonny')['result']['calls'] if c['taken_ms']]:
            self.assertLess(time.monotonic(), deadline, 'the script never started')
            time.sleep(.05)
        # A thread opens on the folder's lead, which starts Sonny's services.
        thread, session = self.open(self.repo())
        self.adopt(thread, session)
        thread.close()
        self.assertEqual(self.daemon.finished(turn, 30)['data']['status'], 'completed')
        events = self.daemon.request('events', bot='calc.task', after=0, limit=256)['result']['events']
        [done] = [e for e in events if e['turn'] == turn and e['event'] == 'tool_completed']
        said = node_item(self.daemon, 'calc.task', done['data']['node'])['result']['output']
        self.assertTrue(said.endswith('Output:\nran'), said)
        # The thread added the companions missing, on its own build.
        kept = {c['name']: c for c in self.daemon.request('companions')['result']['companions']}
        self.assertEqual(kept['sonny-tool-host']['env'], other)
        self.assertIn('sonny-lookout', kept)

    def test_a_turn_the_lead_takes_on_its_own_shows_in_the_thread(self):
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.')
        thread, session = self.open(repo)
        self.adopt(thread, session)
        # A model that reasons before it answers: the reply, which
        # streamed, is said once.
        self.model.history_reasoning = {'type': 'reasoning', 'id': 'rs_1',
                                        'summary': [{'type': 'summary_text', 'text': 'Thought.'}]}
        answered, updates, end = thread.ended(thread.ask('session/prompt', {'sessionId': session,
                                                                            'prompt': self.wrapped('hello')}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual(''.join(u['content']['text'] for u in updates
                                 if u['sessionUpdate'] == 'agent_message_chunk'), 'reply:hello')
        self.model.history_reasoning = None
        # The lookout wakes the lead, as when a task finished: no prompt of
        # the thread's, so the thread is told what started it.
        self.daemon.request('submit', bot='calc.lead', request_id='lookout-1', prompt='fix finished')
        seen = thread.until(lambda m: m.get('params', {}).get('update', {}).get('state') == 'idle')
        updates = [m['params']['update'] for m in seen]
        self.assertEqual(updates[0], {'sessionUpdate': 'state_update', 'state': 'running', 'background': []})
        [said] = [u for u in updates if u['sessionUpdate'] == 'user_message']
        self.assertEqual(said['content'], [{'type': 'text', 'text': 'fix finished'}])
        self.assertRegex(said['messageId'], r'^calc\.lead/\d+$')
        self.assertTrue([u for u in updates if u['sessionUpdate'] == 'agent_message_chunk'])
        self.assertEqual(updates[-1]['stopReason'], 'end_turn')

    def test_the_model_picked_in_the_thread_is_the_leads(self):
        repo = self.repo()
        (self.path / '.sonny').mkdir(exist_ok=True)
        (self.path / '.sonny' / 'models').write_text(
            'openai/synthetic-model\nopenai/other-model # faster\nanthropic/claude-x\n')
        # The provider lists a model the file does not name yet.
        self.model.models = ('synthetic-model', 'other-model', 'newer-model')
        self.model.model_names = {'newer-model': 'Newer Model'}
        self.model.context_window = 1_000_000
        thread, session = self.open(repo)
        option, effort, speed = self.opened['result']['configOptions']
        # Named by `configId`, as version 2 names it.
        self.assertNotIn('id', option)
        self.assertEqual((option['configId'], option['category'], option['currentValue']),
                         ('model', 'model', 'default'))
        self.assertEqual([c['value'] for c in option['options']],
                         ['default', 'openai/synthetic-model', 'openai/other-model', 'openai/newer-model',
                          'anthropic/claude-x'])
        # Shown by the name the provider lists, else the name Sonny gives
        # it, beside the provider; the full id is in the description.
        self.assertEqual([c['name'] for c in option['options'][1:]],
                         ['Synthetic Model · openai', 'Other Model · openai', 'Newer Model · openai',
                          'X · anthropic'])
        self.assertEqual(option['options'][2]['description'], 'faster (openai/other-model)')
        self.assertEqual(option['options'][3]['description'], 'openai/newer-model')
        self.assertEqual((effort['configId'], effort['category'], effort['currentValue']),
                         ('effort', 'thought_level', 'default'))
        self.assertEqual([c['value'] for c in effort['options']],
                         ['default', 'low', 'medium', 'high', 'xhigh', 'max'])
        # A speed as an effort: before there is a lead, every tier.
        self.assertEqual((speed['configId'], speed['category'], speed['currentValue']),
                         ('speed', 'speed', 'default'))
        self.assertEqual([c['value'] for c in speed['options']], ['default', 'standard', 'fast', 'ultrafast'])
        # Picked before there is a lead: the lead Sonny makes runs it.
        picked, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'model', 'type': 'id', 'value': 'openai/other-model'}))
        self.assertEqual(picked['result']['configOptions'][0]['currentValue'], 'openai/other-model')
        answered, updates, end = thread.ended(thread.ask('session/prompt', {'sessionId': session,
                                                                            'prompt': self.wrapped('hello')}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        lead = self.daemon.request('inspect', bot='calc.lead')['result']
        self.assertEqual((lead['provider'], lead['model']), ('openai', 'other-model'))
        # A lead's thread offers its family's models only.
        [shown] = [u for u in updates if u['sessionUpdate'] == 'config_option_update']
        option, _, speed = shown['configOptions']
        # A lead's thread offers the tiers its model serves.
        self.assertEqual(([c['value'] for c in speed['options']], speed['currentValue']),
                         (['default', 'standard'], 'standard'))
        self.assertEqual(option['currentValue'], 'openai/other-model')
        self.assertEqual([c['value'] for c in option['options']],
                         ['default', 'openai/synthetic-model', 'openai/other-model', 'openai/newer-model'])
        refused, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'model', 'type': 'id', 'value': 'anthropic/claude-x'}))
        self.assertEqual(refused['error']['code'], -32602)
        # Picked while the lead is idle: it runs it at once.
        switched, updates = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'model', 'type': 'id', 'value': 'openai/synthetic-model'}))
        self.assertEqual(switched['result']['configOptions'][0]['currentValue'], 'openai/synthetic-model')
        self.assertEqual(self.daemon.request('inspect', bot='calc.lead')['result']['model'], 'synthetic-model')
        # An effort the family takes, at once too; one it does not is refused.
        refused, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'effort', 'type': 'id', 'value': 'ultra'}))
        self.assertEqual(refused['error']['code'], -32602)
        raised, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'effort', 'type': 'id', 'value': 'max'}))
        self.assertEqual(raised['result']['configOptions'][1]['currentValue'], 'max')
        lead = self.daemon.request('inspect', bot='calc.lead')['result']
        self.assertEqual((lead['model'], lead['effort']), ('synthetic-model', 'max'))
        # A tier its model does not serve is refused; standard is taken.
        refused, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'speed', 'type': 'id', 'value': 'fast'}))
        self.assertEqual(refused['error']['code'], -32602)
        steady, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'speed', 'type': 'id', 'value': 'standard'}))
        self.assertEqual(steady['result']['configOptions'][2]['currentValue'], 'standard')
        # Another thread in the folder is a lead of its own, named after its
        # first words, which T3 Code's last pick makes: the lead that is
        # there keeps its own.
        other, again = self.open(repo)
        for option, value in (('model', 'openai/other-model'), ('effort', 'low'), ('speed', 'fast')):
            other.answer_of(other.ask('session/set_config_option', {
                'sessionId': again, 'configId': option, 'type': 'id', 'value': value}))
        answered, _, end = other.ended(other.ask('session/prompt', {'sessionId': again,
                                                                    'prompt': self.wrapped('again')}), again)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        lead = self.daemon.request('inspect', bot='calc.lead')['result']
        self.assertEqual((lead['model'], lead['effort']), ('synthetic-model', 'max'))
        made = self.daemon.request('inspect', bot='calc.lead.again')['result']
        self.assertEqual((made['model'], made['effort'], made['settings']['speed']), ('other-model', 'low', 'fast'))
        # A thread whose first words are `/switch NAME` is that lead, and one
        # asking for a lead the folder has not is refused.
        third, session = self.open(repo)
        self.adopt(third, session, 'again')
        answered, _, end = third.ended(third.ask('session/prompt', {'sessionId': session,
                                                                    'prompt': self.wrapped('and more')}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual(len(self.daemon.request('turns', bot='calc.lead.again')['result']['turns']), 2)
        fourth, session = self.open(repo)
        refused, _ = fourth.answer_of(fourth.ask('session/prompt', {'sessionId': session,
                                                                     'prompt': self.wrapped('/switch gone')}))
        self.assertIn('error', refused)
        # Another lead outlives the folder's first.
        self.assertIn('result', self.daemon.request('delete', bot='calc.lead'))
        fifth, session = self.open(repo)
        self.adopt(fifth, session, 'again')

    def test_a_client_picks_the_lead_behind_a_thread_and_lists_the_leads_to_reopen(self):
        """Any client, not only T3 Code: the agent picker names the folder's
        leads, and `session/list` lists them by ids `session/resume`
        takes."""
        repo = self.repo()
        made = {'workspace': str(repo), 'model': 'openai/synthetic-model', 'instructions': 'Lead.'}
        for bot in ('calc.lead', 'calc.lead.billing'):
            self.assertIn('result', self.daemon.request('create', bot=bot, **made))
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}
        thread = Thread(self, env, repo)
        thread.init(name='slack-bridge')
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(repo), 'mcpServers': []}))
        session = opened['result']['sessionId']
        picker = opened['result']['configOptions'][-1]
        self.assertEqual((picker['configId'], picker['currentValue']), ('agent', 'default'))
        self.assertEqual([c['value'] for c in picker['options']], ['default', 'calc.lead', 'calc.lead.billing'])
        # Picked before the first prompt: that prompt goes to that lead.
        picked, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead.billing'}))
        self.assertEqual(picked['result']['configOptions'][-1]['currentValue'], 'calc.lead.billing')
        hello = [{'type': 'text', 'text': 'hello'}]
        answered, _, end = thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': hello}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual(len(self.daemon.request('turns', bot='calc.lead.billing')['result']['turns']), 1)
        self.assertEqual(self.daemon.request('turns', bot='calc.lead')['result']['turns'], [])
        # Picked once the thread is a lead's: it moves to the one picked.
        moved, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead'}))
        self.assertEqual(moved['result']['configOptions'][-1]['currentValue'], 'calc.lead')
        answered, _, end = thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': hello}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual(len(self.daemon.request('turns', bot='calc.lead')['result']['turns']), 1)
        refused, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead.gone'}))
        self.assertEqual(refused['error']['code'], -32602)
        # Listed by folder and in all: each by its name, its identity and its
        # store's lineage.
        ids = {bot: self.daemon.request('inspect', bot=bot)['result']['bot_id']
               for bot in ('calc.lead', 'calc.lead.billing')}
        for params in ({'cwd': str(repo)}, {}):
            listed, _ = thread.answer_of(thread.ask('session/list', params))
            sessions = listed['result']['sessions']
            self.assertEqual([(s['title'], s['cwd']) for s in sessions],
                             [(bot, str(repo)) for bot in ('calc.lead', 'calc.lead.billing')])
            for found in sessions:
                lead, store = found['sessionId'].rsplit('@', 1)
                self.assertEqual(lead, f'{found["title"]}#{ids[found["title"]]}')
                self.assertRegex(store, r'^[0-9a-f]{16}$')
        first, billing = (s['sessionId'] for s in sessions)
        # A listed lead reopens, as that lead even once a session of that id
        # was moved to another.
        reopened = Thread(self, env, repo)
        reopened.init()
        answered, _ = reopened.answer_of(reopened.ask('session/resume', {'sessionId': first, 'cwd': str(repo),
                                                                          'mcpServers': []}))
        self.assertEqual(answered['result']['configOptions'][-1]['currentValue'], 'calc.lead')
        moved, _ = reopened.answer_of(reopened.ask('session/set_config_option', {
            'sessionId': first, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead.billing'}))
        self.assertEqual(moved['result']['configOptions'][-1]['currentValue'], 'calc.lead.billing')
        reopened.close()
        answered, _ = Thread.resumed(self, env, repo, first)
        self.assertEqual(answered['result']['configOptions'][-1]['currentValue'], 'calc.lead')
        self.assertIn('result', self.resume(repo, billing))
        # One removed since, or of another store, does not.
        lead, store = billing.rsplit('@', 1)
        stale = f'calc.lead.billing#{ids["calc.lead.billing"] + 100}@{store}'
        self.assertIn('error', self.resume(repo, stale))
        other = f'{lead}@{"0" * 16 if store != "0" * 16 else "1" * 16}'
        self.assertIn('another store', self.resume(repo, other)['error']['message'])

    def test_a_task_the_lead_starts_is_a_subagent_of_its_session(self):
        """Any client but T3 Code: a task the lead starts is the lead
        session's subagent, announced on it, linked from the call that
        started it, and followed in a session of its own that opens with
        the lead's brief and takes only a cancel; it is background work of
        the lead's session while it works. `session/list` lists leads only,
        and a lead's session comes back with its history replayed."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD)
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}
        thread = Thread(self, env, repo)
        thread.init(name='slack-bridge')
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(repo), 'mcpServers': []}))
        session = opened['result']['sessionId']
        thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead'}))
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        answered, updates, end = thread.ended(thread.ask('session/prompt', {
            'sessionId': session, 'prompt': [{'type': 'text', 'text': 'script'}]}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        prompted = answered['result']['messageId']
        fix = self.daemon.request('inspect', bot='calc.fix')['result']
        # Announced on the lead's session, by an id of its name, identity
        # and store.
        [announced] = [u for u in updates if u['sessionUpdate'] == 'subagent_update' and 'title' in u]
        child = announced['sessionId']
        # Its own under this session, which another session on the lead
        # does not share.
        mine, task = child.split('/', 1)
        self.assertEqual(mine, session)
        name, store = task.rsplit('@', 1)
        self.assertEqual(name, f'calc.fix#{fix["bot_id"]}')
        self.assertRegex(store, r'^[0-9a-f]{16}$')
        self.assertEqual((announced['title'], announced['cwd'], announced['capabilities']),
                         ('calc.fix', fix['workspace'], {'cancel': {}}))
        # The call that started it links to it.
        linked = [c for u in updates if u['sessionUpdate'] == 'tool_call_update'
                  for c in u.get('content') or [] if c.get('type') == 'session']
        self.assertEqual(linked, [{'type': 'session', 'sessionId': child}])
        # Its session opens with the brief, as the lead's message to it,
        # and its work ends there as any session's does.
        deadline = time.monotonic() + 30
        def shown_done(updates):
            states = [u['state'] for u in updates if u['sessionUpdate'] == 'state_update']
            said = [u for u in updates if u['sessionUpdate'] == 'agent_message_chunk']
            return said and states and states[-1] == 'idle'
        def mirrored():
            return [u['state']['state'] for u in thread.updates(session)
                    if u['sessionUpdate'] == 'subagent_update' and 'state' in u]
        # Its state shows on the lead's session too, sent just after its
        # own session's.
        while not (shown_done(thread.updates(child)) and mirrored()[-1:] == ['idle']):
            self.assertLess(time.monotonic(), deadline, (thread.updates(child), mirrored()))
            try:
                thread.log.append(thread.messages.get(timeout=1))
            except queue.Empty:
                pass
        mine = thread.updates(child)
        [brief] = [u for u in mine if u['sessionUpdate'] == 'session_message']
        self.assertEqual(brief['senderSessionId'], session)
        self.assertRegex(brief['messageId'], r'^calc\.fix/\d+$')
        self.assertIn('Fix calc.py.', brief['content'][0]['text'])
        self.assertTrue([u for u in mine if u['sessionUpdate'] == 'agent_message_chunk'])
        # It takes a cancel, and nothing else.
        refused, _ = thread.answer_of(thread.ask('session/prompt', {
            'sessionId': child, 'prompt': [{'type': 'text', 'text': 'how is it going?'}]}))
        self.assertEqual(refused['error']['code'], -32602)
        closed, _ = thread.answer_of(thread.ask('session/close', {'sessionId': child}))
        self.assertEqual(closed['error']['code'], -32602)
        # Listed: leads only, by folder and in all; a task's id does not
        # open a session of its own.
        for params in ({'cwd': str(repo)}, {}):
            listed, _ = thread.answer_of(thread.ask('session/list', params))
            self.assertEqual([s['title'] for s in listed['result']['sessions']], ['calc.lead'])
        self.assertEqual(self.resume(repo, child)['error']['code'], -32602)
        lead = listed['result']['sessions'][0]['sessionId']
        thread.close()
        # The lookout tells the lead its task ended, in its turn or in one
        # of its own; the lead is at rest once it has heard.
        def heard():
            sent = self.daemon.request('messages', bot='calc.lead')['result']['messages']
            turns = self.daemon.request('turns', bot='calc.lead')['result']['turns']
            return (any(m.get('origin') == 'lookout' for m in sent)
                    and all(m['status'] in ('completed', 'taken') for m in sent)
                    and all(t['status'] == 'completed' for t in turns))
        deadline = time.monotonic() + 30
        while not heard():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.05)
        # The lead's session comes back with its history, as it ended, then
        # where it stands now, before it is answered.
        back = Thread(self, env, repo)
        back.init()
        resumed = back.ask('session/resume', {'sessionId': lead, 'cwd': str(repo), 'mcpServers': [],
                                              'replayFrom': {'type': 'start'}})
        answered, replayed = back.answer_of(resumed)
        self.assertIn('configOptions', answered['result'])
        kinds = [u['sessionUpdate'] for u in replayed]
        done = kinds.index('replay_complete')
        self.assertEqual(kinds[-1], 'state_update')
        self.assertEqual(replayed[-1]['state'], 'idle')
        history = replayed[:done]
        [said] = [u for u in history if u['sessionUpdate'] == 'user_message' and u['messageId'] == prompted]
        self.assertEqual(said['content'], [{'type': 'text', 'text': 'script'}])
        self.assertEqual(said['messageId'], prompted)
        [started] = [u for u in history if u['sessionUpdate'] == 'tool_call_update' and u.get('name') == 'start_task']
        self.assertEqual([u['status'] for u in history if u['sessionUpdate'] == 'tool_call_update'
                          and u['toolCallId'] == started['toolCallId']], ['in_progress', 'completed'])
        # The lead's replies whole, each as one message.
        self.assertTrue([u for u in history if u['sessionUpdate'] == 'agent_message'])
        self.assertNotIn('state_update', kinds[:done])
        # Only from the start.
        refused, _ = back.answer_of(back.ask('session/resume', {
            'sessionId': lead, 'cwd': str(repo), 'mcpServers': [], 'replayFrom': {'type': 'message', 'messageId': prompted}}))
        self.assertEqual(refused['error']['code'], -32602)

    def test_a_client_names_who_wrote_each_prompt_and_who_answered_for_a_call(self):
        """A client several people write through, as a team's chat bridge:
        `_meta.person` names who wrote a prompt, which the lead reads, and
        who chose Allow or Deny, which the daemon keeps."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', sets=LEAD, approve_sets=GATED, approver='manual', settings=SONNY_MADE)
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}
        thread = Thread(self, env, repo)
        thread.init(name='slack-bridge')
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(repo), 'mcpServers': []}))
        session = opened['result']['sessionId']
        thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead'}))
        # A name the daemon does not take is refused before anything is sent.
        refused, _ = thread.answer_of(thread.ask('session/prompt', {
            'sessionId': session, 'prompt': [{'type': 'text', 'text': 'hi'}], '_meta': {'person': 'Ana Lopez'}}))
        self.assertEqual(refused['error']['code'], -32602)
        self.assertEqual(self.daemon.request('turns', bot='calc.lead')['result']['turns'], [])
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'fix', 'brief': 'Fix calc.py.'})]
        prompt = thread.ask('session/prompt', {'sessionId': session, 'prompt': [{'type': 'text', 'text': 'script'}],
                                               '_meta': {'person': 'ana'}})
        [asked] = [m for m in thread.until(lambda m: m.get('method') == 'session/request_permission')
                   if m.get('method') == 'session/request_permission']
        # The model read the words, then who wrote them and when.
        content = self.model.requests.get(timeout=5)['input'][-1]['content']
        self.assertEqual(content[0]['text'], 'script')
        self.assertRegex(content[1]['text'], rf'^\[Message calc\.lead/\d+, written by ana\.{SENT}\]$')
        thread.send({'id': asked['id'], 'result': {'outcome': {'outcome': 'selected', 'optionId': 'deny'},
                                                   '_meta': {'person': 'bo'}}})
        answered, _, end = thread.ended(prompt, session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        events = self.daemon.request('events', bot='calc.lead', after=0, limit=256)['result']['events']
        [denied] = [e['data'] for e in events if e['event'] == 'tool_completed']
        self.assertEqual([(v['by'], v['allow']) for v in denied['approvals']], [('bo', False)])

    def test_reactions_go_both_ways_between_the_lead_and_a_client(self):
        """The lead's own reaction reaches the client as `_sonny/react`; a
        client's reaction to one of the lead's replies is attached to the
        lead's next model call, as the person's in Sonny's window, or as the
        words of the person the client names."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.', declare=[declared('react')], settings=SONNY_MADE)
        self.daemon.request('create', bot='calc.lead.billing', workspace=str(repo),
                            model='openai/synthetic-model', instructions='Lead.')
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}
        thread = Thread(self, env, repo)
        thread.init(name='slack-bridge')
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(repo), 'mcpServers': []}))
        session = opened['result']['sessionId']
        thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead'}))
        script = [{'type': 'text', 'text': 'script'}]
        self.model.call_script = [('react', {'emoji': '👀'})]
        answered, updates, end = thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': script}),
                                              session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertEqual([m['params'] for m in thread.log if m.get('method') == '_sonny/react'],
                         [{'sessionId': session, 'emoji': '👀', 'remove': False}])

        def reply(updates):
            [said] = {u['messageId'] for u in updates if u['sessionUpdate'] == 'agent_message_chunk'}
            return said
        older = reply(updates)
        last = reply(thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': script}), session)[1])

        def react(params):
            answered, _ = thread.answer_of(thread.ask('_sonny/react', {'sessionId': session, **params}))
            return answered
        self.assertEqual(react({'messageId': 'calc.lead-0-9', 'emoji': '🎉'})['error']['code'], -32602)
        self.assertEqual(react({'messageId': older, 'emoji': 'nice'})['error']['code'], -32602)
        self.assertEqual(react({'messageId': older, 'emoji': '🎉'})['result'], {})
        # The person's own is a relation about that reply, which every
        # window draws under it; one again is the same one, and is not sent
        # twice. A teammate's is told the lead, and kept nowhere.
        def on():
            related = self.daemon.request('relations', bot='calc.lead', kinds=['reaction'])['result']['relations']
            return [(r['node'], r['body']) for r in reversed(related)]
        self.assertEqual(len(on()), 1)
        self.assertEqual(on()[0][1], {'key': '🎉'})
        self.assertIn('result', react({'messageId': older, 'emoji': '🎉'}))
        self.assertIn('result', react({'messageId': last, 'emoji': '👍', '_meta': {'person': 'ana'}}))
        self.assertEqual(len(on()), 1)
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        hello = [{'type': 'text', 'text': 'hello'}]
        answered, _, end = thread.ended(thread.ask('session/prompt', {'sessionId': session, 'prompt': hello}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        said = [part['text'] for item in self.model.requests.get(timeout=5)['input'] if item.get('role') == 'user'
                for part in item['content'] if part.get('type') == 'input_text']
        # The older reply quoted; the last, which a teammate reacted to, not.
        self.assertIn('> done\n\n🎉', said)
        self.assertEqual(said.count('> done\n\n🎉'), 1)
        self.assertIn('👍', said)
        self.assertRegex(said[said.index('👍') + 1], rf'^\[Message calc\.lead/\d+, written by ana\.{SENT}\]$')
        # Taken off: off in the window too, and the lead is not told.
        self.assertIn('result', react({'messageId': older, 'emoji': '🎉', 'remove': True}))
        self.assertEqual([body for _, body in on()], [{'key': '🎉'}, {'key': '🎉', 'off': True}])
        self.assertEqual(len({node for node, _ in on()}), 1)
        # Moved to another lead: the first lead's replies are not its.
        moved, _ = thread.answer_of(thread.ask('session/set_config_option', {
            'sessionId': session, 'configId': 'agent', 'type': 'id', 'value': 'calc.lead.billing'}))
        self.assertEqual(moved['result']['configOptions'][-1]['currentValue'], 'calc.lead.billing')
        self.assertEqual(react({'messageId': last, 'emoji': '🎉'})['error']['code'], -32602)

    def test_the_leads_questions_are_forms_and_a_pick_answers_them(self):
        """A client that fills in forms gets each question the lead puts,
        live or still open from before it followed the lead; a pick goes
        to the lead as the person's answer, or as the words of the person
        the client names."""
        repo = self.repo()
        self.daemon.request('create', bot='calc.lead', workspace=str(repo), model='openai/synthetic-model',
                            instructions='Lead.')
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}

        def asked(question, first, second):
            return ('ask', {'question': question, 'why': 'It decides the schema.',
                            'options': [{'label': first, 'explanation': f'{first} it is.'},
                                        {'label': second, 'explanation': f'{second} it is.'}],
                            'recommended': 1, 'one_way': True})

        self.model.call_script = [[asked('Which database?', 'SQLite', 'Postgres'),
                                   asked('Which cache?', 'None', 'Redis')]]
        # Asked while no client that fills in forms follows the lead.
        thread = Thread(self, env, repo)
        thread.init()
        opened, _ = thread.answer_of(thread.ask('session/new', {'cwd': str(repo), 'mcpServers': []}))
        session = opened['result']['sessionId']
        answered, _, end = thread.ended(thread.ask('session/prompt', {
            'sessionId': session, 'prompt': [{'type': 'text', 'text': 'script'}]}), session)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertNotIn('elicitation/create', [m.get('method') for m in thread.log])
        thread.close()
        # A client that does, reopening the thread: both are put to it, the
        # oldest first.
        thread = Thread(self, env, repo)
        thread.init({'elicitation': {'form': {}}})
        thread.answer_of(thread.ask('session/resume', {'sessionId': session, 'cwd': str(repo), 'mcpServers': []}))
        forms = []

        def both(message):
            if message.get('method') == 'elicitation/create':
                forms.append(message)
            return len(forms) == 2
        thread.until(both)
        self.assertEqual([f['params']['message'].split('\n')[0] for f in forms], ['Which database?', 'Which cache?'])
        database = forms[0]['params']
        self.assertEqual(database['mode'], 'form')
        # As its card in a window says it, in its order.
        self.assertEqual(database['message'], 'Which database?\n\nIt decides the schema.\n\nWaits for your pick.')
        self.assertNotIn('toolCallId', database)
        pick = database['requestedSchema']['properties']['pick']
        self.assertNotIn('required', database['requestedSchema'])
        self.assertEqual(pick['oneOf'], [{'const': '1', 'title': '1  SQLite · recommended', 'description': 'SQLite it is.'},
                                         {'const': '2', 'title': '2  Postgres', 'description': 'Postgres it is.'}])
        self.assertEqual(database['requestedSchema']['properties']['words']['title'], 'Or type your answer')
        # The person picks for the first; a teammate the client names for
        # the second.
        thread.send({'id': forms[0]['id'], 'result': {'action': 'accept', 'content': {'pick': '2'}}})
        thread.send({'id': forms[1]['id'], 'result': {'action': 'accept', 'content': {'pick': '1'},
                                                      '_meta': {'person': 'ana'}}})
        # Until both answers reached the model, in whichever order the two
        # picks went: the questions' own options name Postgres too, so the
        # words alone say nothing of which has come.
        sent, texts = [], set()

        def answered(question):
            return any(t.startswith('You asked (') and question in t for t in texts)
        deadline = time.monotonic() + 30
        while not (answered('Which database?') and answered('Which cache?')):
            self.assertLess(time.monotonic(), deadline, sent)
            try:
                sent.append(json.dumps(self.model.requests.get(timeout=1)['input']))
            except queue.Empty:
                continue
            texts |= {part['text'] for item in json.loads(sent[-1])
                      if item.get('role') == 'user' and isinstance(item.get('content'), list)
                      for part in item['content'] if 'text' in part}
        database_answer = next(t for t in texts if t.startswith('You asked (') and 'Which database?' in t)
        self.assertRegex(database_answer, r'^You asked \(ask:\d+/script-0\): Which database\?\n\nPostgres$')
        cache_answer = next(t for t in texts if t.startswith('You asked (') and 'Which cache?' in t)
        self.assertRegex(cache_answer, r'^You asked \(ask:\d+/script-0\.1\): Which cache\?\n\nNone$')
        self.assertTrue(any(re.fullmatch(rf'\[Message calc\.lead\.script/\d+, written by ana\.{SENT}\]', t)
                            for t in texts), texts)
        # Each taken, and each answered, said so of its own call in the
        # thread's history: the person's answer with the words picked,
        # ana's named as hers.
        related = self.daemon.request('relations', bot='calc.lead.script',
                                      kinds=['opened', 'answer'])['result']['relations']
        said = sorted((r['kind'], r['call_id'], (r.get('body') or {}).get('words'),
                       json.dumps(r.get('by'))) for r in related)
        self.assertEqual(len(said), 4, related)
        by_lead = json.dumps({'from': {'bot': 'calc.lead.script', 'turn': json.loads(said[2][3])['from']['turn']}})
        self.assertEqual(said, [('answer', 'script-0', 'Postgres', 'null'),
                                ('answer', 'script-0.1', 'None', json.dumps({'person': 'ana'})),
                                ('opened', 'script-0', None, by_lead),
                                ('opened', 'script-0.1', None, by_lead)], related)
        # Once the person's answers are in, a question asked live comes as a
        # form on the call that put it; declined, it waits on.
        deadline = time.monotonic() + 30
        while any(m['status'] in ('running', 'queued', 'ready') for m in
                  self.daemon.request('messages', bot='calc.lead')['result']['messages']):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.05)
        self.model.call_script.append(asked('Which queue?', 'None', 'SQS'))
        thread.ask('session/prompt', {'sessionId': session, 'prompt': [{'type': 'text', 'text': 'script'}]})
        [live] = [m for m in thread.until(lambda m: m.get('method') == 'elicitation/create')
                  if m.get('method') == 'elicitation/create']
        self.assertEqual(live['params']['message'].split('\n')[0], 'Which queue?')
        # Known to the client by its turn too.
        self.assertRegex(live['params']['toolCallId'], r'^\d+/script-1$')
        # A pick naming someone by a name the daemon would not take answers
        # nothing, and is nobody's words.
        thread.send({'id': live['id'], 'result': {'action': 'accept', 'content': {'pick': '2'},
                                                  '_meta': {'person': 'Ana Lopez'}}})
        hello = thread.ask('session/prompt', {'sessionId': session, 'prompt': [{'type': 'text', 'text': 'hello'}]})
        _, updates, _ = thread.ended(hello, session)
        # The first end after it was shown may be the turn's it waited
        # behind, when that turn ended before taking it in: it runs next.
        later = []
        deadline = time.monotonic() + 30
        while not any('hello' in request for request in later):
            self.assertLess(time.monotonic(), deadline, updates)
            try:
                later.append(json.dumps(self.model.requests.get(timeout=1)['input']))
            except queue.Empty:
                continue
        self.assertFalse(any('script-1): Which queue' in request for request in later))

    def test_the_tasks_questions_come_to_its_subagent_session_as_forms(self):
        """A client that fills in forms, on a lead's session, gets each
        question the lead's tasks put, in the task's subagent session: one
        still open from before it came, asked live, and from a task the
        lead starts since; a pick answers it in that task."""
        repo = self.repo()
        made = {'workspace': str(repo), 'model': 'openai/synthetic-model'}
        self.daemon.request('create', bot='calc.lead', instructions='Lead.', sets=LEAD, **made)
        lead_id = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        self.assertIn('result', self.daemon.request(
            'create', bot='calc.fix', instructions='Task.', declare=[declared('ask', inherit=False)],
            created_by='calc.lead', created_by_id=lead_id, **made))
        env = {k: v for k, v in self.env.items() if not k.startswith('T3_')}

        def asked(question, first, second):
            return ('ask', {'question': question, 'why': 'It decides the schema.',
                            'options': [{'label': first, 'explanation': ''}, {'label': second, 'explanation': ''}],
                            'one_way': True})

        def ran(bot, prompt):
            deadline = time.monotonic() + 30
            while self.daemon.request('inspect', bot=bot)['result']['running_turn'] is not None:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)
            submitted = self.daemon.request('submit', bot=bot, prompt=prompt, request_id=f'{bot}-{time.monotonic()}')
            turn = submitted['result']['message']
            deadline = time.monotonic() + 30
            while self.daemon.request('inspect', bot=bot)['result']['running_turn'] == turn:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)

        def answers(bot):
            turns = self.daemon.request('turns', bot=bot)['result']['turns']
            return [p['text'] for t in turns
                    for p in self.daemon.request('prompts', bot=bot, turn=t['turn'])['result']['prompts']
                    if p['text'].startswith('You asked (')]

        def until_answered(bot, count):
            deadline = time.monotonic() + 30
            while len(answers(bot)) < count:
                self.assertLess(time.monotonic(), deadline, answers(bot))
                time.sleep(.05)
            return answers(bot)

        def form(thread):
            [put] = [m for m in thread.until(lambda m: m.get('method') == 'elicitation/create')
                     if m.get('method') == 'elicitation/create']
            return put

        def child(thread, task):
            [announced] = [m['params']['update']['sessionId'] for m in thread.log
                           if m.get('method') == 'session/update'
                           and m['params']['update']['sessionUpdate'] == 'subagent_update'
                           and m['params']['update'].get('title') == task]
            return announced

        # Asked while no client that fills in forms follows the lead (one
        # that does not has Sonny's tools served).
        thread = Thread(self, env, repo)
        thread.init()
        listed, _ = thread.answer_of(thread.ask('session/list', {'cwd': str(repo)}))
        self.assertIn('result', listed, listed)
        lead = listed['result']['sessions'][0]['sessionId']
        thread.answer_of(thread.ask('session/resume', {'sessionId': lead, 'cwd': str(repo), 'mcpServers': []}))
        self.model.call_script = [[asked('Which database?', 'SQLite', 'Postgres'), asked('Which cache?', 'None', 'Redis')]]
        ran('calc.fix', 'script')
        thread.close()
        thread = Thread(self, env, repo)
        thread.init({'elicitation': {'form': {}}})
        thread.answer_of(thread.ask('session/resume', {'sessionId': lead, 'cwd': str(repo), 'mcpServers': []}))
        # Each it has open, the oldest first, in the session of the task
        # that asked, which shows as the lead's subagent since it has a
        # question open.
        database, cache = form(thread), form(thread)
        fix = child(thread, 'calc.fix')
        self.assertEqual((database['params']['sessionId'], cache['params']['sessionId']), (fix, fix))
        self.assertEqual(database['params']['message'], 'Which database?\n\nIt decides the schema.\n\nWaits for your pick.')
        self.assertTrue(cache['params']['message'].startswith('Which cache?'))
        self.assertNotIn('toolCallId', database['params'])
        thread.send({'id': database['id'], 'result': {'action': 'accept', 'content': {'pick': '2'}}})
        [answer] = until_answered('calc.fix', 1)
        self.assertRegex(answer, r'^You asked \(ask:\d+/script-0\): Which database\?\n\nPostgres$')
        thread.send({'id': cache['id'], 'result': {'action': 'accept', 'content': {'pick': '1'}}})
        self.assertIn('Which cache?\n\nNone', until_answered('calc.fix', 2)[-1])
        # The answers went to the task: the lead's turns, if any, are the
        # lookout's notes of the questions.
        self.assertEqual([t['request_id'] for t in self.daemon.request('turns', bot='calc.lead')['result']['turns']
                          if not t['request_id'].startswith('lookout-')], [])
        # Asked live, on the call that put it.
        self.model.call_script.append(asked('Which queue?', 'None', 'SQS'))
        ran('calc.fix', 'script')
        queue_form = form(thread)
        self.assertEqual(queue_form['params']['sessionId'], fix)
        self.assertTrue(queue_form['params']['message'].startswith('Which queue?'))
        self.assertRegex(queue_form['params']['toolCallId'], r'^\d+/script-')
        thread.send({'id': queue_form['id'], 'result': {'action': 'accept', 'content': {'pick': '1'}}})
        self.assertIn('Which queue?\n\nNone', until_answered('calc.fix', 3)[-1])
        # Asked by a task the lead started after the thread came.
        self.model.call_script = [('start_task', {'title': 'Fix the sums', 'name': 'check', 'brief': 'Check calc.py.', 'reason': 'A check apart from the fix.'})]
        answered, updates, end = thread.ended(thread.ask('session/prompt', {
            'sessionId': lead, 'prompt': [{'type': 'text', 'text': 'script'}]}), lead)
        self.assertEqual(end['stopReason'], 'end_turn', answered)
        self.assertIn('calc.check', [b['name'] for b in self.daemon.request('bots')['result']['bots']], updates)
        self.model.call_script = [asked('Which colour?', 'Red', 'Blue')]
        ran('calc.check', 'script')
        colour = form(thread)
        self.assertEqual(colour['params']['sessionId'], child(thread, 'calc.check'))
        self.assertTrue(colour['params']['message'].startswith('Which colour?'))
        # Another bot made under a task's name, after it is gone, is not
        # that task: its questions are its own.
        self.assertIn('result', self.daemon.request('delete', bot='calc.fix'))
        self.assertIn('result', self.daemon.request(
            'create', bot='calc.fix', instructions='Not a task.', declare=[declared('ask', inherit=False)], **made))
        self.model.call_script = [asked('Which secret?', 'One', 'Two')]
        ran('calc.fix', 'script')
        hello = thread.ask('session/prompt', {'sessionId': lead, 'prompt': [{'type': 'text', 'text': 'hello'}]})
        thread.ended(hello, lead)
        self.assertNotIn('Which secret?', [m['params']['message'].split('\n')[0] for m in thread.log
                                           if m.get('method') == 'elicitation/create'])

    def test_t3_code_threads_pick_their_lead_by_words_not_by_an_option(self):
        """T3 Code carries option picks over to the next thread it opens."""
        thread, _ = self.open(self.repo())
        self.assertEqual([o['configId'] for o in self.opened['result']['configOptions']], ['model', 'effort', 'speed'])

    def resume(self, cwd, session):
        thread = Thread(self, self.env, cwd)
        thread.init()
        answered, _ = thread.answer_of(thread.ask('session/resume', {'sessionId': session, 'cwd': str(cwd),
                                                                      'mcpServers': []}))
        thread.close()
        return answered

    def test_a_thread_comes_back_as_its_bot_and_not_another_made_under_its_name(self):
        repo = self.repo()
        made = {'workspace': str(repo), 'model': 'openai/synthetic-model', 'instructions': 'Lead.'}
        self.daemon.request('create', bot='calc.lead', **made)
        thread, session = self.open(repo)
        self.adopt(thread, session)
        thread.close()
        self.assertIn('result', self.resume(repo, session))
        # The lead removed and another made under its name: the thread is
        # neither, and is refused rather than bound to the new one.
        self.assertIn('result', self.daemon.request('delete', bot='calc.lead'))
        deadline = time.monotonic() + 10
        while 'error' in self.daemon.request('create', bot='calc.lead', **made):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        refused = self.resume(repo, session)
        self.assertIn('calc.lead is gone', refused['error']['message'])

    def test_a_thread_sonny_does_not_know_does_not_come_back(self):
        repo = self.repo()
        thread = Thread(self, self.env, repo)
        thread.init()
        refused, _ = thread.answer_of(thread.ask('session/resume', {'sessionId': 'sonny-gone', 'cwd': str(repo),
                                                                     'mcpServers': []}))
        self.assertIn('sonny-gone', refused['error']['message'])
        self.assertEqual(self.daemon.request('bots')['result']['bots'], [])
