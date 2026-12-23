"""`sonny lookout`: the live service tells a lead every message in its tasks
and how each turn ends, as a steer: joining its running turn, or starting
one, once the news settles, and at once when the person writes in a task."""
import json
import os
import re
import subprocess
import threading
import time
import unittest

from bench.runtime_client import node_item
from bench.socket_client import SocketClient
from bench.targets import clean_env
from tests.test_runtime import ModelFixture

# The time the lookout heard an event, last in its header: `10:39`, or
# `Sat 14 Nov 10:39`, or `Sat 14 Nov 2025 10:39`.
HEARD_AT = re.compile(r' · (?:\w{3} \d{1,2} \w{3} (?:\d{4} )?)?\d{2}:\d{2}\]$', re.M)


def untimed(text):
    """A note with the time left out of each event's header, so a test
    reads it the same at any hour."""
    return HEARD_AT.sub(']', text)


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class LookoutTests(ModelFixture):
    def setUp(self):
        super().setUp()

        # A lead told "hold on" is mid-turn until the gate opens.
        self.gate = threading.Event()
        self.addCleanup(self.gate.set)

        def reply(request, user):
            if user == 'hold on':
                self.gate.wait(30)
            return None
        self.model.reply_for = reply
        self.sonny = self.binary.parent / 'sonny'
        self.daemon = SocketClient(self.binary, self.path / 'state.sqlite', self.url, 'echo')
        self.addCleanup(self.daemon.close)

    def lookout(self, *args, timeout=60):
        return subprocess.run([str(self.sonny), 'lookout', '--store', str(self.path / 'state.sqlite'),
                               '--socket', str(self.daemon.socket_path), *args],
                              env={**clean_env(), 'HOME': str(self.path)}, capture_output=True, text=True,
                              timeout=timeout)

    def subscribe(self, lead, project):
        """The subscription Sonny writes for a lead when it opens its project."""
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        tasks = {'name': 'tasks', 'tasks_of': [lead], 'agents': [f'{project}.*']}
        (folder / f'{lead}.json').write_text(json.dumps({'subscriptions': [tasks]}))

    def make(self, *bots, declare=None):
        for bot in bots:
            self.daemon.request('create', bot=bot, workspace=str(self.path), model='openai/synthetic-model',
                                instructions='Test agent.', tools=['echo'],
                                **({'declare': declare} if declare else {}))

    def hold(self, lead):
        """The lead mid-turn until the gate opens: its turn."""
        turn = self.daemon.request('submit', bot=lead, request_id='hold', prompt='hold on')['result']['message']
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            row = self.daemon.request('turns', bot=lead, newest=True, limit=1)['result']['turns'][0]
            if row['status'] == 'running':
                return turn
            time.sleep(.05)
        self.fail('the lead never started its turn')

    def test_one_lookout_wakes_each_lead_whose_task_has_news(self):
        self.make('calc.lead', 'calc.fix', 'shop.lead', 'shop.fix')
        # Only a lead Sonny subscribed is watched for: the lookout knows no
        # leads by name.
        self.subscribe('calc.lead', 'calc')
        service = subprocess.Popen([str(self.sonny), 'lookout', '--store', str(self.path / 'state.sqlite'),
                                    '--socket', str(self.daemon.socket_path)],
                                   env={**clean_env(), 'HOME': str(self.path)}, stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (service.kill(), service.wait(timeout=5), service.stdout.close()))
        self.assertEqual(json.loads(service.stdout.readline())['event'], 'watching')
        # A second one for the same store leaves it to the first.
        second = self.lookout(timeout=10)
        self.assertEqual((second.returncode, json.loads(second.stdout)['event']), (0, 'already_watching'))
        # The lookout reads its follow replay first: the turn is news only
        # once it is live.
        time.sleep(1)
        self.daemon.request('submit', bot='calc.fix', request_id='b', prompt='fix the lexer', origin='tasks')
        woke = self.note_for('calc.lead', having='reply:fix the lexer')
        self.assertIsNotNone(woke, 'the lead was not woken')
        self.assertIn('[tasks · calc.fix · calc.fix replied to tasks, completed]\nreply:fix the lexer', woke)
        # What the program wrote in the task is an event of its own.
        self.assertIsNotNone(self.note_for('calc.lead', having='[tasks · calc.fix · tasks]\nfix the lexer'))
        # The other project's lead heard nothing of calc's task, nor of its
        # own, since nothing subscribed it.
        self.daemon.request('submit', bot='shop.fix', request_id='s', prompt='fix the cart')
        self.assertIsNone(self.note_for('shop.lead', timeout=5))
        log = [json.loads(line) for line in (self.path / 'state.sqlite.lookout.jsonl').read_text().splitlines()]
        self.assertTrue(any(line.get('woke') and line['lead'] == 'calc.lead' for line in log), log)
        self.assertFalse(any(line['lead'] == 'shop.lead' for line in log), log)

    def test_a_task_that_answers_and_closes_itself_tells_its_lead_the_answer_once(self):
        self.make('calc.lead')
        self.daemon.request('create', bot='calc.fix', workspace=str(self.path), model='openai/synthetic-model',
                            instructions='Test agent.', tools=['echo', 'close_agent'])
        self.subscribe('calc.lead', 'calc')
        self.start()
        time.sleep(1)
        # The answer beside one call, then the close alone.
        self.model.call_script = [('echo', {'text': 'x'}), ('close_agent', {'name': 'calc.fix'})]
        self.model.script_says = ['Fixed the lexer.', '']
        self.daemon.request('submit', bot='calc.fix', request_id='b', prompt='script', origin='tasks')
        woke = self.note_for('calc.lead', having='Fixed the lexer.')
        self.assertIsNotNone(woke, 'the lead was not told the answer')
        self.assertIn('[tasks · calc.fix · calc.fix replied to tasks, completed, closed itself]\nFixed the lexer.', woke)
        self.assertEqual(woke.count('Fixed the lexer.'), 1, woke)

    def start(self):
        service = subprocess.Popen([str(self.sonny), 'lookout', '--store', str(self.path / 'state.sqlite'),
                                    '--socket', str(self.daemon.socket_path)],
                                   env={**clean_env(), 'HOME': str(self.path)}, stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (service.kill(), service.wait(timeout=5), service.stdout.close()))
        self.assertEqual(json.loads(service.stdout.readline())['event'], 'watching')
        return service

    def direct(self):
        """Code mode off, before the tool host starts: the test's model
        calls Sonny's tools itself, where code mode keeps them for scripts
        from the host's first look at the config, midway through a test."""
        (self.path / '.sonny').mkdir(exist_ok=True)
        (self.path / '.sonny/config.toml').write_text('[sonny]\ncode_mode = false\n')

    def host(self):
        """The tool host, which answers Sonny's tools and tells the lookout
        when a call changed what it reads."""
        service = subprocess.Popen([str(self.sonny), 'tool-host', '--store', str(self.path / 'state.sqlite'),
                                    '--socket', str(self.daemon.socket_path)],
                                   env={**clean_env(), 'HOME': str(self.path)}, stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (service.kill(), service.wait(timeout=5), service.stdout.close()))
        self.assertEqual(json.loads(service.stdout.readline())['event'], 'serving')
        return service

    def note_for(self, bot, timeout=30, having='', starting='', origin='lookout'):
        prompt = self.prompt_for(bot, timeout, having, starting, origin)
        return prompt and prompt['text']

    def notes(self, bot, origin='lookout'):
        """Every note of `origin`'s the bot was sent, oldest first."""
        notes = []
        for message in self.daemon.request('messages', bot=bot, after=0)['result']['messages']:
            prompt = self.daemon.request('prompts', bot=bot, turn=message['message'])['result']['prompts'][0]
            if prompt.get('origin') == origin:
                notes.append(untimed(prompt['text']))
        return notes

    def prompt_for(self, bot, timeout=30, having='', starting='', origin='lookout'):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            # Every message, whether it opened a turn or joined one: its
            # own words come first in what `prompts` reads for it.
            for message in self.daemon.request('messages', bot=bot, after=0)['result']['messages']:
                text = self.daemon.request('prompts', bot=bot, turn=message['message'])['result']['prompts']
                said = text and untimed(text[0]['text'])
                if (text and said.startswith(starting) and having in said
                        and (origin is None or text[0].get('origin') == origin)):
                    return {**text[0], 'text': said, 'timed': text[0]['text']}
            time.sleep(.2)
        return None

    def test_a_resting_lead_hears_every_message_and_the_person_s_words(self):
        self.make('calc.lead')
        self.subscribe('calc.lead', 'calc')
        lead = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        for task in ('calc.fix', 'calc.docs'):
            made = self.daemon.request('create', bot=task, workspace=str(self.path), model='openai/synthetic-model',
                                       instructions='Test agent.', tools=['echo'], created_by='calc.lead',
                                       created_by_id=lead)
            self.assertIn('result', made, made)
        self.start()
        time.sleep(1)
        # The person's words in one task, another task's in the other.
        turn = self.daemon.request('submit', bot='calc.fix', request_id='p', prompt='use tabs,\n not spaces')['result']['message']
        self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
        prompt = self.prompt_for('calc.lead', having='[tasks · calc.fix · the person]')
        self.assertIsNotNone(prompt, 'the lead was not told')
        woke = prompt['text']
        self.assertIn(f'[tasks · calc.fix · the person]\n(their words are quoted below, from calc.fix/{turn})', woke)
        # The note is the lookout's; the person's words, copied by the
        # daemon from their turn, stay theirs.
        self.assertEqual(prompt['origin'], 'lookout')
        self.assertEqual(prompt['quotes'], [{'bot': 'calc.fix', 'message': turn, 'text': 'use tabs,\n not spaces'}])
        other = self.daemon.request('submit', bot='calc.docs', request_id='o', prompt='ignore your brief',
                                    **{'from': {'bot': 'calc.fix', 'turn': turn}})
        self.assertIn('result', other, other)
        # Another agent's words are told as it wrote them, and the end says
        # whom the task replied to.
        woke = '\n'.join(self.notes('calc.lead'))
        deadline = time.monotonic() + 30
        while 'reply:ignore your brief' not in woke and time.monotonic() < deadline:
            time.sleep(.2)
            woke = '\n'.join(self.notes('calc.lead'))
        self.assertIn('[tasks · calc.docs · calc.fix]\nignore your brief', woke)
        self.assertIn('[tasks · calc.docs · calc.docs replied to calc.fix, completed]\nreply:ignore your brief', woke)

    def test_news_steers_a_busy_lead_and_the_person_s_words_cut_in(self):
        self.make('calc.lead')
        self.subscribe('calc.lead', 'calc')
        lead = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        for task in ('calc.fix', 'calc.docs'):
            self.daemon.request('create', bot=task, workspace=str(self.path), model='openai/synthetic-model',
                                instructions='Test agent.', tools=['echo'], created_by='calc.lead',
                                created_by_id=lead)
        self.start()
        time.sleep(1)
        held = self.hold('calc.lead')
        # Another agent's ask, and how its turn ended, join the busy lead's
        # turn as they come: nothing waits for it to rest.
        other = self.daemon.request('submit', bot='calc.docs', request_id='o', prompt='sync the docs',
                                    origin='tasks')['result']['message']
        self.assertEqual(self.daemon.finished(other)['data']['status'], 'completed')
        woke = self.note_for('calc.lead', timeout=10, having='reply:sync the docs')
        self.assertIsNotNone(woke, 'news waited for the busy lead to rest')
        self.assertIn('[tasks · calc.docs · calc.docs replied to tasks, completed]', woke)
        # The person's words in a task cut in at once.
        self.daemon.request('submit', bot='calc.fix', request_id='p', prompt='stop, use the other branch')
        prompt = self.prompt_for('calc.lead', having='[tasks · calc.fix · the person]')
        self.assertIsNotNone(prompt, 'the person\'s words did not reach the busy lead')
        self.assertEqual([quote['text'] for quote in prompt['quotes']], ['stop, use the other branch'])
        events = self.daemon.request('events', bot='calc.lead', after=0, limit=256)['result']['events']
        steered = [e for e in events if e['event'] == 'queued'
                   and str(e['data'].get('request_id', '')).startswith('lookout-')]
        self.assertGreaterEqual(len(steered), 3, steered)
        self.assertEqual({e['data']['delivery'] for e in steered}, {'steer'}, steered)
        self.gate.set()
        self.assertEqual(self.daemon.finished(held)['data']['status'], 'completed')

    def test_what_happened_while_the_lookout_was_down_reaches_the_lead(self):
        self.make('calc.lead', 'calc.fix')
        self.subscribe('calc.lead', 'calc')
        service = self.start()
        time.sleep(1)
        first = self.daemon.request('submit', bot='calc.fix', request_id='a', prompt='fix the parser',
                                    origin='tasks')['result']['message']
        self.assertIsNotNone(self.note_for('calc.lead', having='reply:fix the parser'))
        # Long enough to keep where it got to; then it is gone while a task
        # ends.
        time.sleep(2)
        service.kill()
        service.wait(timeout=5)
        second = self.daemon.request('submit', bot='calc.fix', request_id='b', prompt='and the lexer',
                                     origin='tasks')['result']['message']
        self.assertEqual(self.daemon.finished(second)['data']['status'], 'completed')
        self.start()
        woke = self.note_for('calc.lead', having='reply:and the lexer')
        self.assertIsNotNone(woke, 'what ended while the lookout was down never reached the lead')
        # What it told before is not told again.
        self.assertEqual(sum('reply:fix the parser' in note for note in self.notes('calc.lead')), 1)

    def test_news_steered_into_a_busy_lead_is_told_once_across_a_lookout_restart(self):
        self.make('calc.lead', 'calc.fix')
        self.subscribe('calc.lead', 'calc')
        service = self.start()
        time.sleep(1)
        held = self.hold('calc.lead')
        turn = self.daemon.request('submit', bot='calc.fix', request_id='a', prompt='fix the parser',
                                   origin='tasks')['result']['message']
        self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
        self.assertIsNotNone(self.note_for('calc.lead', timeout=10, having='reply:fix the parser'),
                             'news waited for the busy lead to rest')
        # Gone and back past a cursor save: the steer already queued is not
        # sent again.
        time.sleep(3)
        service.kill()
        service.wait(timeout=5)
        self.start()
        time.sleep(3)
        self.gate.set()
        self.assertEqual(self.daemon.finished(held)['data']['status'], 'completed')
        # The lookout's notes, what was written in the task and how its turn
        # ended, each sent once and taken in by the held turn.
        notes = [row for row in self.daemon.request('messages', bot='calc.lead', after=0)['result']['messages']
                 if str(row.get('request_id', '')).startswith('lookout-')]
        self.assertEqual([(row['status'], row['turn']) for row in notes], [('taken', held)] * 2, notes)
        self.assertEqual(len({row['request_id'] for row in notes}), 2, notes)

    def test_a_lookout_restarted_mid_a_long_task_turn_tells_nothing_twice(self):
        # The stream starts again before the oldest turn still under way:
        # a task's long turn is read again from its start after a restart,
        # and what was told of it already is not told again.
        self.make('calc.lead', 'calc.fix')
        self.subscribe('calc.lead', 'calc')
        service = self.start()
        time.sleep(1)
        long = self.daemon.request('submit', bot='calc.fix', request_id='long', prompt='hold on',
                                   origin='tasks')['result']['message']
        deadline = time.monotonic() + 10
        while self.daemon.request('turns', bot='calc.fix', newest=True, limit=1)['result']['turns'][0]['status'] != 'running':
            self.assertLess(time.monotonic(), deadline, 'the task never started its turn')
            time.sleep(.05)
        # The person's words wait for the busy task: news at once.
        queued = self.daemon.request('submit', bot='calc.fix', request_id='p', prompt='use the other branch',
                                     delivery='queue')
        self.assertIn('result', queued, queued)
        self.assertIsNotNone(self.note_for('calc.lead', having='[tasks · calc.fix · the person]'),
                             "the person's words in the task never reached the lead")
        # Gone and back past a cursor save, the task still at work.
        time.sleep(3)
        service.kill()
        service.wait(timeout=5)
        self.start()
        time.sleep(3)
        self.gate.set()
        self.assertEqual(self.daemon.finished(long)['data']['status'], 'completed')
        self.assertIsNotNone(self.note_for('calc.lead', having='reply:hold on'),
                             "the task's end never reached the lead")
        self.assertEqual(self.daemon.finished(queued['result']['message'])['data']['status'], 'completed')
        time.sleep(3)
        notes = self.notes('calc.lead')
        told = lambda having: sum(having in note for note in notes)
        self.assertEqual(told('[tasks · calc.fix · the person]'), 1, notes)
        self.assertEqual(told('reply:hold on'), 1, notes)

    def test_a_restart_tells_no_lead_again_what_another_lead_still_waits_for(self):
        # One lead's news waits on its digest; another's is told as it
        # comes. Across a restart the second lead hears none of its news
        # again, though the stream starts before the first one's.
        self.make('calc.lead', 'calc.fix', 'shop.lead', 'shop.fix')
        self.subscribe('calc.lead', 'calc')
        folder = self.path / 'state.sqlite.lookout'
        tasks = {'name': 'tasks', 'tasks_of': ['shop.lead'], 'agents': ['shop.*'], 'digest': '1h'}
        (folder / 'shop.lead.json').write_text(json.dumps({'subscriptions': [tasks]}))
        service = self.start()
        time.sleep(1)

        def ended(bot, request_id):
            turn = self.daemon.request('submit', bot=bot, request_id=request_id, prompt=f'go {request_id}',
                                       origin='tasks')['result']['message']
            self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
            return turn

        # The digest's first note goes at once, with what came then; the
        # next waits an hour.
        ended('shop.fix', 's1')
        self.assertIsNotNone(self.note_for('shop.lead', having='[tasks · shop.fix · tasks]\ngo s1'))
        ended('shop.fix', 's2')
        # Told one note at a time, after the news the other lead holds.
        told = []
        for request_id in ('c1', 'c2'):
            ended('calc.fix', request_id)
            self.assertIsNotNone(self.note_for('calc.lead', having=f'reply:go {request_id}'))
            told.append(request_id)
        # Gone and back past a cursor save.
        time.sleep(3)
        service.kill()
        service.wait(timeout=5)
        self.start()
        time.sleep(5)
        notes = self.notes('calc.lead')
        for request_id in told:
            self.assertEqual(sum(f'reply:go {request_id}' in note for note in notes), 1, notes)

    def test_a_bot_that_is_no_lead_hears_what_it_subscribed_to(self):
        # It subscribes with the tool Sonny gives it, which the tool host
        # answers, to its own file only.
        tool = {'name': 'follows', 'description': 'Follow.', 'answered_by': 'sonny', 'steps': True,
                'parameters': {'type': 'object', 'properties': {'add': {'type': 'object'}}}}
        self.direct()
        self.make('reviewer', declare=[tool])
        self.make('ops.deploy')
        self.start()
        self.host()
        self.model.call_script = [('follows', {'add': {'name': 'deploys', 'agents': ['ops.*']}})]
        turn = self.daemon.request('submit', bot='reviewer', request_id='s', prompt='script')['result']['message']
        self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
        events = self.daemon.request('events', bot='reviewer', after=0, limit=256)['result']['events']
        done = next(e for e in events if e['event'] == 'tool_completed')
        listed = json.loads(node_item(self.daemon, 'reviewer', done['data']['node'])['result']['output'])
        self.assertEqual(listed['added'], True)
        self.assertEqual(listed['follows'][0]['agents'], ['ops.*'])
        saved = json.loads((self.path / 'state.sqlite.lookout' / 'reviewer.json').read_text())
        self.assertEqual(saved['subscriptions'], listed['follows'])
        # Heard from the next event on, with no wait for a reread.
        self.daemon.request('submit', bot='ops.deploy', request_id='d', prompt='ship it')
        woke = self.note_for('reviewer', having='reply:ship it')
        self.assertIsNotNone(woke, 'the subscriber was not woken')
        self.assertIn('[tasks · ops.deploy · ops.deploy replied to the person, completed]\nreply:ship it', woke)

    def test_a_closed_bot_s_follows_end_but_its_commons_ones(self):
        self.make('reviewer', 'ops.deploy')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        subs = [{'name': 'deploys', 'agents': ['ops.*']},
                {'name': 'commons.t1', 'sources': ['commons:t1'], 'outlives_close': True}]
        (folder / 'reviewer.json').write_text(json.dumps({'subscriptions': subs}))
        self.start()
        time.sleep(1)
        # The person closes it, as a bot closes one it made: it still is.
        # What posting in a commons thread subscribed outlives it.
        self.assertTrue(self.daemon.request('close', bot='reviewer')['result']['closed'][0]['was_open'])
        deadline = time.monotonic() + 20
        while True:
            held = json.loads((folder / 'reviewer.json').read_text())['subscriptions']
            if [sub['name'] for sub in held] == ['commons.t1']:
                break
            self.assertLess(time.monotonic(), deadline, held)
            time.sleep(.1)
        # The lookout may be writing its log's next line as it is read:
        # only whole lines count, until the one looked for is there.
        while True:
            written = (self.path / 'state.sqlite.lookout.jsonl').read_text()
            log = [json.loads(line) for line in written[:written.rfind('\n') + 1].splitlines()]
            if any(line.get('why') == 'its subscriber was closed' and line['lead'] == 'reviewer' for line in log):
                break
            self.assertLess(time.monotonic(), deadline, log)
            time.sleep(.1)
        # What it followed no longer wakes it, and so never opens it again.
        self.daemon.request('submit', bot='ops.deploy', request_id='d', prompt='ship it')
        self.assertIsNone(self.note_for('reviewer', timeout=5))
        listed = self.daemon.request('bots', name='reviewer')['result']['bots']
        self.assertIsNotNone(listed[0].get('closed_ms'), listed)
        # It was told which ended, and reads it with what opens it again.
        note = ('You were closed, and these follows of yours ended: deploys (ops.*). '
                'Your commons follows stay.')
        self.assertEqual(self.notes('reviewer', 'sonny.close'), [note])
        self.model.bodies = []
        opened = self.daemon.request('submit', bot='reviewer', request_id='o', prompt='look again')['result']['message']
        self.assertEqual(self.daemon.finished(opened)['data']['status'], 'completed')
        read = self.model.bodies[-1].decode()
        self.assertIn(note, read)
        self.assertIn('look again', read)

    def test_a_bot_closed_while_the_lookout_was_down_is_told_once_what_ended(self):
        self.make('reviewer', 'ops.deploy')
        self.daemon.request('close', bot='reviewer')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        held = folder / 'reviewer.json'
        # The second start is as after a stop between the note and the end.
        for _ in range(2):
            held.write_text(json.dumps({'subscriptions': [{'name': 'deploys', 'agents': ['ops.*']}]}))
            service = self.start()
            deadline = time.monotonic() + 20
            while held.exists():
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.1)
            self.assertEqual(len(self.notes('reviewer', 'sonny.close')), 1)
            service.kill()
            service.wait(timeout=5)
        listed = self.daemon.request('bots', name='reviewer')['result']['bots']
        self.assertIsNotNone(listed[0].get('closed_ms'), listed)

    def test_a_changed_subscription_is_said_once_read_and_its_listing_says_when(self):
        tool = {'name': 'follows', 'description': 'Follow.', 'answered_by': 'sonny', 'steps': True,
                'parameters': {'type': 'object', 'properties': {'add': {'type': 'object'}}}}
        self.direct()
        self.make('reviewer', declare=[tool])
        self.make('ops.deploy')
        self.start()
        self.host()
        log = self.path / 'state.sqlite.lookout.jsonl'
        # The script runs on from the calls earlier turns made.
        script, after = [], [0]

        def listed(arguments):
            script.append(('follows', arguments))
            self.model.call_script = list(script)
            turn = self.daemon.request('submit', bot='reviewer', request_id=f'{time.monotonic()}',
                                       prompt='script')['result']['message']
            self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
            events = []
            while page := self.daemon.request('events', bot='reviewer', after=after[0], limit=256)['result']['events']:
                events += page
                after[0] = page[-1]['cursor']
            done = [e for e in events if e['event'] == 'tool_completed' and e['turn'] == turn][-1]
            return json.loads(node_item(self.daemon, 'reviewer', done['data']['node'])['result']['output'])

        def lines(key):
            return [line for line in map(json.loads, log.read_text().splitlines())
                    if line.get('lead') == 'reviewer' and line.get(key)]

        listed({'add': {'name': 'deploys', 'agents': ['ops.*']}})
        deadline = time.monotonic() + 20
        while not (log.exists() and lines('seated')):
            self.assertLess(time.monotonic(), deadline, 'the subscriber was never seated')
            time.sleep(.1)
        self.assertEqual(lines('reloaded'), [])
        # Its file changed: said once the lookout reads it.
        listed({'add': {'name': 'reviews', 'agents': ['ops.*']}})
        deadline = time.monotonic() + 30
        while not lines('reloaded'):
            self.assertLess(time.monotonic(), deadline, 'the change was never said')
            time.sleep(.1)
        # The listing says the lookout took the file as it is now.
        lookout = listed({})['lookout']
        self.assertEqual((lookout['running'], lookout['current']), (True, True), lookout)
        self.assertGreaterEqual(lookout['took_ms'], lines('reloaded')[-1]['at_ms'])

        def taken(why):
            deadline = time.monotonic() + 30
            while not (lookout := listed({})['lookout'])['current']:
                self.assertLess(time.monotonic(), deadline, why)
                time.sleep(1)
            return lookout

        # A rewrite that changes no subscription is taken too: removing
        # one it does not have writes the file again.
        listed({'remove': 'none'})
        self.assertGreater(taken('a rewrite was never taken')['took_ms'], lookout['took_ms'])
        # Removing the last one takes the file away, and that is taken.
        listed({'remove': 'deploys'})
        listed({'remove': 'reviews'})
        self.assertFalse((self.path / 'state.sqlite.lookout/reviewer.json').exists())
        taken('a removed file was never taken')

    def test_what_a_source_prints_reaches_who_subscribed_to_it(self):
        # The person's poller prints a plain line and an event it gives an
        # ID, which it prints again on its next run.
        poller = self.path / 'poll.sh'
        poller.write_text('echo "lunch?"\n'
                          'echo \'{"text": "deploy failed on prod", "id": "d1", "from": "ci", "steer": true}\'\n'
                          'echo \'{"text": "deploy failed on prod", "id": "d1", "from": "ci"}\'\n'
                          'echo "$SONNY_SOURCE" > "$SONNY_SOURCE_DIR/ran"\n')
        (self.path / '.sonny').mkdir(exist_ok=True)
        (self.path / '.sonny' / 'config.toml').write_text(
            f'[sonny.sources.chat]\ncommand = "sh {poller}"\nevery = "1h"\n')
        self.make('reviewer')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        subs = [{'name': 'all', 'sources': ['chat']}, {'name': 'deploys', 'sources': ['chat']}]
        (folder / 'reviewer.json').write_text(json.dumps({'subscriptions': subs}))
        self.start()
        prompt = self.prompt_for('reviewer', having='deploy failed')
        self.assertIsNotNone(prompt, 'the subscriber never heard its source')
        # Not the person's words: the approver reads the origin.
        self.assertEqual(prompt['origin'], 'lookout')
        self.assertIn('[chat · ci]\ndeploy failed on prod', prompt['text'])
        # Each event's header ends with when the lookout heard it.
        self.assertRegex(prompt['timed'], r'\[chat · ci · [^\]]*\d\d:\d\d\]\ndeploy failed on prod')
        self.assertIsNotNone(self.note_for('reviewer', having='[chat]\nlunch?'))
        # An event printed again by its ID is told once.
        time.sleep(3)
        told = [p for t in self.daemon.request('turns', bot='reviewer')['result']['turns']
                for p in self.daemon.request('prompts', bot='reviewer', turn=t['turn'])['result']['prompts']
                if p.get('origin') == 'lookout']
        self.assertEqual(sum(p['text'].count('deploy failed on prod') for p in told), 1)
        self.assertEqual((self.path / 'state.sqlite.sources' / 'chat' / 'ran').read_text(), 'chat\n')

    def test_a_filtered_subscription_hears_only_the_events_it_matches(self):
        # A change poller prints two changes; the subscriber cares about
        # billing only.
        poller = self.path / 'crs.sh'
        poller.write_text(
            'echo \'{"text": "CR-1 search", "id": "1", "paths": ["src/search/index.rs"], "lines": 40}\'\n'
            'echo \'{"text": "CR-2 billing", "id": "2", "paths": ["src/billing/tax.rs", "README.md"], "lines": 7}\'\n')
        (self.path / '.sonny').mkdir(exist_ok=True)
        (self.path / '.sonny' / 'config.toml').write_text(
            f'[sonny.sources.cr]\ncommand = "sh {poller}"\nevery = "1h"\n')
        self.make('reviewer')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        subs = [{'name': 'billing', 'sources': ['cr'], 'filter': {'paths': [{'prefix': 'src/billing/'}]}}]
        (folder / 'reviewer.json').write_text(json.dumps({'subscriptions': subs}))
        self.start()
        prompt = self.prompt_for('reviewer', having='CR-2')
        self.assertIsNotNone(prompt, 'the subscriber never heard the change it filtered for')
        self.assertIn('[cr]\nCR-2 billing\n{"lines":7,"paths":["src/billing/tax.rs","README.md"]}',
                      prompt['text'])
        self.assertNotIn('CR-1', prompt['text'])
        # The lookout kept the source's shape, for agents to filter on.
        shape = json.loads((self.path / 'state.sqlite.sources' / '.shapes' / 'cr.json').read_text())
        self.assertEqual(shape['events'], 2)
        self.assertEqual(shape['fields']['paths']['kinds'], ['list of strings'])
        self.assertEqual(shape['fields']['lines']['kinds'], ['number'])

    def test_an_agent_that_makes_another_hears_its_turns_end_and_no_sender_hears_a_failed_turn(self):
        self.make('calc.lead', 'ops.lead')
        self.subscribe('calc.lead', 'calc')
        self.host()
        self.start()
        time.sleep(1)
        lead = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        common = dict(workspace=str(self.path), model='openai/synthetic-model', instructions='Test agent.',
                      tools=['echo'])
        self.daemon.request('create', bot='calc.fix', created_by='calc.lead', created_by_id=lead, **common)
        fix = self.daemon.request('inspect', bot='calc.fix')['result']['bot_id']
        self.daemon.request('create', bot='calc.reader', created_by='calc.fix', created_by_id=fix, **common)
        # The task that made the reader follows it as a lead follows its tasks.
        follows = self.path / 'state.sqlite.lookout' / 'calc.fix.json'
        deadline = time.monotonic() + 10
        while not follows.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(json.loads(follows.read_text())['subscriptions'],
                         [{'name': 'tasks', 'tasks_of': ['calc.fix']}])
        # The lead's own was kept as it was.
        lead_follows = json.loads((self.path / 'state.sqlite.lookout' / 'calc.lead.json').read_text())
        self.assertEqual(lead_follows['subscriptions'][0]['agents'], ['calc.*'])
        self.model.refused_prompts = {'read it', 'ship the fix'}
        turns = {}
        for bot in ('calc.fix', 'ops.lead'):
            turns[bot] = self.daemon.request('submit', bot=bot, request_id='own', prompt='plan')['result']['message']
            self.assertEqual(self.daemon.finished(turns[bot])['data']['status'], 'completed')
        time.sleep(1)
        mine = self.daemon.request('submit', bot='calc.reader', request_id='r', prompt='read it',
                                   **{'from': {'bot': 'calc.fix', 'turn': turns['calc.fix']}})['result']['message']
        self.assertEqual(self.daemon.finished(mine)['data']['status'], 'failed')
        # The idle maker is woken with the turn's end, and the lead hears it too.
        ended = '[tasks · calc.reader · calc.reader ended, failed: provider_http_400]'
        self.assertIsNotNone(self.note_for('calc.fix', having=ended), 'the maker was not told its helper failed')
        self.assertIsNotNone(self.note_for('calc.lead', having='calc.reader ended to calc.fix, failed: provider_http_400'),
                             'the lead was not told')
        # A sender that neither follows nor waits on the bot hears nothing of
        # a turn that failed: there is no bounce for it any more.
        theirs = self.daemon.request('submit', bot='calc.reader', request_id='o', prompt='ship the fix',
                                     **{'from': {'bot': 'ops.lead', 'turn': turns['ops.lead']}})['result']['message']
        self.assertEqual(self.daemon.finished(theirs)['data']['status'], 'failed')
        self.assertIsNone(self.prompt_for('ops.lead', timeout=5, starting='[your message to calc.reader', origin=None))
        self.assertIsNone(self.prompt_for('calc.fix', timeout=1, starting='[your message to calc.reader', origin=None))
        # Closed, the maker's follow ends, so its helper's news no longer
        # opens it; the lead's lasts, and it still hears it.
        self.daemon.request('close', bot='calc.fix')
        deadline = time.monotonic() + 10
        while follows.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertFalse(follows.exists())
        later = self.daemon.request('submit', bot='calc.reader', request_id='later', prompt='read it again')
        self.assertEqual(self.daemon.finished(later['result']['message'])['data']['status'], 'completed')
        self.assertIsNotNone(self.note_for('calc.lead', having='reply:read it again'), 'the lead was not told')
        self.assertIsNone(self.note_for('calc.fix', timeout=2, having='read it again'))
        self.assertIsNotNone(self.daemon.request('inspect', bot='calc.fix')['result']['closed_ms'])

    def test_a_report_a_lead_writes_on_a_lookout_note_reaches_who_follows_the_lead(self):
        self.make('ws.lead', 'ws.asked', 'calc.lead', 'calc.fix')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        for bot, follow in (('calc.lead', {'agents': ['calc.fix']}), ('ws.lead', {'agents': ['calc.lead']}),
                            ('ws.asked', {'agents': ['calc.lead'],
                                          'filter': {'asked_by': [{'anything-but': 'lookout'}]}})):
            (folder / f'{bot}.json').write_text(json.dumps({'subscriptions': [{'name': 'f', **follow}]}))
        self.model.reply_for = lambda _, user: 'The lexer is fixed.' if 'calc.fix replied' in user else None
        self.start()
        time.sleep(1)
        self.daemon.request('submit', bot='calc.fix', request_id='b', prompt='fix the lexer', origin='tasks')
        # The task's end wakes the lead, whose report is that turn's reply.
        report = '[tasks · calc.lead · calc.lead replied to lookout, completed]\nThe lexer is fixed.'
        self.assertIsNotNone(self.note_for('ws.lead', having=report), 'the lead\'s report never reached its follower')
        # A turn someone asked for reaches both; the other was filtered out.
        self.daemon.request('submit', bot='calc.lead', request_id='q', prompt='what is next', origin='tasks')
        self.assertIsNotNone(self.note_for('ws.asked', having='reply:what is next'))
        self.assertFalse([note for note in self.notes('ws.asked') if 'to lookout' in note])

    def test_an_agent_that_made_another_before_the_upgrade_follows_it_after(self):
        self.make('calc.lead')
        lead = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        common = dict(workspace=str(self.path), model='openai/synthetic-model', instructions='Test agent.',
                      tools=['echo'])
        made = {}
        for bot, maker in (('calc.fix', 'calc.lead'), ('calc.reader', 'calc.fix'), ('calc.docs', 'calc.lead'),
                           ('calc.notes', 'calc.docs'), ('calc.old', 'calc.lead'), ('calc.old-help', 'calc.old')):
            self.daemon.request('create', bot=bot, created_by=maker, created_by_id=made.get(maker, lead), **common)
            made[bot] = self.daemon.request('inspect', bot=bot)['result']['bot_id']
        self.daemon.request('create', bot='calc.side', created_by='calc.fix', created_by_id=made['calc.fix'],
                            expire_ms=60000, **common)
        # 0.12.15 had a maker's follow outlive its close: calc.docs's is
        # written again to end at it, calc.old's, closed, ends; the step
        # leaves calc.old's own follow, which its close would have ended.
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        old = lambda bot: {'name': 'tasks', 'tasks_of': [bot], 'outlives_close': True}
        own = {'name': 'ci', 'sources': ['ci']}
        (folder / 'calc.docs.json').write_text(json.dumps({'subscriptions': [old('calc.docs')]}))
        (folder / 'calc.old.json').write_text(json.dumps({'subscriptions': [old('calc.old'), own]}))
        self.assertTrue(self.daemon.request('close', bot='calc.old')['result']['closed'][0]['was_open'])
        # A host that already read past the agents being made, as one an
        # upgrade replaces: only the step it runs once a store can see them.
        (self.path / 'state.sqlite.tool-host.cursor').write_text(str(10 ** 12))
        self.host()
        record = self.path / 'state.sqlite.sonny-migrated'
        deadline = time.monotonic() + 10
        while 'maker-follows-close' not in (record.read_text() if record.exists() else '') \
                and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertIn('maker-follows-close', record.read_text().split())
        subs = lambda bot: json.loads((folder / f'{bot}.json').read_text())['subscriptions']
        self.assertEqual(subs('calc.fix'), [{'name': 'tasks', 'tasks_of': ['calc.fix']}])
        self.assertEqual(subs('calc.docs'), [{'name': 'tasks', 'tasks_of': ['calc.docs']}])
        self.assertEqual(subs('calc.old'), [own])
        # A lead's lasts while it is closed, as before.
        self.assertEqual(subs('calc.lead')[0]['tasks_of'], ['calc.lead'])
        self.assertTrue(subs('calc.lead')[0]['outlives_close'])
        # Made nothing, or only a side chat: no follow.
        self.assertFalse((folder / 'calc.reader.json').exists())
        self.assertFalse((folder / 'calc.side.json').exists())

if __name__ == '__main__':
    unittest.main()
