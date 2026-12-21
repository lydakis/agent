"""Compaction budgets, failures, fork isolation, and request-prefix stability."""
import json
import os
import queue
import sqlite3
import threading
import time
from contextlib import closing
from unittest import skipUnless
from tests.test_runtime import AnthropicModel, ModelFixture, is_summary, lift_instructions, unmarked, UNTOLD
from bench.runtime_client import Client
from bench.targets import clean_env


@skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires release binary')
class AnthropicCompactionTests(ModelFixture):
    handler = AnthropicModel

    def test_a_summary_copies_the_call_before_it_with_its_tools_and_tool_choice(self):
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 8192, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        for n in range(7):
            prompt = ('tool:' if n == 0 else f'{n}:') + 'x' * 500
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        summaries = [r for r in requests if is_summary(r)]
        self.assertTrue(summaries)
        first = summaries[0]
        # The call before it through the span, at a turn's prompt: its
        # system prompt, tools, tool choice, and first messages unchanged,
        # so the cache covers the tools and instructions, and the request
        # to write last. A request of its own would send the tools uncached.
        before = requests[requests.index(first) - 1]
        self.assertEqual(first['system'], before['system'])
        self.assertEqual(first['tools'], before['tools'])
        self.assertNotIn('tool_choice', first)
        self.assertEqual(first['thinking'], before['thinking'])
        copied = first['messages'][:-1]
        self.assertEqual(unmarked(copied), unmarked(before['messages'][:len(copied)]))
        self.assertTrue(first['messages'][-1]['content'][-1]['text'].endswith('Summarize.'))
        blocks = [b for m in first['messages'] for b in m['content']]
        self.assertTrue(any(b['type'] == 'tool_use' for b in blocks))
        self.assertTrue(any(b['type'] == 'tool_result' for b in blocks))
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        self.assertFalse(any(m.get('event') == 'compaction_failed' for m in client.saved))

    def test_a_wide_old_round_is_summarized_at_the_next_boundary(self):
        # As on the Responses route, where a round's calls are one item
        # here: one round of 56 calls, then turns that leave less than the
        # tail target beside it.
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_items': 64})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        # Each prompt is longer than the summary this model writes of it.
        calls = json.dumps([['echo', {'text': f'e{k}'}] for k in range(56)])
        prompts = [f'hello {n}:' + 'x' * 400 for n in range(2)] + [f'calls:{calls}']
        promised = []
        for n, prompt in enumerate(prompts + [f'next {n}:' + 'x' * 400 for n in range(6)]):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=prompt)['result']['message']
            ended = client.finished(turn)
            self.assertEqual(ended['data']['status'], 'completed')
            if ended['data'].get('summary_after'):
                promised.append(turn)
        # Keep submitting at once: the next turn may advance the head in
        # the middle of planning. Only now wait for the promised outcomes.
        for turn in promised:
            client.summarized('Bob', timeout=30, turn=turn)
        terminal = [m['turn'] for m in client.saved
                    if m.get('event') == 'compaction_skipped' or (
                        m.get('event') == 'compacted' and m['data']['request'].get('after_turn'))]
        self.assertCountEqual(terminal, promised)
        self.assertEqual([m['data'] for m in client.saved if m.get('event') == 'compaction_failed'], [])
        compacted = [m['data'] for m in client.saved if m.get('event') == 'compacted']
        self.assertTrue(any(c['covered_turns'][1] >= 3 for c in compacted))

    def test_a_round_larger_than_a_summary_request_goes_as_digests(self):
        from tests.test_turn_compaction import digested_round
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 262144})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        digested_round(self, client, 'Bob')

    def refusing_client(self, **create):
        """A bot whose summaries the classifier declines on its own model."""
        self.model.refuse_summaries = {'synthetic-claude'}
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 8192, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low',
                                               **create))
        return client

    def summaries(self):
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        return [r['model'] for r in requests if is_summary(r)]

    def test_a_refused_summary_goes_to_the_fallback_model(self):
        client = self.refusing_client(fallback='anthropic/synthetic-claude-2')
        for n in range(7):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'{n}:' + 'x' * 500)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The same summary request, answered on the fallback model, as a
        # turn's refused request is.
        summaries = self.summaries()
        self.assertEqual(summaries[:2], ['synthetic-claude', 'synthetic-claude-2'])
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry']
        self.assertIn(('provider_refusal', 'anthropic/synthetic-claude-2'),
                      [(r['error'], r.get('fallback')) for r in retried])
        self.assertFalse(any(m.get('event') == 'compaction_failed' for m in client.saved))

    def test_a_refused_summary_is_kept_with_its_turn_and_not_asked_for_again_unasked(self):
        client = self.refusing_client()
        failed = None
        for n in range(10):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'{n}:' + 'x' * 500)['result']['message']
            data = client.finished(turn)['data']
            self.assertEqual(data['status'], 'completed')
            failed = [m for m in client.saved if m.get('event') == 'compaction_failed']
            if failed:
                break
        # Kept with the turn it ran in, whose end says it did not apply,
        # with what the refusal said and what it was refused on.
        [failure] = failed
        self.assertEqual(failure['turn'], turn)
        self.assertIn('cursor', failure)
        self.assertEqual(data['compaction'], failure['data'])
        self.assertEqual((data['compaction']['error'], data['compaction']['category'],
                          data['compaction']['base'], data['compaction']['fallback_model']),
                         ('provider_refusal', 'reasoning_extraction', None, None))
        self.assertIsInstance(data['compaction']['setup'], int)
        self.assertEqual(self.summaries(), ['synthetic-claude'])
        # Unasked, it is not asked for again on the same summary and
        # fallback while the view fits: each would be billed and refused.
        for n in range(2):
            turn = client.request('submit', bot='Bob', request_id=f'more{n}', prompt=f'more{n}')['result']['message']
            self.assertNotIn('compaction', client.finished(turn)['data'])
        self.assertEqual(self.summaries(), [])
        # Asked for by name, it is tried in the next turn, which says so.
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        turn = client.request('submit', bot='Bob', request_id='asked', prompt='after')['result']['message']
        self.assertEqual(client.finished(turn)['data']['compaction']['error'], 'provider_refusal')
        self.assertEqual(self.summaries(), ['synthetic-claude'])
        # New summary instructions are a summarizer that has not refused,
        # so it is asked unasked, once.
        client.request('configure', bot='Bob', compaction_instructions='Summarize again.')
        for n in range(2):
            turn = client.request('submit', bot='Bob', request_id=f'setup{n}', prompt=f'setup{n}')['result']['message']
            client.finished(turn)
        self.assertEqual(self.summaries(), ['synthetic-claude'])
        # A fallback given since tries again, and answers.
        client.request('configure', bot='Bob', fallback='anthropic/synthetic-claude-2')
        turn = client.request('submit', bot='Bob', request_id='fallback', prompt='last')['result']['message']
        self.assertNotIn('compaction', client.finished(turn)['data'])
        self.assertEqual(self.summaries()[:2], ['synthetic-claude', 'synthetic-claude-2'])
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])

    def test_an_hour_long_cache_pins_the_summary_for_an_hour_too(self):
        # A pinned block at five minutes ahead of the request's own hour
        # breakpoint is refused, so every turn after the first summary
        # failed. Each later call marks the summary as the request does.
        self.model.cache_control = {'type': 'ephemeral', 'ttl': '1h'}
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 8192, 'compact_at': 50, 'cache_ttl': '1h'})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        for n in range(7):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'{n}:' + 'x' * 500)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        pinned = [b for r in requests for m in r['messages'] for b in m['content']
                  if b.get('text', '').startswith('[compaction summary')]
        self.assertTrue(pinned)
        self.assertTrue(all(b['cache_control'] == {'type': 'ephemeral', 'ttl': '1h'} for b in pinned))

    def test_a_bot_moved_to_an_hour_after_its_summary_keeps_working(self):
        # The summary is stored as text and marked as each request is sent,
        # so a bot that compacted before its move to an hour (or a daemon
        # that marked it at five minutes) sends the next turn whole.
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 8192, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        promised = []
        for n in range(7):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'{n}:' + 'x' * 500)['result']['message']
            ended = client.finished(turn)
            self.assertEqual(ended['data']['status'], 'completed')
            if ended['data'].get('summary_after'):
                promised.append(turn)
        # This case moves an already compacted bot. The overlapping
        # case below holds a five-minute request across the move.
        for turn in promised:
            client.summarized('Bob', timeout=30, turn=turn)
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        self.change_to_hour(client)
        self.assert_hour_call(client)

    def change_to_hour(self, client):
        self.assertEqual(client.request('configure', bot='Bob', settings={'cache_ttl': '1h'})['result']['changed'], ['cache_ttl'])
        self.model.cache_control = {'type': 'ephemeral', 'ttl': '1h'}

    def assert_hour_call(self, client):
        turn = client.request('submit', bot='Bob', request_id='moved', prompt='after the move')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        call = self.model.requests.get(timeout=1)
        while is_summary(call) or 'after the move' not in json.dumps(call['messages']):
            call = self.model.requests.get(timeout=1)
        hour = {'type': 'ephemeral', 'ttl': '1h'}
        self.assertEqual(call['cache_control'], hour)
        self.assertTrue(all(b['cache_control'] == hour for b in call['system']))
        summary = call['messages'][0]['content'][0]
        self.assertTrue(summary['text'].startswith('[compaction summary'))
        self.assertEqual(summary['cache_control'], hour)

    def test_an_inflight_five_minute_summary_keeps_its_marks_across_an_hour_move(self):
        # Four prompt/reply pairs cross the item threshold on the fourth
        # reply, not on a work request. Hold that summary at the provider
        # while configure changes the mark for future turns.
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_items': 16, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               compaction_instructions='Summarize.', effort='low'))
        arrival = queue.Queue()
        release, expired = threading.Event(), threading.Event()
        minutes = {'type': 'ephemeral'}

        def old_mark(request):
            if is_summary(request):
                arrival.put(request)
                if not release.wait(timeout=20):
                    expired.set()
            return minutes

        self.model.cache_control = old_mark
        try:
            for n in range(4):
                turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'{n}:' + 'x' * 500)['result']['message']
                ended = client.finished(turn)
                self.assertEqual(ended['data']['status'], 'completed')
            self.assertTrue(ended['data']['summary_after'])
            prior = arrival.get(timeout=5)
            self.change_to_hour(client)
        finally:
            release.set()
        landed = client.summarized('Bob', timeout=10, turn=turn)
        self.assertFalse(expired.is_set())
        self.assertEqual(landed['event'], 'compacted', landed)
        self.assertEqual(prior['cache_control'], minutes)
        self.assertTrue(all(b['cache_control'] == minutes for b in prior['system']))
        self.assert_hour_call(client)

    def test_a_summary_inside_a_turn_copies_the_call_before_it_whole(self):
        # Anthropic reads a cache where a breakpoint went, and the call put
        # its own at its end, so a summary inside a turn copies that call
        # whole, then asks. The result the model answered since stays out.
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 32768})
        self.addCleanup(client.close)
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               tools=['echo', 'shell'], compaction_instructions='Summarize.',
                                               effort='low'))
        turn = client.request('submit', bot='Bob', request_id='1', prompt='long:6')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        indices = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertEqual(len(indices), 2)
        for index in indices:
            # The call before it, or the one before that when a summary
            # beside the boundary's own call reached the model second.
            summary = requests[index]
            calls = [r for r in requests[max(0, index - 2):index] if not is_summary(r)]
            call = next((c for c in reversed(calls)
                         if unmarked(c['messages']) == unmarked(summary['messages'][:-1])), calls[-1])
            self.assertEqual((summary['system'], summary['tools']), (call['system'], call['tools']))
            self.assertEqual(unmarked(summary['messages'][:-1]), unmarked(call['messages']))
            self.assertTrue(summary['messages'][-1]['content'][-1]['text'].endswith('Summarize.'))
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        requested = [e['data']['request'] for e in events if e['event'] == 'compacted']
        self.assertEqual([(r['form'], r['items']) for r in requested], [('copy', 5), ('copy', 5)])
        self.assertTrue(all(r['estimate']['copy'] * 5 < r['estimate']['own'] for r in requested))

    def test_a_paced_copy_retried_after_a_restart_copies_a_sent_call_and_drops_nothing(self):
        # A summary refused at its pool parks; the daemon restarts; the retry
        # copies a call the bot sent, at least as far as the paced copy went.
        # Where the copy cuts (through the span, or the call's window whole)
        # is chosen again from the sizes at the retry, and the turn may make
        # its own call before it, so the two copies need not be the same
        # request (#942). Several windows around the edge where the choice
        # flips, so no size of the tools' text decides the outcome.
        for size in (8000, 8100, 8121, 8192, 8250):
            with self.subTest(context_bytes=size):
                self.paced_copy_retried_after_a_restart(size)

    def paced_copy_retried_after_a_restart(self, size):
        store = self.path / f'state-{size}.sqlite'
        def start():
            client = Client(self.binary, store, self.url,
                            tools='echo,shell', provider='anthropic', family='anthropic',
                            model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                            env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                            settings={'context_bytes': size})
            self.addCleanup(client.close)
            return client
        while not self.model.requests.empty():
            self.model.requests.get()
        client = start()
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               tools=['echo', 'shell'], compaction_instructions='Summarize.',
                                               effort='low'))
        # The copy goes beside the turn's call, and its refusal closes the
        # pool for its Retry-After. The turn parks only when its next call,
        # after the call beside the copy and that call's tools, finds the
        # pool closed for longer than a wait the gate holds: at the default
        # 0.4 s that left about 0.15 s, some 0.1 s more than the call takes
        # here, and on a loaded runner the call went later, waited in the
        # gate and never parked (#1368). Two seconds leave it 1.75 s, as in
        # test_elision's paced summary.
        self.model.compaction_refusals, self.model.compaction_retry_after = 1, '2'
        turn = client.request('submit', bot='Bob', request_id='1', prompt='long:12x40')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        client.close(kill=True)
        client = start()
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        summaries = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertGreaterEqual(len(summaries), 2)
        paced, retry = summaries[:2]
        for index in (paced, retry):
            # A copy of a call the bot sent before it: the same system and
            # tools, its messages that call's, through some node.
            summary = requests[index]
            sent = [r for r in requests[:index] if not is_summary(r)
                    and unmarked(r['messages'][:len(summary['messages']) - 1]) == unmarked(summary['messages'][:-1])]
            self.assertTrue(sent, f'summary {index} copies no call sent before it')
            self.assertEqual((summary['system'], summary['tools']), (sent[-1]['system'], sent[-1]['tools']))
        # Nothing the paced copy covered is missing from the retry.
        covered = requests[paced]['messages'][:-1]
        self.assertEqual(unmarked(requests[retry]['messages'][:len(covered)]), unmarked(covered))
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        requested = [e['data']['request'] for e in events if e['event'] == 'compacted']
        self.assertTrue(requested)
        self.assertTrue(all(r['form'] == 'copy' for r in requested))


@skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires release binary')
class CompactionTests(ModelFixture):
    def test_optional_previews_do_not_block_compaction_of_large_turns(self):
        self.model.compaction_text = 'A brief summary.'
        client = self.client(settings={**UNTOLD, 'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        after = []
        for n in range(15):
            last = self.run_turn(client, 'Bob', n, f'{n}: ' + 'x' * 150)
            self.assertEqual(last['data']['status'], 'completed')
            if last['data'].get('summary_after'):
                after.append(last['turn'])
        # Some of these end past the threshold and summarize after they
        # report, which their ends say. Which ones depends on how fast each
        # summary lands: one still running when the next turn ends keeps
        # that turn from starting its own. Let every one land before
        # counting the large turns'. A shared CI runner can take longer
        # than the default wait for them.
        self.assertTrue(after)
        for turn in after:
            client.summarized('Bob', timeout=30, turn=turn)
        previous = client.request('inspect', bot='Bob')['result']['compaction']
        self.assertIsNotNone(previous)
        self.requests()
        for n in range(15, 20):
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: ' + 'x' * 1700)['data']['status'],
                             'completed')
            current = client.request('inspect', bot='Bob')['result']['compaction']
            self.assertNotEqual(current, previous)
            previous = current
        # The last turn's summary is written as it ends, after it reports.
        requests, deadline = self.requests(), time.monotonic() + 5
        while sum(is_summary(r) for r in requests) < 5 and time.monotonic() < deadline:
            time.sleep(.01)
            requests += self.requests()
        self.assertEqual(sum(is_summary(r) for r in requests), 5)
        self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':'), ensure_ascii=False).encode()) - 2
                            <= 4096 for r in requests))
        self.assertFalse(any(m.get('event') == 'compaction_failed' and m['data']['error'] == 'compaction_context_limit'
                             for m in client.saved))

    def test_output_cap_advances_compaction_without_reducing_the_input_envelope(self):
        for cap in (None, 2048):
            with self.subTest(cap=cap):
                capped = {'max_output_tokens': cap} if cap is not None else {}
                client = Client(self.binary, self.path / f'cap-{cap}.sqlite', self.url,
                                settings={'context_bytes': 8192, 'compact_at': 95, **capped})
                self.addCleanup(client.close)
                self.create(client)
                # Six turns stay under the threshold without a cap (the last
                # sends 6.1 KB of 7.8 KB), so no summary is ever due. A
                # seventh would end past it and summarize after it reports,
                # racing the count below.
                for n in range(6):
                    self.assertEqual(self.run_turn(client, 'Bob', n, 'x' * 450)['data']['status'], 'completed')
                requests = self.requests()
                self.assertEqual(any(is_summary(r) for r in requests), cap is not None)
                self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':')).encode()) - 2 <= 8192
                                    for r in requests))
                client.close()

    def test_retained_prompts_leave_room_for_history_after_repeated_compactions(self):
        client = self.client(tools='echo,history', settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(12):
            text = 'x' * 500 if n % 2 == 0 else '\"\\\nλ' * 100
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: ' + text)['data']['status'], 'completed')
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        for offset in (0, 97):
            ended = self.run_turn(client, 'Bob', f'h-{offset}', f'history:1,{offset}')
            self.assertEqual(ended['data']['status'], 'completed')
            requests = self.requests()
            results = [json.loads(i['output']) for r in requests for i in r['input']
                       if i.get('type') == 'function_call_output' and i.get('call_id') == 'history-1']
            self.assertTrue(results)
            self.assertTrue(all('error' not in r and r['text'] for r in results), results)
            self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':'), ensure_ascii=False).encode()) - 2
                                <= 4096 for r in requests))
        self.assertFalse(any(m.get('event') == 'compaction_failed' and m['data']['error'] == 'compaction_context_limit'
                             for m in client.saved))

    def test_nonshrinking_summary_is_billed_without_installing_it(self):
        self.model.compaction_text = 'x' * 900
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(3):
            self.assertEqual(self.run_turn(client, 'Bob', n, str(n) * 500)['data']['status'], 'completed')
        # The last turn ended past the threshold and summarized as it ended.
        client.summarized('Bob')
        bot = client.request('inspect', bot='Bob')['result']
        self.assertIsNone(bot['compaction'])
        self.assertEqual(bot['tokens_used'], 440)  # three answers plus the rejected summary
        self.assertTrue(any(m.get('event') == 'compaction_failed' and m['data']['error'] == 'compaction_not_smaller'
                            for m in client.saved))

    def test_escaped_summary_cannot_exceed_the_encoded_prefix_budget(self):
        self.model.compaction_text = '\\' * 1100  # raw target fits; encoded block does not
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(3):
            self.assertEqual(self.run_turn(client, 'Bob', n, str(n) * 500)['data']['status'], 'completed')
        # The last turn ended past the threshold and summarized as it ended.
        client.summarized('Bob')
        bot = client.request('inspect', bot='Bob')['result']
        self.assertIsNone(bot['compaction'])
        self.assertEqual(bot['tokens_used'], 440)
        self.assertTrue(any(m.get('event') == 'compaction_failed' and m['data']['error'] == 'compaction_context_limit'
                            for m in client.saved))

    def test_small_items_trigger_compaction_below_the_byte_threshold(self):
        client = self.client(settings={**UNTOLD, 'context_bytes': 65536, 'context_items': 16})
        self.create(client)
        for n in range(10):
            self.assertEqual(self.run_turn(client, 'Bob', n, 'small')['data']['status'], 'completed')
        requests = self.requests()
        self.assertTrue(any(is_summary(r) for r in requests))
        self.assertTrue(all(len(r['input']) <= 15 for r in requests))

    def test_history_result_takes_precedence_over_optional_previews(self):
        client = self.client(tools='history', settings={**UNTOLD, 'context_bytes': 4096})
        client.request('create', bot='Bob', workspace=str(self.path))
        for n in range(30):
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: ' + 'x' * 150)['data']['status'], 'completed')
        self.requests()
        self.model.history_prefill = 1800
        pages = {}
        for offset in (0, 97):
            self.assertEqual(self.run_turn(client, 'Bob', f'h-{offset}', f'history:1,{offset}')['data']['status'],
                             'completed')
            requests = self.requests()
            results = [json.loads(i['output']) for r in requests for i in r['input']
                       if i.get('type') == 'function_call_output' and i.get('call_id') == 'history-1']
            self.assertTrue(results)
            page = results[-1]
            self.assertNotIn('error', page)
            self.assertEqual(page['offset'], offset)
            self.assertTrue(page['text'])
            self.assertEqual(page['next_offset'], offset + len(page['text'].encode()))
            pages[offset] = page['text']
            self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':'), ensure_ascii=False).encode()) - 2 <= 4096
                                for r in requests))
            self.assertTrue(any('[context note]' in str(r['input']) for r in requests))
        # Both pages read the same turn, the second from byte 97 on.
        tail, later = pages[0].encode()[97:], pages[97].encode()
        self.assertTrue(later.startswith(tail) or tail.startswith(later), (tail, later))

    def test_optional_previews_leave_room_for_the_current_prompt(self):
        client = self.client(settings={**UNTOLD, 'context_bytes': 4096})
        client.request('create', bot='Bob', workspace=str(self.path))
        for n in range(30):
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: ' + 'x' * 150)['data']['status'], 'completed')
        self.requests()
        self.assertEqual(self.run_turn(client, 'Bob', 'large', 'y' * 2000)['data']['status'], 'completed')
        requests = self.requests()
        self.assertTrue(requests)
        # The bound is on the bytes sent, so measure UTF-8, not \u escapes.
        self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':'), ensure_ascii=False).encode()) - 2 <= 4096
                            for r in requests))
        self.assertTrue(any('[context note]' in str(r['input']) for r in requests))

    def test_parked_summary_resumes_as_a_summary_after_restart(self):
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        # Under the threshold as these end, so the next prompt crosses it
        # at that turn's start.
        for n in range(2):
            self.run_turn(client, 'Bob', n, str(n) * 300)
        self.requests()
        self.model.compaction_refusals = 1
        turn = client.request('submit', bot='Bob', request_id='next', prompt='2' * 500)['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        client.close(kill=True)
        # The bot keeps its settings across the restart.
        client = Client(self.binary, self.path / 'state.sqlite', self.url)
        self.addCleanup(client.close)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The refused summary and its retry, then the one ordinary call. A
        # summary for the next head may follow once the turn ends, before
        # or after this read: it is the later head's.
        requests = self.requests()
        self.assertEqual([i for i, r in enumerate(requests) if not is_summary(r)], [2])
        self.assertLessEqual(len(requests), 4)
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])

    def test_exhausted_summary_is_skipped_when_the_ordinary_call_resumes(self):
        for restart in (False, True):
            with self.subTest(restart=restart):
                path = self.path / f'park-{restart}.sqlite'
                client = Client(self.binary, path, self.url, settings={'context_bytes': 4096, 'compact_at': 50})
                self.addCleanup(client.close)
                self.create(client)
                for n in range(2):
                    self.run_turn(client, 'Bob', n, str(n) * 300)
                self.requests()
                # Only the final 429 uses this delay. With the default 400 ms
                # the ordinary call has just 150 ms after refusal to find at
                # least MIN_PARK left, including recording compaction_failed.
                # Leave it 1.75 s as in the paced-copy fixture (#1368).
                self.model.compaction_refusals, self.model.compaction_retry_after = 64, '2'
                turn = client.request('submit', bot='Bob', request_id='next', prompt='2' * 500)['result']['message']

                def ours(m):
                    return m.get('bot') == 'Bob' and m.get('turn') == turn

                failed = client.receive(lambda m: ours(m) and m.get('event') == 'compaction_failed', timeout=15)
                self.assertEqual(failed['data']['error'], 'provider_http_429')
                # receive also searches saved events. A summary retry's earlier
                # park is not the ordinary call parking after exhaustion.
                paced = client.receive(lambda m: ours(m) and m.get('event') == 'turn_paced'
                                       and m['cursor'] > failed['cursor'])
                self.assertGreater(paced['data']['resume_at_ms'], 0)
                self.assertNotIn('blocked', paced['data'])
                self.assertNotIn('retrying', paced['data'])
                if restart:
                    client.close(kill=True)
                    client = Client(self.binary, path, self.url)
                    self.addCleanup(client.close)
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                # The 64 refused summaries, then the one ordinary call. A
                # summary for the next head may follow once the turn ends,
                # before or after this read: it is the later head's.
                requests = self.requests()
                self.assertEqual([i for i, r in enumerate(requests) if not is_summary(r)], [64])
                later = requests[65:]
                # A subsequent head may compact again; the failed attempt does
                # not permanently disable compaction for this bot.
                self.run_turn(client, 'Bob', 'later', 'continue')
                later += self.requests()
                self.assertTrue(any(is_summary(r) for r in later))
                client.close()

    def run_turn(self, client, bot, request, prompt):
        response = client.request('submit', bot=bot, request_id=str(request), prompt=prompt)
        self.assertIn('result', response)
        return client.finished(response['result']['message'])

    def requests(self):
        out = []
        while not self.model.requests.empty():
            out.append(self.model.requests.get())
        return out

    def create(self, client, bot='Bob', **options):
        response = client.request('create', bot=bot, workspace=str(self.path),
                                  compaction_instructions='Summarize.', **options)
        self.assertIn('result', response)

    def test_summary_cost_is_durable_and_makes_the_next_call_the_last(self):
        # Each call reports 100 in and 10 out, 110 tokens. Two answers and
        # the summary spend the budget of 330, so the third turn's call
        # after its summary is its last, without tool calls, and the turn
        # ends on it.
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client, budget_tokens=330)
        for n in range(3):
            ended = self.run_turn(client, 'Bob', n, str(n) * 500)
        self.assertEqual((ended['data']['status'], ended['data']['limit']), ('completed', 'budget'))
        requests = self.requests()
        # Two answers, one summary, and the third turn's answer.
        self.assertEqual([is_summary(r) for r in requests], [False, False, True, False])
        self.assertEqual(requests[-1]['tool_choice'], 'none')
        bob = client.request('inspect', bot='Bob')['result']
        self.assertEqual(bob['tokens_used'], 440)
        self.assertEqual(client.request('submit', bot='Bob', request_id='after', prompt='more')['error'],
                         'budget_exhausted')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        usage = [e['data'] for e in events if e['event'] == 'usage']
        self.assertEqual(sum(u['input_tokens'] + u['output_tokens'] for u in usage), 440)
        # Counting work, the first answer is all new; a later one is charged
        # its output and its new prompt's share, not the history it sends
        # again; the summary, its output alone.
        work = [u['work_tokens'] for u in usage]
        self.assertEqual(work[:1] + work[2:3], [110, 10])
        self.assertTrue(all(10 < w < 110 for w in work[1:2] + work[3:]), work)
        self.assertEqual(bob['work_tokens'], sum(work))
        self.assertEqual(sum(u.get('purpose') == 'compaction' for u in usage), 1)
        # The summary names the model that wrote it, so it is priced at that
        # model's rates even when that is not the turn's model.
        summary = next(u for u in usage if u.get('purpose') == 'compaction')
        bob = client.request('inspect', bot='Bob')['result']
        self.assertEqual([(m['provider'], m['model']) for m in summary['models']],
                         [(bob['provider'], bob['model'])])
        self.assertFalse(any(m.get('event') == 'text_delta' and '[compaction request]' in m.get('text', '')
                             for m in client.saved))
        self.assertTrue(any(m.get('event') == 'compaction_text_delta' for m in client.saved))
        client.close()
        db = sqlite3.connect(self.path / 'state.sqlite')
        self.addCleanup(db.close)
        self.assertEqual(db.execute('select sum(model_rounds) from turns').fetchone()[0], 4)
        self.assertEqual(db.execute('select sum(input_tokens+output_tokens) from turns').fetchone()[0], 440)

    def test_empty_summary_is_charged_even_though_the_view_is_not_changed(self):
        self.model.empty_compaction = True
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client, budget_tokens=330)
        for n in range(3):
            ended = self.run_turn(client, 'Bob', n, str(n) * 500)
        # The summary is charged, so the call after it is the last.
        self.assertEqual(ended['data']['limit'], 'budget')
        self.assertEqual(len(self.requests()), 4)
        bot = client.request('inspect', bot='Bob')['result']
        self.assertEqual(bot['tokens_used'], 440)
        self.assertIsNone(bot['compaction'])
        self.assertTrue(any(m.get('event') == 'compaction_failed' and m['data']['error'] == 'empty_summary'
                            for m in client.saved))

    def test_forks_compact_shared_cuts_and_keep_their_own_summary(self):
        client = self.client(settings={'context_bytes': 8192, 'compact_at': 50, 'compact_keep': 25})
        self.create(client)
        for n in range(3):
            self.run_turn(client, 'Bob', n, str(n) * 500)
        # The fork copies Bob's settings with his history, so the same next
        # prompt crosses both thresholds at the same point.
        client.request('fork', source='Bob', bot='Alice', workspace=str(self.path))
        db = sqlite3.connect(self.path / 'state.sqlite')
        self.addCleanup(db.close)
        self.assertEqual(db.execute('select count(*) from compactions').fetchone()[0], 0)
        for bot in ('Bob', 'Alice'):
            self.assertEqual(self.run_turn(client, bot, 'next', 'y' * 1500)['data']['status'], 'completed')
            # Each summary leaves the view past the threshold, so the turn
            # summarizes again as it ends.
            client.summarized(bot)
        firsts = []
        for bot in ('Bob', 'Alice'):
            events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
            compacted = [e['data'] for e in events if e['event'] == 'compacted']
            self.assertEqual(len(compacted), 2)
            self.assertNotIn('after_turn', compacted[0]['request'])
            self.assertTrue(compacted[1]['request']['after_turn'])
            firsts.append(compacted[0])
        rows = db.execute('select node,cut from compactions order by node').fetchall()
        self.assertEqual(len(rows), 4)
        self.assertEqual(len({node for node, _ in rows}), 4)
        self.assertEqual(firsts[0]['cut'], firsts[1]['cut'])

    def test_failed_summaries_do_not_grow_requests_with_the_transcript(self):
        self.model.reject_compaction = True
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(24):
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: ' + 'x' * 500)['data']['status'], 'completed')
        summaries = [r for r in self.requests() if is_summary(r)]
        self.assertTrue(summaries)
        self.assertTrue(all(len(json.dumps(r['input'], separators=(',', ':')).encode()) <= 4098 for r in summaries))
        # Once the backlog outgrows the budget, each attempt is a catch-up
        # step over the oldest turns, still within the budget.
        self.assertTrue(summaries[-1]['input'][0]['content'][0]['text'].startswith('0: '))
        self.assertEqual(len(client.request('turns', bot='Bob', after=0, limit=64)['result']['turns']), 24)
        # The first attempts copy the bot's calls; a catch-up step is a
        # request of its own: the client's instructions, no tools, and a key
        # of its own.
        self.assertEqual(summaries[0]['instructions'], 'Test agent.')
        self.assertEqual((summaries[-1]['instructions'], summaries[-1]['tools']), ('Summarize.', []))
        self.assertTrue(summaries[-1]['prompt_cache_key'].endswith('-summary'))

    def test_a_backlog_is_caught_up_oldest_first_once_summaries_succeed(self):
        self.model.reply_text = 'x' * 500
        self.model.reject_compaction = True
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(12):
            self.run_turn(client, 'Bob', n, f'{n}: short')
        self.model.reject_compaction = False
        for n in range(12, 24):
            self.assertEqual(self.run_turn(client, 'Bob', n, f'{n}: short')['data']['status'], 'completed')
        compacted, after = [], 0
        while page := client.request('events', bot='Bob', after=after, limit=256)['result']['events']:
            compacted += [e['data'] for e in page if e['event'] == 'compacted']
            after = page[-1]['cursor']
        steps = [c for c in compacted if c['catch_up']]
        self.assertGreater(len(steps), 1)
        # Steps are contiguous from the first turn, each within the budget,
        # and ordinary compaction takes over once caught up.
        self.assertEqual(compacted[0]['span_turns'][0], 1)
        for earlier, later in zip(compacted, compacted[1:]):
            self.assertEqual(later['span_turns'][0], earlier['span_turns'][1] + 1)
        self.assertTrue(all(c['bytes'] <= 4096 for c in steps))
        self.assertTrue(all(c['covered_turns'][0] == 1 for c in compacted))
        self.assertEqual([c['catch_up'] for c in compacted],
                         [True] * len(steps) + [False] * (len(compacted) - len(steps)))
        self.assertFalse(compacted[-1]['catch_up'])
        for c in compacted:
            self.assertGreater(c['reclaimed_bytes'], 0)
            self.assertGreaterEqual(c['reclaimed_items'], 0)
            self.assertEqual(c['headroom_bytes'], c['input_limit']['bytes'] - c['context_after']['bytes'])

    def test_a_wide_old_round_is_summarized_at_the_next_boundary(self):
        # One round of 28 calls leaves the newest turns short of the tail
        # the summary aims to keep: it keeps less rather than refuse.
        client = self.client(settings={'context_items': 64})
        self.create(client)
        for n in range(2):
            self.run_turn(client, 'Bob', n, f'hello {n}')
        self.model.call_script = [[('echo', {'text': f'e{k}'}) for k in range(28)]]
        self.run_turn(client, 'Bob', 'wide', 'script')
        for n in range(6):
            self.assertEqual(self.run_turn(client, 'Bob', f'n{n}', f'next {n}')['data']['status'], 'completed')
        self.assertEqual([m['data'] for m in client.saved if m.get('event') == 'compaction_failed'], [])
        compacted = [m['data'] for m in client.saved if m.get('event') == 'compacted']
        self.assertTrue(any(c['covered_turns'][1] >= 3 for c in compacted))

    def test_prompt_cache_keys_follow_the_shared_prefix(self):
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        self.create(client, bot='Eve')
        # A fork repeats its source's prefix and so shares its key, as does a
        # fork of that fork; a new bot means a new prefix and a key of its own.
        client.request('fork', source='Bob', bot='Alice', workspace=str(self.path))
        client.request('fork', source='Alice', bot='Ann', workspace=str(self.path))
        keys = {}
        for name in ('Alice', 'Ann', 'Eve'):
            self.run_turn(client, name, name, 'small')
            keys[name] = self.requests()[0]['prompt_cache_key']
        for n in range(3):
            self.run_turn(client, 'Bob', n, str(n) * 500)
        bob = self.requests()
        calls = {r['prompt_cache_key'] for r in bob if not is_summary(r)}
        summaries = {r['prompt_cache_key'] for r in bob if is_summary(r)}
        self.assertEqual(len(calls), 1)
        # A summary copies the bot's call, so it shares the call's key.
        self.assertEqual(summaries, calls)
        # The key is the store's, not the daemon's: a restart keeps every
        # bot's cache affinity, and it is announced in ready.
        identity = client.ready['store']['identity']
        self.assertTrue(all(k.startswith(identity + '-') for k in calls | set(keys.values())))
        client.close()
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        settings={'context_bytes': 4096, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertEqual(client.ready['store']['identity'], identity)
        self.run_turn(client, 'Bob', 'again', 'small')
        later = self.requests()
        self.assertEqual({r['prompt_cache_key'] for r in later if not is_summary(r)}, calls)
        # A live backup has the same durable lineage and bot IDs, but must
        # not route a divergent conversation through the source's cache key.
        copied = self.path / 'copy.sqlite'
        source = sqlite3.connect(self.path / 'state.sqlite')
        destination = sqlite3.connect(copied)
        source.backup(destination)
        source.close()
        destination.close()
        clone = Client(self.binary, copied, self.url,
                       settings={'context_bytes': 4096, 'compact_at': 50})
        self.addCleanup(clone.close)
        self.assertEqual(clone.ready['store']['lineage'], client.ready['store']['lineage'])
        self.assertNotEqual(clone.ready['store']['identity'], identity)
        self.run_turn(clone, 'Bob', 'copy', 'small')
        self.assertNotIn(self.requests()[0]['prompt_cache_key'], calls)
        copied_identity = clone.ready['store']['identity']
        clone.close()
        replacement = self.path / 'replacement.sqlite'
        source = sqlite3.connect(self.path / 'state.sqlite')
        destination = sqlite3.connect(replacement)
        source.backup(destination)
        source.close()
        destination.close()
        os.replace(replacement, copied)
        restored = Client(self.binary, copied, self.url,
                          settings={'context_bytes': 4096, 'compact_at': 50})
        self.addCleanup(restored.close)
        self.assertNotEqual(restored.ready['store']['identity'], copied_identity)
        self.assertEqual({keys['Alice'], keys['Ann']}, calls)
        self.assertEqual(len({keys['Eve']} | calls), 2)

    def test_normal_calls_and_forks_reuse_an_unchanged_compacted_prefix(self):
        client = self.client(settings={'context_bytes': 4096, 'compact_at': 50})
        self.create(client)
        for n in range(3):
            self.run_turn(client, 'Bob', n, str(n) * 500)
        client.summarized('Bob')
        # A larger budget prevents another compaction while testing pure append.
        # Settings are fixed at creation, so the test edits the store.
        client.close()
        with closing(sqlite3.connect(self.path / 'state.sqlite')) as db, db:
            db.execute('''UPDATE bots SET settings='{"context_bytes":16384}' WHERE name='Bob' ''')
        client = Client(self.binary, self.path / 'state.sqlite', self.url)
        self.addCleanup(client.close)
        self.requests()
        self.run_turn(client, 'Bob', 'a', 'small-a')
        calls = self.requests()
        first = calls[-1]
        client.request('fork', source='Bob', bot='Alice', workspace=str(self.path))
        self.run_turn(client, 'Bob', 'b', 'small-b')
        calls += self.requests()
        second = calls[-1]
        self.run_turn(client, 'Alice', 'c', 'small-c')
        calls += self.requests()
        fork = calls[-1]
        self.assertFalse(any(is_summary(r) for r in calls))
        self.assertTrue(first['input'][0]['content'][0]['text'].startswith('[compaction summary'))
        self.assertEqual(first['input'], second['input'][:len(first['input'])])
        self.assertEqual(second['input'][:-1], fork['input'][:-1])
        self.assertEqual(first['tools'], second['tools'])
        self.assertEqual(first['instructions'], second['instructions'])


@skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires release binary')
class AnthropicThinkingBindingTests(ModelFixture):
    """The endpoint refuses a replayed thinking block whose earlier context
    changed, as newer Claude models do for enforced accounts."""
    handler = AnthropicModel

    def setUp(self):
        super().setUp()
        self.model.bind_thinking = True
        self.model.binding_errors = []

    def anthropic(self, settings, url=None):
        client = Client(self.binary, self.path / 'state.sqlite', url or self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'}, settings=settings)
        self.addCleanup(client.close)
        return client

    def requests(self):
        out = []
        while not self.model.requests.empty():
            out.append(self.model.requests.get())
        return out

    def turn(self, client, bot, request, prompt):
        turn = client.request('submit', bot=bot, request_id=str(request), prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    @staticmethod
    def thinking(message):
        return sum(b['type'] == 'thinking' for b in message['content'])

    def test_a_sliding_window_drops_thinking_bound_to_the_turns_it_left(self):
        client = self.anthropic(settings={'context_bytes': 4096})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        for n in range(12):
            self.turn(client, 'Bob', n, ('tool:' if n % 3 == 0 else f'{n}:') + 'x' * 400)
        requests = self.requests()
        self.assertEqual(self.model.binding_errors, [])
        assistants = [[self.thinking(m) for m in r['messages'] if m['role'] == 'assistant'] for r in requests]
        # The window slid: some requests sent older answers without thinking,
        # and answers written after the slide kept theirs.
        self.assertTrue(any(0 in counts for counts in assistants))
        self.assertTrue(any(counts and counts[-1] == 1 and 0 in counts for counts in assistants))

    def test_summaries_and_the_compacted_window_replay_only_bound_thinking(self):
        client = self.anthropic(settings={'context_bytes': 8192, 'compact_at': 50})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low',
                       compaction_instructions='Summarize.')
        for n in range(8):
            self.turn(client, 'Bob', n, ('tool:' if n % 3 == 0 else f'{n}:') + 'x' * 500)
        requests = self.requests()
        self.assertEqual(self.model.binding_errors, [])
        summaries = [r for r in requests if is_summary(r)]
        self.assertTrue(summaries)
        # A summary copies the bot's call, so the thinking that call replayed
        # is still bound to what precedes it, and goes along.
        self.assertTrue(any(self.thinking(m) for r in summaries for m in r['messages']))

    def test_a_fork_keeps_its_sources_thinking(self):
        client = self.anthropic(settings={'context_bytes': 65536})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        for n in range(3):
            self.turn(client, 'Bob', n, ('tool:' if n == 0 else f'{n}:') + 'x' * 100)
        self.requests()
        client.request('fork', source='Bob', bot='Alice', workspace=str(self.path))
        self.turn(client, 'Alice', 'a', 'same')
        alice = self.requests()[0]
        self.assertEqual(self.model.binding_errors, [])
        self.assertTrue(all(self.thinking(m) for m in alice['messages'] if m['role'] == 'assistant'))

    def test_an_answer_of_only_thinking_is_left_out_once_its_context_changes(self):
        client = self.anthropic(settings={**UNTOLD, 'context_bytes': 4096})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        text = lambda m: m['content'][0].get('text')
        self.turn(client, 'Bob', 0, 'x' * 1500)
        self.turn(client, 'Bob', 1, 'think-only')
        self.turn(client, 'Bob', 2, 'after')
        bob = self.requests()[-1]
        # Under unchanged context the answer goes back as it was written.
        self.assertEqual(text(bob['messages'][0]), 'x' * 1500)
        self.assertEqual([self.thinking(m) for m in bob['messages']], [0, 1, 0, 1, 0])
        # A long prompt slides the window past the first turn, which changes
        # the context in front of the answer: its only block goes, and so
        # does the answer.
        self.turn(client, 'Bob', 3, 'y' * 1500)
        slid = self.requests()[-1]
        self.assertEqual(self.model.binding_errors, [])
        texts = [text(m) for m in slid['messages']]
        self.assertNotIn('x' * 1500, texts)
        at = texts.index('think-only')
        self.assertEqual([m['role'] for m in slid['messages'][at:at + 2]], ['user', 'user'])
        self.assertEqual(texts[at + 1], 'after')
        self.assertFalse(any(self.thinking(m) for m in slid['messages'][:at + 2]))

    def assistants(self, request):
        return [self.thinking(m) for m in request['messages'] if m['role'] == 'assistant']

    def test_a_turn_on_another_model_replays_no_thinking_it_did_not_write(self):
        client = self.anthropic(settings={'context_bytes': 65536})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 'Bob', 0, 'first')
        self.turn(client, 'Bob', 1, 'second')
        self.requests()
        other = client.request('submit', bot='Bob', request_id='2', prompt='other',
                               model='anthropic/synthetic-claude-2')['result']['message']
        self.assertEqual(client.finished(other)['data']['status'], 'completed')
        # Back on the bot's model, which did not write the answer before.
        self.turn(client, 'Bob', 3, 'back')
        self.turn(client, 'Bob', 4, 'again')
        sent = self.requests()
        self.assertEqual(self.model.binding_errors, [])
        self.assertEqual([r['model'] for r in sent], ['synthetic-claude-2', 'synthetic-claude', 'synthetic-claude'])
        # Each model is sent only the thinking it wrote since it took over.
        self.assertEqual([self.assistants(r) for r in sent], [[0, 0], [0, 0, 0], [0, 0, 0, 1]])

    def test_a_provider_bound_to_another_endpoint_replays_no_thinking(self):
        client = self.anthropic(settings={'context_bytes': 65536})
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 'Bob', 0, 'first')
        self.turn(client, 'Bob', 1, 'second')
        client.close()
        self.requests()
        # The same provider name, model and conversation on an endpoint that
        # holds other keys.
        client = self.anthropic(settings={'context_bytes': 65536},
                                url=self.url.replace('127.0.0.1', 'localhost'))
        self.turn(client, 'Bob', 2, 'moved')
        self.turn(client, 'Bob', 3, 'again')
        sent = self.requests()
        self.assertEqual(self.model.binding_errors, [])
        self.assertEqual([self.assistants(r) for r in sent], [[0, 0], [0, 0, 1]])

    def test_thinking_the_provider_drops_is_reported_live(self):
        client = self.anthropic(None)
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 'Bob', 0, 'kept')
        self.model.report_drops = 2
        self.turn(client, 'Bob', 1, 'dropped')
        drops = [m for m in client.saved if m.get('event') == 'thinking_dropped']
        self.assertEqual([(m['bot'], m['count'], m['durable']) for m in drops], [('Bob', 2, False)])


@skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires release binary')
class AnthropicUnreadableThinkingTests(ModelFixture):
    """Leave out replayed thinking only once a request without it is
    accepted after a 400, and never for other provider errors."""
    handler = AnthropicModel

    def anthropic(self):
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'},
                        settings={'context_bytes': 65536})
        self.addCleanup(client.close)
        return client

    def requests(self):
        out = []
        while not self.model.requests.empty():
            out.append(self.model.requests.get())
        return out

    def turn(self, client, request, prompt):
        turn = client.request('submit', bot='Bob', request_id=str(request), prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    @staticmethod
    def signatures(request):
        return [b['signature'] for m in request['messages'] for b in m['content'] if b['type'] == 'thinking']

    def unreadable(self, failure, rate_limits=0):
        """Bob answers a turn; then the provider cannot read that answer's
        thinking back. Returns the client and the second turn's requests."""
        client = self.anthropic()
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 0, 'first')
        self.requests()
        self.model.signature, self.model.unreadable = 'sig-2', {'sig-1'}
        self.model.unreadable_error, self.model.rate_limits = failure, rate_limits
        self.turn(client, 1, 'second')
        return client, self.requests()

    def test_a_400_withholds_the_thinking_and_later_turns_leave_it_out(self):
        # The message is not read: any 400 the thinking caused qualifies.
        client, sent = self.unreadable((400, 'Invalid request.'))
        self.assertEqual([self.signatures(r) for r in sent], [['sig-1'], []])
        self.assertTrue(any(m.get('event') == 'retry' and m['data'].get('thinking_withheld') for m in client.saved))
        # Later turns no longer replay it, and keep the thinking written since.
        client.close()
        client = self.anthropic()
        self.turn(client, 2, 'third')
        self.turn(client, 3, 'tool:x')
        later = self.requests()
        self.assertTrue(later and all('sig-1' not in self.signatures(r) for r in later))
        self.assertIn('sig-2', self.signatures(later[-1]))

    def test_an_invalid_thinking_signature_is_withheld_at_once(self):
        _, sent = self.unreadable((400, 'messages.1.content.0: Invalid `signature` in `thinking` block.'))
        self.assertEqual([self.signatures(r) for r in sent], [['sig-1'], []])

    def test_a_400_the_thinking_did_not_cause_keeps_it(self):
        client = self.anthropic()
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 0, 'first')
        self.requests()
        self.model.unreadable_any, self.model.unreadable_error = True, (
            400, 'thinking.budget_tokens: must be less than max_tokens')
        turn = client.request('submit', bot='Bob', request_id='1', prompt='second')['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual((finished['status'], finished['error']), ('failed', 'provider_http_400'))
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-1'], []])
        self.model.unreadable_error = None
        self.turn(client, 2, 'third')
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-1']])

    def transient(self, failure):
        # Two transient failures must not change the request or the bot's
        # later context, whatever the error says about thinking.
        self.model.unreadable_failures = 2
        client, sent = self.unreadable(failure)
        self.assertEqual([self.signatures(r) for r in sent], [['sig-1']] * 3)
        self.assertFalse(any(m.get('event') == 'retry' and m['data'].get('thinking_withheld') for m in client.saved))
        client.close()
        client = self.anthropic()
        self.turn(client, 2, 'third')
        self.assertIn('sig-1', self.signatures(self.requests()[0]))

    def test_transient_http_server_errors_keep_the_thinking(self):
        self.transient((500, 'Internal server error'))

    def test_transient_stream_errors_keep_the_thinking(self):
        self.transient(('stream', 'Internal server error'))

    def test_a_server_error_naming_the_reasoning_keeps_it(self):
        self.transient((500, 'Internal error while restoring the reasoning'))

    def test_a_stream_error_naming_the_thinking_keeps_it(self):
        self.transient(('stream', 'Failed to decrypt thinking block'))

    def test_a_rate_limit_keeps_thinking_until_a_400(self):
        _, sent = self.unreadable((400, 'Invalid request.'), rate_limits=1)
        self.assertEqual([self.signatures(r) for r in sent], [['sig-1'], ['sig-1'], []])

    def test_a_request_signature_refusal_keeps_the_thinking(self):
        client = self.anthropic()
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 0, 'first')
        self.requests()
        self.model.unreadable, self.model.unreadable_error = {'sig-1'}, (
            403, 'The request signature we calculated does not match the signature you provided.')
        turn = client.request('submit', bot='Bob', request_id='1', prompt='second')['result']['message']
        # A refused signature is the person's to fix (the keys, the clock):
        # the turn is held on it, not ended.
        held = client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn
                              and 'blocked' in m['data'])
        self.assertEqual(held['data']['blocked']['code'], 'provider_http_403')
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        self.model.unreadable_error = None
        self.turn(client, 2, 'third')
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-1'], ['sig-1']])

    def test_a_generic_stream_error_retries_without_withholding_thinking(self):
        client = self.anthropic()
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 0, 'first')
        self.requests()
        self.model.unreadable, self.model.unreadable_error = {'sig-1'}, ('stream', 'Internal server error')
        turn = client.request('submit', bot='Bob', request_id='1', prompt='second')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        self.model.unreadable_error = None
        self.turn(client, 2, 'third')
        sent = [self.signatures(r) for r in self.requests()]
        self.assertGreater(len(sent), 2)
        self.assertEqual(sent, [['sig-1']] * len(sent))

    def test_a_400_on_the_last_attempt_keeps_the_thinking_until_a_request_without_it_is_accepted(self):
        client = self.anthropic()
        client.request('create', bot='Bob', workspace=str(self.path), effort='low')
        self.turn(client, 0, 'first')
        self.requests()
        self.model.signature = 'sig-2'
        self.model.unreadable, self.model.unreadable_error = {'sig-1'}, (400, 'Invalid request.')
        # Seven rate limits leave the 400 the call's eighth and last attempt.
        self.model.rate_limits = 7
        turn = client.request('submit', bot='Bob', request_id='1', prompt='second')['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual((finished['status'], finished['error']), ('failed', 'provider_http_400'))
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-1']] * 8)
        # Nothing showed the thinking caused it, so the next turn sends it
        # once more, and leaves it out once a request without it succeeds.
        self.turn(client, 2, 'third')
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-1'], []])
        self.turn(client, 3, 'fourth')
        self.assertEqual([self.signatures(r) for r in self.requests()], [['sig-2']])


@skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires release binary')
class SummaryCopyTests(ModelFixture):
    """A summary request copies the bot's last call through the span it
    summarizes, with the request to write after it, so the provider reads
    it from cache, when that is estimated cheaper than a request of its
    own."""

    def start(self, tools='echo', budget=4096, **options):
        client = self.client(tools=tools, settings={'context_bytes': budget, 'compact_at': 50})
        response = client.request('create', bot='Bob', workspace=str(self.path), tools=tools.split(','),
                                  compaction_instructions='Summarize.', **options)
        self.assertIn('result', response)
        return client

    def turn(self, client, request, prompt):
        turn = client.request('submit', bot='Bob', request_id=request, prompt=prompt)['result']['message']
        ended = client.finished(turn)
        self.assertEqual(ended['data']['status'], 'completed', ended)

    def requests(self):
        out = []
        while not self.model.requests.empty():
            out.append(self.model.requests.get())
        return out

    def events(self, client, *kinds):
        events, after = [], 0
        while page := client.request('events', bot='Bob', after=after, limit=256)['result']['events']:
            events += [e for e in page if e['event'] in kinds]
            after = page[-1]['cursor']
        return events

    def copied_call(self, requests, index):
        """The call a summary copies: the one before it, or, for a summary
        beside a turn's call, the one before that when the boundary's own
        call reached the model first."""
        copied = requests[index]['input'][:-1]
        calls = [r for r in requests[max(0, index - 2):index] if not is_summary(r)]
        call = next((c for c in reversed(calls) if c['input'][:len(copied)] == copied), calls[-1])
        return call

    def copies(self, requests):
        """Each summary copies the call before it through its span: the same
        instructions, tools, tool choice, cache key, and the start of its
        input, which the Responses cache reads, then the request to write."""
        indices = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertTrue(indices)
        for index in indices:
            summary, call = requests[index], self.copied_call(requests, index)
            self.assertFalse(is_summary(call))
            self.assertEqual(summary['instructions'], call['instructions'])
            self.assertEqual(summary['tools'], call['tools'])
            self.assertNotIn('tool_choice', summary)
            self.assertEqual(summary['prompt_cache_key'], call['prompt_cache_key'])
            copied = summary['input'][:-1]
            self.assertEqual(copied, call['input'][:len(copied)])
            self.assertTrue(summary['input'][-1]['content'][0]['text'].endswith('Summarize.'))
        return indices

    def test_summaries_copy_the_call_before_them_on_the_turns_route(self):
        self.model.routes = []
        client = self.start(tools='shell', budget=8192)
        self.turn(client, 'a', 'first: ' + 'x' * 300)
        self.model.call_script = [('shell', {'command': 'seq 1 300'})] * 3
        self.turn(client, 'b', 'script')
        requests = self.requests()
        first, second = [n for n, r in enumerate(requests) if is_summary(r)]
        self.copies(requests[:second])
        # One at the turn's prompt, one inside the turn, each beside a call.
        # The first copies the call before it, on the turn's first routing
        # token, to the server that holds the call's cache. The second is
        # due a boundary after the first was installed: the call between
        # sent the view from before it, so no call sent the view it would
        # copy, and it is a request of its own.
        compacted = [e['data'] for e in self.events(client, 'compacted')]
        self.assertEqual([(c['pinned'] is not None, c['request']['form'], c['request']['beside'])
                          for c in compacted], [(False, 'copy', True), (True, 'own', True)])
        self.assertIsNone(self.model.routes[1])
        self.assertEqual(self.model.routes[first], 'route-2')

    def test_a_summary_copies_the_view_from_before_the_stubs_of_its_boundary(self):
        client = self.client(tools='shell,read',
                             settings={'context_bytes': 16384, 'compact_at': 50, 'compact_keep': 10})
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell', 'read'],
                       compaction_instructions='Summarize.')
        self.turn(client, 'a', 'first: ' + 'x' * 1500)
        self.model.call_script = [('shell', {'command': f'seq {n}0001 {n}0400'}) for n in range(1, 6)]
        self.turn(client, 'b', 'script')
        requests = self.requests()
        index, = self.copies(requests)
        self.assertEqual([e['event'] for e in self.events(client, 'elided', 'compacted')],
                         ['elided', 'elided', 'compacted', 'elided', 'elided'])
        # The boundary stubbed a result the call before it saw whole, then
        # summarized beside its own call: the copy shows that result as the
        # call before did, and the boundary's call sends its stub.
        outputs = lambda r: [i['output'] for i in r['input'] if i.get('type') == 'function_call_output']
        call = self.copied_call(requests, index)
        own = next(r for r in requests[requests.index(call) + 1:] if not is_summary(r))
        copied = outputs(requests[index])
        self.assertEqual(copied, outputs(call)[:len(copied)])
        self.assertFalse(copied[-1].startswith('[tool result elided'))
        self.assertTrue(outputs(own)[len(copied) - 1].startswith('[tool result elided'))

    def test_a_summary_the_budget_forces_copies_the_call_before_it(self):
        # The third result cannot fit beside the first two, so the view is
        # over the budget at that boundary. The forced summary, a catch-up
        # step, still copies the call that sent the first two.
        client = self.start(tools='shell', budget=16384)
        turn = client.request('submit', bot='Bob', request_id='1',
                              prompt='long:2x100,1x700,1x10')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = self.requests()
        index, = self.copies(requests)
        self.assertEqual(requests[index]['input'][:-1], requests[index - 1]['input'])
        compacted, = [e['data'] for e in self.events(client, 'compacted')]
        self.assertTrue(compacted['catch_up'])
        self.assertEqual((compacted['request']['form'], compacted['request']['items']), ('copy', 5))
        self.assertGreater(compacted['request']['estimate']['own'], 4 * compacted['request']['estimate']['copy'])

    def test_a_paced_summary_the_budget_forces_copies_the_same_call_after_a_restart(self):
        # The view the retry reads is still over the budget; the call it
        # copies was not, and the retry sends that call again.
        client = self.start(tools='shell', budget=16384)
        self.model.compaction_refusals = 1
        turn = client.request('submit', bot='Bob', request_id='1',
                              prompt='long:2x100,1x700,1x10')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        client.close(kill=True)
        client = Client(self.binary, self.path / 'state.sqlite', self.url, 'shell',
                        settings={'context_bytes': 16384, 'compact_at': 50})
        self.addCleanup(client.close)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = self.requests()
        paced, retry = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertEqual((self.copies(requests[:retry]), retry), ([paced], paced + 1))
        self.assertEqual(requests[retry], requests[paced])
        compacted, = [e['data'] for e in self.events(client, 'compacted')]
        self.assertTrue(compacted['catch_up'])
        self.assertEqual((compacted['request']['form'], compacted['request']['items']), ('copy', 5))

    def test_a_copy_that_calls_a_tool_is_billed_and_asked_again_on_its_own(self):
        # As Claude Code does: the copy's reply is not installed, and the
        # summary is asked for again at once, without tools.
        self.model.compaction_call = True
        client = self.start()
        for n in range(3):
            self.turn(client, str(n), str(n) * 500)
        client.summarized('Bob')
        requests = self.requests()
        copy, own = [n for n, r in enumerate(requests) if is_summary(r)]
        # Started as a turn ended, it may go beside the next turn's call.
        self.assertGreater(own, copy)
        self.assertEqual(self.copies(requests[:own]), [copy])
        self.assertEqual((requests[own]['tools'], requests[own]['instructions']), ([], 'Summarize.'))
        bot = client.request('inspect', bot='Bob')['result']
        self.assertIsNotNone(bot['compaction'])
        self.assertEqual(bot['tokens_used'], 550)  # three answers and both summaries
        failed = [m for m in client.saved if m.get('event') == 'compaction_failed']
        self.assertEqual([(m['data']['error'], m['data'].get('fallback')) for m in failed], [('compaction_tool_call', True)])
        self.assertEqual(self.events(client, 'tool_started'), [])
        # The event names the request whose summary went in.
        compacted, = self.events(client, 'compacted')
        self.assertEqual((compacted['data']['request']['form'], compacted['data']['request']['items']),
                         ('own', None))

    def test_a_turn_on_another_model_than_the_summarizer_gets_a_request_of_its_own(self):
        self.model.bodies = []
        self.model.models = ('synthetic-model', 'synthetic-large')
        self.model.routes = []
        client = self.start()
        for n in range(3):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=str(n) * 500,
                                  model='openai/synthetic-large')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The last turn summarizes as it ends, on the bot's summarizer.
        client.summarized('Bob')
        requests = self.requests()
        index, = [n for n, r in enumerate(requests) if is_summary(r)]
        summary = requests[index]
        # The bot's summarizer cannot read the cache of the turn's model,
        # nor take its routing token.
        self.assertEqual({r['model'] for r in requests if not is_summary(r)}, {'synthetic-large'})
        self.assertEqual((summary['model'], summary['instructions'], summary['tools']),
                         ('synthetic-model', 'Summarize.', []))
        self.assertTrue(summary['prompt_cache_key'].endswith('-summary'))
        self.assertIsNone(self.model.routes[index])
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        self.assertEqual(self.request_of_its_own(client), self.own_bytes(summary))

    def test_a_turn_back_on_the_summarizer_does_not_copy_a_call_another_model_sent(self):
        self.model.bodies = []
        # The history this turn starts from was sent by the previous turn's
        # model, which the summarizer's cache never saw.
        self.model.models = ('synthetic-model', 'synthetic-large')
        client = self.start()
        # Under the threshold until the last prompt, so that turn summarizes
        # as it starts, before any call of its own.
        for n, size in enumerate((300, 300, 700)):
            model = {'model': 'openai/synthetic-large'} if n < 2 else {}
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=str(n) * size,
                                  **model)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # It summarizes again as it ends, counted once that lands.
        client.summarized('Bob', turn=turn)
        requests = self.requests()
        index, after = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertEqual(after, len(requests) - 1)
        summary = requests[index]
        self.assertEqual(requests[index - 1]['model'], 'synthetic-large')
        self.assertEqual((summary['model'], summary['instructions'], summary['tools']),
                         ('synthetic-model', 'Summarize.', []))
        self.assertEqual(self.request_of_its_own(client, 0), self.own_bytes(summary))

    def test_a_turn_after_one_that_failed_before_a_call_does_not_copy_it(self):
        self.model.bodies = []
        # The previous turn's prompt is stored, but its only request was
        # refused with no usage, so no call sent the history it ends.
        self.model.refused_prompts = {'1' * 600}
        client = self.start()
        for n in range(3):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=str(n) * 600)['result']['message']
            ended = client.finished(turn)['data']
            self.assertEqual(ended['status'], 'failed' if n == 1 else 'completed', ended)
        # The last turn summarizes again as it ends; that one is counted
        # once it lands, so it never races the requests read here.
        client.summarized('Bob', turn=turn)
        requests = self.requests()
        index, after = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertEqual(after, len(requests) - 1)
        self.assertEqual(requests[index - 1]['input'][-1]['content'][0]['text'], '1' * 600)
        summary = requests[index]
        self.assertEqual((summary['instructions'], summary['tools']), ('Summarize.', []))
        self.assertEqual(self.request_of_its_own(client, 0), self.own_bytes(summary))

    def test_a_turn_after_one_that_summarized_and_failed_before_a_call_does_not_copy_it(self):
        self.model.bodies = []
        # The previous turn summarized, took a steer, and its only ordinary
        # request was refused: no call sent the view its summary left.
        self.model.refused_prompts = {'1' * 1200}
        client = self.start()
        # Under the threshold as it ends, so no summary starts after it to
        # race the next turn's: that turn summarizes as it starts.
        self.turn(client, '0', '0' * 300)
        self.requests()
        gate = threading.Event()
        self.model.request_gates = queue.Queue()
        self.model.request_gates.put(gate)
        turn = client.request('submit', bot='Bob', request_id='1', prompt='1' * 1200)['result']['message']
        self.assertTrue(is_summary(self.model.requests.get(timeout=5)))
        steer = client.request('submit', bot='Bob', request_id='s', prompt='steer:go',
                               delivery='steer', expected_turn=turn)['result']['message']
        gate.set()
        self.assertEqual(client.finished(turn)['data']['status'], 'failed')
        self.assertEqual(client.finished(steer)['data'].get('turn'), turn)
        self.turn(client, '2', '2' * 1200)
        requests = self.requests()
        index, = [n for n, r in enumerate(requests) if is_summary(r)]
        self.assertEqual(requests[index - 1]['input'][-1]['content'][0]['text'], 'steer:go')
        summary = requests[index]
        self.assertEqual((summary['instructions'], summary['tools']), ('Summarize.', []))
        self.assertEqual(self.request_of_its_own(client, 1), self.own_bytes(summary))

    def request_of_its_own(self, client, index=None):
        """The one summary's `request`, or the one `index` names: a request
        of its own, priced."""
        compacted = self.events(client, 'compacted')
        compacted, = compacted if index is None else [compacted[index]]
        request = compacted['data']['request']
        self.assertEqual((request['form'], request['items'], request['estimate']['copy']), ('own', None, None))
        return request['estimate']['own']

    def own_bytes(self, summary):
        """What a Responses request of its own sends, as the summary is
        priced: its instructions, its empty tool list, and its input's
        items as they went after the instructions' developer message, read
        from the request's body."""
        body, = [b for b in self.model.bodies if lift_instructions(json.loads(b)) == summary]
        text = body.decode()
        start = text.index('"input":') + len('"input":')
        decoder = json.JSONDecoder()
        _, end = decoder.raw_decode(text, start)
        _, lead = decoder.raw_decode(text, start + 1)
        items = text[lead + 1:end] if text[lead] == ',' else text[lead:end]
        return len(summary['instructions']) + len(json.dumps(summary['tools'])) + len(items.encode()) - 1

    def test_a_summary_by_a_model_without_persistent_mode_asks_at_its_default(self):
        self.model.models = ('gpt-6.3-astra', 'gpt-6.2-astra')
        # Room for the mode's instructions, which go ahead of each turn.
        client = self.start(budget=20480, model='openai/gpt-6.3-astra', effort='persistent',
                            compaction_model='openai/gpt-6.2-astra')
        for n in range(3):
            self.turn(client, str(n), str(n) * 2500)
        client.summarized('Bob')
        requests = self.requests()
        summary, = [r for r in requests if is_summary(r)]
        self.assertEqual(summary['model'], 'gpt-6.2-astra')
        self.assertNotIn('reasoning', summary)
        self.assertEqual({r['reasoning']['effort'] for r in requests if not is_summary(r)}, {'disabled'})
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])

    def test_a_summary_by_another_model_is_a_request_of_its_own(self):
        self.model.bodies = []
        self.model.models = ('synthetic-model', 'synthetic-small')
        client = self.start(compaction_model='openai/synthetic-small')
        for n in range(3):
            self.turn(client, str(n), str(n) * 500)
        client.summarized('Bob')
        summary, = [r for r in self.requests() if is_summary(r)]
        self.assertEqual((summary['model'], summary['instructions'], summary['tools']),
                         ('synthetic-small', 'Summarize.', []))
        self.assertTrue(summary['prompt_cache_key'].endswith('-summary'))
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        self.assertEqual(self.request_of_its_own(client), self.own_bytes(summary))
