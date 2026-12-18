"""A view the provider refuses as past the model's window is summarized and
sent once more, as Pi Durable compacts and asks again; a second refusal ends
the turn on it, and the bot's next turn summarizes before its first call, as
Codex marks the window full. Only the providers' typed signals count."""
import json
import os
import unittest

from bench.runtime_client import Client
from bench.targets import clean_env
from tests.test_runtime import AnthropicModel, ModelFixture, is_summary

class Overflow:
    """What every family's tests share: a history, then a refused view."""

    def drain(self):
        sent = []
        while not self.model.requests.empty():
            sent.append(self.model.requests.get_nowait())
        return sent

    def history(self, client, bot, turns=6, size=2000):
        self.assertIn('result', client.request('create', bot=bot, workspace=str(self.path),
                                               compaction_instructions='Summarize.'))
        for n in range(turns):
            turn = client.request('submit', bot=bot, request_id=str(n),
                                  prompt=f'{n}:' + 'x' * size)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertFalse(any(is_summary(r) for r in self.drain()))

    def events(self, client, bot, turn, name):
        events = client.request('events', bot=bot, after=0, limit=256)['result']['events']
        return [e['data'] for e in events if e['event'] == name and e['turn'] == turn]

    def refused_then_summarized(self, client, bot, form):
        """The first view is refused: one summary, then the call once more,
        on the smaller view, and the turn completes."""
        refusals = [form]
        self.model.context_full = lambda request, *_: refusals.pop() if refusals else None
        turn = client.request('submit', bot=bot, request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual(end['status'], 'completed', end)
        sent = self.drain()
        self.assertEqual([is_summary(r) for r in sent], [False, True, False])
        self.assertLess(len(json.dumps(sent[2])), len(json.dumps(sent[0])))
        retry, = self.events(client, bot, turn, 'retry')
        self.assertEqual((retry['error'], retry['compact'], retry['delay_ms']),
                         ('provider_context_full', True, 0))
        compacted, = self.events(client, bot, turn, 'compacted')
        self.assertEqual(compacted['trigger']['reason'], 'context_full')
        return turn


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class ResponsesContextFullTests(Overflow, ModelFixture):
    def test_a_refused_view_is_summarized_and_sent_once_more(self):
        client = self.client()
        for bot, form in (('Bob', 'http'), ('Ann', 'stream')):
            with self.subTest(form=form):
                self.model.context_full = None
                self.history(client, bot)
                self.refused_then_summarized(client, bot, form)

    def test_a_second_refusal_ends_the_turn_and_the_next_turn_summarizes_first(self):
        client = self.client()
        # Turns small enough that a second summary finds some to take.
        self.history(client, 'Bob', turns=16, size=500)
        self.model.context_full = lambda request, user: 'http'
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        # Refused, summarized, refused again: once more, never a loop.
        self.assertEqual([is_summary(r) for r in self.drain()], [False, True, False])
        self.assertEqual(len(self.events(client, 'Bob', turn, 'retry')), 1)
        # The window counts as full from that view on: the next turn
        # summarizes before its call, which then fits.
        self.model.context_full = None
        turn = client.request('submit', bot='Bob', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual(end['status'], 'completed', end)
        sent = self.drain()
        self.assertEqual([is_summary(r) for r in sent], [True, False])
        compacted, = self.events(client, 'Bob', turn, 'compacted')
        self.assertEqual(compacted['trigger']['reason'], 'bytes')

    def test_a_second_refusal_after_a_park_still_ends_the_turn(self):
        client = self.client()
        self.history(client, 'Bob')
        # Refused, summarized, parked on a rate limit, then refused again:
        # the park keeps that the call already went once more.
        calls = []

        def refuse(request, user):
            calls.append(request)
            return None if len(calls) == 2 else 'http'
        self.model.context_full = refuse
        parks = [True]
        self.model.pace = lambda request, user: bool(parks) and parks.pop()
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False, True, False, False])
        self.assertEqual(len(self.events(client, 'Bob', turn, 'turn_paced')), 1)
        self.assertEqual(len(self.events(client, 'Bob', turn, 'compacted')), 1)
        retries = self.events(client, 'Bob', turn, 'retry')
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_context_full'])

    def test_a_summary_parked_on_a_rate_limit_still_comes_before_the_call_goes_once_more(self):
        # The token threshold off, so only the kept refusal summarizes as
        # the turn resumes; the call is refused twice, so the turn ends on
        # the second refusal after one summary.
        client = self.client(settings={'compact_tokens': 0})
        self.history(client, 'Bob')
        calls = []

        def refuse(request, user):
            calls.append(request)
            return 'http' if len(calls) <= 2 else None
        self.model.context_full = refuse
        self.model.compaction_refusals = 1
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False, True, True, False])
        self.assertEqual(len(self.events(client, 'Bob', turn, 'turn_paced')), 1)
        retries = self.events(client, 'Bob', turn, 'retry')
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_context_full'])

    def test_a_refusal_waiting_on_its_summary_outlasts_a_start_without_its_provider(self):
        # Parked on the summary's rate limit; a start without the bot's
        # provider holds the turn and parks it again; the next start with
        # it still summarizes first, and the call goes only once more.
        provider = ('--provider', f'changed=responses,{self.url}')
        client = self.client(extra=provider, settings={'compact_tokens': 0})
        self.assertIn('result', client.request('create', bot='Bob', workspace=str(self.path),
                                               model='changed/synthetic-model',
                                               compaction_instructions='Summarize.'))
        for n in range(6):
            turn = client.request('submit', bot='Bob', request_id=str(n),
                                  prompt=f'{n}:' + 'x' * 2000)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.drain()
        calls = []

        def refuse(request, user):
            calls.append(request)
            return 'http' if len(calls) <= 2 else None
        self.model.context_full = refuse
        self.model.compaction_refusals, self.model.compaction_retry_after = 1, '1'
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        client.close(kill=True)
        client = self.client()
        client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn
                       and (e['data'].get('blocked') or {}).get('code') == 'provider_unavailable')
        client.close(kill=True)
        client = self.client(extra=provider)
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False, True, True, False])
        retries = self.events(client, 'Bob', turn, 'retry')
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_context_full'])

    def test_a_bot_with_its_token_threshold_off_still_summarizes_a_refused_view(self):
        # Its byte budget alone would keep the whole view; the summary keeps
        # shares of the view the provider refused instead.
        client = self.client(settings={'compact_tokens': 0})
        self.history(client, 'Bob')
        self.refused_then_summarized(client, 'Bob', 'http')

    def test_a_bot_with_nothing_to_summarize_ends_the_turn_on_the_refusal(self):
        client = self.client()
        self.history(client, 'Bob', turns=0)
        self.model.context_full = lambda request, user: 'http'
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False])
        self.assertEqual(self.events(client, 'Bob', turn, 'compacted'), [])

    def test_a_400_that_outlasts_a_summary_ends_the_turn_and_is_not_taken_for_a_full_window(self):
        # A 400 that is not about size, refused whatever the request: sent
        # without the replayed reasoning, then summarized and sent once
        # more, then the turn ends on the 400.
        client = self.client()
        self.history(client, 'Bob', turns=16, size=500)
        self.model.refused_prompts = {'go'}
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_http_400'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False, False, True, False])
        retries = self.events(client, 'Bob', turn, 'retry')
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_http_400'])
        # Nothing of it is kept as the window's size: the next turn goes
        # without a summary first.
        self.model.refused_prompts = set()
        turn = client.request('submit', bot='Bob', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual(end['status'], 'completed', end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False])

    def test_a_400_whose_summary_parks_keeps_its_recovery_across_the_park(self):
        # The summary after the 400 parks on a rate limit: as the turn
        # resumes it summarizes, the call goes once more, and its 400 ends
        # the turn with no second withheld resend.
        client = self.client(settings={'compact_tokens': 0})
        self.history(client, 'Bob', turns=16, size=500)
        self.model.refused_prompts = {'go'}
        self.model.compaction_refusals = 1
        turn = client.request('submit', bot='Bob', request_id='go', prompt='go')['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_http_400'), end)
        self.assertEqual([is_summary(r) for r in self.drain()], [False, False, True, True, False])
        self.assertEqual(len(self.events(client, 'Bob', turn, 'turn_paced')), 1)
        retries = self.events(client, 'Bob', turn, 'retry')
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_http_400'])
        self.model.refused_prompts = set()
        turn = client.request('submit', bot='Bob', request_id='next', prompt='next')['result']['message']
        self.assertEqual(client.finished(turn, timeout=30)['data']['status'], 'completed')
        self.assertEqual([is_summary(r) for r in self.drain()], [False])


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class AnthropicContextFullTests(Overflow, ModelFixture):
    handler = AnthropicModel

    def client(self, **_):
        client = Client(self.binary, self.path / 'state.sqlite', self.url,
                        tools='echo,shell', provider='anthropic', family='anthropic',
                        model='synthetic-claude', key_env='ANTHROPIC_TEST_KEY',
                        env={**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'})
        self.addCleanup(client.close)
        return client

    def test_a_reply_cut_at_the_window_or_a_request_past_the_size_limit_is_summarized_and_sent_again(self):
        client = self.client()
        for bot, form in (('Bob', 'stop'), ('Ann', '413')):
            with self.subTest(form=form):
                self.model.context_full = None
                self.history(client, bot)
                self.refused_then_summarized(client, bot, form)



@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class WindowLimitTests(ModelFixture):
    """The model's window is the input limit (Nov 30 item 8): a view, or a
    summary request with a place to cut inside it, goes only within 95% of
    it, Codex's usable window, by the bot's last call's bytes a token. A
    model that refuses a prompt past its window in words alone, as
    Anthropic and Bedrock do, never sees one."""
    WINDOW = 60_000

    def setUp(self):
        super().setUp()
        # A byte a token, and past the window a 400 naming no code.
        self.model.bytes_per_token, self.model.refuse_past = 1, self.WINDOW

    def lead(self, window=None, turns=2, size=2000, **create):
        client = self.client(tools='shell',
                             settings={'context_windows': {'openai/*': window or self.WINDOW}})
        client.request('create', bot='Lead', workspace=str(self.path), tools=['shell'],
                       compaction_instructions='Summarize.', **create)
        for n in range(turns):
            turn = client.request('submit', bot='Lead', request_id=f'h{n}',
                                  prompt=f'{n}:' + 'h' * size)['result']['message']
            self.assertEqual(client.finished(turn, timeout=30)['data']['status'], 'completed')
        return client

    def sent(self):
        sent = []
        while not self.model.requests.empty():
            sent.append(self.model.requests.get_nowait())
        return sent

    def healthy(self, client, sent):
        """Nothing went past the window or was refused, and no summary
        failed."""
        self.assertEqual(getattr(self.model, 'refused_long', 0), 0)
        self.assertLessEqual(max(len(json.dumps(r)) for r in sent), self.WINDOW)
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        self.assertFalse([e for e in events if e['event'] in ('compaction_failed', 'retry')])
        return [e['data'] for e in events if e['event'] == 'compacted']

    def test_a_burst_of_messages_past_the_window_heals_on_the_next_call(self):
        # A lead's slow call, and meanwhile twelve 8 KB notes, half again
        # the window: they join at one boundary, after which the summary
        # takes the older notes too, cut between two of them, and the call
        # goes within the window. No turn fails.
        calls = []

        def respond(request, user):
            if user != 'go' or is_summary(request):
                return None
            calls.append(request)
            return [['shell', {'command': 'sleep 2', 'timeout_ms': 5000}]] if len(calls) == 1 else 'done'
        self.model.respond = respond
        client = self.lead()
        turn = client.request('submit', bot='Lead', request_id='go', prompt='go')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn, timeout=30)
        notes = [client.request('submit', bot='Lead', request_id=f'n{n}', delivery='steer',
                                expected_turn=turn,
                                prompt=f'steer: note {n} ' + 'n' * 8000)['result']['message']
                 for n in range(12)]
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        self.assertEqual({client.finished(n)['data']['status'] for n in notes}, {'taken'})
        sent = self.sent()
        compacted = self.healthy(client, sent)
        self.assertTrue(compacted)
        # The newest note goes to the model whole, after the prompt.
        work = [r for r in sent if not is_summary(r)]
        texts = [i['content'][0]['text'] for i in work[-1]['input'] if i.get('role') == 'user']
        self.assertIn('go', texts)
        self.assertTrue(texts[-1].startswith('steer: note 11 '))

    def test_a_bot_already_past_the_window_recovers_on_its_next_message(self):
        # A history of 90 KB on a window that held it, then the window is
        # the 60,000 tokens the model takes: the bot's next message
        # summarizes in requests that fit, oldest first, and goes on.
        self.model.refuse_past = None
        client = self.lead(window=400_000, turns=9, size=10_000)
        self.sent()
        client.request('configure', bot='Lead', settings={'context_windows': {'openai/*': self.WINDOW}})
        self.model.refuse_past = self.WINDOW
        turn = client.request('submit', bot='Lead', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        compacted = self.healthy(client, self.sent())
        self.assertTrue(compacted)

    def test_a_summary_asked_for_on_a_bot_past_the_window_succeeds(self):
        # As `agent compact` asks: the summary goes in requests that fit.
        self.model.refuse_past = None
        client = self.lead(window=400_000, turns=9, size=10_000)
        self.sent()
        client.request('configure', bot='Lead', settings={'context_windows': {'openai/*': self.WINDOW}})
        self.model.refuse_past = self.WINDOW
        self.assertFalse(client.request('compact', bot='Lead')['result']['duplicate'])
        turn = client.request('submit', bot='Lead', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        compacted = self.healthy(client, self.sent())
        self.assertIn('requested', [c['trigger']['reason'] for c in compacted])

    def test_a_summary_has_the_room_its_own_request_leaves(self):
        # A bot with 30 KB of instructions and 28 KB messages: no message
        # fits beside the bot's instructions in a summary sized as the
        # view, but each fits the summarizer's own request, which sends
        # its instructions instead.
        self.model.refuse_past = None
        client = self.lead(window=400_000, turns=3, size=28_000, instructions='i' * 30_000)
        self.sent()
        client.request('configure', bot='Lead', settings={'context_windows': {'openai/*': self.WINDOW}})
        self.model.refuse_past = self.WINDOW
        turn = client.request('submit', bot='Lead', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        compacted = self.healthy(client, self.sent())
        self.assertTrue(compacted)

    def test_a_summary_has_the_room_of_its_own_models_window(self):
        # A bot moved to a 60,000-token model with 80 KB turns behind it,
        # its summarizer a 400,000-token model: each turn goes to the
        # summarizer whole, as its window takes it.
        self.model.refuse_past, self.model.models = None, ('synthetic-model', 'big')
        client = self.lead(window=1_000_000, turns=2, size=80_000, compaction_model='openai/big')
        self.sent()
        client.request('configure', bot='Lead', settings={'context_windows': {
            'openai/big': 400_000, 'openai/*': self.WINDOW}})
        self.model.refuse_past = lambda request: 400_000 if request['model'] == 'big' else self.WINDOW
        turn = client.request('submit', bot='Lead', request_id='next', prompt='next')['result']['message']
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        sent = self.sent()
        self.assertEqual(getattr(self.model, 'refused_long', 0), 0)
        self.assertLessEqual(max(len(json.dumps(r)) for r in sent if r['model'] != 'big'), self.WINDOW)
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        self.assertFalse([e for e in events if e['event'] in ('compaction_failed', 'retry')])
        self.assertTrue([e for e in events if e['event'] == 'compacted'])

    def test_a_view_no_summary_can_fit_is_not_sent(self):
        # A bot with no summarizer, whose one message alone is past the
        # window: the turn ends as a full window, with no call made.
        client = self.client(tools='shell', settings={'context_windows': {'openai/*': self.WINDOW}})
        client.request('create', bot='Lead', workspace=str(self.path), tools=['shell'])
        turn = client.request('submit', bot='Lead', request_id='0', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn, timeout=30)['data']['status'], 'completed')
        self.sent()
        turn = client.request('submit', bot='Lead', request_id='1',
                              prompt='x' * (self.WINDOW + 1000))['result']['message']
        end = client.finished(turn, timeout=30)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
        self.assertEqual(self.sent(), [])

    def test_a_turn_past_its_item_limit_ends_on_that_limit(self):
        # Astra's 0.11.3 repro: five tiny echo calls against a four-item
        # limit, on a window their bytes come nowhere near. The turn ends on
        # the item limit it is past, not as a full window; with room for
        # the items, the same turn completes on the same window.
        calls = []

        def respond(request, user):
            if user != 'go':
                return None
            calls.append(request)
            return [['echo', {'text': str(n)}] for n in range(5)] if len(calls) == 1 else 'done'
        self.model.respond = respond
        for items, ended, answered in ((4, ('failed', 'context_limit'), 1),
                                       (16, ('completed', None), 2)):
            with self.subTest(context_items=items):
                calls.clear()
                client = self.client(settings={'context_windows': {'openai/*': self.WINDOW},
                                               'context_items': items})
                bot = f'Lead{items}'
                client.request('create', bot=bot, workspace=str(self.path))
                turn = client.request('submit', bot=bot, request_id='go', prompt='go')['result']['message']
                end = client.finished(turn, timeout=30)['data']
                client.close()
                self.assertEqual((end['status'], end.get('error')), ended, end)
                self.assertEqual(len(calls), answered)
                self.assertLess(max(len(json.dumps(r)) for r in self.sent()), self.WINDOW // 10)

    def test_a_bot_sets_the_share_of_the_window_it_may_send(self):
        # A 40 KB message on a 60,000-token window: within Codex's 95%, it
        # goes; at 50%, it is past the usable window, so it does not.
        for percent, sent in ((None, True), (50, False)):
            with self.subTest(usable_window_percent=percent):
                settings = {'context_windows': {'openai/*': self.WINDOW}}
                if percent:
                    settings['usable_window_percent'] = percent
                client = self.client(tools='shell', settings=settings)
                bot = f'Lead{percent}'
                client.request('create', bot=bot, workspace=str(self.path), tools=['shell'])
                expected = 95 if percent is None else percent
                record = client.request('inspect', bot=bot)['result']
                self.assertEqual(record['settings']['usable_window_percent'], expected)
                turn = client.request('submit', bot=bot, request_id='0', prompt='hello')['result']['message']
                self.assertEqual(client.finished(turn, timeout=30)['data']['status'], 'completed')
                self.sent()
                turn = client.request('submit', bot=bot, request_id='1',
                                      prompt='x' * 40_000)['result']['message']
                end = client.finished(turn, timeout=30)['data']
                if sent:
                    self.assertEqual(end['status'], 'completed', end)
                    self.assertEqual(len(self.sent()), 1)
                else:
                    self.assertEqual((end['status'], end['error']), ('failed', 'provider_context_full'), end)
                    self.assertEqual(self.sent(), [])
                client.close()
        error = self.client().request('create', bot='Bad', workspace=str(self.path),
                                      settings={'usable_window_percent': 0})['error']
        self.assertEqual(error, 'invalid_setting')


if __name__ == '__main__':
    unittest.main()


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class UntypedRefusalTests(ModelFixture):
    """A provider that refuses a prompt too long with a 400 naming no code,
    as Anthropic and Bedrock do, after the bot's bytes a token misled its
    estimate (Dec 3 feedback: leads failed every turn on it). The turn
    summarizes and sends once more, and the bot's turns after it go on."""
    WINDOW = 20_000

    def setUp(self):
        super().setUp()
        # Ordinary text at 4 bytes a token for the request's model, and
        # '#' (dense content: JSON, hashes, base64) at 2; past the window,
        # a 400 naming no code.
        self.per_model = {'synthetic-model': 4.0}

        def tokens(request):
            text = json.dumps(request)
            dense = text.count('#')
            return int((len(text) - dense) / self.per_model.get(request['model'], 4.0) + dense / 2)
        self.model.tokens, self.model.refuse_past = tokens, self.WINDOW
        self.model.models = ('synthetic-model', 'synthetic-model-b')

    def lead(self):
        client = self.client(settings={'context_windows': {'openai/*': self.WINDOW},
                                       'compact_tokens': 0})
        client.request('create', bot='Lead', workspace=str(self.path),
                       compaction_instructions='Summarize.')
        for n in range(20):
            turn = client.request('submit', bot='Lead', request_id=f'h{n}',
                                  prompt=f'{n}:' + 'h' * 2000)['result']['message']
            self.assertEqual(client.finished(turn, timeout=30)['data']['status'], 'completed')
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        return client

    def recovers(self, client, prompt):
        """The turn past the window summarizes once and completes; the next
        turns complete with nothing refused."""
        turn = client.request('submit', bot='Lead', request_id='past',
                              prompt=prompt)['result']['message']
        end = client.finished(turn, timeout=60)['data']
        self.assertEqual(end['status'], 'completed', end)
        events = client.request('events', bot='Lead', after=0, limit=256)['result']['events']
        retries = [e['data'] for e in events if e['event'] == 'retry' and e['turn'] == turn]
        self.assertEqual([r['error'] for r in retries if r.get('compact')], ['provider_http_400'])
        self.assertTrue([e for e in events if e['event'] == 'compacted' and e['turn'] == turn])
        refused = getattr(self.model, 'refused_long', 0)
        for n in range(3):
            turn = client.request('submit', bot='Lead', request_id=f'next{n}',
                                  prompt=f'next {n}')['result']['message']
            end = client.finished(turn, timeout=60)['data']
            self.assertEqual(end['status'], 'completed', end)
        self.assertEqual(getattr(self.model, 'refused_long', 0), refused)

    def test_content_denser_than_the_history_recovers(self):
        # The estimate reads the dense message at the history's 4 bytes a
        # token; the provider counts it at 2.
        self.recovers(self.lead(), 'dense:' + '#' * 22_000)

    def test_a_model_with_a_denser_tokenizer_recovers(self):
        # The history counted at 4 bytes a token, then the lead moves to a
        # model whose tokenizer takes 2: the old model's ratio misleads.
        client = self.lead()
        self.per_model['synthetic-model-b'] = 2.0
        client.request('configure', bot='Lead', model='openai/synthetic-model-b')
        self.recovers(client, 'switched: ' + 'm' * 4_000)
