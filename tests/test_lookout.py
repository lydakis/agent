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

    def start(self):
        service = subprocess.Popen([str(self.sonny), 'lookout', '--store', str(self.path / 'state.sqlite'),
                                    '--socket', str(self.daemon.socket_path)],
                                   env={**clean_env(), 'HOME': str(self.path)}, stdout=subprocess.PIPE, text=True)
        self.addCleanup(lambda: (service.kill(), service.wait(timeout=5), service.stdout.close()))
        self.assertEqual(json.loads(service.stdout.readline())['event'], 'watching')
        return service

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

    def notes(self, bot):
        """Every lookout note the bot was sent, oldest first."""
        notes = []
        for message in self.daemon.request('messages', bot=bot, after=0)['result']['messages']:
            prompt = self.daemon.request('prompts', bot=bot, turn=message['message'])['result']['prompts'][0]
            if prompt.get('origin') == 'lookout':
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

    def test_the_first_follows_call_after_reopening_can_lead_the_lookout(self):
        tool = {'name': 'follows', 'description': 'Follow.', 'answered_by': 'sonny', 'steps': True,
                'parameters': {'type': 'object', 'properties': {'add': {'type': 'object'},
                                                                 'lost': {'type': 'boolean'}}}}
        self.make('reviewer', declare=[tool])
        self.make('ops.deploy')
        self.host()
        script = []

        def call(arguments):
            script.append(('follows', arguments))
            self.model.call_script = list(script)
            turn = self.daemon.request('submit', bot='reviewer', request_id=f'run-{len(script)}',
                                       prompt='script')['result']['message']
            self.assertEqual(self.daemon.finished(turn)['data']['status'], 'completed')
            events = self.daemon.request('events', bot='reviewer', after=0, limit=256)['result']['events']
            done = next(e for e in events if e['event'] == 'tool_completed' and e['turn'] == turn)
            return json.loads(node_item(self.daemon, 'reviewer', done['data']['node'])['result']['output'])

        # No lookout process is running: the listing and the matching
        # durable event must suffice on the very first tool call.
        prior = {'name': 'deploys', 'agents': ['ops.*'], 'digest': '5m'}
        self.assertTrue(call({'add': prior})['added'])
        self.daemon.request('close', bot='reviewer')
        first = call({'lost': True})
        self.assertEqual([r['definition']['name'] for r in first['lost']], ['deploys'])
        self.assertEqual(first['lost'][0]['definition']['digest'], '5m')
        self.assertEqual(call({})['follows'], [])
        self.assertTrue(call({'add': prior})['added'])
        self.assertTrue(call({'lost': True})['lost'][0]['active'])
        self.daemon.request('close', bot='reviewer')
        # A write first also reconciles the close: adding the same
        # definition is not a retry and survives the late stream.
        self.assertTrue(call({'add': prior})['added'])
        second = call({'lost': True})
        self.assertGreater(second['close_cursor'], first['close_cursor'])
        # Replay begins before the second close. Wait for the saved
        # offset to pass it, not merely for process startup.
        mark = self.path / 'state.sqlite.lookout.cursor'
        mark.write_text(f"{first['close_cursor']}\n")
        self.start()
        deadline = time.monotonic() + 20
        while int(mark.read_text().split()[0]) <= second['close_cursor']:
            self.assertLess(time.monotonic(), deadline, mark.read_text()[:80])
            time.sleep(.05)
        self.assertEqual([r['name'] for r in call({})['follows']], ['deploys'])
        self.daemon.request('submit', bot='ops.deploy', request_id='d', prompt='new work')
        self.assertIsNotNone(self.note_for('reviewer', having='reply:new work'))

    def test_a_missed_close_never_backfills_on_start_or_replays_a_stale_follow(self):
        self.make('reviewer', 'ops.deploy')
        folder = self.path / 'state.sqlite.lookout'
        folder.mkdir(exist_ok=True)
        file = folder / 'reviewer.json'
        original = json.dumps({'subscriptions': [
            {'name': 'deploys', 'agents': ['ops.*']},
            {'name': 'commons.t1', 'sources': ['commons:t1'], 'outlives_close': True}]})
        file.write_text(original)
        self.daemon.request('close', bot='reviewer')
        bot = self.daemon.request('bots', name='reviewer')['result']['bots'][0]
        cursor = bot['last_close_cursor']
        reopened = self.daemon.request('submit', bot='reviewer', request_id='wake',
                                       prompt='open again')['result']['message']
        self.daemon.finished(reopened)
        mark = self.path / 'state.sqlite.lookout.cursor'
        mark.write_text(f"{cursor - 1}\n")
        self.start()
        deadline = time.monotonic() + 20
        while int(mark.read_text().split()[0]) <= cursor:
            self.assertLess(time.monotonic(), deadline, mark.read_text()[:80])
            time.sleep(.05)
        self.assertEqual(file.read_text(), original)
        self.daemon.request('submit', bot='ops.deploy', request_id='d', prompt='new work')
        self.assertIsNone(self.note_for('reviewer', timeout=5))
        self.assertEqual(file.read_text(), original)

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

    def test_a_changed_subscription_is_said_once_read_and_its_listing_says_when(self):
        tool = {'name': 'follows', 'description': 'Follow.', 'answered_by': 'sonny', 'steps': True,
                'parameters': {'type': 'object', 'properties': {'add': {'type': 'object'}}}}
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
        (self.path / '.agent').mkdir(exist_ok=True)
        (self.path / '.agent' / 'config.toml').write_text(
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
        (self.path / '.agent').mkdir(exist_ok=True)
        (self.path / '.agent' / 'config.toml').write_text(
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

    def test_a_failed_message_goes_back_to_its_sender_unless_its_lead_hears_the_end(self):
        self.make('calc.lead', 'ops.lead')
        self.subscribe('calc.lead', 'calc')
        lead = self.daemon.request('inspect', bot='calc.lead')['result']['bot_id']
        self.daemon.request('create', bot='calc.fix', workspace=str(self.path), model='openai/synthetic-model',
                            instructions='Test agent.', tools=['echo'], created_by='calc.lead', created_by_id=lead)
        self.model.refused_prompts = {'fix the lexer', 'ship the fix'}
        turns = {}
        for bot in ('calc.lead', 'ops.lead'):
            turns[bot] = self.daemon.request('submit', bot=bot, request_id='own', prompt='plan')['result']['message']
            self.assertEqual(self.daemon.finished(turns[bot])['data']['status'], 'completed')
        self.start()
        time.sleep(1)
        # The lead's own task fails its message: the lead hears that end
        # from the tasks source, so no bounce comes as well.
        mine = self.daemon.request('submit', bot='calc.fix', request_id='l', prompt='fix the lexer',
                                   **{'from': {'bot': 'calc.lead', 'turn': turns['calc.lead']}})['result']['message']
        self.assertEqual(self.daemon.finished(mine)['data']['status'], 'failed')
        woke = self.note_for('calc.lead', having='[tasks · calc.fix · calc.fix ended, failed: provider_http_400]')
        self.assertIsNotNone(woke, 'the lead was not told its task failed')
        # Another project's lead hears nothing of calc.fix: its message
        # comes back to it.
        theirs = self.daemon.request('submit', bot='calc.fix', request_id='o', prompt='ship the fix',
                                     **{'from': {'bot': 'ops.lead', 'turn': turns['ops.lead']}})['result']['message']
        self.assertEqual(self.daemon.finished(theirs)['data']['status'], 'failed')
        bounce = self.prompt_for('ops.lead', starting='[your message to calc.fix', origin=None)
        self.assertIsNotNone(bounce, 'the sender was not told its message failed')
        self.assertIn(f'turn {theirs} ended provider_http_400', bounce['text'])
        self.assertIsNone(self.prompt_for('calc.lead', timeout=3, starting='[your message to calc.fix', origin=None))

if __name__ == '__main__':
    unittest.main()
