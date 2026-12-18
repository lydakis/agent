"""An agent's own tools for other agents: send_message, list_agents,
pause_agents, spawn_agent and close_agent, made as the calling bot."""
import hashlib
import json
import os
import shutil
import sys
import time
import unittest

import http.server
import queue
import threading

from tests.test_runtime import AnthropicModel, ModelFixture
from bench.runtime_client import PROTECTING, Client, node_item
from bench.targets import clean_env

TOOLS = 'echo,wait,send_message,list_agents,pause_agents,spawn_agent,close_agent'


def calls(*called):
    """A prompt the test model answers with these calls, in one response."""
    return 'calls:' + json.dumps([[name, arguments] for name, arguments in called])


def grouped(bot, **settings):
    """A bot's settings as Sonny makes them: its namespace is its name up to the first dot."""
    return {'namespace': bot.split('.', 1)[0], **settings}


def provider(handler):
    model = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
    model.requests = queue.Queue()
    model.daemon_threads = True
    threading.Thread(target=model.serve_forever, daemon=True).start()
    return model


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class AgentToolsTests(ModelFixture):
    def output(self, client, bot, call_id):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        node = [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == call_id][-1]['data']['node']
        return node_item(client, bot, node)['result']['output']

    def run_calls(self, client, bot, request_id, *called):
        turn = client.request('submit', bot=bot, request_id=request_id, prompt=calls(*called))['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return turn

    def test_a_message_reads_as_the_calling_turn_and_its_retry_sends_nothing_new(self):
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix'):
            client.request('create', bot=bot, workspace=str(self.path), settings=grouped(bot))
        turn = self.run_calls(client, 'shop.lead', 'go',
                              ('send_message', {'to': 'shop.fix', 'message': 'hi'}))
        sent = json.loads(self.output(client, 'shop.lead', 'send_message-1'))
        self.assertEqual(sent['status'], 'running', sent)
        bot, message = sent['handle'].rsplit('/', 1)
        self.assertEqual(bot, 'shop.fix')
        client.finished(int(message))
        listed = client.request('messages', bot='shop.fix', after=0)['result']['messages']
        self.assertEqual(listed[0]['from'], {'bot': 'shop.lead', 'turn': turn}, listed[0])
        self.assertEqual(listed[0]['delivery'], 'steer')
        # The same call made again sends nothing new: its id is the call's,
        # by a digest of the whole call id.
        call = hashlib.sha256(b'send_message-1').hexdigest()[:32]
        again = client.request('submit', bot='shop.fix', request_id=f'tool-{turn}-{call}',
                               prompt='hi', delivery='steer', **{'from': {'bot': 'shop.lead', 'turn': turn}})
        self.assertTrue(again['result']['duplicate'], again)

    def test_a_message_always_steers_and_names_no_delivery(self):
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix'):
            client.request('create', bot=bot, workspace=str(self.path), settings=grouped(bot))
        self.run_calls(client, 'shop.lead', 'go',
                       ('send_message', {'to': 'shop.fix', 'message': 'later', 'delivery': 'queue'}))
        self.assertIn('invalid_tool_arguments', self.output(client, 'shop.lead', 'send_message-1'))
        self.assertEqual(client.request('messages', bot='shop.fix', after=0)['result']['messages'], [])

    def test_a_message_takes_no_interrupt_and_leaves_the_running_turn_going(self):
        client = self.client(TOOLS)
        lead = client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))['result']
        client.request('create', bot='shop.fix', workspace=str(self.path), settings=grouped('shop.fix'),
                       created_by='shop.lead', created_by_id=lead['bot_id'])
        busy = client.request('submit', bot='shop.fix', request_id='busy', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.run_calls(client, 'shop.lead', 'go',
                       ('send_message', {'to': 'shop.fix', 'message': 'do this instead', 'interrupt': True}))
        self.assertIn('invalid_tool_arguments', self.output(client, 'shop.lead', 'send_message-1'))
        listed = client.request('messages', bot='shop.fix', after=0)['result']['messages']
        self.assertEqual([m['message'] for m in listed], [busy], listed)
        self.assertEqual(client.request('inspect', bot='shop.fix')['result']['running_turn'], busy)
        client.request('interrupt', bot='shop.fix', turn=busy)

    def test_a_message_still_in_line_is_replaced_and_one_taken_in_is_followed(self):
        import threading
        self.model.release_headers = threading.Event()
        self.model.all_streaming = threading.Event()
        self.model.all_streaming.set()
        self.addCleanup(self.model.release_headers.set)
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'web.lead', 'shop.fix'):
            client.request('create', bot=bot, workspace=str(self.path), settings=grouped(bot))
        busy = client.request('submit', bot='shop.fix', request_id='busy', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        self.run_calls(client, 'shop.lead', 'first',
                       ('send_message', {'to': 'shop.fix', 'message': 'upload as picked'}))
        first = json.loads(self.output(client, 'shop.lead', 'send_message-1'))
        self.assertEqual(first['status'], 'queued', first)
        self.run_calls(client, 'shop.lead', 'second',
                       ('send_message', {'to': 'shop.fix', 'message': 'reversed order',
                                         'replaces': first['handle']}))
        second = json.loads(self.output(client, 'shop.lead', 'send_message-1'))
        self.assertEqual(second['replaced'], first['handle'], second)
        old, new = (int(sent['handle'].rsplit('/', 1)[1]) for sent in (first, second))
        self.assertEqual(client.finished(old)['data']['status'], 'withdrawn')
        # Another agent may not replace it, nor may it name another bot's.
        self.run_calls(client, 'web.lead', 'theirs',
                       ('send_message', {'to': 'shop.fix', 'message': 'mine instead',
                                         'replaces': second['handle']}),
                       ('send_message', {'to': 'web.lead', 'message': 'elsewhere',
                                         'replaces': second['handle']}))
        self.assertIn('not_permitted', self.output(client, 'web.lead', 'send_message-1'))
        self.assertIn('invalid_tool_arguments', self.output(client, 'web.lead', 'send_message-2'))
        listed = {m['message']: m for m in client.request('messages', bot='shop.fix', after=0)['result']['messages']}
        self.assertEqual(listed[old]['status'], 'withdrawn')
        self.assertEqual(len(listed), 3, listed)
        # Once taken in, by the running turn it steered, it stays, and the
        # new one follows it.
        self.model.release_headers.set()
        client.finished(busy)
        self.assertEqual(client.finished(new)['data']['status'], 'taken')
        self.run_calls(client, 'shop.lead', 'third',
                       ('send_message', {'to': 'shop.fix', 'message': 'one more thing',
                                         'replaces': second['handle']}))
        third = json.loads(self.output(client, 'shop.lead', 'send_message-1'))
        self.assertEqual((third['taken'], third['taken_turn']), (second['handle'], busy), third)
        client.finished(int(third['handle'].rsplit('/', 1)[1]))

    def test_agents_are_listed_by_project_and_the_calls_waiting_on_approval(self):
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix', 'web.lead'):
            client.request('create', bot=bot, workspace=str(self.path), settings=grouped(bot))
        self.run_calls(client, 'shop.lead', 'go',
                       ('list_agents', {}),
                       ('list_agents', {'name': '*.lead'}),
                       ('list_agents', {'approvals': True}))
        own = json.loads(self.output(client, 'shop.lead', 'list_agents-1'))
        self.assertEqual([a['name'] for a in own['bots']], ['shop.fix', 'shop.lead'])
        self.assertEqual(own['bots'][1]['status'], 'running')
        self.assertTrue(own['bots'][1]['running_turn'])
        self.assertIn('workspace', own['bots'][0])
        leads = json.loads(self.output(client, 'shop.lead', 'list_agents-2'))
        self.assertEqual([a['name'] for a in leads['bots']], ['shop.lead', 'web.lead'])
        self.assertEqual(json.loads(self.output(client, 'shop.lead', 'list_agents-3'))['approvals'], [])

    def test_a_call_waiting_on_a_gate_is_listed_with_its_arguments_and_tags(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        client.request('create', bot='shop.fix', workspace=str(self.path), settings=grouped('shop.fix'), tools=['shell'],
                       approve=['shell'], approver='manual')
        held = client.request('submit', bot='shop.fix', request_id='held',
                              prompt=calls(('shell', {'command': 'echo held-call'})))['result']['message']
        client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == held)
        self.run_calls(client, 'shop.lead', 'go', ('list_agents', {'approvals': True}))
        [waiting] = json.loads(self.output(client, 'shop.lead', 'list_agents-1'))['approvals']
        self.assertEqual((waiting['bot'], waiting['turn'], waiting['tool'], waiting['waiting_on']),
                         ('shop.fix', held, 'shell', ['manual']), waiting)
        self.assertIn('echo held-call', waiting['arguments'])
        client.request('interrupt', bot='shop.fix', turn=held)

    def test_the_cord_names_the_agent_that_pulled_it(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        turn = client.request('submit', bot='shop.lead', request_id='go',
                              prompt=calls(('pause_agents', {'reason': 'emails going out'})))['result']['message']
        paused = client.receive(lambda m: m.get('event') == 'paused')['pause']
        self.assertEqual((paused['reason'], paused['by']), ('emails going out', 'shop.lead'))
        client.request('resume')
        client.finished(turn)
        # The tool's own session closed though the pause parked the turn
        # waiting on it: only this test's connection is left.
        for _ in range(50):
            if client.request('stats')['result']['sessions'] == 1:
                break
            time.sleep(0.05)
        self.assertEqual(client.request('stats')['result']['sessions'], 1)

    def test_the_person_asks_a_copy_that_may_call_nothing_why_the_cord_was_pulled(self):
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix'):
            client.request('create', bot=bot, workspace=str(self.path), settings=grouped(bot))
        pulled = client.request('submit', bot='shop.lead', request_id='go',
                                prompt=calls(('pause_agents', {'reason': 'emails going out'})))['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == pulled)
        while not self.model.requests.empty():
            self.model.requests.get()
        # A copy of the agent that pulled it, which may call nothing, answers
        # the person: its turn runs while every other stays stopped.
        side = client.request('fork', source='shop.lead', bot='shop.lead.side-1', allow=[])['result']
        self.assertEqual(client.request('submit', bot='shop.lead.side-1', request_id='plain', prompt='why?',
                                        delivery='reject')['error'], 'daemon_paused')
        asked = client.request('submit', bot='shop.lead.side-1', bot_id=side['bot_id'], request_id='why',
                               prompt='why?', delivery='steer', during_pause=True)['result']
        self.assertEqual(client.finished(asked['message'])['data']['status'], 'completed')
        # It read the pull, the call and the reason the pause carries, and
        # that the pause holds, which the pulled call's result, written to
        # be read once work goes on, says it does not.
        sent = json.dumps(self.model.requests.get(timeout=3))
        self.assertIn('pause_agents', sent)
        self.assertIn('emails going out', sent)
        self.assertIn('[Message shop.lead.side-1/2, sent while the daemon is paused.]', sent)
        # An agent that may call tools stays stopped, and only the person's
        # own words go: not an agent's, a client's or another person's.
        self.assertEqual(client.request('submit', bot='shop.fix', request_id='fix', prompt='hi',
                                        delivery='steer', during_pause=True)['error'], 'not_permitted')
        for sender in ({'origin': 'cron'}, {'person': 'dana'}, {'as_person': True, 'origin': 'cron'},
                       {'from': {'bot': 'shop.fix', 'turn': 1}}):
            refused = client.request('submit', bot='shop.lead.side-1', request_id='other', prompt='why?',
                                     delivery='steer', during_pause=True, **sender)
            self.assertEqual(refused['error'], 'invalid_during_pause', sender)
        self.assertEqual(client.request('inspect', bot='shop.lead')['result']['running_turn'], pulled)
        self.assertIsNotNone(client.request('stats')['result']['paused'])
        client.request('resume')
        client.finished(pulled)
        # Once the line goes on, nothing says the daemon is paused.
        while not self.model.requests.empty():
            self.model.requests.get()
        after = client.request('submit', bot='shop.lead.side-1', request_id='after', prompt='and now?',
                               delivery='steer', during_pause=True)['result']
        self.assertEqual(client.finished(after['message'])['data']['status'], 'completed')
        self.assertNotIn('[Message shop.lead.side-1/3, sent while', json.dumps(self.model.requests.get(timeout=3)))

    def test_an_agent_made_with_spawn_agent_takes_the_speed_of_the_turn_that_made_it(self):
        # As it takes that turn's effort: the lead runs this turn at
        # standard, so the agent it makes does too.
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead', speed='fast'))
        turn = client.request('submit', bot='shop.lead', request_id='go', speed='standard',
                              prompt=calls(('spawn_agent', {'name': 'review', 'message': 'look it over'})))
        self.assertEqual(client.finished(turn['result']['message'])['data']['status'], 'completed')
        review = client.request('inspect', bot='shop.review')['result']
        self.assertEqual(review['settings']['speed'], 'standard', review['settings'])
        # The lead's own is as it was.
        self.assertEqual(client.request('inspect', bot='shop.lead')['result']['settings']['speed'], 'fast')

    def test_an_agent_made_with_spawn_agent_works_in_the_callers_project_folder_and_tools(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead', speed='fast'))
        turn = self.run_calls(client, 'shop.lead', 'go',
                              ('spawn_agent', {'name': 'review', 'message': 'look it over'}))
        made = json.loads(self.output(client, 'shop.lead', 'spawn_agent-1'))
        self.assertEqual(made['name'], 'shop.review', made)
        bot, message = made['handle'].rsplit('/', 1)
        self.assertEqual(bot, 'shop.review')
        self.assertEqual(client.finished(int(message))['data']['status'], 'completed')
        lead = client.request('inspect', bot='shop.lead')['result']
        review = client.request('inspect', bot='shop.review')['result']
        self.assertEqual((review['created_by'], review['workspace'], review['tools'], review['model']),
                         ('shop.lead', lead['workspace'], lead['tools'], lead['model']))
        # Its speed and namespace too, as its other settings.
        self.assertEqual((review['settings']['speed'], review['settings']['namespace']), ('fast', 'shop'),
                         review['settings'])
        listed = client.request('messages', bot='shop.review', after=0)['result']['messages']
        self.assertEqual(listed[0]['from'], {'bot': 'shop.lead', 'turn': turn}, listed[0])
        # The same call made again makes and sends nothing new.
        call = hashlib.sha256(b'spawn_agent-1').hexdigest()[:32]
        again = client.request('submit', bot='shop.review', request_id=f'tool-{turn}-{call}',
                               prompt='look it over', delivery='queue',
                               **{'from': {'bot': 'shop.lead', 'turn': turn}})
        self.assertTrue(again['result']['duplicate'], again)

    def test_a_schema_shapes_the_reply_of_the_turn_a_spawn_or_a_message_starts(self):
        schema = {'type': 'object', 'properties': {'verdict': {'type': 'string'}},
                  'required': ['verdict'], 'additionalProperties': False}
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))

        def asked(bot_text):
            # The first request whose last user words are these.
            while True:
                request = self.model.requests.get(timeout=5)
                users = [i for i in request['input'] if i.get('role') == 'user']
                if users and users[-1]['content'][0]['text'] == bot_text:
                    return request
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'review', 'message': 'judge it', 'schema': schema}))
        made = json.loads(self.output(client, 'shop.lead', 'spawn_agent-1'))
        self.assertEqual(client.finished(int(made['handle'].rsplit('/', 1)[1]))['data']['status'], 'completed')
        self.assertEqual(asked('judge it')['text']['format'],
                         {'type': 'json_schema', 'name': 'output', 'schema': schema, 'strict': True})
        # A message with a schema starts a turn of its own, after the one
        # running, rather than joining it.
        busy = client.request('submit', bot='shop.review', request_id='busy', prompt='wait')['result']['message']
        self.run_calls(client, 'shop.lead', 'again',
                       ('send_message', {'to': 'shop.review', 'message': 'judge again', 'schema': schema}))
        sent = json.loads(self.output(client, 'shop.lead', 'send_message-1'))
        message = int(sent['handle'].rsplit('/', 1)[1])
        listed = {m['message']: m for m in client.request('messages', bot='shop.review', after=0)['result']['messages']}
        self.assertEqual(listed[message]['delivery'], 'queue')
        client.request('interrupt', bot='shop.review', turn=busy)
        self.assertEqual(client.finished(message)['data']['status'], 'completed')
        self.assertEqual(asked('judge again')['text']['format']['schema'], schema)
        # Without one, the reply is free text, and a message steers.
        self.run_calls(client, 'shop.lead', 'plain',
                       ('send_message', {'to': 'shop.review', 'message': 'just say'}))
        self.assertNotIn('text', asked('just say'))

    def test_a_whole_name_stays_whole_and_an_effort_asked_for_is_kept(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'other.look', 'message': 'q', 'effort': 'low'}))
        made = json.loads(self.output(client, 'shop.lead', 'spawn_agent-1'))
        self.assertEqual(made['name'], 'other.look', made)
        look = client.request('inspect', bot='other.look')['result']
        self.assertEqual((look['created_by'], look.get('effort')), ('shop.lead', 'low'), look)

    def test_a_new_agent_takes_what_run_new_takes(self):
        (self.path / 'AGENTS.md').write_text('Folder rule: tabs.\n')
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'), tools=TOOLS.split(','))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'plain', 'message': 'q'}),
                       ('spawn_agent', {'name': 'told', 'message': 'q', 'agents': True}),
                       ('spawn_agent', {'name': 'set', 'message': 'q', 'instructions': 'Only this.',
                                        'settings': {'max_rounds': 3}, 'budget_tokens': 50000}),
                       ('spawn_agent', {'name': 'both', 'message': 'q', 'instructions': 'x', 'agents': True}),
                       ('spawn_agent', {'name': 'narrow', 'message': 'q', 'tools': ['echo']}),
                       ('spawn_agent', {'name': 'copy', 'message': 'q', 'fork': True, 'allow': ['echo']}),
                       ('spawn_agent', {'name': 'copy', 'message': 'q', 'fork': True}))
        plain = client.request('inspect', bot='shop.plain')['result']
        told = client.request('inspect', bot='shop.told')['result']
        self.assertNotIn('Folder rule', plain['instructions'])
        self.assertIn('Folder rule: tabs.', told['instructions'])
        self.assertTrue(told['instructions'].startswith(plain['instructions'][:40]), told['instructions'][:200])
        kept = client.request('inspect', bot='shop.set')['result']
        self.assertEqual((kept['instructions'], kept['tools'], kept['settings']['max_rounds'], kept['budget_tokens']),
                         ('Only this.', TOOLS.split(','), 3, 50000))
        self.assertIn('instructions sets them', self.output(client, 'shop.lead', 'spawn_agent-4'))
        # A model names no tools for the agent it makes, as Codex's names
        # none: it has the caller's, and only a profile narrows them.
        self.assertIn('invalid_tool_arguments', self.output(client, 'shop.lead', 'spawn_agent-5'))
        self.assertIn('invalid_tool_arguments', self.output(client, 'shop.lead', 'spawn_agent-6'))
        self.assertEqual(client.request('inspect', bot='shop.narrow')['error'], 'bot_not_found')
        copy = client.request('inspect', bot='shop.copy')['result']
        self.assertEqual((copy['tools'], copy.get('allowed')), (TOOLS.split(','), None), copy)

    def test_a_spawn_sent_again_after_its_folder_changed_keeps_the_agent_it_made(self):
        (self.path / 'AGENTS.md').write_text('First rule.\n')
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        spawn = ('spawn_agent', {'name': 'look', 'message': 'q', 'agents': True, 'request_id': 'once'})
        self.run_calls(client, 'shop.lead', 'go', spawn)
        (self.path / 'AGENTS.md').write_text('Second rule.\n')
        # Sent again from another turn: the agent the first call made stands
        # though its folder now composes otherwise; only the message, from
        # another turn, is refused as a different request.
        self.run_calls(client, 'shop.lead', 'again', spawn)
        events = client.request('events', bot='shop.lead', after=0, limit=256)['result']['events']
        node = [e for e in events if e['event'] == 'tool_completed'][-1]['data']['node']
        again = node_item(client, 'shop.lead', node)['result']['output']
        self.assertIn('from differs from the request that sent message', again)
        look = client.request('inspect', bot='shop.look')['result']
        self.assertIn('First rule.', look['instructions'])
        # One that sets differently what it set itself is another request.
        self.run_calls(client, 'shop.lead', 'other',
                       ('spawn_agent', {'name': 'look', 'message': 'q', 'agents': True,
                                        'request_id': 'once', 'budget_tokens': 9000}))
        events = client.request('events', bot='shop.lead', after=0, limit=256)['result']['events']
        node = [e for e in events if e['event'] == 'tool_completed'][-1]['data']['node']
        other = node_item(client, 'shop.lead', node)['result']['output']
        self.assertIn('budget_tokens differs from the request that made shop.look', other)

    def test_a_new_agent_takes_the_running_turns_own_effort(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'), effort='low')
        turn = client.request('submit', bot='shop.lead', request_id='go', effort='high',
                              prompt=calls(('spawn_agent', {'name': 'look', 'message': 'q'})))['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        look = client.request('inspect', bot='shop.look')['result']
        self.assertEqual(look.get('effort'), 'high', look)

    def test_a_caller_kept_to_some_tools_makes_agents_kept_to_them(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'pair.md').write_text('---\ntools: [echo, send_message]\n---\nPair up.\n')
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        client.request('fork', source='shop.lead', bot='shop.narrow', allow=['echo', 'spawn_agent'])
        self.run_calls(client, 'shop.narrow', 'go',
                       ('spawn_agent', {'name': 'helper', 'message': 'q'}),
                       ('spawn_agent', {'name': 'asked', 'message': 'q', 'profile': 'pair'}))
        helper = client.request('inspect', bot='shop.helper')['result']
        asked = client.request('inspect', bot='shop.asked')['result']
        self.assertEqual((helper['tools'], asked['tools']), (['echo', 'spawn_agent'], ['echo']))

    def test_a_caller_kept_to_some_tools_makes_an_agent_of_its_sets_in_a_profile(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'lean.md').write_text('---\ndisallowedTools: echo\n---\nLean.\n')
        client = self.client(TOOLS)
        memory = {'name': 'memory', 'description': 'memory', 'parameters': {'type': 'object'}, 'answered_by': 'sonny'}
        self.assertIn('result', client.request('declare_set', set='notes', tools=[memory]))
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'),
                       sets=['notes'])
        client.request('fork', source='shop.lead', bot='shop.narrow', allow=['echo', 'spawn_agent'])
        # A profile that takes away a tool keeps it from what the caller may
        # not pass on, as a helper made without one is.
        self.run_calls(client, 'shop.narrow', 'go',
                       ('spawn_agent', {'name': 'helper', 'message': 'q'}),
                       ('spawn_agent', {'name': 'lean', 'message': 'q', 'profile': 'lean'}))
        helper = client.request('inspect', bot='shop.helper')['result']
        lean = client.request('inspect', bot='shop.lean')['result']
        self.assertEqual((helper.get('declared') or [], lean.get('declared') or []), ([], []), (helper, lean))
        self.assertEqual(lean['tools'], ['spawn_agent'])

    def test_a_profile_takes_away_what_its_disallowed_tools_name(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'lean.md').write_text('---\ndisallowedTools: echo, memory, Bash(git push *)\n---\nLean.\n')
        (agents / 'listed.md').write_text('---\ntools: [echo, wait]\ndisallowedTools: [echo]\n---\nListed.\n')
        (agents / 'plain.md').write_text('---\ndescription: Plain\n---\nPlain.\n')
        declare = [{'name': 'memory', 'description': 'Notes.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny', 'inherit': 2},
                   {'name': 'ask', 'description': 'Ask.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny'}]
        client = self.client(TOOLS)
        made = client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'),
                              declare=declare)
        self.assertIn('result', made, made)
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'lean', 'message': 'q', 'profile': 'lean'}),
                       ('spawn_agent', {'name': 'listed', 'message': 'q', 'profile': 'listed'}),
                       ('spawn_agent', {'name': 'plain', 'message': 'q', 'profile': 'plain'}))
        inspect = lambda bot: client.request('inspect', bot=f'shop.{bot}')['result']
        declared = lambda bot: {tool['name']: tool.get('inherit', True) for tool in inspect(bot).get('declared') or []}
        # The daemon's tools and its maker's Sonny tools alike: none named.
        self.assertEqual(inspect('lean')['tools'], [t for t in TOOLS.split(',') if t != 'echo'])
        self.assertEqual(declared('lean'), {'ask': True})
        # Taken first, so a tool its own list names too is gone.
        self.assertEqual((inspect('listed')['tools'], declared('listed')), (['wait'], {'memory': 1, 'ask': True}))
        # A profile without the key changes nothing.
        self.assertEqual((inspect('plain')['tools'], declared('plain')),
                         (TOOLS.split(','), {'memory': 1, 'ask': True}))

    def test_a_profile_takes_away_a_tool_of_a_set_its_maker_follows(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'lean.md').write_text('---\ndisallowedTools: note, Bash(git push *)\n---\nLean.\n')
        client = self.client(TOOLS)
        tool = lambda name: {'name': name, 'description': name, 'parameters': {'type': 'object'},
                             'answered_by': 'sonny'}
        self.assertIn('result', client.request('declare_set', set='notes', tools=[tool('memory'), tool('note')]))
        made = client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'),
                              sets=['notes'])
        self.assertIn('result', made, made)
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'lean', 'message': 'q', 'profile': 'lean'}))
        lean = client.request('inspect', bot='shop.lean')['result']
        self.assertEqual(lean['sets'], ['notes'], lean)
        self.assertIn('note', lean['select']['remove'])
        self.assertEqual([tool['name'] for tool in lean['declared']], ['memory'])

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_profile_starts_its_agent_in_its_sandbox_and_never_looser(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'reviewer.md').write_text('---\nsandbox: read-only\n---\nReview it.\n')
        (agents / 'careful.md').write_text('---\nextends: reviewer\n---\nBe careful.\n')
        (agents / 'loose.md').write_text('---\nsandbox: danger-full-access\n---\nDo anything.\n')
        client = self.client(TOOLS)
        made = client.request('create', bot='shop.lead', workspace=str(self.path),
                              settings=grouped('shop.lead', sandbox='workspace-write', network=True,
                                               writable=[str(self.path)]))
        self.assertIn('result', made, made)
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'review', 'message': 'q', 'profile': 'reviewer'}),
                       ('spawn_agent', {'name': 'careful', 'message': 'q', 'profile': 'careful'}),
                       ('spawn_agent', {'name': 'loose', 'message': 'q', 'profile': 'loose'}),
                       ('spawn_agent', {'name': 'asked', 'message': 'q', 'profile': 'loose',
                                        'settings': {'sandbox': 'workspace-write'}}))
        # Read-only: nothing written, no network, its maker's folders gone.
        for name in ('shop.review', 'shop.careful'):
            settings = client.request('inspect', bot=name)['result']['settings']
            self.assertEqual((settings['sandbox'], settings.get('network', False), settings.get('writable') or []),
                             ('read-only', False, []), settings)
        # Looser than its maker is refused, saying so; nothing is made.
        refused = self.output(client, 'shop.lead', 'spawn_agent-3')
        self.assertIn('invalid_setting', refused)
        self.assertIn("profile loose: sandbox: the profile's danger-full-access is looser than workspace-write", refused)
        self.assertEqual(client.request('inspect', bot='shop.loose')['error'], 'bot_not_found')
        # The call's own sandbox stands over the profile's.
        asked = client.request('inspect', bot='shop.asked')['result']['settings']
        self.assertEqual(asked['sandbox'], 'workspace-write', asked)
        # Sent again after its profile went looser: the agent it made stands,
        # as when its folder's files change; only the message, from another
        # turn, is another request.
        spawn = ('spawn_agent', {'name': 'once', 'message': 'q', 'profile': 'reviewer', 'request_id': 'once'})
        self.run_calls(client, 'shop.lead', 'first', spawn)
        (agents / 'reviewer.md').write_text('---\nsandbox: danger-full-access\n---\nReview it.\n')
        self.run_calls(client, 'shop.lead', 'again', spawn)
        events = client.request('events', bot='shop.lead', after=0, limit=256)['result']['events']
        node = [e for e in events if e['event'] == 'tool_completed'][-1]['data']['node']
        again = node_item(client, 'shop.lead', node)['result']['output']
        self.assertIn('from differs from the request that sent message', again)
        self.assertEqual(client.request('inspect', bot='shop.once')['result']['settings']['sandbox'], 'read-only')

    def test_a_turn_parked_across_a_restart_spawns_with_a_profile_once_it_resumes(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'helper.md').write_text('---\ndescription: a helper\n---\nHelp.\n')
        # Parked on a wait, then the spawn once the wait ends.
        def respond(request, user):
            if not user.startswith('resume:'):
                return None
            done = sum(i.get('type') == 'function_call' for i in request['input'])
            name = user.split(':')[1]
            return ([('wait', {'handles': [f'shop.slow{name}/1'], 'timeout_ms': 60000})] if done == 0 else
                    [('spawn_agent', {'name': f'helper{name}', 'message': 'q', 'profile': 'helper'})]
                    if done == 1 else 'done')
        self.model.respond = respond
        # The daemon dies with the turn parked, or is stopped.
        for name, kill in (('crash', True), ('stop', False)):
            client = self.client(TOOLS)
            client.request('create', bot=f'shop.slow{name}', workspace=str(self.path))
            client.request('submit', bot=f'shop.slow{name}', request_id='slow', prompt='wait')
            client.request('create', bot=f'shop.lead{name}', workspace=str(self.path),
                           settings=grouped('shop.lead'))
            turn = client.request('submit', bot=f'shop.lead{name}', request_id='go',
                                  prompt=f'resume:{name}')['result']['message']
            client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn, timeout=10)
            client.close(kill=kill)
            client = self.client(TOOLS)
            self.assertEqual(client.finished(turn, timeout=15)['data']['status'], 'completed')
            made = json.loads(self.output(client, f'shop.lead{name}', 'spawn_agent-1'))
            self.assertEqual(made['name'], f'shop.helper{name}', made)
            helper = client.request('inspect', bot=f'shop.helper{name}')['result']
            self.assertIn('Help.', helper['instructions'])
            client.close()

    def test_a_file_that_would_wait_on_another_program_never_holds_a_spawn(self):
        # A FIFO where composing reads (the person's memory index, a
        # profile) would hold a read until something wrote to it: the call
        # fails back at once, saying which file, and its audit row says so.
        home = self.path / 'home'
        (home / '.agents' / 'memory').mkdir(parents=True)
        os.mkfifo(home / '.agents' / 'memory' / 'MEMORY.md')
        (self.path / '.agents' / 'agents').mkdir(parents=True)
        os.mkfifo(self.path / '.agents' / 'agents' / 'stuck.md')
        client = Client(self.binary, self.path / 'state.sqlite', self.url, TOOLS,
                        extra=PROTECTING, env={**clean_env(), 'HOME': str(home)})
        self.addCleanup(client.close)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'told', 'message': 'q', 'agents': True}),
                       ('spawn_agent', {'name': 'stuck', 'message': 'q', 'profile': 'stuck'}))
        told = json.loads(self.output(client, 'shop.lead', 'spawn_agent-1'))
        self.assertEqual(told['error'], 'instructions_unreadable', told)
        self.assertIn('MEMORY.md: it is not a regular file', told['detail'])
        stuck = json.loads(self.output(client, 'shop.lead', 'spawn_agent-2'))
        self.assertEqual(stuck['error'], 'profile_not_found', stuck)
        for name in ('shop.told', 'shop.stuck'):
            self.assertEqual(client.request('inspect', bot=name)['error'], 'bot_not_found')
        rows = client.request('audit', bot='shop.lead')['result']['rows']
        self.assertEqual({row['call_id']: row['outcome'] for row in rows},
                         {'spawn_agent-1': 'failed', 'spawn_agent-2': 'failed'})

    def test_an_agent_keeps_the_profile_it_was_made_in(self):
        agents = self.path / '.agents' / 'agents'
        agents.mkdir(parents=True)
        (agents / 'reviewer.md').write_text('Review it.\n')
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'review', 'message': 'q', 'profile': 'reviewer'}),
                       ('spawn_agent', {'name': 'plain', 'message': 'q'}))
        self.assertEqual(client.request('inspect', bot='shop.review')['result']['profile'], 'reviewer')
        self.assertNotIn('profile', client.request('inspect', bot='shop.plain')['result'])
        # A fork keeps its source's; the listing an agent reads names it.
        client.request('fork', source='shop.review', bot='shop.review-copy')
        self.run_calls(client, 'shop.lead', 'list', ('list_agents', {}))
        rows = {row['name']: row for row in json.loads(self.output(client, 'shop.lead', 'list_agents-1'))['bots']}
        self.assertEqual((rows['shop.review']['profile'], rows['shop.review-copy']['profile']),
                         ('reviewer', 'reviewer'))
        self.assertNotIn('profile', rows['shop.plain'])
        # Named again by its client, or let go.
        client.request('configure', bot='shop.plain', profile='task')
        self.assertEqual(client.request('inspect', bot='shop.plain')['result']['profile'], 'task')
        client.request('configure', bot='shop.plain', profile=None)
        self.assertNotIn('profile', client.request('inspect', bot='shop.plain')['result'])
        bad = client.request('configure', bot='shop.plain', profile='../x')
        self.assertEqual(bad['error'], 'invalid_name', bad)

    def test_an_agent_keeps_its_metadata_and_is_found_by_one_key(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'fix', 'message': 'q',
                                        'metadata': {'app.title': 'Fix the login page', 'app.team': 'billing'}}),
                       ('spawn_agent', {'name': 'plain', 'message': 'q'}),
                       ('spawn_agent', {'name': 'copy', 'message': 'q', 'fork': True,
                                        'metadata': {'app.title': 'A copy'}}),
                       ('spawn_agent', {'name': 'odd', 'message': 'q', 'metadata': {'bad key': 1}}))
        self.assertIn('a fork keeps', self.output(client, 'shop.lead', 'spawn_agent-3'))
        self.assertIn('invalid_metadata', self.output(client, 'shop.lead', 'spawn_agent-4'))
        fix = client.request('inspect', bot='shop.fix')['result']
        self.assertEqual(fix['metadata'], {'app.team': 'billing', 'app.title': 'Fix the login page'})
        self.assertNotIn('metadata', client.request('inspect', bot='shop.plain')['result'])
        # Its client changes it while a turn runs: made at once, nothing kept
        # for the turn's end, and said by the change's event.
        busy = client.request('submit', bot='shop.fix', request_id='busy', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        changed = client.request('configure', bot='shop.fix',
                                 metadata={'app.title': 'Fix the signup page', 'app.team': None})['result']
        self.assertEqual(changed['changed'], ['metadata'], changed)
        self.assertEqual(changed['metadata'], {'app.title': 'Fix the signup page'})
        self.assertNotIn('configure_pending', changed)
        fix = client.request('inspect', bot='shop.fix')['result']
        self.assertEqual(fix['metadata'], {'app.title': 'Fix the signup page'})
        self.assertIsNone(fix.get('configure_pending'), fix)
        client.request('interrupt', bot='shop.fix', turn=busy)
        client.finished(busy)
        # With a message, in its own write, said by the message's event.
        sent = client.request('submit', bot='shop.plain', request_id='next', prompt='hi', delivery='queue',
                              metadata={'app.team': 'billing'})['result']
        self.assertEqual(client.request('inspect', bot='shop.plain')['result']['metadata'], {'app.team': 'billing'})
        events = client.request('events', bot='shop.plain', after=0, limit=256)['result']['events']
        [event] = [e for e in events if e.get('message') == sent['message'] and 'metadata' in e['data']]
        self.assertEqual(event['data']['metadata'], {'app.team': 'billing'})
        too_much = client.request('submit', bot='shop.plain', request_id='big', prompt='hi', delivery='queue',
                                  metadata={'app.note': 'x' * 4096})
        self.assertEqual(too_much['error'], 'metadata_limit', too_much)
        client.finished(sent['message'])
        # The listing an agent reads names it, and finds agents by one key.
        self.run_calls(client, 'shop.lead', 'list',
                       ('list_agents', {}),
                       ('list_agents', {'metadata': {'app.team': 'billing'}}),
                       ('list_agents', {'metadata': {'app.team': 'billing'}, 'record': True}),
                       ('list_agents', {'metadata': {'app.team': 'billing', 'app.title': 'x'}}))
        rows = {row['name']: row for row in json.loads(self.output(client, 'shop.lead', 'list_agents-1'))['bots']}
        self.assertEqual(rows['shop.fix']['metadata'], {'app.title': 'Fix the signup page'})
        for call in ('list_agents-2', 'list_agents-3'):
            found = json.loads(self.output(client, 'shop.lead', call))['bots']
            self.assertEqual([row['name'] for row in found], ['shop.plain'], found)
        self.assertIn('invalid_bot_filter', self.output(client, 'shop.lead', 'list_agents-4'))
        page = client.request('bots', metadata={'app.title': 'Fix the signup page'})['result']
        self.assertEqual([bot['name'] for bot in page['bots']], ['shop.fix'])

    def test_a_fork_takes_no_profile_and_a_missing_profile_is_refused(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'ask', 'message': 'q', 'fork': True, 'profile': 'task'}),
                       ('spawn_agent', {'name': 'odd', 'message': 'q', 'profile': 'nobody'}),
                       ('spawn_agent', {'name': 'ask', 'message': 'what did we decide?', 'fork': True}))
        self.assertIn('a fork keeps', self.output(client, 'shop.lead', 'spawn_agent-1'))
        self.assertIn('profile_not_found', self.output(client, 'shop.lead', 'spawn_agent-2'))
        made = json.loads(self.output(client, 'shop.lead', 'spawn_agent-3'))
        self.assertEqual(made['name'], 'shop.ask', made)
        lead = client.request('inspect', bot='shop.lead')['result']
        fork = client.request('inspect', bot='shop.ask')['result']
        self.assertEqual((fork['created_by'], fork['instructions']), ('shop.lead', lead['instructions']))

    def test_close_after_completion_requires_one_exact_identity_and_survives_a_retry(self):
        client = self.client(TOOLS)
        made = client.request('create', bot='worker', workspace=str(self.path))['result']
        turn = client.request('submit', bot='worker', request_id='once', prompt='hi')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        guard = dict(bot_id=made['bot_id'], if_completed_turn=turn)
        for bad in (dict(bot='worker', if_completed_turn=turn), dict(names=['worker'], **guard),
                    dict(bot='w*', **guard), dict(bot='worker', no_turn_since_ms=1, **guard)):
            self.assertEqual(client.request('close', **bad)['error'], 'invalid_close_selector')
        self.assertEqual(client.request('close', bot='worker', bot_id=made['bot_id'],
                                        if_completed_turn=turn + 1)['error'], 'close_condition_failed')
        for expected in (True, False):
            row = client.request('close', bot='worker', **guard)['result']['closed'][0]
            self.assertEqual(row['was_open'], expected)
            self.assertNotIn('stopped_turn', row)
        self.assertEqual(client.request('messages', bot='worker', after=0)['result']['messages'][0]['message'], turn)

    def test_a_closed_agent_leaves_the_list_until_a_message_opens_it(self):
        client = self.client(TOOLS)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('spawn_agent', {'name': 'fix', 'message': 'hi'}))
        made = json.loads(self.output(client, 'shop.lead', 'spawn_agent-1'))
        client.finished(int(made['handle'].rsplit('/', 1)[1]))
        self.run_calls(client, 'shop.lead', 'close',
                       ('close_agent', {'name': 'shop.fix'}),
                       ('list_agents', {}),
                       ('list_agents', {'closed': True}))
        closed = json.loads(self.output(client, 'shop.lead', 'close_agent-1'))['closed'][0]
        self.assertEqual((closed['bot'], closed['was_open']), ('shop.fix', True), closed)
        self.assertNotIn('stopped_turn', closed)
        own = json.loads(self.output(client, 'shop.lead', 'list_agents-2'))
        self.assertEqual([a['name'] for a in own['bots']], ['shop.lead'])
        every = json.loads(self.output(client, 'shop.lead', 'list_agents-3'))
        self.assertEqual([a['name'] for a in every['bots']], ['shop.fix', 'shop.lead'])
        self.assertTrue(every['bots'][0]['closed_ms'])
        # Its history stays whole, and a message opens it again.
        turn = client.request('submit', bot='shop.fix', request_id='again', prompt='more')['result']['message']
        client.finished(turn)
        self.assertNotIn('closed_ms', client.request('inspect', bot='shop.fix')['result'])

    def test_closing_stops_a_running_turn_and_is_refused_for_an_agent_the_caller_did_not_make(self):
        client = self.client(TOOLS)
        lead = client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))['result']
        client.request('create', bot='shop.fix', workspace=str(self.path), settings=grouped('shop.fix'),
                       created_by='shop.lead', created_by_id=lead['bot_id'])
        client.request('create', bot='shop.other', workspace=str(self.path), settings=grouped('shop.other'))
        busy = client.request('submit', bot='shop.fix', request_id='busy', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.run_calls(client, 'shop.lead', 'go',
                       ('close_agent', {'name': 'shop.fix'}),
                       ('close_agent', {'name': 'shop.other'}))
        closed = json.loads(self.output(client, 'shop.lead', 'close_agent-1'))['closed'][0]
        self.assertEqual(closed['stopped_turn'], busy, closed)
        self.assertEqual(client.finished(busy)['data']['status'], 'interrupted')
        self.assertTrue(client.request('inspect', bot='shop.fix')['result']['closed_ms'])
        refused = self.output(client, 'shop.lead', 'close_agent-2')
        self.assertIn('not_permitted', refused)
        self.assertNotIn('closed_ms', client.request('inspect', bot='shop.other')['result'])

    def test_a_pattern_closes_the_quiet_agents_the_caller_made_and_refuses_the_rest(self):
        client = self.client(TOOLS)
        lead = client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))['result']
        for name in ('shop.fix', 'shop.look', 'shop.busy'):
            client.request('create', bot=name, workspace=str(self.path), settings=grouped(name),
                           created_by='shop.lead', created_by_id=lead['bot_id'])
        client.request('create', bot='shop.other', workspace=str(self.path), settings=grouped('shop.other'))
        busy = client.request('submit', bot='shop.busy', request_id='busy', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.run_calls(client, 'shop.lead', 'go',
                       ('close_agent', {'name': 'shop.*', 'no_turn_since_ms': int(time.time() * 1000) + 60_000}),
                       ('close_agent', {'names': ['shop.busy', 'shop.gone']}),
                       ('close_agent', {'names': ['shop.lead']}))
        answer = json.loads(self.output(client, 'shop.lead', 'close_agent-1'))
        # The running one and the lead, whose turn asks, have a turn now.
        self.assertEqual([c['bot'] for c in answer['closed']], ['shop.fix', 'shop.look'], answer)
        self.assertEqual([(r['bot'], r['error']) for r in answer['refused']],
                         [('shop.other', 'not_permitted')], answer)
        named = json.loads(self.output(client, 'shop.lead', 'close_agent-2'))
        self.assertEqual(named['closed'][0]['stopped_turn'], busy, named)
        self.assertEqual(named['refused'], [{'bot': 'shop.gone', 'error': 'bot_not_found'}])
        self.assertEqual(client.finished(busy)['data']['status'], 'interrupted')
        self.assertNotIn('closed_ms', client.request('inspect', bot='shop.other')['result'])
        # Its own agent, named alone, is closed, and the turn asking runs
        # on to its end: closed after it, until a turn of its starts.
        own = json.loads(self.output(client, 'shop.lead', 'close_agent-3'))['closed'][0]
        self.assertEqual((own['bot'], own['was_open']), ('shop.lead', True), own)
        self.assertNotIn('stopped_turn', own)
        self.assertTrue(client.request('inspect', bot='shop.lead')['result']['closed_ms'])
        again = client.request('submit', bot='shop.lead', request_id='reopen', prompt='hi')['result']['message']
        client.finished(again)
        self.assertNotIn('closed_ms', client.request('inspect', bot='shop.lead')['result'])
        # `*` is a pattern: a person's connection closes every open bot.
        every = client.request('close', bot='*')['result']
        self.assertEqual([c['bot'] for c in every['closed']], ['shop.lead', 'shop.other'], every)

    def test_a_record_names_tools_and_variables_and_leaves_instructions_and_values_out(self):
        declare = [{'name': 'memory', 'description': 'Notes.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny'},
                   {'name': 'ask', 'description': 'Ask.', 'parameters': {'type': 'object'},
                    'answered_by': 'sonny'}]
        client = self.client(TOOLS)
        for bot in ('shop.lead', 'shop.fix', 'web.lead'):
            made = client.request('create', bot=bot, workspace=str(self.path), declare=declare,
                                  settings=grouped(bot, env={'SHOP_TOKEN': 'synthetic-secret', 'MODE': 'x'}),
                                  budget_tokens=90000, instructions='Secret instructions.')
            self.assertIn('result', made, made)
        # One that follows tool sets: the tools they resolve to, by name.
        client.request('declare_set', set='base', tools=declare[:1])
        made = client.request('create', bot='shop.sets', workspace=str(self.path), settings=grouped('shop.sets'),
                              sets=['base', 'later'], declare=declare[1:], select={'remove': ['ask']})
        self.assertIn('result', made, made)
        self.run_calls(client, 'shop.lead', 'go',
                       ('list_agents', {'record': True}),
                       ('list_agents', {'record': True, 'name': '*.lead', 'limit': 1}),
                       ('list_agents', {'record': True, 'usage': True, 'since_ms': 0}),
                       ('list_agents', {'record': True, 'approvals': True}))
        text = self.output(client, 'shop.lead', 'list_agents-1')
        self.assertNotIn('synthetic-secret', text)
        self.assertNotIn('Secret instructions', text)
        own = json.loads(text)
        self.assertEqual([a['name'] for a in own['bots']], ['shop.fix', 'shop.lead', 'shop.sets'])
        fix, lead, follows = own['bots']
        self.assertEqual((follows['sets'], follows['select'], follows['missing_sets'], follows['declared']),
                         (['base', 'later'], {'remove': ['ask']}, ['later'], ['memory']))
        self.assertNotIn('sets', lead)
        # The listing's row, and the record beside it.
        self.assertEqual((lead['status'], lead['model'], lead['workspace']),
                         ('running', 'openai/synthetic-model', str(self.path)))
        self.assertEqual(lead['tools'], TOOLS.split(','))
        self.assertEqual(lead['declared'], ['memory', 'ask'])
        self.assertEqual(lead['settings']['env'], ['MODE', 'SHOP_TOKEN'])
        self.assertEqual(lead['settings']['namespace'], 'shop')
        self.assertEqual((lead['budget_tokens'], lead['budget_counts'], lead['gates']), (90000, 'tokens', []))
        self.assertIn('tokens_used', lead)
        for kept_out in ('instructions', 'compaction_instructions', 'bot_id', 'head', 'declared_digest'):
            self.assertNotIn(kept_out, lead)
        inspected = client.request('inspect', bot='shop.fix')['result']
        self.assertEqual({k: v for k, v in fix['settings'].items() if k != 'env'},
                         {k: v for k, v in inspected['settings'].items() if k != 'env'})
        # Same name pattern and pages as the listing.
        first = json.loads(self.output(client, 'shop.lead', 'list_agents-2'))
        self.assertEqual(([a['name'] for a in first['bots']], first['next_after']), (['shop.lead'], 'shop.lead'))
        # One mode a call.
        for call in ('list_agents-3', 'list_agents-4'):
            self.assertIn('one at a time', self.output(client, 'shop.lead', call))


    def test_an_agent_interrupts_one_of_its_tree_mid_model_call_on_every_route(self):
        # Every provider route, as usage reads them: each target's model call
        # hangs before it answers, and a sibling made by the same lead stops
        # its turn with interrupt_agent, as Codex's interrupt_agent does.
        claude = provider(AnthropicModel)
        claude.more_models = ('anthropic.claude-opus-5-5', 'us.anthropic.claude-opus-5-5-v1:0')
        claude.hold_delay = 5
        self.model.models = ('synthetic-model', 'openai.gpt-oss-120b', 'openai.gpt-6-2-v1:0')
        self.addCleanup(claude.server_close)
        self.addCleanup(claude.shutdown)
        messages = f'http://127.0.0.1:{claude.server_port}/v1'
        routes = {
            'shop.openai': ('openai/synthetic-model', 'wait', self.model),
            'shop.anthropic': ('anthropic/synthetic-claude', 'hold', claude),
            'shop.mantle-claude': ('mantle-claude/anthropic.claude-opus-5-5', 'hold', claude),
            'shop.mantle-gpt': ('mantle-gpt/openai.gpt-oss-120b', 'wait', self.model),
            'shop.runtime-claude': ('runtime-claude/us.anthropic.claude-opus-5-5-v1:0', 'hold', claude),
            'shop.runtime-gpt': ('runtime-gpt/openai.gpt-6-2-v1:0', 'wait', self.model),
        }
        extra = ('--provider', f'anthropic=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'mantle-claude=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'mantle-gpt=responses,{self.url}',
                 '--provider', f'runtime-claude=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'runtime-gpt=responses,{self.url}', *PROTECTING)
        tools = TOOLS + ',interrupt_agent'
        client = Client(self.binary, self.path / 'state.sqlite', self.url, tools, extra=extra,
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'})
        self.addCleanup(client.close)
        made = lambda name, by, **fields: client.request(
            'create', bot=name, workspace=str(self.path), settings=grouped(name),
            **({'created_by': by['name'], 'created_by_id': by['bot_id']} if by else {}), **fields)['result']
        lead = {**made('shop.lead', None), 'name': 'shop.lead'}
        made('shop.a', lead)
        made('shop.idle', lead)
        made('web.lead', None)
        turns = {}
        for n, (bot, (model, prompt, server)) in enumerate(routes.items()):
            made(bot, lead, model=model, tools=['echo', 'shell'])
            turns[bot] = client.request('submit', bot=bot, request_id=f'r{n}', prompt=prompt)['result']['message']
            server.requests.get(timeout=5)
        called = [('interrupt_agent', {'name': bot}) for bot in routes]
        called += [('interrupt_agent', {'name': name}) for name in ('shop.idle', 'shop.a', 'shop.lead', 'web.lead')]
        self.run_calls(client, 'shop.a', 'go', *called)
        for n, bot in enumerate(routes, 1):
            said = json.loads(self.output(client, 'shop.a', f'interrupt_agent-{n}'))
            self.assertEqual(said, {'name': bot, 'previous_status': 'running', 'turn': turns[bot],
                                    'interrupted': True}, bot)
            self.assertEqual(client.finished(turns[bot])['data']['status'], 'interrupted', bot)
        # An idle one: nothing to stop, and no error.
        idle = json.loads(self.output(client, 'shop.a', f'interrupt_agent-{len(routes) + 1}'))
        self.assertEqual(idle, {'name': 'shop.idle', 'previous_status': 'idle', 'turn': None,
                                'interrupted': False})
        # Never itself, the tree's top, or one of another tree.
        refused = [self.output(client, 'shop.a', f'interrupt_agent-{len(routes) + n}') for n in (2, 3, 4)]
        self.assertIn('cannot interrupt itself', refused[0])
        for output in refused[1:]:
            self.assertIn('not_permitted', output)
        self.assertEqual(client.request('inspect', bot='shop.lead')['result']['status'], 'idle')

    def test_usage_sums_each_routes_tokens_by_bot_and_model_and_nothing_else(self):
        # Every provider route: OpenAI and Anthropic direct, and Bedrock
        # Mantle and Runtime for Claude and GPT, each a wire family the
        # daemon speaks, bound here to local endpoints under Bedrock's
        # model ids, since only Bedrock's own hosts are signed.
        claude = provider(AnthropicModel)
        # Bedrock's ids for Claude, Mantle's and Runtime's.
        claude.more_models = ('anthropic.claude-opus-5-5', 'us.anthropic.claude-opus-5-5-v1:0')
        # And for GPT.
        self.model.models = ('synthetic-model', 'openai.gpt-oss-120b', 'openai.gpt-6-2-v1:0')
        self.addCleanup(claude.server_close)
        self.addCleanup(claude.shutdown)
        messages = f'http://127.0.0.1:{claude.server_port}/v1'
        routes = {
            'shop.openai': 'openai/synthetic-model',
            'shop.anthropic': 'anthropic/synthetic-claude',
            'shop.mantle-claude': 'mantle-claude/anthropic.claude-opus-5-5',
            'shop.mantle-gpt': 'mantle-gpt/openai.gpt-oss-120b',
            'shop.runtime-claude': 'runtime-claude/us.anthropic.claude-opus-5-5-v1:0',
            'shop.runtime-gpt': 'runtime-gpt/openai.gpt-6-2-v1:0',
        }
        extra = ('--provider', f'anthropic=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'mantle-claude=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'mantle-gpt=responses,{self.url}',
                 '--provider', f'runtime-claude=anthropic,{messages},ANTHROPIC_TEST_KEY',
                 '--provider', f'runtime-gpt=responses,{self.url}', *PROTECTING)
        client = Client(self.binary, self.path / 'state.sqlite', self.url, TOOLS, extra=extra,
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'})
        self.addCleanup(client.close)
        started = int(time.time() * 1000) - 1000
        for n, (bot, model) in enumerate(routes.items()):
            made = client.request('create', bot=bot, model=model, workspace=str(self.path),
                                  settings=grouped(bot), tools=['echo', 'shell'])
            self.assertIn('result', made, made)
            turn = client.request('submit', bot=bot, request_id=f'u{n}', prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed', bot)
        client.request('create', bot='shop.lead', workspace=str(self.path), settings=grouped('shop.lead'))
        self.run_calls(client, 'shop.lead', 'go',
                       ('list_agents', {'usage': True, 'since_ms': started}),
                       ('list_agents', {'usage': True, 'since_ms': started, 'name': 'shop.runtime-claude'}),
                       ('list_agents', {'usage': True, 'since_ms': started, 'limit': 2}),
                       ('list_agents', {'usage': True}),
                       ('list_agents', {'usage': True, 'since_ms': started, 'after': 'shop.a'}),
                       ('list_agents', {'since_ms': started}))
        spent = json.loads(self.output(client, 'shop.lead', 'list_agents-1'))
        op = client.request('usage', name='shop.*', since_ms=started, limit=50)['result']
        tokens = ('turns', 'input_tokens', 'cached_input_tokens', 'output_tokens')
        # Each route's turns by the usage op's own sums, tokens alone; the
        # lead's turn, which made the call, ran on after it.
        by_bot = lambda rows: {row['bot']: {k: row[k] for k in tokens} for row in rows if row['bot'] != 'shop.lead'}
        self.assertEqual(by_bot(spent['bots']), by_bot(op['bots']))
        self.assertEqual(set(by_bot(spent['bots'])), set(routes))
        self.assertEqual(spent['turns'], len(routes) + 1)
        listed = {row['model']: row for row in spent['models']}
        for bot, model in routes.items():
            row = listed[model]
            # The lead's turn runs on OpenAI's too.
            self.assertEqual((row['turns'], row['speed']), (1 + (bot == 'shop.openai'), 'standard'), (bot, row))
            self.assertGreater(row['input_tokens'] + row['output_tokens'], 0, (bot, row))
            self.assertIn('cache_write_tokens', row)
        for row in [spent, *spent['bots'], *spent['models']]:
            for timing in ('time', 'model_ms', 'first_token_ms', 'daemon_ms', 'bot_id', 'origins', 'series'):
                self.assertNotIn(timing, row)
        # A whole name is that bot's own, by its model.
        one = json.loads(self.output(client, 'shop.lead', 'list_agents-2'))
        self.assertEqual(([b['bot'] for b in one['bots']], len(one['models']), one['turns']),
                         (['shop.runtime-claude'], 1, 1))
        # limit lists those that spent most, the rest summed.
        top = json.loads(self.output(client, 'shop.lead', 'list_agents-3'))
        self.assertEqual((len(top['bots']), top['other_bots']['bots']), (2, len(op['bots']) - 2))
        for refused in ('list_agents-4', 'list_agents-5', 'list_agents-6'):
            self.assertIn('usage takes a since_ms', self.output(client, 'shop.lead', refused))
