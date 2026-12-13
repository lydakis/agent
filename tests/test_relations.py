"""Relations: what one entry of a bot's history says about another, read
with the entry it is about by the bots whose histories hold it."""
import json
import os
import sqlite3
import subprocess
import sys
import unittest
from contextlib import closing
from pathlib import Path

from tests.test_answered import EXEC, START
from tests import test_runtime
from tests.test_runtime import ModelFixture


def entries(client, bot):
    """Every entry of `bot`'s history, oldest first."""
    nodes = client.request('history_nodes', bot=bot, limit=400)['result']['nodes']
    read = client.request('history_items', bot=bot, nodes=[n['node'] for n in nodes])
    return sorted(read['result']['items'], key=lambda e: e['node'])


def call_entry(client, bot, call_id):
    """The entry holding the model's call `call_id`."""
    return next(e for e in entries(client, bot)
                if e['item'].get('type') == 'function_call' and e['item'].get('call_id') == call_id)


def said(entry):
    """What an entry's relations say, oldest first."""
    return [(r['kind'], r.get('call_id'), r.get('body')) for r in entry.get('relations', [])]


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class RelationTests(ModelFixture):
    def asked(self, client=None):
        """Lead calls its declared tool, and its client answers with a
        relation on the call; the turn, and the call's entry."""
        client = client or self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[START])
        self.model.call_script = [('start_task', {'name': 'fix'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        answered = client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='asked',
                                  relates_to={'kind': 'opened', 'body': {'question': 'which?'}})
        self.assertIn('result', answered, answered)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return client, turn, call_entry(client, 'Lead', 'script-0')

    def answer(self, client, call, request_id, bot='Lead', **sent):
        turn = client.request('submit', bot=bot, request_id=request_id, prompt='the first', delivery='queue',
                              relates_to={'kind': 'answer', 'target': {'node': call['node'], 'call_id': 'script-0'},
                                          'body': {'option': 1}}, **sent)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return turn

    def test_a_result_and_a_message_relate_to_the_call_they_answer(self):
        client, turn, call = self.asked()
        # The result's relation is about its own call, at the call's node,
        # written by the bot's turn.
        [opened] = call['relations']
        self.assertEqual({k: opened[k] for k in ('kind', 'node', 'call_id', 'at', 'body', 'by')},
                         {'kind': 'opened', 'node': call['node'], 'call_id': 'script-0', 'at': call['node'],
                          'body': {'question': 'which?'}, 'by': {'from': {'bot': 'Lead', 'turn': turn}}})
        answered = self.answer(client, call, 'a1', person='George')
        call = call_entry(client, 'Lead', 'script-0')
        self.assertEqual(said(call), [('opened', 'script-0', {'question': 'which?'}),
                                      ('answer', 'script-0', {'option': 1})])
        answer = call['relations'][1]
        # At the node the message became, by who sent it.
        prompt = next(e for e in entries(client, 'Lead') if e.get('message') == answered)
        self.assertEqual((answer['at'], answer['by']), (prompt['node'], {'person': 'George'}))
        # Each said so on the bot's stream as it happened.
        related = [m for m in client.saved if m.get('event') == 'related']
        self.assertEqual([(m['data']['kind'], m.get('turn')) for m in related],
                         [('opened', turn), ('answer', answered)])
        self.assertEqual(related[1]['data'], answer)
        # Listed newest first, by kind.
        listed = client.request('relations', bot='Lead', kinds=['answer', 'opened'])['result']
        self.assertEqual([r['kind'] for r in listed['relations']], ['answer', 'opened'])
        self.assertIsNone(listed['next_before'])
        page = client.request('relations', bot='Lead', kinds=['answer', 'opened'], limit=1)['result']
        self.assertEqual(([r['kind'] for r in page['relations']], page['next_before']), (['answer'], answer['id']))
        rest = client.request('relations', bot='Lead', kinds=['answer', 'opened'], before=answer['id'])['result']
        self.assertEqual([r['kind'] for r in rest['relations']], ['opened'])
        # A retry of the same message relates nothing twice; another
        # relation under its request is refused.
        again = client.request('submit', bot='Lead', request_id='a1', prompt='the first', delivery='queue',
                               person='George', relates_to={'kind': 'answer', 'body': {'option': 1},
                                                            'target': {'node': call['node'], 'call_id': 'script-0'}})
        self.assertEqual(again['result']['message'], answered, again)
        other = client.request('submit', bot='Lead', request_id='a1', prompt='the first', delivery='queue',
                               person='George', relates_to={'kind': 'answer', 'body': {'option': 2},
                                                            'target': {'node': call['node'], 'call_id': 'script-0'}})
        self.assertEqual((other['error'], other['field']), ('idempotency_conflict', 'relates_to'))

    def test_a_fork_sees_what_was_related_before_it_and_its_source_nothing_after(self):
        client, turn, call = self.asked()
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        self.assertEqual(said(call_entry(client, 'Copy', 'script-0')), [('opened', 'script-0', {'question': 'which?'})])
        # Each answers its own copy of the call; neither sees the other's.
        self.answer(client, call, 'a1')
        self.answer(client, call, 'c1', bot='Copy')
        for bot in ('Lead', 'Copy'):
            self.assertEqual([k for k, _, _ in said(call_entry(client, bot, 'script-0'))], ['opened', 'answer'])
            listed = client.request('relations', bot=bot, kinds=['answer'])['result']['relations']
            self.assertEqual(len(listed), 1, (bot, listed))
        [lead] = client.request('relations', bot='Lead', kinds=['answer'])['result']['relations']
        [copy] = client.request('relations', bot='Copy', kinds=['answer'])['result']['relations']
        self.assertNotEqual(lead['at'], copy['at'])
        # What the source relates after, even at an entry both hold, the
        # fork does not see.
        late = client.request('relate', bot='Lead', at=call['node'], request_id='late', kind='note',
                              target={'node': call['node']})
        self.assertIn('result', late, late)
        self.assertEqual(len(client.request('relations', bot='Lead', kinds=['note'])['result']['relations']), 1)
        self.assertEqual(client.request('relations', bot='Copy', kinds=['note'])['result']['relations'], [])
        self.assertNotIn('note', [k for k, _, _ in said(call_entry(client, 'Copy', 'script-0'))])
        # A fork of the fork reads what each of its sources related before.
        self.assertIn('result', client.request('fork', source='Copy', bot='Third', workspace=str(self.path)))
        self.assertEqual(client.request('relations', bot='Third', kinds=['answer', 'opened'])['result']['relations'],
                         client.request('relations', bot='Copy', kinds=['answer', 'opened'])['result']['relations'])
        # Deleting them frees every relation and what each fork read.
        for bot in ('Third', 'Copy', 'Lead'):
            self.assertIn('result', client.request('delete', bot=bot))
        with closing(sqlite3.connect(self.path / 'state.sqlite')) as db:
            self.assertEqual([db.execute(f'SELECT COUNT(*) FROM {table}').fetchone()[0]
                              for table in ('relations', 'forks')], [0, 0])

    def test_a_pattern_lists_what_each_named_bot_reads_with_its_bot(self):
        client, turn, call = self.asked()
        self.answer(client, call, 'a1')
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        self.answer(client, call, 'c1', bot='Copy')
        kinds = ['answer', 'opened']
        one = {bot: client.request('relations', bot=bot, kinds=kinds)['result']['relations']
               for bot in ('Lead', 'Copy')}
        everyone = client.request('relations', bot='*', kinds=kinds)['result']
        self.assertIsNone(everyone['next_before'])
        # Newest first, each with the bot whose history holds it: what Copy
        # reads of Lead's comes once for each.
        self.assertEqual([(r['bot'], r['kind']) for r in everyone['relations']],
                         [('Copy', 'answer'), ('Lead', 'answer'), ('Copy', 'answer'),
                          ('Lead', 'opened'), ('Copy', 'opened')])
        for bot, listed in one.items():
            self.assertEqual([{k: v for k, v in r.items() if k != 'bot'}
                              for r in everyone['relations'] if r['bot'] == bot], listed)
        # A page at a time looks at `limit` relations, every bot reading
        # one with it.
        paged, before = [], None
        while True:
            page = client.request('relations', bot='*', kinds=kinds, limit=1,
                                  **({'before': before} if before else {}))['result']
            paged.append([r['bot'] for r in page['relations']])
            before = page['next_before']
            if before is None:
                break
        self.assertEqual(paged, [['Copy'], ['Lead', 'Copy'], ['Lead', 'Copy']])
        # Only the bots it names.
        copy = client.request('relations', bot='C*', kinds=kinds)['result']['relations']
        self.assertEqual([{k: v for k, v in r.items() if k != 'bot'} for r in copy], one['Copy'])
        self.assertEqual(client.request('relations', bot='Nobody*', kinds=kinds)['result'],
                         {'relations': [], 'next_before': None})
        # An entry is one bot's.
        refused = client.request('relations', bot='*', kinds=kinds, nodes=[call['node']])
        self.assertEqual(refused['error'], 'invalid_relation_page', refused)
        # A pattern's page may look at more than one bot's.
        for bot, limit, ok in (('*', 1024, True), ('*', 1025, False), ('Lead', 257, False)):
            page = client.request('relations', bot=bot, kinds=kinds, limit=limit)
            self.assertEqual('result' in page, ok, page)

    def test_a_fork_never_sees_what_its_source_relates_after_it_though_others_are_deleted(self):
        client, turn, call = self.asked()
        # Another bot's relation is the newest there is when Lead forks.
        client.request('create', bot='Other', workspace=str(self.path))
        other = client.request('submit', bot='Other', request_id='o', prompt='hello')['result']['message']
        self.assertEqual(client.finished(other)['data']['status'], 'completed')
        node = entries(client, 'Other')[0]['node']
        client.request('relate', bot='Other', at=node, request_id='o1', kind='note', target={'node': node})
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        # Gone, its relation's number is never given again: what Lead
        # relates next stays out of the fork.
        self.assertIn('result', client.request('delete', bot='Other'))
        late = client.request('relate', bot='Lead', at=call['node'], request_id='late', kind='note',
                              target={'node': call['node']})
        self.assertIn('result', late, late)
        self.assertEqual(client.request('relations', bot='Copy', kinds=['note'])['result']['relations'], [])

    def test_a_page_of_one_kind_says_when_there_are_more(self):
        client, turn, call = self.asked()
        for n in range(3):
            client.request('relate', bot='Lead', at=call['node'], request_id=f'n{n}', kind='note',
                           target={'node': call['node']}, body={'n': n})
        page = client.request('relations', bot='Lead', kinds=['note'], limit=2)['result']
        self.assertEqual([r['body']['n'] for r in page['relations']], [2, 1])
        self.assertIsNotNone(page['next_before'])
        rest = client.request('relations', bot='Lead', kinds=['note'], limit=2,
                              before=page['next_before'])['result']
        self.assertEqual(([r['body']['n'] for r in rest['relations']], rest['next_before']), ([0], None))

    def test_an_entry_past_what_it_carries_is_listed_whole_by_its_node(self):
        client, turn, call = self.asked()
        prompt = entries(client, 'Lead')[0]
        client.request('relate', bot='Lead', at=call['node'], request_id='p', kind='note',
                       target={'node': prompt['node']})
        for n in range(70):
            client.request('relate', bot='Lead', at=call['node'], request_id=f'n{n}', kind='note',
                           target={'node': call['node']}, body={'n': n})
        call = call_entry(client, 'Lead', 'script-0')
        self.assertEqual((len(call['relations']), call.get('relations_more')), (64, True))
        # Its own, newest first, a page at a time, and no other entry's.
        page = client.request('relations', bot='Lead', kinds=['note', 'opened'], nodes=[call['node']],
                              limit=40)['result']
        rest = client.request('relations', bot='Lead', kinds=['note', 'opened'], nodes=[call['node']],
                              before=page['next_before'], limit=40)['result']
        listed = page['relations'] + rest['relations']
        self.assertIsNone(rest['next_before'])
        self.assertEqual([r.get('body', {}).get('n') for r in listed], [*range(69, -1, -1), None])
        self.assertEqual({r['node'] for r in listed}, {call['node']})
        self.assertEqual(listed[::-1][:64], call['relations'])

    def test_target_pages_ignore_newer_reactions_on_other_replies(self):
        client, _, call = self.asked()
        node = call['node']
        other = next(e['node'] for e in entries(client, 'Lead') if e['node'] != node)
        for target, count in ((node, 65), (other, 80)):
            for n in range(count):
                write = client.request('relate', bot='Lead', at=target, kind='reaction',
                                       target={'node': target}, request_id=f'r-{target}-{n}',
                                       body={'key': str(n)})
                self.assertIn('result', write)
        item = client.request('history_items', bot='Lead', nodes=[node])['result']['items'][0]
        self.assertTrue(item['relations_more'])
        query = dict(bot='Lead', kinds=['reaction'], nodes=[node], limit=64)
        page = client.request('relations', **query)['result']
        rest = client.request('relations', before=page['next_before'], **query)['result']
        self.assertEqual([len(page['relations']), len(rest['relations'])], [64, 1])
        self.assertIsNone(rest['next_before'])
        self.assertEqual([(r['node'], r['body']['key']) for r in page['relations'] + rest['relations']],
                         [(node, str(n)) for n in reversed(range(65))])
        # Several entries' at once, newest first, each named by its entry.
        both = dict(bot='Lead', kinds=['reaction'], nodes=[node, other], limit=256)
        listed = client.request('relations', **both)['result']
        self.assertIsNone(listed['next_before'])
        self.assertEqual([(r['node'], r['body']['key']) for r in listed['relations']],
                         [(other, str(n)) for n in reversed(range(80))] + [(node, str(n)) for n in reversed(range(65))])
        for nodes in ([], list(range(1, 402))):
            refused = client.request('relations', bot='Lead', kinds=['reaction'], nodes=nodes)
            self.assertEqual(refused['error'], 'invalid_relation_page', refused)

    def test_an_entry_asked_for_twice_gets_each_relation_once_and_pages_stop_at_half_a_response(self):
        client, _, call = self.asked()
        node = call['node']
        # Each body near the most a relation may say: together more than
        # half a response.
        count = 250
        for n in range(count):
            write = client.request('relate', bot='Lead', at=node, kind='reaction', target={'node': node},
                                   request_id=f'big-{n}', body={'key': str(n), 'pad': '"' * 1000})
            self.assertIn('result', write, write)
        query = dict(bot='Lead', kinds=['reaction'], nodes=[node, node, node], limit=256)
        listed, before = [], None
        while True:
            page = client.request('relations', before=before, **query) if before else \
                client.request('relations', **query)
            self.assertIn('result', page, page)
            self.assertLess(len(json.dumps(page)), 1024 * 1024)
            listed.append(page['result']['relations'])
            before = page['result']['next_before']
            if before is None:
                break
        self.assertGreater(len(listed), 1)
        self.assertEqual([(r['node'], r['body']['key']) for page in listed for r in page],
                         [(node, str(n)) for n in reversed(range(count))])

    def test_a_message_no_turn_took_in_relates_nothing(self):
        client, turn, call = self.asked()
        # Attached to a call the idle bot has not made: not read, so not
        # related, and gone with the message.
        attached = client.request('submit', bot='Lead', request_id='r1', prompt='+1', delivery='attach',
                                  relates_to={'kind': 'reaction', 'target': {'node': call['node']},
                                              'body': {'key': '+1'}})
        self.assertIn('result', attached, attached)
        self.assertEqual(client.request('relations', bot='Lead', kinds=['reaction'])['result']['relations'], [])
        self.assertEqual(said(call_entry(client, 'Lead', 'script-0')), [('opened', 'script-0', {'question': 'which?'})])
        # Taken in with the next turn's first call, it relates then.
        self.answer(client, call, 'a1')
        self.assertEqual([r['kind'] for r in
                          client.request('relations', bot='Lead', kinds=['reaction'])['result']['relations']],
                         ['reaction'])

    def test_a_message_in_line_says_what_it_will_relate_once_taken(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[START])
        self.model.call_script = [('start_task', {'name': 'fix'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        call = call_entry(client, 'Lead', 'script-0')
        relation = {'kind': 'answer', 'target': {'node': call['node'], 'call_id': 'script-0'},
                    'body': {'words': 'Ship it'}}

        def send(request_id):
            sent = client.request('submit', bot='Lead', request_id=request_id, prompt='Ship it',
                                  delivery='queue', person='George', relates_to=relation)['result']
            return sent['message']

        def waiting():
            page = client.request('messages', bot='Lead', waiting=True)['result']['messages']
            return [(m['message'], m.get('relates_to')) for m in page]

        # In line behind the running turn: its event and its row say what
        # it will relate, though it relates nothing yet.
        first = send('a1')
        queued = client.receive(lambda m: m.get('event') == 'queued' and m.get('message') == first)
        self.assertEqual(queued['data']['relates_to'], relation)
        self.assertEqual(waiting(), [(first, relation)])
        self.assertEqual(client.request('relations', bot='Lead', kinds=['answer'])['result']['relations'], [])
        # Taken back, it leaves the line; one sent again waits in its place.
        client.request('interrupt', bot='Lead', turn=first)
        client.receive(lambda m: m.get('event') == 'message_ended' and m.get('message') == first)
        second = send('a2')
        self.assertEqual(waiting(), [(second, relation)])
        # Taken in once the turn ends: the turn it opens says so, and the
        # relation happens then.
        client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='asked')
        accepted = client.receive(lambda m: m.get('event') == 'accepted' and m.get('turn') == second)
        self.assertEqual(accepted['data']['relates_to'], relation)
        self.assertEqual(client.finished(second)['data']['status'], 'completed')
        self.assertEqual(waiting(), [])
        [row] = [m for m in client.request('messages', bot='Lead')['result']['messages'] if m['message'] == second]
        self.assertEqual(row['relates_to'], relation)
        self.assertEqual(said(call_entry(client, 'Lead', 'script-0')), [('answer', 'script-0', {'words': 'Ship it'})])
        # A message sent with none says none.
        plain = client.request('submit', bot='Lead', request_id='p', prompt='hi')['result']['message']
        self.assertNotIn('relates_to', client.finished(plain)['data'])
        [row] = [m for m in client.request('messages', bot='Lead')['result']['messages'] if m['message'] == plain]
        self.assertNotIn('relates_to', row)

    def test_what_a_relation_may_say_and_be_about(self):
        client, turn, call = self.asked()
        bad = [({'kind': ''}, 'invalid_relation'),
               ({'kind': 'a b'}, 'invalid_relation'),
               ({'kind': 'answer', 'body': 'x' * 3000, 'target': {'node': call['node']}}, 'invalid_relation'),
               ({'kind': 'answer', 'target': {'node': call['node'], 'call_id': ''}}, 'invalid_relation'),
               ({'kind': 'answer'}, 'invalid_relation'),
               ({'kind': 'answer', 'target': {'node': 999_999}}, 'item_not_in_bot_history'),
               ({'kind': 'answer', 'target': {'node': call['node']}, 'nope': 1}, 'invalid_request')]
        for relation, code in bad:
            refused = client.request('submit', bot='Lead', request_id='bad', prompt='x', delivery='queue',
                                     relates_to=relation)
            self.assertEqual(refused.get('error'), code, (relation, refused))
        # A refusal relates nothing.
        self.model.call_script = [('start_task', {'name': 'fix'}), ('start_task', {'name': 'again'})]
        turn = client.request('submit', bot='Lead', request_id='t2', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        refused = client.request('tool_result', bot='Lead', turn=turn, call_id='script-1',
                                 error={'code': 'no'}, relates_to={'kind': 'opened'})
        self.assertEqual(refused['error'], 'invalid_relation')

    def test_relate_annotates_after_the_fact_once(self):
        client, turn, call = self.asked()
        prompt = next(e for e in entries(client, 'Lead') if e.get('message') == turn)
        related = client.request('relate', bot='Lead', at=prompt['node'], request_id='backfill-1', kind='answer',
                                 target={'node': call['node'], 'call_id': 'script-0'}, body={'option': 3})
        relation = related['result']['relation']
        # Written by the daemon's own person, who is named by no one.
        self.assertEqual(relation['at'], prompt['node'])
        self.assertNotIn('by', relation)
        again = client.request('relate', bot='Lead', at=prompt['node'], request_id='backfill-1', kind='answer',
                               target={'node': call['node'], 'call_id': 'script-0'}, body={'option': 3})
        self.assertEqual(again['result']['relation'], relation)
        other = client.request('relate', bot='Lead', at=prompt['node'], request_id='backfill-1', kind='answer',
                               target={'node': call['node'], 'call_id': 'script-0'}, body={'option': 4})
        self.assertEqual(other['error'], 'idempotency_conflict')
        outside = client.request('relate', bot='Lead', at=999_999, request_id='backfill-2', kind='answer',
                                 target={'node': call['node']})
        self.assertEqual(outside['error'], 'item_not_in_bot_history')
        # On the model's own item, it is the turn's that wrote it.
        mine = client.request('relate', bot='Lead', at=call['node'], request_id='backfill-3', kind='closed',
                              target={'node': call['node'], 'call_id': 'script-0'})['result']['relation']
        self.assertEqual(mine['by'], {'from': {'bot': 'Lead', 'turn': turn}})
        self.assertEqual([k for k, _, _ in said(call_entry(client, 'Lead', 'script-0'))], ['opened', 'answer', 'closed'])
        # A fork's relation on an entry it inherited names its source's turn.
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        theirs = client.request('relate', bot='Copy', at=call['node'], request_id='backfill-4', kind='note',
                                target={'node': call['node']})['result']['relation']
        self.assertEqual(theirs['by'], {'from': {'bot': 'Lead', 'turn': turn}})

    def test_a_script_s_step_relates_to_itself_before_and_after_its_call_ends(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC])
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        step = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='1',
                              name='ask', arguments={'question': 'which?'})
        self.assertEqual(step['result']['decision'], 'allow', step)
        ended = client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step='1', output='asked',
                               relates_to={'kind': 'opened'})
        self.assertIn('result', ended, ended)
        # Told again, the first telling holds and relates nothing more.
        again = client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step='1', output='asked',
                               relates_to={'kind': 'opened'})
        self.assertIn('result', again, again)
        # A step that failed relates nothing, though told again as taken.
        step = client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step='2',
                              name='ask', arguments={'question': 'and?'})
        self.assertEqual(step['result']['decision'], 'allow', step)
        client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step='2', failed=True)
        client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step='2', output='asked',
                       relates_to={'kind': 'opened'})
        running = client.request('step_calls', bot='Lead', turn=turn, call_id='script-0')['result']['steps']
        self.assertEqual([(s['call_id'], [r['kind'] for r in s.get('relations', [])]) for s in running],
                         [('script-0/1', ['opened']), ('script-0/2', [])])
        self.assertEqual(len(client.request('relations', bot='Lead', kinds=['opened'])['result']['relations']), 1)
        self.assertEqual(running[0]['relations'][0]['call_id'], 'script-0/1')
        client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        [answer] = [e for e in entries(client, 'Lead') if e.get('stepped') == ['script-0']]
        kept = client.request('step_calls', bot='Lead', node=answer['node'], call_id='script-0')['result']['steps']
        self.assertEqual([[r['kind'] for r in s.get('relations', [])] for s in kept], [['opened'], []])
        # A later turn's call of the same ID relates its own steps; each
        # turn's read by turn finds its own.
        self.model.script_ids_per_turn = True
        later = client.request('submit', bot='Lead', request_id='t2', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == later)
        client.request('approve_step', bot='Lead', turn=later, call_id='script-0', step='1',
                       name='ask', arguments={'question': 'later?'})
        client.request('step_result', bot='Lead', turn=later, call_id='script-0', step='1', output='asked',
                       relates_to={'kind': 'later'})
        client.request('tool_result', bot='Lead', turn=later, call_id='script-0', output='done')
        self.assertEqual(client.finished(later)['data']['status'], 'completed')
        for of, kind in ((turn, 'opened'), (later, 'later')):
            steps = client.request('step_calls', bot='Lead', turn=of, call_id='script-0')['result']['steps']
            self.assertEqual([r['kind'] for r in steps[0]['relations']], [kind], (of, steps))


    def test_a_page_of_steps_holds_what_relates_to_them_within_its_bytes(self):
        client = self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC])
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        for step in range(1, 10):
            client.request('approve_step', bot='Lead', turn=turn, call_id='script-0', step=str(step),
                           name='ask', arguments={'question': str(step)})
            client.request('step_result', bot='Lead', turn=turn, call_id='script-0', step=str(step), output='ok')
        client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        call = call_entry(client, 'Lead', 'script-0')
        # Each step as full of notes as a step's bundle holds.
        for step in range(1, 10):
            for n in range(64):
                noted = client.request('relate', bot='Lead', at=call['node'], request_id=f'{step}.{n}', kind='note',
                                       target={'node': call['node'], 'call_id': f'script-0/{step}'},
                                       body={'words': 'x' * 2000})
                self.assertIn('result', noted, noted)
        read, after = [], None
        while True:
            asked = {'after': after} if after else {}
            page = client.request('step_calls', bot='Lead', turn=turn, call_id='script-0', **asked)
            self.assertIn('result', page, str(page)[:300])
            read += page['result']['steps']
            after = page['result']['next_after']
            if after is None:
                break
        self.assertEqual([(s['call_id'], len(s['relations'])) for s in read],
                         [(f'script-0/{step}', 64) for step in range(1, 10)])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class FlagTests(ModelFixture):
    """Flags: a relation raises or lowers one on its entry, and the daemon
    keeps what each bot has raised now."""

    def asked(self, client=None):
        client = client or self.client('echo')
        client.request('create', bot='Lead', workspace=str(self.path), declare=[START])
        self.model.call_script = [('start_task', {'name': 'fix'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        answered = client.request('tool_result', bot='Lead', turn=turn, call_id='script-0', output='asked',
                                  relates_to={'kind': 'opened', 'raise': 'open'})
        self.assertIn('result', answered, answered)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        return client, turn, call_entry(client, 'Lead', 'script-0')

    def settle(self, client, call, request_id, bot='Lead'):
        turn = client.request('submit', bot=bot, request_id=request_id, prompt='the first', delivery='queue',
                              relates_to={'kind': 'answer', 'lower': 'open',
                                          'target': {'node': call['node'], 'call_id': 'script-0'}})
        self.assertEqual(client.finished(turn['result']['message'])['data']['status'], 'completed')

    def flagged(self, client, bot='*', flag='open', **page):
        listed = client.request('flagged', bot=bot, flag=flag, **page)['result']
        return [(f['bot'], f['node'], f.get('call_id')) for f in listed['flagged']], listed

    def test_a_flag_raised_is_listed_until_a_relation_lowers_it(self):
        client, turn, call = self.asked()
        [opened] = call['relations']
        self.assertEqual(opened['raise'], 'open')
        flagged, listed = self.flagged(client)
        self.assertEqual(flagged, [('Lead', call['node'], 'script-0')])
        self.assertEqual(listed['flagged'][0]['relation'], opened)
        self.assertIsNone(listed['next_after'])
        self.assertEqual(self.flagged(client, bot='Lead')[0], flagged)
        self.assertEqual(self.flagged(client, bot='Other')[0], [])
        self.assertEqual(self.flagged(client, flag='other')[0], [])
        # Lowered once the answer is taken in: it says so on the stream.
        self.settle(client, call, 'a1')
        self.assertEqual(self.flagged(client)[0], [])
        related = [m['data'] for m in client.saved if m.get('event') == 'related']
        self.assertEqual([(r['kind'], r.get('raise'), r.get('lower')) for r in related],
                         [('opened', 'open', None), ('answer', None, 'open')])
        # Raised again after the fact.
        raised = client.request('relate', bot='Lead', at=call['node'], request_id='r', kind='opened',
                                target={'node': call['node'], 'call_id': 'script-0'}, **{'raise': 'open'})
        self.assertIn('result', raised, raised)
        self.assertEqual(self.flagged(client)[0], [('Lead', call['node'], 'script-0')])

    def test_a_relation_raises_or_lowers_a_named_flag(self):
        client, turn, call = self.asked()
        target = {'node': call['node'], 'call_id': 'script-0'}
        for n, (flags, error) in enumerate([({'raise': 'a', 'lower': 'a'}, 'invalid_relation'),
                                            ({'raise': ''}, 'invalid_relation'),
                                            ({'raise': 'a b'}, 'invalid_relation'),
                                            ({'lower': 'open'}, None)]):
            put = client.request('relate', bot='Lead', at=call['node'], request_id=f'f{n}', kind='closed',
                                 target=target, **flags)
            self.assertEqual(put.get('error'), error, (flags, put))
        self.assertEqual(self.flagged(client)[0], [])
        # The same request again changes nothing; another flag under it is refused.
        again = client.request('relate', bot='Lead', at=call['node'], request_id='f3', kind='closed',
                               target=target, lower='open')
        self.assertIn('result', again, again)
        other = client.request('relate', bot='Lead', at=call['node'], request_id='f3', kind='closed',
                               target=target, lower='other')
        self.assertEqual(other.get('error'), 'idempotency_conflict', other)
        for bot, limit, ok in (('*', 1024, True), ('*', 1025, False), ('Lead', 0, False)):
            page = client.request('flagged', bot=bot, flag='open', limit=limit)
            self.assertEqual('result' in page, ok, page)

    def test_a_fork_holds_the_flags_its_history_raised_and_lowers_its_own(self):
        client, turn, call = self.asked()
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        self.assertEqual(self.flagged(client)[0], [('Lead', call['node'], 'script-0'),
                                                   ('Copy', call['node'], 'script-0')])
        # Each lowers its own.
        self.settle(client, call, 'c1', bot='Copy')
        self.assertEqual(self.flagged(client)[0], [('Lead', call['node'], 'script-0')])
        # A fork further back than its source's head holds what was raised
        # there, though the source lowered it since.
        self.settle(client, call, 'a1')
        self.assertEqual(self.flagged(client)[0], [])
        result = next(e for e in entries(client, 'Lead') if e['item'].get('type') == 'function_call_output'
                      and e['item'].get('call_id') == 'script-0')
        self.assertIn('result', client.request('fork', source='Lead', bot='Back', workspace=str(self.path),
                                               checkpoint=result['node']))
        self.assertEqual(self.flagged(client)[0], [('Back', call['node'], 'script-0')])
        # A page at a time, in the order they were raised.
        self.assertIn('result', client.request('fork', source='Back', bot='Back2', workspace=str(self.path)))
        flagged, listed = self.flagged(client, limit=1)
        self.assertEqual(flagged, [('Back', call['node'], 'script-0')])
        rest, listed = self.flagged(client, after=listed['next_after'])
        self.assertEqual((rest, listed['next_after']), ([('Back2', call['node'], 'script-0')], None))
        # Deleting them leaves none.
        for bot in ('Back2', 'Back', 'Copy', 'Lead'):
            self.assertIn('result', client.request('delete', bot=bot))
        with closing(sqlite3.connect(self.path / 'state.sqlite')) as db:
            self.assertEqual(db.execute('SELECT COUNT(*) FROM flags').fetchone()[0], 0)


    def test_going_back_keeps_which_flag_each_relation_raised_and_forward_raises_them_again(self):
        client, turn, call = self.asked()
        self.assertIn('result', client.request('fork', source='Lead', bot='Copy', workspace=str(self.path)))
        self.settle(client, call, 'c1', bot='Copy')
        # Lowered by an answer, then raised again at the call: the later
        # stands, though the answer is at a later entry.
        self.settle(client, call, 'a1')
        raised = client.request('relate', bot='Lead', at=call['node'], request_id='r', kind='opened',
                                target={'node': call['node'], 'call_id': 'script-0'}, **{'raise': 'open'})
        self.assertIn('result', raised, raised)
        self.assertEqual(self.flagged(client)[0], [('Lead', call['node'], 'script-0')])
        client.close()
        store = self.path / 'state.sqlite'
        root = Path(__file__).resolve().parent.parent
        down = subprocess.run([sys.executable, root / 'release' / 'store_down.py', store, '125'],
                              capture_output=True, text=True)
        self.assertEqual(down.returncode, 0, down.stderr)
        with closing(sqlite3.connect(store)) as db:
            tables = {row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            columns = {row[1] for row in db.execute('PRAGMA table_info(relations)')}
        self.assertNotIn('flags', tables)
        self.assertNotIn('flag', columns)
        kept = [json.loads(line) for line in Path(f'{store}.flags.jsonl').read_text().splitlines()]
        self.assertEqual([(row['raised'], row['applied']) for row in kept], [(1, 1), (0, 2), (0, 3), (1, 4)])
        again = self.client('echo')
        self.assertEqual(self.flagged(again)[0], [('Lead', call['node'], 'script-0')])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class RelationSwitchTests(unittest.TestCase):
    start = test_runtime.SwitchFamilyTests.start
    run_turn = test_runtime.SwitchFamilyTests.run_turn

    def test_a_relation_follows_its_entry_to_the_other_family_and_back(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        self.run_turn(client, '1', 'hello')
        [reply] = [e for e in entries(client, 'Bob') if e['item'].get('role') == 'assistant']
        turn = client.request('submit', bot='Bob', request_id='r', prompt='+1', delivery='queue',
                              relates_to={'kind': 'reaction', 'target': {'node': reply['node']},
                                          'body': {'key': '+1'}})['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        for request_id, model in (('2', 'anthropic/synthetic-claude'), ('3', 'openai/synthetic-model')):
            client.request('configure', bot='Bob', model=model, effort='low')
            self.run_turn(client, request_id, 'hello again')
            first = [e for e in entries(client, 'Bob') if e['item'].get('role') == 'assistant'][0]
            self.assertIn('reaction', [r['kind'] for r in first.get('relations', [])], (model, first))
            listed = client.request('relations', bot='Bob', kinds=['reaction'])['result']['relations']
            self.assertEqual(len(listed), 1, model)
            # Listed by the entry as this side holds it, too.
            by_node = client.request('relations', bot='Bob', kinds=['reaction'],
                                     nodes=[first['node'], first['node']])
            self.assertEqual(by_node['result']['relations'], listed, model)
            # Each names the entry as this side of the switch holds it.
            [bundled] = [r for r in first['relations'] if r['kind'] == 'reaction']
            self.assertEqual((bundled['node'], listed[0]['node']), (first['node'], first['node']), model)
            # Related at the copy, it reads on the original too once the
            # bot switches back.
            if model.startswith('anthropic'):
                noted = client.request('relate', bot='Bob', at=first['node'], request_id='n', kind='note',
                                       target={'node': first['node']})
                self.assertIn('result', noted, noted)
        last = [e for e in entries(client, 'Bob') if e['item'].get('role') == 'assistant'][0]
        self.assertEqual([r['kind'] for r in last.get('relations', [])], ['reaction', 'note'], last)
        self.assertEqual(len(client.request('relations', bot='Bob', kinds=['note'])['result']['relations']), 1)

    def test_a_fork_keeps_what_its_deleted_source_related_before_a_switch(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        self.run_turn(client, '1', 'hello')
        [reply] = [e for e in entries(client, 'Bob') if e['item'].get('role') == 'assistant']
        noted = client.request('relate', bot='Bob', at=reply['node'], request_id='n', kind='note',
                               target={'node': reply['node']})
        self.assertIn('result', noted, noted)
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')
        self.run_turn(client, '2', 'hello again')
        self.assertIn('result', client.request('fork', source='Bob', bot='Copy', workspace=str(path)))
        # Bob's own history, written before the switch, goes with Bob; the
        # fork holds only the copy of it, which keeps what was related.
        self.assertIn('result', client.request('delete', bot='Bob'))
        first = [e for e in entries(client, 'Copy') if e['item'].get('role') == 'assistant'][0]
        self.assertEqual([r['kind'] for r in first.get('relations', [])], ['note'], first)
        [kept] = client.request('relations', bot='Copy', kinds=['note'])['result']['relations']
        self.assertEqual(kept['at'], first['node'], kept)
