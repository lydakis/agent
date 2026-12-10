"""Tool sets: a client declares its tools once, by name, and each bot follows
sets by name and selects of what they give it, resolved at each read."""
import os
import sqlite3
import unittest

from bench.runtime_client import node_item
from tests import test_answered, test_runtime


def tool(name, description='A tool.', **extra):
    return {'name': name, 'description': description,
            'parameters': {'type': 'object', 'properties': {'text': {'type': 'string'}},
                           'additionalProperties': False}} | extra


def strict(name, field, **extra):
    """A tool whose one argument, `field`, is required."""
    return tool(name, parameters={'type': 'object', 'properties': {field: {'type': 'string'}},
                                  'required': [field], 'additionalProperties': False}, **extra)


MEMORY, NOTE, LEAD = tool('memory'), tool('note'), tool('new_project')
START = strict('start_task', 'name', answered_by='client')


def names(record):
    return [t['name'] for t in record.get('declared', [])]


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class ToolSetTests(test_runtime.ModelFixture):
    started, answer = test_answered.AnsweredToolTests.started, test_answered.AnsweredToolTests.answer

    def make(self, client, bot, **create):
        return client.request('create', bot=bot, workspace=str(self.path), **create)

    def run_turn(self, client, bot, prompt='hi', key='1'):
        turn = client.request('submit', bot=bot, request_id=key, prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        last = None
        while not self.model.requests.empty():
            last = self.model.requests.get()
        return last

    def test_a_set_is_declared_once_and_listed_and_the_same_tools_again_change_nothing(self):
        client = self.client('echo')
        declared = client.request('declare_set', set='base', tools=[MEMORY, NOTE])['result']
        self.assertTrue(declared['changed'])
        self.assertRegex(declared['digest'], '^[0-9a-f]{64}$')
        again = client.request('declare_set', set='base', tools=[MEMORY, NOTE])['result']
        self.assertEqual((again['changed'], again['digest']), (False, declared['digest']))
        by_digest = client.request('declare_set', set='base', tools=declared['digest'])['result']
        self.assertFalse(by_digest['changed'])
        client.request('declare_set', set='lead.only', tools=[LEAD], inherit=False)
        self.assertEqual(client.request('sets')['result']['sets'], [
            {'set': 'base', 'digest': declared['digest'], 'tools': ['memory', 'note'], 'inherit': True},
            {'set': 'lead.only', 'digest': client.request('sets')['result']['sets'][1]['digest'],
             'tools': ['new_project'], 'inherit': False}])
        # Inherit alone is a change; an empty list removes the set.
        self.assertTrue(client.request('declare_set', set='lead.only', tools=[LEAD])['result']['changed'])
        self.assertTrue(client.request('declare_set', set='lead.only', tools=[])['result']['changed'])
        self.assertEqual([s['set'] for s in client.request('sets')['result']['sets']], ['base'])
        self.assertFalse(client.request('declare_set', set='lead.only', tools=[])['result']['changed'])
        # A set is checked as `declare` checks a list, and named as a set.
        for name, tools, code in (('base', [dict(MEMORY, name='echo')], 'invalid_declare'),
                                  ('base', [MEMORY, MEMORY], 'invalid_declare'),
                                  ('a b', [MEMORY], 'invalid_choice'),
                                  ('base', 'f' * 64, 'tool_list_unknown')):
            self.assertEqual(client.request('declare_set', set=name, tools=tools)['error'], code)

    def test_a_set_s_tools_pass_on_as_the_set_does_not_each_by_a_count(self):
        client = self.client('echo')
        refused = client.request('declare_set', set='base', tools=[tool('memory', inherit=1)])
        self.assertEqual(refused['error'], 'invalid_declare', refused)
        self.assertEqual(client.request('sets')['result']['sets'], [])
        for inherit in (True, None):
            fields = {} if inherit is None else {'inherit': inherit}
            self.assertIn('result', client.request('declare_set', set='base', tools=[tool('memory', **fields)]))

    def test_a_bot_follows_its_sets_and_a_change_reaches_it_with_no_write_to_it(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[MEMORY])
        lead = self.make(client, 'Lead', sets=['base', 'later'], declare=[NOTE])['result']
        self.assertEqual(names(lead), ['memory', 'note'])
        self.assertEqual((lead['sets'], lead['missing_sets']), (['base', 'later'], ['later']))
        own = client.request('inspect', bot='Task')
        self.assertEqual(own['error'], 'bot_not_found')
        self.assertNotEqual(lead['own_digest'], lead['declared_digest'])
        request = self.run_turn(client, 'Lead')
        self.assertEqual([t['name'] for t in request['tools']], ['echo', 'memory', 'note'])
        # A set declared later reaches it at its next turn; the store writes
        # nothing to the bot.
        client.request('declare_set', set='later', tools=[tool('plan'), dict(MEMORY, description='New.')])
        record = client.request('inspect', bot='Lead')['result']
        self.assertEqual(names(record), ['memory', 'plan', 'note'])
        self.assertNotIn('missing_sets', record)
        # The later set's memory replaces the earlier one's, where it stood.
        self.assertEqual(record['declared'][0]['description'], 'New.')
        request = self.run_turn(client, 'Lead', key='2')
        self.assertEqual([t['name'] for t in request['tools']], ['echo', 'memory', 'plan', 'note'])
        # Its own list replaces a set's tool of the same name.
        client.request('configure', bot='Lead', declare=[dict(MEMORY, description='Mine.')])
        record = client.request('inspect', bot='Lead')['result']
        self.assertEqual([(t['name'], t['description']) for t in record['declared']],
                         [('memory', 'Mine.'), ('plan', 'A tool.')])
        listed = {b['name']: b for b in client.request('bots')['result']['bots']}
        self.assertEqual(listed['Lead']['declared_digest'], record['declared_digest'])
        self.assertEqual(listed['Lead']['sets'], ['base', 'later'])

    def test_a_selection_removes_some_or_keeps_exactly_some_of_every_source(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[MEMORY, NOTE])
        self.make(client, 'Lead', sets=['base'], declare=[dict(LEAD, inherit=False), tool('private')])
        removed = self.make(client, 'Without', created_by='Lead',
                            created_by_id=client.request('inspect', bot='Lead')['result']['bot_id'],
                            select={'remove': ['note']})['result']
        self.assertEqual((names(removed), removed['select']), (['memory', 'private'], {'remove': ['note']}))
        # An exact list holds across every source: a private tool its creator
        # passes on is not added.
        exact = self.make(client, 'Exact', created_by='Lead',
                          created_by_id=removed['created_by_id'], select=['memory'])['result']
        self.assertEqual(names(exact), ['memory'])
        # A tool added to the set later reaches the one that removes some,
        # not the one that keeps exactly some.
        client.request('declare_set', set='base', tools=[MEMORY, NOTE, tool('later')])
        self.assertEqual(names(client.request('inspect', bot='Without')['result']), ['memory', 'later', 'private'])
        self.assertEqual(names(client.request('inspect', bot='Exact')['result']), ['memory'])
        # A name that is no tool is kept and selects nothing.
        client.request('configure', bot='Exact', select=['memory', 'unknown'])
        self.assertEqual(names(client.request('inspect', bot='Exact')['result']), ['memory'])
        self.assertEqual(client.request('configure', bot='Exact', select=['a b'])['error'], 'invalid_choice')
        self.assertEqual(client.request('configure', bot='Exact', select={'only': ['x']})['error'], 'invalid_request')

    def test_a_bot_made_by_another_takes_its_sets_but_those_kept_from_its_makes(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[MEMORY])
        client.request('declare_set', set='lead', tools=[LEAD], inherit=False)
        lead = self.make(client, 'Lead', sets=['base', 'lead'], select={'remove': ['note']})['result']
        self.assertEqual(names(lead), ['memory', 'new_project'])
        task = self.make(client, 'Task', created_by='Lead', created_by_id=lead['bot_id'])['result']
        self.assertEqual((task['sets'], task['select'], names(task)), (['base'], {'remove': ['note']}, ['memory']))
        # Given, each field is its own; left out, the maker's.
        given = self.make(client, 'Given', created_by='Lead', created_by_id=lead['bot_id'],
                          sets=['lead'], select=None)['result']
        self.assertEqual((given['sets'], 'select' in given, names(given)), (['lead'], False, ['new_project']))
        # A fork keeps its source's choice and own list.
        fork = client.request('fork', source='Lead', bot='Fork')['result']
        self.assertEqual((fork['sets'], fork['select'], names(fork)),
                         (['base', 'lead'], {'remove': ['note']}, ['memory', 'new_project']))
        # A resend with the same key gets the same bot; with other sets it conflicts.
        first = self.make(client, 'Keyed', sets=['base'], request_id='k')['result']
        self.assertEqual(self.make(client, 'Keyed', sets=['base'], request_id='k')['result']['bot_id'],
                         first['bot_id'])
        self.assertEqual(self.make(client, 'Keyed', sets=['lead'], request_id='k')['error'], 'idempotency_conflict')

    def test_a_gate_on_a_tool_out_of_a_set_for_now_stays_on_an_agent_made_or_forked_meanwhile(self):
        client = self.client()
        self.assertIn('result', client.request('declare_set', set='notes', tools=[tool('memory'), tool('note')]))
        made = self.make(client, 'Lead', sets=['notes'], approve=['note'], approver='manual')
        self.assertIn('result', made, made)
        lead = made['result']['bot_id']
        # Out of the set while the lead makes a helper, then back.
        client.request('declare_set', set='notes', tools=[tool('memory')])
        helper = self.make(client, 'Helper', created_by='Lead', created_by_id=lead)
        self.assertIn('result', helper, helper)
        copy = client.request('fork', source='Lead', bot='Copy')
        self.assertIn('result', copy, copy)
        client.request('declare_set', set='notes', tools=[tool('memory'), tool('note')])
        for bot in ('Helper', 'Copy'):
            gates = client.request('inspect', bot=bot)['result']['gates']
            self.assertEqual([gate['tools'] for gate in gates], [['note']], (bot, gates))
        # A tool its maker has and it was made without leaves its gates.
        narrow = self.make(client, 'Narrow', created_by='Lead', created_by_id=lead, select={'remove': ['note']})
        self.assertEqual(narrow['result'].get('gates') or [], [], narrow)

    def test_a_configure_of_the_choice_is_kept_and_null_clears_it(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[MEMORY])
        self.make(client, 'Lead', declare=[NOTE])
        changed = client.request('configure', bot='Lead', sets=['base'], select={'remove': ['note']})['result']
        self.assertEqual(changed['changed'], ['choice'])
        self.assertEqual(names(client.request('inspect', bot='Lead')['result']), ['memory'])
        self.assertEqual(client.request('configure', bot='Lead', sets=['base'])['result']['changed'], [])
        cleared = client.request('configure', bot='Lead', select=None)['result']
        self.assertEqual(cleared['changed'], ['choice'])
        self.assertEqual(names(client.request('inspect', bot='Lead')['result']), ['memory', 'note'])
        client.request('configure', bot='Lead', sets=None)
        record = client.request('inspect', bot='Lead')['result']
        self.assertEqual((names(record), 'sets' in record, record['own_digest']),
                         (['note'], False, record['declared_digest']))
        # A gate given with a choice is checked against what it will have.
        gated = client.request('configure', bot='Lead', sets=['base'], approve=['memory'], approver='t')
        self.assertEqual(sorted(gated['result']['changed']), ['choice', 'gates'])

    def test_a_digest_declares_a_stored_list_only_warm_or_after_a_restart(self):
        client = self.client('echo')
        base = client.request('declare_set', set='base', tools=[MEMORY])['result']['digest']
        lead = self.make(client, 'Lead', sets=['base'], declare=[NOTE])['result']
        resolved = lead['declared_digest']
        for attempt in range(2):
            self.assertEqual(self.make(client, f'Own{attempt}', declare=lead['own_digest'])['result']['declared'],
                             [NOTE | {'result': 'ok'}])
            self.assertEqual(names(self.make(client, f'Set{attempt}', declare=base)['result']), ['memory'])
            self.assertEqual(self.make(client, f'Resolved{attempt}', declare=resolved)['error'],
                             'tool_list_unknown')
            self.assertEqual(client.request('configure', bot='Lead', declare=resolved)['error'],
                             'tool_list_unknown')
            client.close()
            client = self.client('echo')
        # Sets are stored: a restarted daemon resolves the same.
        self.assertEqual(client.request('inspect', bot='Lead')['result']['declared_digest'], resolved)

    def test_a_turn_keeps_the_tools_it_was_shown_when_a_set_changes_under_it(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[START, strict('note', 'text')])
        # It parks at once on the call its client answers, and resumes from
        # the store.
        self.make(client, 'Lead', sets=['base'], settings={'approval_hold_ms': 0})
        # A plain call: the turn's next request and its next call are as the
        # model was shown before.
        self.model.call_script = [('start_task', {'name': 'fix'}), ('note', {'text': 'hi'})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        changed = [START, strict('note', 'emoji'), tool('wave')]
        client.request('declare_set', set='base', tools=changed)
        self.answer(client, turn, output='started')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        shown = [[t['name'] for t in r['tools']] for r in requests]
        self.assertEqual(shown, [['echo', 'start_task', 'note']] * len(requests))
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed' and e['data']['call_id'] == 'script-1']
        self.assertEqual(node_item(client, 'Lead', done[0]['data']['node'])['result']['output'], 'ok')
        # The next turn has the set as it is now.
        request = self.run_turn(client, 'Lead', key='2')
        self.assertEqual([t['name'] for t in request['tools']], ['echo', 'start_task', 'note', 'wave'])

    def test_a_gated_call_is_checked_as_it_was_shown_when_a_set_changes_while_it_waits(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[strict('note', 'text')])
        self.make(client, 'Lead', sets=['base'], approve=['note'], approver='manual',
                  settings={'approval_hold_ms': 0})
        self.model.call_script = [('note', {'text': 'hi'})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        client.request('declare_set', set='base', tools=[strict('note', 'emoji')])
        client.request('answer', bot='Lead', turn=turn, call_id='script-0', request=1, decision='allow', by='t')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        [done] = [e for e in events if e['event'] == 'tool_completed']
        self.assertEqual(node_item(client, 'Lead', done['data']['node'])['result']['output'], 'ok')

    def test_a_waiting_call_is_checked_as_it_was_shown_after_a_restart(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[strict('note', 'text')])
        self.make(client, 'Lead', sets=['base'], approve=['note'], approver='manual',
                  settings={'approval_hold_ms': 0})
        self.model.call_script = [('note', {'text': 'hi'})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        client.request('declare_set', set='base', tools=[strict('note', 'emoji')])
        # The daemon stops while the call waits; the turn it resumes is
        # checked as it was shown.
        client.close()
        client = self.client('echo')
        client.request('answer', bot='Lead', turn=turn, call_id='script-0', request=1, decision='allow', by='t')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        [done] = [e for e in events if e['event'] == 'tool_completed']
        self.assertEqual(node_item(client, 'Lead', done['data']['node'])['result']['output'], 'ok')
        # Once the turn ends, the sets it was kept to go, and the list only
        # they held with them.
        client.close()
        with sqlite3.connect(self.path / 'state.sqlite') as store:
            self.assertEqual(store.execute('SELECT count(*) FROM turn_sets').fetchone(), (0,))
            self.assertEqual(store.execute('SELECT count(*) FROM tool_lists').fetchone(), (1,))

    def test_a_script_step_is_checked_as_its_turn_was_shown_when_a_set_changes(self):
        exec_tool = {'name': 'exec', 'description': 'Run a script.',
                     'parameters': {'type': 'object', 'properties': {'code': {'type': 'string'}},
                                    'required': ['code'], 'additionalProperties': False},
                     'answered_by': 'client', 'steps': True}
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[exec_tool, strict('note', 'text')])
        self.make(client, 'Lead', sets=['base'])
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        self.started(client, turn)
        client.request('declare_set', set='base', tools=[exec_tool, strict('note', 'emoji')])
        step = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                              name='note', arguments={'text': 'hi'})
        self.assertEqual(step['result']['decision'], 'allow', step)
        self.answer(client, turn, output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The next turn's step is checked as the set is now. The script
        # counts the call already in history, so this is its second.
        self.model.call_script = [None, ('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='2', prompt='script')['result']['message']
        self.started(client, turn)
        step = client.request('approve_step', bot='Lead', turn=turn, call_id='script-1', step='1',
                              name='note', arguments={'text': 'hi'})
        self.assertEqual(step['error'], 'invalid_arguments', step)
        self.answer(client, turn, call_id='script-1', output='done')
        client.finished(turn)

    def call_waits(self, client, bot, key, script):
        """Whether the scripted call of a turn on `bot` waits for a
        verdict; it is allowed if it does, and the turn completes."""
        self.model.call_script = script
        turn = client.request('submit', bot=bot, request_id=key, prompt='script')['result']['message']
        seen = client.receive(lambda m: m.get('turn') == turn and m.get('event') in (
            'approval_requested', 'turn_finished'))
        waited = seen['event'] == 'approval_requested'
        if waited:
            [call] = seen['data']['calls']
            client.request('answer', bot=bot, turn=turn, call_id=call['call_id'], request=call['request'],
                           decision='allow', by='t')
            seen = client.finished(turn)
        self.assertEqual(seen['data']['status'], 'completed')
        return waited

    def test_a_gate_that_names_a_set_holds_its_tools_one_added_later_too(self):
        client = self.client('echo')
        client.request('declare_set', set='acts', tools=[tool('note')])
        lead = self.make(client, 'Lead', sets=['acts'], approve_sets=['acts', 'later'],
                         approver='manual')['result']
        self.assertEqual(lead['gates'], [{'tag': 'manual', 'tools': [], 'sets': ['acts', 'later']}])
        self.assertTrue(self.call_waits(client, 'Lead', '1', [('note', {'text': 'hi'})]))
        self.assertFalse(self.call_waits(client, 'Lead', '2', [None, ('echo', {'text': 'hi'})]))
        # A tool that joins the set is held with no write to the bot.
        client.request('declare_set', set='acts', tools=[tool('note'), tool('wave')])
        self.assertEqual(client.request('inspect', bot='Lead')['result']['gates'], lead['gates'])
        self.assertTrue(self.call_waits(client, 'Lead', '3', [None, None, ('wave', {'text': 'hi'})]))
        # A bot it makes keeps the gate and the sets it names.
        task = self.make(client, 'Task', created_by='Lead', created_by_id=lead['bot_id'])['result']
        self.assertEqual(task['gates'], lead['gates'])
        # A set the bot does not follow holds nothing; the gate names it still.
        other = self.make(client, 'Other', declare=[tool('note')], approve_sets=['acts'],
                          approver='manual')['result']
        self.assertEqual(other['gates'], [{'tag': 'manual', 'tools': [], 'sets': ['acts']}])
        self.assertFalse(self.call_waits(client, 'Other', '1', [('note', {'text': 'hi'})]))
        # A gate with tools and sets; `approve_sets: []` alone removes it.
        both = client.request('configure', bot='Other', approve=['echo'], approve_sets=['acts'],
                              approver='manual')['result']
        self.assertEqual(both['changed'], ['gates'])
        self.assertEqual(client.request('inspect', bot='Other')['result']['gates'],
                         [{'tag': 'manual', 'tools': ['echo'], 'sets': ['acts']}])
        self.assertEqual(client.request('configure', bot='Other', approve_sets=[])['result']['changed'], ['gates'])
        self.assertEqual(client.request('inspect', bot='Other')['result'].get('gates', []), [])
        # The last is bounded as given, before its repeats go.
        for fields in ({'approve_sets': ['a b'], 'approver': 'manual'}, {'approve_sets': ['acts']},
                       {'approve_sets': [], 'approver': 'manual'},
                       {'approve_sets': ['acts'] * 20_000, 'approver': 'manual'}):
            self.assertEqual(client.request('configure', bot='Other', **fields)['error'], 'invalid_gate', fields)

    def test_a_sandboxed_bot_is_shown_a_tool_s_sandboxed_description(self):
        client = self.client('echo')
        client.request('declare_set', set='base', tools=[tool('run', 'Runs.', description_sandboxed='Runs boxed.')])
        self.make(client, 'Open', sets=['base'])
        boxed = self.make(client, 'Boxed', sets=['base'], settings={'sandbox': 'read-only'})
        if boxed.get('error') == 'sandbox_unavailable':
            self.skipTest('no sandbox here')
        self.assertIn('result', boxed, boxed)
        for bot, text in (('Open', 'Runs.'), ('Boxed', 'Runs boxed.')):
            request = self.run_turn(client, bot)
            [shown] = [t for t in request['tools'] if t['name'] == 'run']
            self.assertEqual(shown['description'], text, bot)
        # The record shows the definition as declared.
        [run] = client.request('inspect', bot='Boxed')['result']['declared']
        self.assertEqual((run['description'], run['description_sandboxed']), ('Runs.', 'Runs boxed.'))


if __name__ == '__main__':
    unittest.main()
