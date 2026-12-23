"""Actual Rust process, disk recovery, provider transport, and tool loop."""
from contextlib import closing
import hashlib
import http.server
import json
import os
from pathlib import Path
import queue
import re
import signal
import socket
import sqlite3
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

from bench.targets import clean_env
from bench.runtime_client import PROTECTING, Client, node_item, poll, serve_args

# Longer than 256 bytes, with text a shell would run if pasted unquoted.
# Settings for a bot whose tests read its requests as the scripted model
# writes them, item by item or byte by byte: its permissions block, which
# tests/test_permissions_block.py covers, left out, as Codex's own tests
# turn off `include_permissions_instructions` where they read other items.
UNTOLD = {'include_permissions_instructions': False}

ODD_CALL_ID = "odd $(touch pwned) 'x'\n" + 'L' * 300


def alive(pid):
    """An exited child can still answer signal zero until init reaps it."""
    import psutil
    try:
        return psutil.Process(pid).status() != psutil.STATUS_ZOMBIE
    except psutil.NoSuchProcess:
        return False


def input_tokens(server, request):
    """What the provider counts for a request: 100, or with
    `bytes_per_token` set, its encoded size in those, or what a `tokens`
    function counts, as a tokenizer reading the content does."""
    tokens = getattr(server, 'tokens', None)
    if tokens:
        return tokens(request)
    per = getattr(server, 'bytes_per_token', None)
    return len(json.dumps(request)) // per if per else 100


def is_summary(request):
    """A summary request in either form: a copy of the bot's call, or a
    request of its own over a span. Both end in the compaction request. A
    request for a digest of a tool result, which ends in the digest
    request, is answered as one too."""
    items = request.get('input') or request.get('messages') or []
    content = items[-1].get('content') if items else None
    if not (isinstance(content, list) and bool(content) and items[-1].get('role') == 'user'):
        return False
    text = content[-1].get('text', '')
    return text.startswith('[compaction request]') or is_digest(request)


def is_digest(request):
    """A request for a digest of a tool result too large for a summary
    request with the rest of its round."""
    items = request.get('input') or request.get('messages') or []
    content = items[-1].get('content') if len(items) == 1 else None
    return (isinstance(content, list) and bool(content)
            and '\n[digest request] ' in content[-1].get('text', ''))

def read_body(handler):
    """The request's body, or None when the daemon stopped while sending
    it, as one a test closes mid-upload does: no request arrived."""
    length = int(handler.headers['Content-Length'])
    body = handler.rfile.read(length)
    if len(body) < length:
        handler.close_connection = True
        return None
    return body

def lift_instructions(request):
    """A Responses request sends its bot's instructions as the input's
    first, developer, message; tests read them as `instructions`, and the
    input as the history after them."""
    items = request.get('input')
    if isinstance(items, list) and items and items[0].get('role') == 'developer':
        request['instructions'] = items.pop(0)['content'][0]['text']
    return request

class Model(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_GET(self):
        # A listing only when a test gives the model a context window.
        window = getattr(self.server, 'context_window', None)
        if not self.path.endswith('/models') or window is None:
            self.send_response(404)
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        models = getattr(self.server, 'models', None) or ('synthetic-model',)
        names = getattr(self.server, 'model_names', {})
        tiers = getattr(self.server, 'service_tiers', {})
        listed = [{'id': m, 'context_window': window} | ({'display_name': names[m]} if m in names else {})
                  | ({'service_tiers': [{'id': t} for t in tiers[m]]} if m in tiers else {})
                  for m in models]
        body = json.dumps({'data': listed}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        try:
            body = read_body(self)
            if body is None:
                return
            request = lift_instructions(json.loads(body))
            self.server.requests.put(request)
            if hasattr(self.server, 'bodies'):
                self.server.bodies.append(body)
            if hasattr(self.server, 'hold_after_summary'):
                # Work calls sent after the first summary, or just before
                # it, beside it, wait for the test.
                if is_summary(request):
                    self.server.summarized = True
                elif time.sleep(.1) or getattr(self.server, 'summarized', False):
                    self.server.hold_after_summary.wait(timeout=10)
            if hasattr(self.server, 'timeline'):
                # When each request arrived, and for a summary, when it ended
                # after `summary_delay`.
                started = time.monotonic()
                if is_summary(request):
                    self.server.summarizing = True
                    time.sleep(getattr(self.server, 'summary_delay', 0))
                    self.server.summarizing = False
                self.server.timeline.append((is_summary(request), started, time.monotonic()))
            if hasattr(self.server, 'request_gates'):
                try:
                    gate = self.server.request_gates.get_nowait()
                except queue.Empty:
                    pass
                else:
                    gate.wait(timeout=5)
            if hasattr(self.server, 'routes'):
                # Sticky routing: a fresh token on every response; the client
                # should keep the first of its turn.
                self.server.routes.append(self.headers.get('x-codex-turn-state'))
            if hasattr(self.server, 'expected_authorization'):
                self.server.auth_checks.append(self.headers.get('Authorization') == self.server.expected_authorization)
            if hasattr(self.server, 'limited_keys'):
                # Accounts by key: each request's, and a 429 for every
                # request on a limited one.
                key = self.headers.get('Authorization')
                self.server.keys.append(key)
                if key in self.server.limited_keys:
                    body = getattr(self.server, 'limited_body', b'{"error":{"message":"try later"}}')
                    self.send_response(429)
                    self.send_header('Content-Type', 'application/json')
                    self.send_header('Content-Length', str(len(body)))
                    self.send_header('Retry-After', '2')
                    self.end_headers()
                    self.wfile.write(body)
                    return
            if getattr(self.server, 'reject_compaction', False) and is_summary(request):
                body = b'{"error":{"message":"synthetic compaction refusal"}}'
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if refusal := getattr(self.server, 'effort_refusal', None):
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(refusal)))
                self.end_headers()
                self.wfile.write(refusal)
                return
            refused = getattr(self.server, 'refused_reasoning', None)
            if refused and any(i.get('type') == 'reasoning' and i.get('encrypted_content') == refused
                               for i in request.get('input', [])):
                # A provider that can no longer read a reasoning item's state.
                body = b'{"error":{"message":"invalid encrypted view"}}'
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if is_summary(request) and len(body) > getattr(self.server, 'summary_window', len(body)):
                # A summary or digest request past the summarizer's window,
                # as `summary_window` bytes: refused with OpenAI's code, as
                # Bedrock Mantle refuses it too, or (`summary_refusal`
                # 'words') in words alone, a 400 naming no code.
                self.server.refused_summaries = getattr(self.server, 'refused_summaries', []) + [len(body)]
                error = {'message': 'Your input exceeds the context window of this model.',
                         'type': 'invalid_request_error'}
                if getattr(self.server, 'summary_refusal', 'code') == 'code':
                    error['code'] = 'context_length_exceeded'
                answer = json.dumps({'error': error}).encode()
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)
                self.wfile.flush()
                return
            refused = is_summary(request) and getattr(self.server, 'compaction_refusals', 0)
            if refused and is_digest(request) and getattr(self.server, 'digests_first', 0):
                # Digests answered before the refusals start.
                self.server.digests_first -= 1
                refused = False
            if refused:
                self.server.compaction_refusals -= 1
                body = b'{"error":{"message":"synthetic compaction rate limit"}}'
                self.send_response(429)
                self.send_header('Content-Length', str(len(body)))
                # Exhaust retries quickly, then force the ordinary call to park.
                last = getattr(self.server, 'compaction_retry_after', '0.4')
                self.send_header('Retry-After', last if self.server.compaction_refusals == 0 else '0.001')
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            assert self.path == '/v1/responses'
            assert request['model'] in getattr(self.server, 'models', ('synthetic-model',))
            texts = [i['content'][0]['text'] for i in request['input'] if i.get('role') == 'user']
            # A `steer:` message joins the running task, which its prompt drives.
            user = next((t for t in reversed(texts) if not t.startswith('steer:')), texts[-1])
            # An automation's message comes after its one-line header.
            if user.startswith('[automation ') and '\n' in user:
                user = user.split('\n', 1)[1]
            # Past the model's window, as `context_full` says for a work
            # call: a 400 naming OpenAI's code, or (`stream`) a failed
            # response with it.
            full = getattr(self.server, 'context_full', None)
            full = full(request, user) if full and not is_summary(request) else None
            # A request past `refuse_past` tokens, as `input_tokens` counts
            # them, summary or not: refused in words alone, as Anthropic and
            # Bedrock refuse a prompt too long, a 400 naming no code. A
            # function gives the window of the request's model.
            window = getattr(self.server, 'refuse_past', None)
            window = window(request) if callable(window) else window
            if window and input_tokens(self.server, request) > window:
                full = 'words'
            if full == 'words':
                body = json.dumps({'error': {
                    'message': 'prompt is too long', 'type': 'invalid_request_error'}}).encode()
                self.server.refused_long = getattr(self.server, 'refused_long', 0) + 1
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if full == 'http':
                body = json.dumps({'error': {
                    'message': 'Your input exceeds the context window of this model.',
                    'type': 'invalid_request_error', 'param': 'input',
                    'code': 'context_length_exceeded'}}).encode()
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if user in getattr(self.server, 'unauthorized_prompts', ()):
                # A key the provider refuses: the person's to fix.
                body = b'{"error":{"message":"synthetic bad key"}}'
                self.send_response(401)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if user in getattr(self.server, 'refused_prompts', ()):
                # A refusal with no usage: the turn fails without a model round.
                body = b'{"error":{"message":"synthetic refusal"}}'
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            attempts = getattr(self.server, 'attempts', {})
            attempt = attempts[user] = attempts.get(user, 0) + 1
            self.server.attempts = attempts
            # When each attempt reached the model, by this process's clock.
            arrived = getattr(self.server, 'arrived', {})
            arrived[user, attempt] = time.monotonic()
            self.server.arrived = arrived
            pace_at = getattr(self.server, 'pace_at', None)
            pace = getattr(self.server, 'pace', None)
            if not is_summary(request) and (
                    (pace_at is not None
                     and sum(i.get('type') == 'function_call_output' for i in request['input']) >= pace_at)
                    or (pace and pace(request, user))):
                # Once, after that many results, or when `pace` says: a 429
                # that parks the turn. A turn parks only on a pool closed
                # for MIN_PARK (250 ms) when its next call comes up, after
                # the retry's store writes, so the wait leaves room for them.
                self.server.pace_at = None
                body = b'{"error":{"message":"try later"}}'
                self.send_response(429)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.send_header('Retry-After', '1')
                self.end_headers()
                self.wfile.write(body)
                return
            if user == 'tool:park-rounds' and (attempt <= 8 or attempt == 10):
                body = b'{"error":{"message":"try later"}}'
                self.send_response(429 if attempt <= 8 else 503)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                if attempt <= 8:
                    self.send_header('Retry-After', '0.3')
                self.end_headers()
                self.wfile.write(body)
                return
            if ((user.startswith(('flaky:', 'origin:', 'limited:', 'waitretry:', 'busy:')) and attempt == 1)
                    or (user.startswith('outage:') and attempt <= int(user.split(':')[1]))
                    or user.startswith('limited-forever:') or (user == 'tool:limited' and attempt == 2)):
                # Transport-level refusals: a 503 or a CDN's 520 the next
                # attempt clears, a 429 with Retry-After (for tool:limited, on
                # the call after the tool), or a 429 that never lifts.
                body = json.dumps({'error': {'message': 'try later'}}).encode()
                self.send_response(520 if user.startswith('origin:') else
                                   503 if user.startswith(('flaky:', 'waitretry:', 'outage:', 'busy:')) else 429)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                if user.startswith('busy:'):
                    # A 503 that says when to come back.
                    self.send_header('Retry-After', '0.7')
                elif not user.startswith(('flaky:', 'origin:', 'waitretry:', 'outage:')):
                    delays = getattr(self.server, 'retry_delays', ['0.05'])
                    self.send_header('Retry-After', delays[min(attempt - 1, len(delays) - 1)])
                self.end_headers()
                self.wfile.write(body)
                return
            if user == 'flaky:gate':
                self.server.gate_entered.set()
                self.server.release_headers.wait(timeout=5)
            if user == 'gate':
                self.server.release_headers.wait(timeout=5)
            if user == 'wait':
                time.sleep(5)
            if user == 'burst':
                time.sleep(.3)  # Allow the CLI to attach its live follower.
            if user == 'slow':
                time.sleep(.5)
            last = request['input'][-1]
            if user.startswith('waitgate:') and last.get('type') == 'function_call_output':
                self.server.wait_resumed.put(request['instructions'])
                self.server.release_waiters.wait(timeout=5)
            if user.startswith('budget:'):
                count = sum(i.get('type') == 'function_call' for i in request['input']) + 1
                text = '' if count <= 205 else 'done'
                output = ([{'type': 'function_call', 'name': 'wait', 'call_id': f'budget-{count}',
                            'arguments': json.dumps({'handles': [user[7:] if count == 100 else 'proc:999']})}]
                          if count <= 205 else [{'type': 'message', 'role': 'assistant',
                                                 'content': [{'type': 'output_text', 'text': text}]}])
            elif (respond := getattr(self.server, 'respond', None)) and (said := respond(request, user)) is not None:
                # A test's own model: calls as [[name, arguments], ...], each
                # with its call id after if not NAME-N, or an answer in words.
                text = '' if isinstance(said, list) else said
                # Text arguments make a custom tool's call.
                output = ([{'type': 'custom_tool_call', 'name': name, 'call_id': (id or [f'{name}-{n + 1}'])[0],
                            'input': arguments} if isinstance(arguments, str) else
                           {'type': 'function_call', 'name': name, 'call_id': (id or [f'{name}-{n + 1}'])[0],
                            'arguments': json.dumps(arguments)} for n, (name, arguments, *id) in enumerate(said)]
                          if isinstance(said, list) else
                          [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': said}]}])
            elif getattr(self.server, 'task_script', None) is not None:
                # A scripted agent: one shell command a model call, then an
                # answer quoting every throughput the last result reported,
                # each with its close.
                step = self.server.task_step
                if not is_summary(request):
                    self.server.task_step += 1
                text = ''
                if step < len(self.server.task_script):
                    output = [{'type': 'function_call', 'name': 'shell', 'call_id': f'task-{step}',
                               'arguments': json.dumps({'command': self.server.task_script[step]})}]
                else:
                    found = re.findall(r'(?:close (\S+) )?throughput: ([0-9]+)', last.get('output', ''))
                    numbers = ', '.join(f'{close} {number}'.strip() for close, number in found)
                    text = f"Done. make bench reports throughput: {numbers or '?'} rows/s."
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif last.get('type') == 'function_call_output' and user.startswith('bgwait:') and '"handle"' in last['output']:
                # Second step of a start-then-wait turn: park on the process handle.
                text = ''
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': [json.loads(last['output'])['handle']]})}]
            elif user.startswith('long:'):
                # One long task: a shell call a round, each result about
                # 11 KiB and each appending its round to rounds.log, then a
                # read of the first elided result, then done.
                # `long:COUNTxLINES,...` sets each round's lines instead.
                # Progress is the newest call since the prompt: a cut inside
                # the turn summarizes older rounds but keeps the prompt.
                start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                            and not i['content'][0]['text'].startswith('steer:'))
                calls = [i for i in request['input'][start:] if i.get('type') == 'function_call']
                done = max((int(c['call_id'][5:]) + 1 for c in calls if c['call_id'][5:].isdigit()), default=0)
                stubs = [i for i in request['input'] if i.get('type') == 'function_call_output'
                         and i['output'].startswith('[tool result elided')]
                spec = user[5:]
                sizes = ([600] * int(spec) if 'x' not in spec else
                         [int(lines) for part in spec.split(',')
                          for count, lines in [part.split('x')] for _ in range(int(count))])
                text = ''
                # With `long_wait`, the rounds end by starting that command
                # in the background and waiting on it.
                waited = getattr(self.server, 'long_wait', None)
                named = {c['call_id'] for c in calls}
                if done >= len(sizes) and waited and 'long-bg' not in named:
                    output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'long-bg',
                               'arguments': json.dumps({'command': waited, 'timeout_ms': 5000, 'background': True})}]
                elif done >= len(sizes) and waited and 'long-wait' not in named:
                    output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'long-wait',
                               'arguments': json.dumps({'handles': [json.loads(last['output'])['handle']]})}]
                elif done < len(sizes):
                    output = [{'type': 'function_call', 'name': 'shell', 'call_id': f'long-{done}',
                               'arguments': json.dumps({'command': f"seq -f 'round {done} line %g' 1 {sizes[done]}; echo {done} >> rounds.log",
                                                        'timeout_ms': 5000})}]
                elif stubs and not any(c['name'] == 'read' for c in calls):
                    reference = re.search(r'artifact "(result/[0-9]+)"', stubs[0]['output']).group(1)
                    output = [{'type': 'function_call', 'name': 'read', 'call_id': 'long-read',
                               'arguments': json.dumps({'artifact': reference})}]
                else:
                    text = f'done after {done} rounds'
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif user == 'script' and getattr(self.server, 'call_script', None):
                # One round a step of `call_script`, then an answer; a cut
                # inside the turn keeps at least its newest call in view. A
                # step is a call, or a list of calls made in one round.
                # `script_ids_per_turn`: each turn numbers its calls from
                # 0, as a model that reuses call IDs across turns does.
                rounds = request['input']
                if getattr(self.server, 'script_ids_per_turn', False):
                    rounds = rounds[max(n for n, i in enumerate(rounds) if i.get('role') == 'user'):]
                done = max((int(i['call_id'][7:].split('.')[0]) + 1 for i in rounds
                            if i.get('type') in ('function_call', 'custom_tool_call')
                            and i['call_id'].startswith('script-')),
                           default=0)
                text = ''
                if getattr(self.server, 'hold_script_at', None) == done:
                    # The results of every round before it are stored; the
                    # test kills the daemon while this request waits.
                    self.server.script_held.set()
                    self.server.script_release.wait(timeout=20)
                if done < len(self.server.call_script):
                    step = self.server.call_script[done]
                    calls = step if isinstance(step, list) else [step]
                    # Text arguments make a custom tool's call.
                    output = [{'type': 'custom_tool_call', 'name': name, 'input': arguments}
                              if isinstance(arguments, str) else
                              {'type': 'function_call', 'name': name, 'arguments': json.dumps(arguments)}
                              for name, arguments in calls]
                    for n, item in enumerate(output):
                        item['call_id'] = f'script-{done}' + (f'.{n}' if n else '')
                    # `script_says`: words the model writes beside the calls,
                    # the same each round or a list of one a round.
                    says = getattr(self.server, 'script_says', None)
                    if isinstance(says, list):
                        says = says[done]
                    if says:
                        text = says
                        output.insert(0, {'type': 'message', 'role': 'assistant',
                                          'content': [{'type': 'output_text', 'text': text}]})
                else:
                    text = 'done'
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif user.startswith(('rewait:', 'rewait2:', 'liftwait:', 'liftyield:')):
                # Calls this turn: a `liftwait:` command in the foreground
                # (`liftyield:`, one that yields at 500 ms),
                # then a wait on any handle a result names, again while one
                # is pending, then the last result echoed.
                start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                            and not i['content'][0]['text'].startswith('steer:'))
                outputs = [json.loads(i['output']) for i in request['input'][start:]
                           if i.get('type') == 'function_call_output']
                calls = sum(i.get('type') == 'function_call' for i in request['input'][start:])
                handle = next((o['handle'] for o in outputs if 'handle' in o), user.split(':', 1)[1])
                text = ''
                if user.startswith(('liftwait:', 'liftyield:')) and not outputs:
                    timeout_ms = 500 if user.startswith('liftyield:') else 5000
                    output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'lift-1',
                               'arguments': json.dumps({'command': user.split(':', 1)[1], 'timeout_ms': timeout_ms})}]
                elif user.startswith('rewait2:') and not outputs:
                    # Two waits in one response.
                    output = [{'type': 'function_call', 'name': 'wait', 'call_id': f'wait-{n}',
                               'arguments': json.dumps({'handles': [handle]})} for n in (1, 2)]
                elif not outputs or outputs[-1].get('pending') or 'handle' in outputs[-1]:
                    output = [{'type': 'function_call', 'name': 'wait', 'call_id': f'wait-{calls + 1}',
                               'arguments': json.dumps({'handles': [handle]})}]
                else:
                    text = 'echo:' + json.dumps(outputs[-1])
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif user.startswith('para:'):
                # `para:CMD|CMD|...`: every command in one response, then
                # the results in the order they were recorded.
                start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                            and not i['content'][0]['text'].startswith('steer:'))
                outputs = [i for i in request['input'][start:] if i.get('type') == 'function_call_output']
                text = ''
                if not outputs:
                    output = [{'type': 'function_call', 'name': 'shell', 'call_id': f'para-{n}',
                               'arguments': json.dumps({'command': command, 'timeout_ms': 5000})}
                              for n, command in enumerate(user[5:].split('|'), 1)]
                else:
                    text = 'echo:' + json.dumps([i['call_id'] for i in outputs])
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif user.startswith('sayslow:'):
                # An answer and a slow command in one response, then a word
                # for whatever steered it.
                start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                            and not i['content'][0]['text'].startswith('steer:'))
                if not any(i.get('type') == 'function_call_output' for i in request['input'][start:]):
                    text = user[8:]
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]},
                              {'type': 'function_call', 'name': 'shell', 'call_id': 'slow-1',
                               'arguments': json.dumps({'command': getattr(self.server, 'slow_command', 'sleep 2')})}]
                else:
                    text = 'heard'
                    output = [{'type': 'message', 'role': 'assistant',
                               'content': [{'type': 'output_text', 'text': text}]}]
            elif user == 'cached:reused-call':
                text = ''
                output = [{'type': 'function_call', 'name': 'echo', 'call_id': 'same-id',
                           'arguments': '{"text":"ok"}'}]
            elif last.get('type') == 'function_call_output':
                # A result with pictures is a list of parts: its text echoes.
                result = last['output']
                text = 'echo:' + (result if isinstance(result, str) else
                                  ''.join(part.get('text', '') for part in result))
                output = [{'id': 'msg_echo', 'type': 'message', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': text}]}]
            elif user.startswith('bg:') or user.startswith('bgwait:'):
                text = ''
                command = user.split(':', 1)[1]
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'bg-1',
                           'arguments': json.dumps({'command': command,
                               'timeout_ms': getattr(self.server, 'background_timeout_ms', 5000), 'background': True})}]
            elif user.startswith('note:') and last.get('type') != 'function_call_output':
                text = ''
                output = [{'type': 'function_call', 'name': 'note', 'call_id': 'note-1',
                           'arguments': json.dumps({'text': user[5:]})}]
            elif user.startswith('readart:'):
                text = ''
                reference, _, rest = user[8:].partition(' ')
                arguments = {'artifact': reference}
                if rest:
                    offset, limit = rest.split(',')
                    arguments.update(offset=int(offset), limit=int(limit))
                output = [{'type': 'function_call', 'name': 'read', 'call_id': 'readart-1',
                           'arguments': json.dumps(arguments)}]
            elif user.startswith('readpic:') and last.get('type') != 'function_call_output':
                text = ''
                output = [{'type': 'function_call', 'name': 'read', 'call_id': 'readpic-1',
                           'arguments': json.dumps({'path': user[8:]})}]
            elif user.startswith('history:') and last.get('type') != 'function_call_output':
                text = ''
                output = [{'type': 'function_call', 'name': 'history', 'call_id': 'history-1',
                           'arguments': json.dumps({'turn': int(user[8:].split(',')[0]),
                                                    'offset': int(user.split(',')[1]) if ',' in user else 0})}]
                if getattr(self.server, 'history_prefill', 0):
                    text = 'p' * self.server.history_prefill
                    output.insert(0, {'type': 'message', 'role': 'assistant',
                                      'content': [{'type': 'output_text', 'text': text}]})
            elif user.startswith('waitany:'):
                text = ''
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': user[8:].split(','), 'any': True})}]
            elif user.startswith(('wait:', 'waitretry:')):
                text = ''
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': user.split(':', 1)[1].split(',')})}]
            elif user.startswith('waitgate:'):
                text = ''
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': [user[9:]]})}]
            elif user.startswith('waitthen:'):
                # One response with a wait followed by another call.
                text = ''
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': user[9:].split(',')})},
                          {'type': 'function_call', 'name': 'echo', 'call_id': 'after-1',
                           'arguments': json.dumps({'text': 'after-the-wait'})}]
            elif user.startswith('waitt:'):
                text = ''
                timeout, handles = user[6:].split(':', 1)
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': handles.split(','), 'timeout_ms': int(timeout)})}]
            elif user.startswith('detach:'):
                text = ''
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'detach-1',
                           'arguments': json.dumps({'command': user[7:], 'detach': True})}]
            elif user.startswith('multi:'):
                # One response planning several commands, in order.
                text = ''
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': f'shell-{i + 1}',
                           'arguments': json.dumps({'command': command, 'timeout_ms': 2000})}
                          for i, command in enumerate(user[6:].split('|'))]
            elif user.startswith('waitshell:'):
                # A wait, then a command, in one response.
                text = ''
                handle, _, command = user[10:].partition('|')
                output = [{'type': 'function_call', 'name': 'wait', 'call_id': 'wait-1',
                           'arguments': json.dumps({'handles': [handle]})},
                          {'type': 'function_call', 'name': 'shell', 'call_id': 'shell-1',
                           'arguments': json.dumps({'command': command, 'timeout_ms': 2000})}]
            elif user.startswith('shell:'):
                text = ''
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'shell-1',
                           'arguments': json.dumps({'command': user[6:], 'timeout_ms': 2000})}]
            elif user.startswith('calls:'):
                # Calls given whole, as [[name, arguments], ...], in one response.
                text = ''
                output = [{'type': 'function_call', 'name': name, 'call_id': f'{name}-{i + 1}',
                           'arguments': json.dumps(arguments)}
                          for i, (name, arguments) in enumerate(json.loads(user[6:]))]
            elif user.startswith('shellecho:'):
                # A command, then an echo, in one response.
                text = ''
                command, _, echoed = user[10:].partition('|')
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'shell-1',
                           'arguments': json.dumps({'command': command, 'timeout_ms': 2000})},
                          {'type': 'function_call', 'name': 'echo', 'call_id': 'echo-1',
                           'arguments': json.dumps({'text': echoed})}]
            elif user.startswith('echoshell:'):
                # An echo, then a command, in one response.
                text = ''
                echoed, _, command = user[10:].partition('|')
                output = [{'type': 'function_call', 'name': 'echo', 'call_id': 'echo-1',
                           'arguments': json.dumps({'text': echoed})},
                          {'type': 'function_call', 'name': 'shell', 'call_id': 'shell-1',
                           'arguments': json.dumps({'command': command, 'timeout_ms': 2000})}]
            elif user.startswith('oddshell:'):
                # A long call id a shell would read as syntax.
                text = ''
                output = [{'type': 'function_call', 'name': 'shell', 'call_id': ODD_CALL_ID,
                           'arguments': json.dumps({'command': user[9:], 'timeout_ms': 2000})}]
            elif user.startswith('tool:'):
                text = ''
                output = [{'type': 'function_call', 'name': 'echo', 'call_id': 'echo-1',
                           'arguments': json.dumps({'text': user[5:]})}]
            elif user == 'large-call-id':
                text = ''
                output = [{'type': 'function_call', 'name': 'echo', 'call_id': 'c' * 65536,
                           'arguments': json.dumps({'text': 'ok'})}]
            else:
                reply_for = getattr(self.server, 'reply_for', None)
                text = (reply_for and reply_for(request, user)) or getattr(self.server, 'reply_text', 'reply:' + user)
                output = [{'id': 'msg_text', 'type': 'message', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': text}]}]
            if is_summary(request):
                text = getattr(self.server, 'compaction_text', 'A short synthetic summary.')
                if callable(text):
                    # A summarizer that answers each request as it is asked.
                    text = text(request)
                output = [{'type': 'message', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': text}]}]
                if getattr(self.server, 'compaction_call', False) and request.get('tools'):
                    # A copy offers the bot's tools, and a model may call one.
                    output.append({'type': 'function_call', 'name': 'echo', 'call_id': 'summary-call',
                                   'arguments': json.dumps({'text': 'instead'})})
            if request.get('tool_choice') == 'none' and any(o.get('type') == 'function_call' for o in output):
                # A model shown tools it may not call answers in words.
                text = 'final reply'
                output = [{'type': 'message', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': text}]}]
            if getattr(self.server, 'history_reasoning', None):
                output.insert(0, self.server.history_reasoning)
            if getattr(self.server, 'empty_compaction', False) and is_summary(request):
                text, output = '', []
            events = [{'type': 'response.created', 'response': {'id': 'response_test'}}]
            if text:
                events.append({'type': 'response.output_text.delta', 'delta': text})
            if user != 'truncate':
                # A dated snapshot answers, as providers name it.
                events.append({'type': 'response.completed', 'response': {
                    'model': request['model'] + '-2026-09-26', 'status': 'completed', 'output': output,
                    'usage': {'input_tokens': input_tokens(self.server, request), 'output_tokens': 10,
                              'input_tokens_details': {'cached_tokens': 40 if user.startswith('cached:') else 0}}}})
            if user == 'incomplete':
                events = [{'type': 'response.incomplete', 'response': {'status': 'incomplete',
                    'incomplete_details': {'reason': 'max_output_tokens'}, 'output': [],
                    'usage': {'input_tokens': 100, 'output_tokens': 10}}}]
            if user.startswith('filtered:') and request['model'] == 'synthetic-model':
                # The content filter stops the response, as OpenAI's API and
                # Bedrock's OpenAI routes report it; any other model answers.
                events = [{'type': 'response.incomplete', 'response': {'status': 'incomplete',
                    'incomplete_details': {'reason': 'content_filter'}, 'output': [],
                    'usage': {'input_tokens': 100, 'output_tokens': 0}}}]
            if (cut := getattr(self.server, 'cut_words', None)) and cut(request, user):
                # The model's own output cap cuts its words short.
                events = [{'type': 'response.output_item.added', 'output_index': 0,
                           'item': {'type': 'message', 'role': 'assistant', 'content': []}},
                          {'type': 'response.output_text.delta', 'output_index': 0, 'delta': 'Half a sen'},
                          {'type': 'response.incomplete', 'response': {
                              'status': 'incomplete', 'incomplete_details': {'reason': 'max_output_tokens'},
                              'output': [], 'usage': {'input_tokens': 100, 'output_tokens': 32000}}}]
            if (cut := getattr(self.server, 'cut_short', None)) and cut(request, user):
                # The model's own output cap cuts a reply short while it
                # writes a call, as the endpoint reports it. Each cut's call
                # has an id of its own, as a model's does.
                cuts = sum(1 for i in request['input'] if i.get('call_id', '').startswith('cut-')) // 2
                events = [{'type': 'response.output_item.added', 'output_index': 0,
                           'item': {'type': 'function_call', 'name': 'write', 'call_id': f'cut-{cuts + 1}',
                                    'arguments': ''}},
                          {'type': 'response.function_call_arguments.delta', 'output_index': 0,
                           'delta': '{"path":"a.txt","content":"partial'},
                          {'type': 'response.incomplete', 'response': {
                              'status': 'incomplete', 'incomplete_details': {'reason': 'max_output_tokens'},
                              'output': [], 'usage': {'input_tokens': 100, 'output_tokens': 32000}}}]
            if user.startswith('streamlimit:') and attempt == 1:
                # A rate limit the provider reports inside the stream.
                events = [{'type': 'response.failed', 'response': {'status': 'failed', 'error': {
                    'code': 'rate_limit_exceeded', 'message': 'Rate limit reached. Please try again in 300ms.'}}}]
            if full == 'stream':
                events = [{'type': 'response.failed', 'response': {'status': 'failed', 'error': {
                    'code': 'context_length_exceeded',
                    'message': 'Your input exceeds the context window of this model.'}}}]
            if user.startswith('streamfailed:') and attempt == 1:
                # The provider fails the response midway for a cause of its
                # own, with a code no client knows.
                events = [{'type': 'response.output_text.delta', 'delta': 'partial'},
                          {'type': 'response.failed', 'response': {'status': 'failed', 'error': {
                              'code': 'service_unavailable', 'message': 'The service is temporarily unavailable.'}}}]
            if user.startswith('streamlimit-flat:') and attempt == 1:
                events = [{'type': 'error', 'code': 'rate_limit_exceeded',
                           'message': 'Please try again in 300ms.', 'param': None, 'sequence_number': 1}]
            if getattr(self.server, 'fail_billed_at', None) == attempt:
                # A billed attempt the provider then fails, to be retried.
                events = [{'type': 'response.failed', 'response': {'status': 'failed',
                    'usage': {'input_tokens': 100, 'output_tokens': 10}, 'error': {
                    'code': 'rate_limit_exceeded', 'message': 'Please try again in 1ms.'}}}]
            if user.startswith('tool:billed-retry:') and attempt == 1:
                events = [{'type': 'response.failed', 'response': {'status': 'failed',
                    'usage': {'input_tokens': 100, 'output_tokens': 10}, 'error': {
                    'code': 'rate_limit_exceeded', 'message': 'Please try again in 1ms.'}}}]
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Transfer-Encoding', 'chunked')
            if hasattr(self.server, 'routes'):
                self.send_header('x-codex-turn-state', f'route-{len(self.server.routes)}')
            if user.startswith('paced:'):
                # The allowance is spent; the daemon must hold the next call.
                self.send_header('x-ratelimit-limit-tokens', '60000')
                self.send_header('x-ratelimit-remaining-tokens', '0')
                self.send_header('x-ratelimit-reset-tokens', '400ms')
            self.end_headers()
            if user == 'burst':
                text = 'reply:burst'
                deltas = [{'type': 'response.output_text.delta', 'delta': ''}] * 20000
                frames = deltas + events
                body = b''.join(('data: ' + json.dumps(e) + '\n\n').encode() for e in frames)
                self.wfile.write(f'{len(body):x}\r\n'.encode() + body + b'\r\n0\r\n\r\n')
                self.wfile.flush()
                return
            if user == 'gate':
                self.wfile.flush()
                self.server.all_streaming.wait(timeout=5)
            for event in events:
                encoded = json.dumps(event, ensure_ascii=False,
                                     indent=2 if getattr(self.server, 'history_multiline', False) else None)
                frame = (''.join('data: ' + line + '\r\n' for line in encoded.split('\n')) + '\r\n').encode()
                # Split inside UTF-8 sequences and SSE line boundaries.
                chunk_size = getattr(self.server, 'chunk_size', None) or (
                    8192 if user == 'large-call-id' or user.startswith('budget:') else 7)
                for offset in range(0, len(frame), chunk_size):
                    part = frame[offset:offset + chunk_size]
                    self.wfile.write(f'{len(part):x}\r\n'.encode() + part + b'\r\n')
            self.wfile.write(b'0\r\n\r\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


def unmarked(messages):
    """Messages without their cache breakpoints: each call marks where the
    last one ended, so the same history differs only in those marks."""
    return [{**m, 'content': [{k: v for k, v in b.items() if k != 'cache_control'} for b in m['content']]}
            for m in messages]


def thinking_binding(request, before, host):
    """What a synthetic signature binds to, as newer Claude models do: the
    model, the endpoint that holds the key (here the Host header), the system
    prompt, the tool set, and every message before the block, minus earlier
    thinking blocks and cache markers."""
    def plain(value):
        if isinstance(value, dict):
            return {k: plain(v) for k, v in value.items() if k != 'cache_control'}
        if isinstance(value, list):
            return [plain(v) for v in value]
        return value
    messages = [{**m, 'content': [b for b in m['content'] if b['type'] not in ('thinking', 'redacted_thinking')]}
                for m in before]
    bound = [request['model'], host, plain(request.get('system')),
             sorted(t['name'] for t in request.get('tools', [])), plain(messages)]
    return 'sig:' + hashlib.sha256(json.dumps(bound, sort_keys=True).encode()).hexdigest()[:16]


def open_searches(messages):
    """The hosted searches a request leaves open, which run once every call
    beside them is answered, and those that can't: anything but tool results
    follows the message, as the API refuses it."""
    waiting, refused = [], []
    for index, message in enumerate(messages):
        answered = {b['tool_use_id'] for m in messages[index:index + 1] + [
            next((m for m in messages[index + 1:] if m['role'] == 'assistant'), {'content': []})]
            for b in m['content'] if b['type'] == 'web_search_tool_result'}
        calls = [b['id'] for b in message['content'] if b['type'] == 'server_tool_use' and b['id'] not in answered]
        only_results = all(b['type'] == 'tool_result' for m in messages[index + 1:] for b in m['content'])
        (waiting if only_results else refused).extend(calls)
    return waiting, refused


class AnthropicModel(http.server.BaseHTTPRequestHandler):
    """Synthetic Anthropic Messages endpoint: thinking, text, tool_use, tool_result.
    With `bind_thinking` set on the server, signatures bind to the conversation
    before them and a replayed block whose context changed is refused, as the
    strict check does; `report_drops` makes it report dropped blocks instead."""
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_POST(self):
        try:
            body = read_body(self)
            if body is None:
                return
            request = json.loads(body)
            self.server.requests.put(request)
            if hasattr(self.server, 'arrivals'):
                self.server.arrivals.append((time.monotonic(), request))
            assert self.path == '/v1/messages'
            assert self.headers.get('x-api-key') == 'synthetic-anthropic-key'
            assert self.headers.get('anthropic-version') == '2023-06-01'
            # No request asks for a server-side fallback, which would stick;
            # a refused request's own retry redeems the refusal's credit.
            assert 'fallbacks' not in request
            # A request whose history changes the effort opts into its beta.
            marked = any(m['role'] == 'system' for m in request['messages'])
            assert self.headers.get('anthropic-beta') == (
                'thinking-binding-controls-2026-08-01,fallback-credit-2026-07-01,'
                'server-side-fallback-2026-07-01,fast-mode-2026-02-01'
                + (',mid-conversation-output-config-2026-07-01' if marked else ''))
            if 'fallback_credit_token' in request:
                assert (request['fallback_credit_token'] == 'credit-1'
                        and request['model'] in ('synthetic-claude-2', 'synthetic-claude-3'))
                self.server.credits = getattr(self.server, 'credits', 0) + 1
            if 'thinking' in request:
                assert request['thinking']['block_binding'] == {'prefix_mismatch_behavior': 'drop_block'}
            assert request['model'] in ('synthetic-claude', 'synthetic-claude-2', 'synthetic-claude-3',
                                        'claude-opus-5-5', 'claude-opus-4-8',
                                        *getattr(self.server, 'more_models', ())) and request['stream']
            searching, refused = open_searches(request['messages'])
            if refused:
                body = json.dumps({'type': 'error', 'error': {'type': 'invalid_request_error', 'message':
                    f'`web_search` tool use with id `{refused[0]}` was found without a corresponding '
                    '`web_search_tool_result` block'}}).encode()
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            # The API refuses blank text wherever a message holds it.
            if any(b['type'] == 'text' and not b['text'].strip()
                   for m in request['messages'] for b in m['content']):
                body = (b'{"type":"error","error":{"type":"invalid_request_error","message":'
                        b'"messages: text content blocks must contain non-whitespace text"}}')
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            cache = getattr(self.server, 'cache_control', {'type': 'ephemeral'})
            # A test can hold this request across a settings change.
            # Its expected lifetime still belongs to the original turn.
            if callable(cache):
                cache = cache(request)
            for block in request.get('system', []):
                assert block['text'] and block['cache_control'] == cache
            assert request['cache_control'] == cache
            # The API reads breakpoints in order (tools, system, messages,
            # then the request's own last one) and refuses a longer lifetime
            # after a shorter one.
            marks = [b['cache_control'] for b in request.get('tools', []) + request.get('system', [])
                     + [b for m in request['messages'] for b in m['content']] if 'cache_control' in b]
            ttls = [{'5m': 300, '1h': 3600}[m.get('ttl', '5m')] for m in marks + [request['cache_control']]]
            # It takes four breakpoints at most, the request's own among them.
            if len(ttls) > 4:
                body = (b'{"type":"error","error":{"type":"invalid_request_error","message":'
                        b'"A maximum of 4 blocks with cache_control may be provided."}}')
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if any(later > earlier for earlier, later in zip(ttls, ttls[1:])):
                body = (b'{"type":"error","error":{"type":"invalid_request_error","message":'
                        b'"a ttl=1h cache_control block must not come after a ttl=5m cache_control block"}}')
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            summary = is_summary(request)
            # A summary of its own disables tool calls; a copy of the bot's
            # call keeps its tool choice, which the message cache covers.
            own = request.get('system', [{}])[0].get('text') == 'Summarize.'
            history_uses_tools = any(b['type'] in ('tool_use', 'tool_result')
                                     for m in request['messages'] for b in m['content'])
            if (history_uses_tools and not request.get('tools')) or (
                    own and request.get('tools') and request.get('tool_choice') != {'type': 'none'}):
                body = b'{"error":{"message":"tool history needs definitions; summarization must disable tool calls"}}'
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if not own:
                # A turn's last call may go without tool calls; none is forced.
                assert request.get('tool_choice') in (None, {'type': 'none'})
            assert [t['name'] for t in request['tools']][:2] == ['echo', 'shell']
            assert 'input_schema' in request['tools'][0]
            last = request['messages'][-1]
            # Only a turn paused after a hosted search ends with the answer.
            assert last['role'] == 'user' or last['content'][1]['type'] == 'server_tool_use'
            if summary and len(body) > getattr(self.server, 'summary_window', len(body)):
                # As on Responses, past `summary_window` bytes: Anthropic and
                # Bedrock refuse a prompt too long in words alone.
                self.server.refused_summaries = getattr(self.server, 'refused_summaries', []) + [len(body)]
                answer = (b'{"type":"error","error":{"type":"invalid_request_error",'
                          b'"message":"prompt is too long: 250000 tokens > 200000 maximum"}}')
                self.send_response(400)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)
                self.wfile.flush()
                return
            if summary and getattr(self.server, 'compaction_refusals', 0):
                # As on Responses: a rate limit whose last wait parks the turn.
                self.server.compaction_refusals -= 1
                body = b'{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}'
                self.send_response(429)
                self.send_header('Content-Length', str(len(body)))
                last = getattr(self.server, 'compaction_retry_after', '0.4')
                self.send_header('Retry-After', last if self.server.compaction_refusals == 0 else '0.001')
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            signature = getattr(self.server, 'signature', 'sig-1')
            # Simulate replay failures: `unreadable` names the signatures,
            # `unreadable_error` the HTTP status and message, or 'stream'
            # for an api_error after the stream began. An optional failure
            # count also models a transient outage with the same request,
            # and `unreadable_any` a failure whatever the request replays.
            # The fallback model's pool closes long enough to park the turn.
            if request['model'] == 'synthetic-claude-2' and getattr(self.server, 'limit_fallback', 0):
                self.server.limit_fallback -= 1
                body = b'{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}'
                self.send_response(429)
                self.send_header('Retry-After', '1.2')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if request.get('speed') == 'fast' and getattr(self.server, 'fast_limits', 0):
                # Fast mode's own rate limit, with the wait it names.
                self.server.fast_limits -= 1
                body = b'{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}'
                self.send_response(429)
                self.send_header('Retry-After', self.server.fast_retry_after)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if request.get('speed') == 'fast' and getattr(self.server, 'fast_refused', False):
                # The tier itself refused: the person's to change.
                body = (b'{"type":"error","error":{"type":"invalid_request_error",'
                        b'"message":"speed: fast mode is not available for this model"}}')
                self.send_response(400)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if getattr(self.server, 'rate_limits', 0):
                self.server.rate_limits -= 1
                body = b'{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}'
                self.send_response(429)
                self.send_header('Retry-After', '0.001')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            failure = getattr(self.server, 'unreadable_error', None)
            remaining = getattr(self.server, 'unreadable_failures', None)
            if failure and remaining != 0 and (getattr(self.server, 'unreadable_any', False) or any(
                    b['type'] == 'thinking' and b['signature'] in self.server.unreadable
                    for m in request['messages'] for b in m['content'])):
                if remaining is not None:
                    self.server.unreadable_failures -= 1
                status, message = failure
                kind = {400: 'invalid_request_error', 403: 'permission_error'}.get(status, 'api_error')
                body = json.dumps({'type': 'error', 'error': {'type': kind, 'message': message}})
                if status == 'stream':
                    frames = [('message_start', {'message': {'model': request['model'], 'usage': {'input_tokens': 5}}}),
                              ('error', json.loads(body))]
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    self.send_header('Transfer-Encoding', 'chunked')
                    self.end_headers()
                    for kind, data in frames:
                        frame = f'event: {kind}\ndata: {json.dumps({"type": kind, **data})}\n\n'.encode()
                        self.wfile.write(f'{len(frame):x}\r\n'.encode() + frame + b'\r\n')
                    self.wfile.write(b'0\r\n\r\n')
                else:
                    self.send_response(status)
                    self.send_header('Content-Type', 'application/json')
                    self.send_header('Content-Length', str(len(body)))
                    self.end_headers()
                    self.wfile.write(body.encode())
                self.wfile.flush()
                return
            if getattr(self.server, 'bind_thinking', False):
                for index, message in enumerate(request['messages']):
                    for block in message['content']:
                        if block['type'] == 'thinking' and block['signature'] != thinking_binding(
                                request, request['messages'][:index], self.headers.get('Host')):
                            self.server.binding_errors.append(index)
                            body = json.dumps({'type': 'error', 'error': {'type': 'invalid_request_error',
                                'message': f'messages.{index}: The block is bound to a different conversation.'}}).encode()
                            self.send_response(400)
                            self.send_header('Content-Length', str(len(body)))
                            self.end_headers()
                            self.wfile.write(body)
                            self.wfile.flush()
                            return
                signature = thinking_binding(request, request['messages'], self.headers.get('Host'))
            blocks = [{'type': 'thinking', 'thinking': 'plan', 'signature': signature}]
            details = None
            prompt = next((b['text'] for m in request['messages'] if m['role'] == 'user'
                           for b in m['content'] if b['type'] == 'text' and b['text'].startswith('long:')), '')
            if summary and request['model'] in getattr(self.server, 'refuse_summaries', ()):
                # A classifier declines a summary as it restates the work.
                blocks.append({'type': 'text', 'text': 'Partial '})
                stop = 'refusal'
                details = {'type': 'refusal', 'category': 'reasoning_extraction', 'explanation': None}
            elif prompt and not summary:
                # The Messages form of the long task: shell rounds, then done.
                start = max(n for n, m in enumerate(request['messages'])
                            if any(b['type'] == 'text' and b['text'] == prompt for b in m['content']))
                calls = max((int(b['id'][11:]) + 1 for m in request['messages'][start:]
                             for b in m['content'] if b['type'] == 'tool_use'
                             and b['id'].startswith('toolu_long_')), default=0)
                # `long:COUNTxLINES,...` sets each round's lines, as on Responses.
                spec = prompt[5:]
                sizes = ([600] * int(spec) if 'x' not in spec else
                         [int(lines) for part in spec.split(',')
                          for count, lines in [part.split('x')] for _ in range(int(count))])
                if calls < len(sizes):
                    blocks.append({'type': 'tool_use', 'id': f'toolu_long_{calls}', 'name': 'shell',
                                   'input': {'command': f"seq -f 'round {calls} line %g' 1 {sizes[calls]}"}})
                    stop = 'tool_use'
                else:
                    blocks.append({'type': 'text', 'text': f'done after {calls} rounds'})
                    stop = 'end_turn'
            elif last['role'] == 'assistant':
                # A paused turn, resent as it stood: finish the answer.
                blocks.append({'type': 'text', 'text': 'resumed'})
                stop = 'end_turn'
            elif searching:
                # The search left open runs now, and answers first.
                blocks = [{'type': 'web_search_tool_result', 'tool_use_id': searching[0], 'content': []},
                          {'type': 'text', 'text': 'found'}]
                stop = 'end_turn'
            elif last['content'][0]['type'] == 'tool_result':
                # A result that says 'silent' is answered with nothing at all,
                # as a reply after a reaction with nothing to add.
                if last['content'][0]['content'].startswith('silent'):
                    blocks = []
                elif last['content'][0]['content'].startswith('refuse:all'):
                    # What a tool read sets the classifier off, before
                    # the model writes anything.
                    blocks = []
                    stop = 'refusal'
                    details = {'type': 'refusal', 'category': 'cyber', 'explanation': None}
                else:
                    blocks.append({'type': 'text', 'text': 'echo:' + last['content'][0]['content']})
                stop = 'refusal' if details else 'end_turn'
            else:
                user = last['content'][0]['text']
                before = request['messages'][-2]['content'] if len(request['messages']) > 1 else []
                if (isinstance(before, list) and before and before[0].get('type') == 'tool_result'
                        and str(before[0].get('content', '')).startswith('refuse:all')):
                    # A message steered in after what sets the classifier off.
                    blocks = []
                    stop = 'refusal'
                    details = {'type': 'refusal', 'category': 'cyber', 'explanation': None}
                elif user == 'think-only':
                    stop = 'end_turn'
                elif user == 'silent':
                    blocks = []
                    stop = 'end_turn'
                elif user.startswith('blank'):
                    # A reply of only blank text, after thinking when asked.
                    blocks = blocks[:user == 'blank:thinking'] + [{'type': 'text', 'text': ' \n'}]
                    stop = 'end_turn'
                elif user.startswith('tool:'):
                    blocks.append({'type': 'tool_use', 'id': 'toolu_1', 'name': 'echo', 'input': {'text': user[5:]}})
                    stop = 'tool_use'
                elif user.startswith('calls:'):
                    # Calls given whole, as [[name, arguments], ...], in one
                    # message, after `says` words when the server has them.
                    if getattr(self.server, 'says', None):
                        blocks.append({'type': 'text', 'text': self.server.says})
                    blocks += [{'type': 'tool_use', 'id': f'toolu_{name}_{i + 1}', 'name': name, 'input': arguments}
                               for i, (name, arguments) in enumerate(json.loads(user[6:]))]
                    stop = 'tool_use'
                elif user.startswith('shell:'):
                    blocks.append({'type': 'tool_use', 'id': 'toolu_1', 'name': 'shell',
                                   'input': {'command': user[6:]}})
                    stop = 'tool_use'
                elif user.startswith('both:'):
                    # A hosted search and a command in one message: the
                    # search waits for the command's result.
                    blocks += [{'type': 'server_tool_use', 'id': 'srvtoolu_1', 'name': 'web_search',
                                'input': {'query': 'rust'}},
                               {'type': 'tool_use', 'id': 'toolu_1', 'name': 'shell',
                                'input': {'command': user[5:]}}]
                    stop = 'tool_use'
                elif user.startswith('search:'):
                    # The hosted search runs here, and the server pauses the
                    # turn after it, as a long search does.
                    blocks += [{'type': 'server_tool_use', 'id': 'srvtoolu_1', 'name': 'web_search',
                                'input': {'query': user[7:]}},
                               {'type': 'web_search_tool_result', 'tool_use_id': 'srvtoolu_1',
                                'content': [{'type': 'web_search_result', 'url': 'https://example.test',
                                             'title': 'Example', 'encrypted_content': 'opaque'}]},
                               {'type': 'text', 'text': 'found'}]
                    stop = 'pause_turn'
                elif user.startswith('refuse:') and (request['model'] == 'synthetic-claude'
                                                     or user.startswith(('refuse:all', 'refuse:midway'))):
                    # A classifier declines what was sent, or, midway,
                    # what the model was writing: the partial is
                    # discarded, and the refusal names its category and,
                    # on the first model, a credit for the retry.
                    if user.startswith('refuse:midway'):
                        blocks.append({'type': 'text', 'text': 'Partial '})
                    else:
                        blocks = []
                    stop = 'refusal'
                    details = {'type': 'refusal', 'category': 'cyber', 'explanation': None}
                    if request['model'] == 'synthetic-claude':
                        details['fallback_credit_token'] = 'credit-1'
                elif user.startswith('fallback:'):
                    # A classifier declines mid-output and another model
                    # finishes: the declined partial stays in the stream.
                    blocks += [{'type': 'text', 'text': 'Partial '},
                               {'type': 'tool_use', 'id': 'toolu_0', 'name': 'echo', 'input': {'text': 'declined'}},
                               {'type': 'fallback', 'from': {'model': 'synthetic-claude'},
                                'to': {'model': 'synthetic-fallback'}},
                               {'type': 'text', 'text': 'rest'},
                               {'type': 'tool_use', 'id': 'toolu_1', 'name': 'echo', 'input': {'text': user[9:]}}]
                    stop = 'tool_use'
                else:
                    text = 'A short synthetic digest.' if is_digest(request) else 'reply:' + user
                    blocks.append({'type': 'text', 'text': text})
                    stop = 'max_tokens' if user == 'incomplete' else 'end_turn'
            # Past the model's window, as `context_full` says for a work
            # call: a reply cut at the window (`stop`), or a request past
            # the endpoint's size limit (`413`).
            full = getattr(self.server, 'context_full', None)
            full = full(request) if full and not summary else None
            if full == '413':
                body = (b'{"type":"error","error":{"type":"request_too_large",'
                        b'"message":"Request exceeds the maximum allowed number of bytes."}}')
                self.send_response(413)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                self.wfile.flush()
                return
            if full == 'stop':
                blocks = blocks[:1] + [{'type': 'text', 'text': 'Partial '}]
                stop = 'model_context_window_exceeded'
            # Five tokens, or what a `tokens` function counts.
            counted = self.server.tokens(request) if getattr(self.server, 'tokens', None) else 5
            start = {'model': request['model'] + '-20260926',
                     'usage': {'input_tokens': counted, 'cache_read_input_tokens': 2,
                               **getattr(self.server, 'start_usage', {})}}
            if getattr(self.server, 'report_drops', 0):
                start['input_transformations'] = [{'type': 'thinking_dropped', 'message_index': 1, 'block_index': 0,
                                                   'reason': 'prefix_binding_mismatch'}
                                                  for _ in range(self.server.report_drops)]
            events = [('message_start', {'message': start})]
            for index, block in enumerate(blocks):
                if block['type'] == 'fallback' or block['type'].endswith('_tool_result'):
                    events.append(('content_block_start', {'index': index, 'content_block': block}))
                    events.append(('content_block_stop', {'index': index}))
                    continue
                start = {**block, 'thinking': ''} if block['type'] == 'thinking' else (
                    {**block, 'text': ''} if block['type'] == 'text' else {**block, 'input': {}})
                events.append(('content_block_start', {'index': index, 'content_block': start}))
                if block['type'] == 'thinking':
                    events.append(('content_block_delta', {'index': index, 'delta': {'type': 'thinking_delta', 'thinking': block['thinking']}}))
                    events.append(('content_block_delta', {'index': index, 'delta': {'type': 'signature_delta', 'signature': block['signature']}}))
                elif block['type'] == 'text':
                    for part in (block['text'][:3], block['text'][3:]):
                        events.append(('content_block_delta', {'index': index, 'delta': {'type': 'text_delta', 'text': part}}))
                else:
                    payload = json.dumps(block['input'])
                    for part in (payload[:4], payload[4:]):
                        events.append(('content_block_delta', {'index': index, 'delta': {'type': 'input_json_delta', 'partial_json': part}}))
                events.append(('content_block_stop', {'index': index}))
            usage = {'output_tokens': 7}
            if any(b['type'] == 'fallback' for b in blocks):
                usage['iterations'] = [
                    {'type': 'message', 'model': 'synthetic-claude', 'input_tokens': 5, 'cache_read_input_tokens': 2,
                     'cache_creation_input_tokens': 0, 'output_tokens': 4},
                    {'type': 'fallback_message', 'model': 'synthetic-fallback', 'input_tokens': 6,
                     'cache_read_input_tokens': 0, 'cache_creation_input_tokens': 1, 'output_tokens': 7}]
            delta = {'stop_reason': stop, **({'stop_details': details} if details else {})}
            events.append(('message_delta', {'delta': delta, 'usage': usage}))
            events.append(('message_stop', {}))
            # An overload after the stream began, as Anthropic sends one.
            if getattr(self.server, 'overloads', 0):
                self.server.overloads -= 1
                events = [events[0], ('error', {'error': {'type': 'overloaded_error', 'message': 'Overloaded'}})]
            # A slow start: the answer to 'hold' waits this long for its headers.
            held = last['content'][0].get('text') == 'hold'
            if held:
                time.sleep(self.server.hold_delay)
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Transfer-Encoding', 'chunked')
            self.end_headers()
            # A long reply: the first answer not held streams its start, then
            # pauses this long before the rest, as a long generation does.
            generating = 0 if held else getattr(self.server, 'generate_delay', 0)
            if not held:
                self.server.generate_delay = 0
            for index, (kind, body) in enumerate(events):
                frame = f'event: {kind}\ndata: {json.dumps({"type": kind, **body})}\n\n'.encode()
                self.wfile.write(f'{len(frame):x}\r\n'.encode() + frame + b'\r\n')
                if index == 0 and generating:
                    self.wfile.flush()
                    time.sleep(generating)
            self.wfile.write(b'0\r\n\r\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class AnthropicRuntimeTests(unittest.TestCase):
    def start(self, extra=(), settings=None, tools='echo,shell'):
        root = Path(__file__).resolve().parent.parent
        temp = tempfile.TemporaryDirectory(dir=root / '.local')
        self.addCleanup(temp.cleanup)
        path = Path(temp.name)
        model = http.server.ThreadingHTTPServer(('127.0.0.1', 0), AnthropicModel)
        model.requests = queue.Queue()
        model.daemon_threads = True
        threading.Thread(target=model.serve_forever, daemon=True).start()
        self.addCleanup(model.server_close)
        self.addCleanup(model.shutdown)
        env = {**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'}
        client = Client(root / '.local/target/release/agent', path / 'state.sqlite',
                        f'http://127.0.0.1:{model.server_port}/v1', tools, model='synthetic-claude',
                        key_env='ANTHROPIC_TEST_KEY', env=env, provider='anthropic', family='anthropic',
                        extra=extra, settings={**UNTOLD, **(settings or {})})
        self.addCleanup(client.close)
        return client, model, path

    def test_blank_text_stays_stored_and_each_request_leaves_it_out(self):
        # The API refuses blank text, so a reply of only that, kept as the
        # model wrote it, would refuse every request after it; as Pi does,
        # each request leaves it out instead.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        turns = []
        for n, prompt in enumerate(('blank', 'blank:thinking', 'hello')):
            turn = client.request('submit', bot='Bob', request_id=f'b{n}', prompt=prompt)['result']['message']
            end = client.finished(turn)['data']
            self.assertEqual(end['status'], 'completed', end)
            turns.append(turn)
        requests = [model.requests.get(timeout=1) for _ in turns]
        for request in requests:
            self.assertFalse([b for m in request['messages'] for b in m['content']
                              if b['type'] == 'text' and not b['text'].strip()])
        # The reply of only blank text is left out whole; the one beside
        # thinking goes as its thinking.
        last = requests[-1]['messages']
        self.assertEqual([m['role'] for m in last], ['user', 'user', 'assistant', 'user'])
        self.assertEqual([b['type'] for b in last[2]['content']], ['thinking'])
        # The store keeps both replies as the model wrote them.
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        replies = [node_item(client, 'Bob', e['data']['node'])['result']['content']
                   for e in events if e['event'] == 'message' and e['turn'] in turns[:2]]
        self.assertEqual([[b['type'] for b in c] for c in replies], [['text'], ['thinking', 'text']])
        self.assertEqual([c[-1]['text'] for c in replies], [' \n', ' \n'])

    def test_a_prompt_may_be_up_to_one_mib_as_in_codex(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        limit = 1024 * 1024
        refused = client.request('submit', bot='Bob', request_id='over', prompt='x' * (limit + 1))
        self.assertEqual(refused['error'], 'prompt_limit')
        self.assertEqual(refused['detail'], f'prompt may be up to {limit} bytes')
        # One of the whole limit goes to the model whole.
        prompt = 'shell:sleep 1 #' + 'x' * (limit - 15)
        self.assertEqual(len(prompt), limit)
        turn = client.request('submit', bot='Bob', request_id='whole', prompt=prompt)['result']['message']
        # And a steer as long joins the running turn whole, past what one
        # batch of steers took before.
        steer = 'y' * limit
        steered = client.request('submit', bot='Bob', request_id='steer', prompt=steer, delivery='steer')
        self.assertIn('result', steered)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first, second = model.requests.get(timeout=1), model.requests.get(timeout=1)
        self.assertEqual(first['messages'][-1]['content'][0]['text'], prompt)
        texts = [b.get('text') for m in second['messages'] for b in m['content'] if isinstance(b, dict)]
        self.assertIn(steer, texts)

    def test_a_turns_reply_follows_the_schema_it_was_sent_with(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        schema = {'type': 'object', 'additionalProperties': False, 'required': ['a'],
                  'properties': {'a': {'type': 'string'}}}
        def submit(request_id, prompt, **fields):
            return client.request('submit', bot='Bob', request_id=request_id, prompt=prompt, **fields)
        self.assertEqual(submit('x1', 'hello', output_schema=['no'])['error'], 'invalid_output_schema')
        self.assertEqual(submit('x2', 'hello', output_schema={'description': 'x' * 65_536})['error'],
                         'invalid_output_schema')
        # It shapes the reply of the turn it starts; a steer joins one.
        for delivery in ('steer', 'attach'):
            self.assertEqual(submit('x3', 'hello', output_schema=schema, delivery=delivery)['error'],
                             'invalid_delivery')
        # Every call of the turn asks for it, beside the effort, and the
        # tools stay callable.
        turn = submit('s1', 'tool:shared', output_schema=schema)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first, second = model.requests.get(timeout=1), model.requests.get(timeout=1)
        for sent in (first, second):
            self.assertEqual(sent['output_config'],
                             {'effort': 'low', 'format': {'type': 'json_schema', 'schema': schema}})
            self.assertNotIn('tool_choice', sent)
        # A turn sent without one is free text.
        turn = submit('s3', 'hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(model.requests.get(timeout=1)['output_config'], {'effort': 'low'})

    def test_an_hour_long_cache_is_marked_and_priced_apart(self):
        client, model, path = self.start(settings={'cache_ttl': '1h'})
        model.cache_control = {'type': 'ephemeral', 'ttl': '1h'}
        # A report without the per-lifetime split: every write is an hour's.
        model.start_usage = {'cache_creation_input_tokens': 3}
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        turn = client.request('submit', bot='Bob', request_id='h1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual([r['max_tokens'] > 0 for r in (model.requests.get(timeout=1),
                                                         model.requests.get(timeout=1))], [True, True])
        self.assertTrue(model.requests.empty())
        usage = [m['data'] for m in client.saved if m.get('event') == 'usage']
        self.assertEqual([(u['cache_write_tokens'], u['cache_write_1h_tokens']) for u in usage], [(3, 3)] * 2)

    def test_each_call_marks_where_the_last_call_ended(self):
        # The API finds a cached prefix only about 20 blocks back from a
        # breakpoint, and a round of many calls adds more than that: each
        # call marks the end of the last one, so its cache stays in reach.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        calls = json.dumps([['echo', {'text': str(n)}] for n in range(12)])
        for key, prompt in (('m1', 'calls:' + calls), ('m2', 'hello')):
            turn = client.request('submit', bot='Bob', request_id=key, prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = [model.requests.get(timeout=1) for _ in range(3)]
        marked = [[(m, b) for m, message in enumerate(r['messages'])
                   for b, block in enumerate(message['content']) if 'cache_control' in block]
                  for r in requests]
        # The first call has no last call; each one after it marks the last
        # block in front of the newest reply: the prompt, then the twelfth
        # result.
        ends = [[], *[[(m - 1, len(r['messages'][m - 1]['content']) - 1)]
                      for r in requests[1:] for m in [max(n for n, message in enumerate(r['messages'])
                                                          if message['role'] == 'assistant')]]]
        self.assertEqual(marked, ends)
        self.assertEqual(ends[1][0][0], 0)
        result = requests[2]['messages'][ends[2][0][0]]['content'][-1]
        self.assertEqual((result['type'], result['tool_use_id'], result['cache_control']),
                         ('tool_result', 'toolu_echo_12', {'type': 'ephemeral'}))

    def test_a_changed_tool_list_sends_the_turn_without_its_old_thinking(self):
        # Thinking is bound to the tools it was written beside: once they
        # change, the next turn sends it as text alone, not as a block the
        # provider refuses.
        client, model, path = self.start()
        model.bind_thinking, model.binding_errors = True, []
        note = {'name': 'note', 'description': 'A tool.',
                'parameters': {'type': 'object', 'properties': {'text': {'type': 'string'}}}}
        client.request('declare_set', set='base', tools=[note])
        client.request('create', bot='Bob', workspace=str(path), effort='low', sets=['base'])
        turn = client.request('submit', bot='Bob', request_id='t1', prompt='tool:x')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        client.request('declare_set', set='base', tools=[note, {**note, 'name': 'wave'}])
        turn = client.request('submit', bot='Bob', request_id='t2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not model.requests.empty():
            requests.append(model.requests.get())
        self.assertEqual(model.binding_errors, [])
        self.assertEqual([[t['name'] for t in r['tools']][2:] for r in requests],
                         [['note']] * 2 + [['note', 'wave']])
        self.assertFalse([b for m in requests[-1]['messages'] for b in m['content'] if b['type'] == 'thinking'])

    def test_configure_moves_a_bot_to_the_hour_long_cache(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        moved = client.request('configure', bot='Bob', settings={'cache_ttl': '1h'})['result']
        self.assertEqual(moved['changed'], ['cache_ttl'])
        self.assertEqual(client.request('configure', bot='Bob', settings={'cache_ttl': '1h'})['result']['changed'], [])
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['cache_ttl'], '1h')
        # Its next call marks the cache for an hour.
        model.cache_control = {'type': 'ephemeral', 'ttl': '1h'}
        turn = client.request('submit', bot='Bob', request_id='c1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_bots_speed_reaches_only_the_models_that_serve_it(self):
        # The built-in list names exact Claude models; the bot's speeds,
        # the person's [speeds], add one.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'speeds': {'anthropic/synthetic-claude': ['fast']}})
        record = client.request('inspect', bot='Bob')['result']
        self.assertEqual(record['settings']['speed'], 'standard')
        self.assertEqual(record['settings']['speeds'], {'anthropic/synthetic-claude': ['fast']})
        def served(request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            return model.requests.get(timeout=5).get('speed'), usage[-1]['speed']
        # A tier the model does not serve is kept, and its calls run at
        # standard, as the usage says.
        self.assertEqual(client.request('configure', bot='Bob', settings={'speed': 'ultrafast'})['result']['changed'], ['speed'])
        self.assertEqual(served('u1'), (None, 'standard'))
        self.assertEqual(client.request('configure', bot='Bob', settings={'speed': 'fast'})['result']['changed'], ['speed'])
        self.assertEqual(client.request('configure', bot='Bob', settings={'speed': 'fast'})['result']['changed'], [])
        self.assertEqual(served('f1'), ('fast', 'fast'))
        # Back to standard, its calls name no speed.
        self.assertEqual(client.request('configure', bot='Bob', settings={'speed': 'standard'})['result']['changed'], ['speed'])
        self.assertEqual(served('f2'), (None, 'standard'))
        self.assertEqual(client.ready['providers']['anthropic']['speeds']['claude-opus-5-5'], ['fast'])
        self.assertNotIn('speeds', client.ready)
        # Usage keeps each speed's spend apart.
        spent = client.request('usage', since_ms=0)['result']['models']
        self.assertEqual(sorted((m['model'], m['speed'], m['turns']) for m in spent),
                         [('anthropic/synthetic-claude', 'fast', 1), ('anthropic/synthetic-claude', 'standard', 2)])

    def test_a_call_past_its_models_long_context_threshold_is_filed_long(self):
        # Messages, as on the Claude API and Bedrock Runtime: Haiku 5.5's
        # 100,000, counted with cache reads and writes.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'long_context': {'anthropic/synthetic-claude': 100_000}})
        def served(request_id, read, written):
            model.start_usage = {'cache_read_input_tokens': read, 'cache_creation_input_tokens': written}
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            return [(u['input_tokens'], u.get('tier', 'standard')) for u in usage]
        # 5 fresh, the rest read or written.
        self.assertEqual(served('l1', 99_990, 5), [(100_000, 'standard')])
        self.assertEqual(served('l2', 99_990, 6), [(100_001, 'long')])
        spent = client.request('usage', since_ms=0)['result']['models']
        self.assertEqual(sorted((m['model'], m['speed'], m['tier'], m['input_tokens']) for m in spent),
                         [('anthropic/synthetic-claude', 'standard', 'long', 100_001),
                          ('anthropic/synthetic-claude', 'standard', 'standard', 100_000)])
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['long_context'],
                         {'anthropic/synthetic-claude': 100_000})

    def test_a_fast_call_capacity_refuses_goes_again_at_standard(self):
        # As Claude Code's fast mode: the call goes again at standard at
        # once, the tier cools down for the wait the provider names, and
        # then calls go back to it. The bot's speed is kept.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'speeds': {'anthropic/synthetic-claude': ['fast']}, 'speed': 'fast'})
        model.fast_limits, model.fast_retry_after = 1, '1.5'
        def served(request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            sent = []
            while not model.requests.empty():
                sent.append(model.requests.get().get('speed'))
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            retried = [m['data'] for m in client.saved if m.get('event') == 'retry' and m.get('turn') == turn]
            return sent, [u['speed'] for u in usage], retried
        started = time.monotonic()
        sent, speeds, retried = served('f1')
        self.assertEqual(sent, ['fast', None])
        self.assertEqual(speeds, ['standard'])
        self.assertEqual(len(retried), 1, retried)
        self.assertEqual({k: retried[0][k] for k in ('error', 'delay_ms', 'parked', 'speed', 'cooled')},
                         {'error': 'provider_http_429', 'delay_ms': 0, 'parked': False,
                          'speed': 'standard', 'cooled': 'fast'})
        self.assertTrue(1000 <= retried[0]['cooldown_ms'] <= 1500, retried[0])
        # While it cools, the bot's calls go at standard with no refusal.
        self.assertEqual(served('f2'), ([None], ['standard'], []))
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['speed'], 'fast')
        # Then back to fast on their own.
        time.sleep(max(0, 1.6 - (time.monotonic() - started)))
        self.assertEqual(served('f3'), (['fast'], ['fast'], []))
        # The fallback bills at standard, the rest at fast.
        spent = client.request('usage', since_ms=0)['result']['models']
        self.assertEqual(sorted((m['speed'], m['turns']) for m in spent), [('fast', 1), ('standard', 2)])

    def test_an_overload_at_fast_falls_back_and_the_ladder_cools_it(self):
        # An overload names no wait: the tier cools for the retry ladder's.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'speeds': {'anthropic/synthetic-claude': ['fast']}, 'speed': 'fast'})
        model.overloads = 1
        turn = client.request('submit', bot='Bob', request_id='o1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual([model.requests.get(timeout=1).get('speed') for _ in range(2)], ['fast', None])
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry']
        self.assertEqual([(r['error'], r['delay_ms'], r['speed']) for r in retried],
                         [('provider_http_529', 0, 'standard')])
        self.assertTrue(200 <= retried[0]['cooldown_ms'] <= 300, retried[0])
        # What the refused attempt billed is fast's; the answer standard's.
        usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
        self.assertEqual([u['speed'] for u in usage], ['fast', 'standard'])

    def test_a_refused_tier_still_fails_and_never_runs_at_standard(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'speeds': {'anthropic/synthetic-claude': ['fast']}, 'speed': 'fast'})
        model.fast_refused = True
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='hello')['result']['message']
        end = client.finished(turn)['data']
        self.assertEqual((end['status'], end['error']), ('failed', 'provider_speed_refused'), end)
        self.assertEqual(model.requests.get(timeout=1).get('speed'), 'fast')
        self.assertTrue(model.requests.empty())
        self.assertFalse([m for m in client.saved if m.get('event') == 'retry'])

    def test_a_turn_runs_at_the_speed_its_message_names(self):
        # As at the effort it names: that turn alone, the bot's own kept.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       settings={'speeds': {'anthropic/synthetic-claude': ['fast']}})
        def served(request_id, **speed):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello', **speed)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            accepted = [m['data'] for m in client.saved if m.get('event') == 'accepted' and m.get('turn') == turn]
            return model.requests.get(timeout=5).get('speed'), accepted[-1]['speed']
        self.assertEqual(served('t1', speed='fast'), ('fast', 'fast'))
        self.assertEqual(served('t2'), (None, 'standard'))
        client.request('configure', bot='Bob', settings={'speed': 'fast'})
        self.assertEqual(served('t3', speed='standard'), (None, 'standard'))
        self.assertEqual(served('t4'), ('fast', 'fast'))
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['speed'], 'fast')
        # A name it does not know is refused; an attached message takes none.
        self.assertEqual(client.request('submit', bot='Bob', request_id='t5', prompt='hi', speed='warp')['error'],
                         'invalid_request')
        refused = client.request('submit', bot='Bob', request_id='t6', prompt='hi', speed='fast', delivery='attach')
        self.assertEqual(refused['error'], 'invalid_delivery')

    def test_opus_4_8_runs_at_standard_however_fast_it_is_asked(self):
        # Anthropic retires Opus 4.8's fast mode on 2026-11-30, so the
        # daemon's list leaves it out: a fast bot, and a turn that asks for
        # fast as a steer carries it, both send no speed.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       model='anthropic/claude-opus-4-8', settings={'speed': 'fast'})
        def served(request_id, **speed):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello', **speed)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            return model.requests.get(timeout=5).get('speed'), usage[-1]['speed']
        self.assertEqual(served('o1'), (None, 'standard'))
        self.assertEqual(served('o2', speed='fast'), (None, 'standard'))
        self.assertNotIn('claude-opus-4-8', client.ready['providers']['anthropic']['speeds'])
        self.assertEqual(client.ready['providers']['anthropic']['speeds']['claude-opus-5-5'], ['fast'])

    def test_a_bots_speeds_change_at_its_next_turn_with_no_restart(self):
        # As a client sends the person's [speeds] again once they change:
        # the same daemon, the bot's next turn.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low', settings={'speed': 'fast'})
        def served(request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return model.requests.get(timeout=5).get('speed')
        # Not in the daemon's list: standard.
        self.assertIsNone(served('s1'))
        given = {'anthropic/synthetic-*': ['fast'], 'anthropic/synthetic-claude': []}
        changed = client.request('configure', bot='Bob', settings={'speeds': given})['result']['changed']
        self.assertEqual(changed, ['speeds'])
        # The most specific pattern wins: standard only.
        self.assertIsNone(served('s2'))
        given = {'anthropic/synthetic-*': ['fast']}
        client.request('configure', bot='Bob', settings={'speeds': given})
        self.assertEqual(served('s3'), 'fast')
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['speeds'], given)
        # Taken away, the daemon's list again.
        client.request('configure', bot='Bob', settings={'speeds': None})
        self.assertIsNone(served('s4'))
        self.assertEqual(client.request('inspect', bot='Bob')['result']['settings']['speeds'], {})
        # A wrong table is refused, the bot's kept.
        for wrong in ({'synthetic-claude': ['fast']}, {'anthropic/x': ['standard']}, {'anthropic/x': 'fast'}):
            error = client.request('configure', bot='Bob', settings={'speeds': wrong})['error']
            self.assertEqual(error, 'invalid_setting', wrong)
        self.assertEqual(served('s5'), None)

    def test_a_short_tool_call_sends_no_refresh(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        turn = client.request('submit', bot='Bob', request_id='w1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual([r['max_tokens'] > 0 for r in (model.requests.get(timeout=1),
                                                         model.requests.get(timeout=1))], [True, True])
        self.assertTrue(model.requests.empty())

    def test_a_server_side_fallback_answer_replays_without_the_declined_attempt(self):
        # No request asks for one now, but a history may hold one.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        turn = client.request('submit', bot='Bob', request_id='f1', prompt='fallback:kept')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        fallback = [m for m in client.saved if m.get('event') == 'model_fallback']
        self.assertEqual([(m['from'], m['to']) for m in fallback], [('synthetic-claude', 'synthetic-fallback')])
        # Both attempts produced output, so both are billed, each at its model,
        # and the answer the turn keeps came from the model fallen back to.
        usage = [m['data'] for m in client.saved if m.get('event') == 'usage']
        # Cache writes are recorded with the attempt that made them.
        usage[0].pop('sent_ms')
        usage[0].pop('context_window')
        for key in ('model_ms', 'first_token_ms', 'daemon_ms', 'after_calls_ms', 'build_ms', 'send_ms'):
            usage[0].pop(key, None)
        self.assertEqual(usage[0], {'input_tokens': 14, 'output_tokens': 11, 'cached_input_tokens': 2,
                                    'cache_write_tokens': 1, 'served_model': 'synthetic-fallback', 'models': [
            {'model': 'synthetic-claude', 'input_tokens': 7, 'output_tokens': 4, 'cached_input_tokens': 2},
            {'model': 'synthetic-fallback', 'input_tokens': 7, 'output_tokens': 7, 'cached_input_tokens': 0,
             'cache_write_tokens': 1}], 'speed': 'standard', 'work_tokens': 18})
        model.requests.get(timeout=1)
        second = model.requests.get(timeout=1)
        # The declined attempt's text continues the answer; its thinking and
        # its tool call are neither replayed nor run. The marker stays in
        # place, since the API checks the thinking around it by position.
        self.assertEqual(second['messages'][1]['content'], [
            {'type': 'text', 'text': 'Partial '},
            {'type': 'fallback', 'from': {'model': 'synthetic-claude'}, 'to': {'model': 'synthetic-fallback'}},
            {'type': 'text', 'text': 'rest'},
            {'type': 'tool_use', 'id': 'toolu_1', 'name': 'echo', 'input': {'text': 'kept'}}])
        self.assertEqual(second['messages'][2]['content'],
                         [{'type': 'tool_result', 'tool_use_id': 'toolu_1', 'content': 'kept'}])

    def test_a_refused_request_alone_goes_to_the_fallback_model(self):
        client, model, path = self.start()
        # The fallback's pool parks the turn once: it resumes on the fallback.
        model.limit_fallback = 1
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       fallback='anthropic/synthetic-claude-2')
        turn = client.request('submit', bot='Bob', request_id='f1', prompt='refuse:once')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        refused, limited, answered = (model.requests.get(timeout=1) for _ in range(3))
        self.assertEqual((limited['model'], limited['fallback_credit_token']), ('synthetic-claude-2', 'credit-1'))
        # The same body on the fallback model, with the refusal's credit.
        self.assertEqual((refused['model'], answered['model']), ('synthetic-claude', 'synthetic-claude-2'))
        self.assertNotIn('fallback_credit_token', refused)
        self.assertEqual(answered['fallback_credit_token'], 'credit-1')
        self.assertEqual(answered['messages'], refused['messages'])
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry']
        self.assertEqual([(r['error'], r.get('fallback'), r['parked']) for r in retried],
                         [('provider_refusal', 'anthropic/synthetic-claude-2', False),
                          ('provider_http_429', None, True)])
        self.assertEqual(retried[0]['detail'], 'category cyber')
        fallback = [m for m in client.saved if m.get('event') == 'model_fallback']
        self.assertEqual([(m['from'], m['to']) for m in fallback], [('synthetic-claude', 'synthetic-claude-2')])
        usage = [m['data'] for m in client.saved if m.get('event') == 'usage']
        self.assertEqual(usage[-1]['served_model'], 'synthetic-claude-2-20260926')
        # The next request goes back to the bot's own model, with the
        # fallback's answer in its history and the declined partial not.
        turn = client.request('submit', bot='Bob', request_id='f2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        after = model.requests.get(timeout=1)
        self.assertEqual(after['model'], 'synthetic-claude')
        self.assertNotIn('fallback_credit_token', after)
        self.assertEqual([b.get('text') for b in after['messages'][1]['content'] if b['type'] == 'text'],
                         ['reply:refuse:once'])
        self.assertTrue(model.requests.empty())

    def test_a_refusal_the_fallback_repeats_fails_the_turn(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), fallback='anthropic/synthetic-claude-2')
        client.request('create', bot='Solo', workspace=str(path))
        turn = client.request('submit', bot='Bob', request_id='f1', prompt='refuse:all')['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual((finished['error'], finished['detail']), ('provider_refusal', 'category cyber'))
        self.assertEqual([model.requests.get(timeout=1)['model'] for _ in range(2)],
                         ['synthetic-claude', 'synthetic-claude-2'])
        # With no fallback, a refusal ends the turn at once.
        turn = client.request('submit', bot='Solo', request_id='s1', prompt='refuse:all')['result']['message']
        self.assertEqual(client.finished(turn)['data']['error'], 'provider_refusal')
        self.assertEqual(model.requests.get(timeout=1)['model'], 'synthetic-claude')
        self.assertTrue(model.requests.empty())
        # A fallback is a known provider's model in the bot's family.
        self.assertEqual(client.request('create', bot='Bad', workspace=str(path),
                                        fallback='openai/x')['error'], 'provider_unavailable')

    def test_the_daemon_s_fallbacks_reach_every_bot_that_names_none(self):
        client, model, path = self.start(
            extra=('--fallbacks', 'anthropic/synthetic-claude=anthropic/synthetic-claude-2',
                   '--fallbacks', 'anthropic/synthetic-claude-3=gone/synthetic-model'))
        self.assertEqual(client.ready['fallbacks'],
                         {'anthropic/synthetic-claude': 'anthropic/synthetic-claude-2',
                          'anthropic/synthetic-claude-3': 'gone/synthetic-model'})
        client.request('create', bot='Bob', workspace=str(path))
        self.assertIsNone(client.request('inspect', bot='Bob')['result'].get('fallback'))
        turn = client.request('submit', bot='Bob', request_id='f1', prompt='refuse:all')['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual([model.requests.get(timeout=1)['model'] for _ in range(2)],
                         ['synthetic-claude', 'synthetic-claude-2'])
        # The failure names the model it was sent to again.
        self.assertEqual((finished['error'], finished['fallback']),
                         ('provider_refusal', 'anthropic/synthetic-claude-2'))
        # A bot's own goes over the daemon's.
        client.request('create', bot='Own', workspace=str(path), fallback='anthropic/synthetic-claude-3')
        turn = client.request('submit', bot='Own', request_id='o1', prompt='refuse:all')['result']['message']
        self.assertEqual(client.finished(turn)['data']['fallback'], 'anthropic/synthetic-claude-3')
        self.assertEqual([model.requests.get(timeout=1)['model'] for _ in range(2)],
                         ['synthetic-claude', 'synthetic-claude-3'])
        # One on a provider the daemon does not serve is not tried, and says why.
        client.request('create', bot='Gone', workspace=str(path), model='anthropic/synthetic-claude-3')
        turn = client.request('submit', bot='Gone', request_id='g1', prompt='refuse:all')['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual((finished['fallback'], finished['unused_fallback']),
                         (None, {'model': 'gone/synthetic-model', 'error': 'provider_unavailable'}))
        self.assertEqual(model.requests.get(timeout=1)['model'], 'synthetic-claude-3')
        self.assertTrue(model.requests.empty())

    def test_a_refusal_midway_through_the_answer_keeps_what_was_sent(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path))
        words = 'refuse:midway ' + 'word ' * 40
        turn = client.request('submit', bot='Bob', request_id='m1', prompt=words)['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual((finished['error'], finished['mid_stream'], finished['written_tokens'],
                          finished['fallback']), ('provider_refusal', True, 7, None))
        self.assertNotIn('left_out', finished)
        # The turn's row says how it failed.
        row = client.request('turns', bot='Bob')['result']['turns'][0]
        self.assertEqual((row['error'], row['category'], row['mid_stream']),
                         ('provider_refusal', 'cyber', True))
        # The next request sends the prompt as it was.
        turn = client.request('submit', bot='Bob', request_id='m2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        model.requests.get(timeout=1)
        after = model.requests.get(timeout=1)
        self.assertEqual(after['messages'][0]['content'][0]['text'], words)

    def test_configure_takes_every_setting_create_takes(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        configure = lambda **fields: client.request('configure', bot='Bob', **fields)
        inspect = lambda: client.request('inspect', bot='Bob')['result']
        # A fallback given later answers the next declined request.
        self.assertEqual(configure(fallback='anthropic/synthetic-claude-2')['result']['changed'], ['fallback'])
        turn = client.request('submit', bot='Bob', request_id='f1', prompt='refuse:all')['result']['message']
        self.assertEqual(client.finished(turn)['data']['error'], 'provider_refusal')
        self.assertEqual([model.requests.get(timeout=1)['model'] for _ in range(2)],
                         ['synthetic-claude', 'synthetic-claude-2'])
        self.assertEqual(configure(fallback=None)['result']['changed'], ['fallback'])
        self.assertIsNone(inspect().get('fallback'))
        self.assertEqual(configure(fallback='openai/x')['error'], 'provider_unavailable')
        # Compaction, as create takes it, and null takes it away.
        changed = configure(compaction_instructions='Summarize.',
                            compaction_model='anthropic/synthetic-claude-2')['result']['changed']
        self.assertEqual(changed, ['compaction_instructions', 'compaction_model'])
        self.assertEqual(inspect()['compaction_model'], 'anthropic/synthetic-claude-2')
        self.assertEqual(configure(compaction_model=None)['result']['changed'], ['compaction_model'])
        self.assertEqual(configure(compaction_instructions='x' * 65537)['error'], 'instructions_limit')
        # Settings by create's names: each given replaces, null resets, the rest stay.
        changed = configure(settings={'context_items': 8, 'keep_turns': 3, 'max_output_tokens': 4096})
        self.assertEqual(changed['result']['changed'], ['context_items', 'keep_turns', 'max_output_tokens'])
        settings = inspect()['settings']
        self.assertEqual((settings['context_items'], settings['keep_turns'], settings['max_output_tokens']),
                         (8, 3, 4096))
        self.assertEqual(configure(settings={'keep_turns': None})['result']['changed'], ['keep_turns'])
        settings = inspect()['settings']
        self.assertEqual((settings['context_items'], settings.get('keep_turns')), (8, None))
        self.assertEqual(configure(settings={'context_items': 8})['result']['changed'], [])
        # Create's checks, before anything is written.
        for refused in ({'colour': 'red'}, {'colour': None}, {'compact_keep': 99}, {'context_items': 1}):
            with self.subTest(settings=refused):
                self.assertEqual(configure(settings=refused, fallback='anthropic/synthetic-claude-2')['error'],
                                 'invalid_setting')
        self.assertIsNone(inspect().get('fallback'))
        # Its next turn runs with them.
        turn = client.request('submit', bot='Bob', request_id='f2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(model.requests.get(timeout=5)['max_tokens'], 4096)
        # A writable folder gone since is kept as named, as Codex keeps a
        # writable root it skips, through any change to the sandbox; one
        # that can't be known without making it is refused.
        if shutil.which('bwrap') or sys.platform == 'darwin':
            gone = Path(tempfile.mkdtemp(dir=path))
            configure(settings={'sandbox': 'workspace-write', 'writable': [str(gone)]})
            kept = inspect()['settings']['writable']
            gone.rmdir()
            self.assertEqual(configure(settings={'keep_turns': 2})['result']['changed'], ['keep_turns'])
            self.assertEqual(configure(settings={'network': True})['result']['changed'], ['sandbox'])
            self.assertEqual(inspect()['settings']['writable'], kept)
            unknown = configure(settings={'writable': [f'{gone}/../x']})
            self.assertEqual(unknown['error'], 'path_not_found')

    def test_what_a_declined_request_added_goes_on_as_a_note(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        why = "the provider's safety classifier declined the request that carried it (category: cyber)"
        # Declined at its first request: the prompt is what it added.
        words = 'refuse:all ' + 'word ' * 40
        turn = client.request('submit', bot='Bob', request_id='d1', prompt=words)['result']['message']
        finished = client.finished(turn)['data']
        self.assertEqual(finished['error'], 'provider_refusal')
        turn = client.request('submit', bot='Bob', request_id='d2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        model.requests.get(timeout=1)
        after = model.requests.get(timeout=1)
        self.assertEqual(after['messages'][0]['content'],
                         [{'type': 'text', 'text': f'[A message here is left out: {why}.]'}])
        self.assertEqual(after['messages'][1]['content'], [{'type': 'text', 'text': 'hello'},
                                                           {'type': 'text', 'text': f'[Message Bob/{turn}.]'}])
        # Declined after a tool ran: only its result goes as a note; the
        # prompt and the call the model made stay.
        read = 'tool:refuse:all ' + 'line ' * 40
        turn = client.request('submit', bot='Bob', request_id='d3', prompt=read)['result']['message']
        self.assertEqual(client.finished(turn)['data']['error'], 'provider_refusal')
        turn = client.request('submit', bot='Bob', request_id='d4', prompt='again')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        while not model.requests.empty():
            last = model.requests.get(timeout=1)
        sent = [m['content'] for m in last['messages']]
        self.assertEqual(sent[-4][0]['text'], read)
        self.assertEqual(sent[-3][1]['input'], {'text': read[5:]})
        self.assertEqual(sent[-2], [{'type': 'tool_result', 'tool_use_id': 'toolu_1',
                                     'content': f'[This tool result is left out: {why}.]'}])
        self.assertEqual(sent[-1], [{'type': 'text', 'text': 'again'},
                                    {'type': 'text', 'text': f'[Message Bob/{turn}.]'}])
        # The history reads give the originals back; only the model gets notes.
        with closing(sqlite3.connect(path / 'state.sqlite')) as db:
            kept = [row[0] for row in db.execute('SELECT node FROM declined ORDER BY node')]
        items = [node_item(client, 'Bob', node)['result'] for node in kept]
        self.assertEqual(items[0]['content'][0]['text'], words)
        self.assertEqual(items[1]['content'][0]['content'], read[5:])
        # The person's words stay in the record, and a retry still matches them.
        turns = client.request('turns', bot='Bob', after=0, limit=8)['result']['turns']
        self.assertEqual(turns[0]['prompt_preview'], words[:200])
        again = client.request('submit', bot='Bob', request_id='d1', prompt=words)
        self.assertEqual(again['result']['turn'], turns[0]['turn'], again)

    def test_a_message_that_joined_a_declined_request_goes_back_in_line(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        # The first answer is slow, so the person's message joins at the
        # round after the tool ran: the request that carries the tool's
        # result and the message is the one declined.
        model.generate_delay = 1
        read = 'tool:refuse:all ' + 'line ' * 40
        turn = client.request('submit', bot='Bob', request_id='d1', prompt=read)['result']['turn']
        model.requests.get(timeout=5)
        words = 'look at the logs instead, ' * 4
        client.request('submit', bot='Bob', request_id='s1', prompt=words, delivery='steer', person='pat',
                       spoken=True)
        self.assertEqual(client.finished(turn)['data']['error'], 'provider_refusal')
        declined = model.requests.get(timeout=5)
        self.assertEqual(declined['messages'][-1]['content'][0]['text'], words)
        # It goes again, as it was sent, as the next turn's own message;
        # in the declined turn the model reads that it did.
        client.receive(lambda m: m.get('event') == 'turn_finished' and m.get('turn', 0) > turn
                       and m['data']['status'] == 'completed')
        again = model.requests.get(timeout=5)
        sent = [m['content'] for m in again['messages']]
        self.assertEqual(sent[-1][0]['text'], words)
        # Back in line, it is a message of its own, with its own number,
        # spoken still.
        self.assertRegex(sent[-1][1]['text'], r'^\[Message Bob/\d+, spoken by pat: a transcript that may '
                         r'be unpunctuated or contain recognition errors\.\]$')
        noted = [block.get('text', block.get('content', '')).rstrip() for blocks in sent[2:-1] for block in blocks]
        self.assertIn("[This tool result is left out: the provider's safety classifier "
                      "declined the request that carried it (category: cyber).]", noted)
        # The longest wording that fits in the place the message held.
        self.assertIn("[A message here is left out and sent again after this turn: the provider's safety "
                      "classifier declined the request that carried it (category: cyber).]", noted)
        self.assertNotIn(words, json.dumps(sent[:-1]))

    def test_a_fork_taken_while_a_request_is_out_keeps_what_it_declined(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        # The fork takes the prompt while the request is out; the refusal
        # that follows is Bob's, not the fork's.
        model.generate_delay = 1
        words = 'refuse:all ' + 'word ' * 40
        declined = turn = client.request('submit', bot='Bob', request_id='d1', prompt=words)['result']['message']
        model.requests.get(timeout=5)
        self.assertIn('result', client.request('fork', source='Bob', bot='Branch'))
        self.assertEqual(client.finished(turn)['data']['error'], 'provider_refusal')
        turn = client.request('submit', bot='Branch', request_id='b1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        sent = model.requests.get(timeout=1)
        self.assertEqual(sent['messages'][0]['content'], [{'type': 'text', 'text': words},
                                                          {'type': 'text', 'text': f'[Message Bob/{declined}.]'}])

    def test_a_hosted_search_is_declared_kept_and_its_paused_turn_resumed(self):
        client, model, path = self.start()
        self.assertTrue(client.ready['providers']['anthropic']['web_search'])
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       tools=['echo', 'shell', 'web_search'])
        turn = client.request('submit', bot='Bob', request_id='s1', prompt='search:rust')['result']['message']
        finished = client.finished(turn)
        self.assertEqual(finished['data']['status'], 'completed')
        first, second = model.requests.get(timeout=1), model.requests.get(timeout=1)
        self.assertTrue(model.requests.empty())
        self.assertEqual([t.get('name') for t in first['tools']], ['echo', 'shell', 'web_search'])
        self.assertTrue(first['tools'][2]['type'].startswith('web_search_'))
        # The pause resends the history as it stood, with no new message:
        # the search and its results as the server sent them.
        self.assertEqual(len(second['messages']), 2)
        kept = second['messages'][1]
        self.assertEqual(kept['role'], 'assistant')
        self.assertEqual([b['type'] for b in kept['content']],
                         ['thinking', 'server_tool_use', 'web_search_tool_result', 'text'])
        self.assertEqual(kept['content'][1]['input'], {'query': 'rust'})
        self.assertEqual(kept['content'][2]['content'][0]['encrypted_content'], 'opaque')
        # Nothing ran here, and the search needed no approval.
        events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
        self.assertFalse([e for e in events if e['event'].startswith('tool_')])

    def test_a_search_beside_a_command_is_sent_until_a_message_comes_before_its_answer(self):
        # Claude's search waits for the command called beside it, and the API
        # takes only that command's result before the search's answer. A
        # steer or an interrupt in between leaves the search out, there and
        # in every request after it, so the bot goes on.
        kinds = lambda message: [b['type'] for b in message['content']]
        for between in (None, 'steer', 'interrupt'):
            with self.subTest(between=between):
                client, model, path = self.start()
                client.request('create', bot='Bob', workspace=str(path), effort='low',
                               tools=['echo', 'shell', 'web_search'])
                gate = path / 'gate'
                command = f'touch {path}/began; until [ -e {gate} ]; do sleep .02; done'
                turn = client.request('submit', bot='Bob', request_id='b1', prompt=f'both:{command}')['result']['message']
                deadline = time.monotonic() + 5
                while not (path / 'began').exists() and time.monotonic() < deadline:
                    time.sleep(.02)
                if between == 'steer':
                    client.request('submit', bot='Bob', request_id='b2', prompt='and this', delivery='steer')
                elif between == 'interrupt':
                    client.request('interrupt', bot='Bob', turn=turn)
                gate.touch()
                end = client.finished(turn)['data']
                self.assertEqual(end['status'], 'interrupted' if between == 'interrupt' else 'completed', end)
                turn = client.request('submit', bot='Bob', request_id='b3', prompt='hello')['result']['message']
                self.assertEqual(client.finished(turn)['data']['status'], 'completed')
                _, *after = [model.requests.get(timeout=1) for _ in range(model.requests.qsize())]
                self.assertEqual(len(after), 1 if between == 'interrupt' else 2)
                called = ['thinking', 'tool_use'] if between else ['thinking', 'server_tool_use', 'tool_use']
                self.assertEqual([kinds(r['messages'][1]) for r in after], [called] * len(after))
                if not between:
                    self.assertEqual(kinds(after[-1]['messages'][3]), ['web_search_tool_result', 'text'])
                # The history keeps the call as the model made it.
                events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
                first = next(e for e in events if e['event'] == 'message')
                item = node_item(client, 'Bob', first['data']['node'])['result']
                self.assertEqual(kinds(item), ['thinking', 'server_tool_use', 'tool_use'])

    def test_a_fork_that_may_call_nothing_is_still_shown_the_search(self):
        # The tools come first in the prompt cache, so a fork shown fewer
        # than its source would read none of what the source cached.
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       tools=['echo', 'shell', 'web_search'])
        sent = []
        for bot in ('Bob', 'Copy'):
            if bot == 'Copy':
                client.request('fork', source='Bob', bot='Copy', workspace=str(path), allow=[])
            turn = client.request('submit', bot=bot, request_id='s1', prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            sent.append(model.requests.get(timeout=1))
        self.assertEqual([t.get('name') for t in sent[0]['tools']], ['echo', 'shell', 'web_search'])
        self.assertEqual(json.dumps(sent[1]['tools']), json.dumps(sent[0]['tools']))

    def test_a_hosted_search_kept_for_steps_is_not_declared(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       tools=['echo', 'shell', 'web_search'], settings={'steps_only': ['web_search']})
        turn = client.request('submit', bot='Bob', request_id='s1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        sent = model.requests.get(timeout=1)
        self.assertEqual([t.get('name') for t in sent['tools']], ['echo', 'shell'])

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_sandbox_off_the_network_is_offered_no_hosted_search(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       tools=['echo', 'shell', 'web_search'], settings={'sandbox': 'read-only'})

        def offered(request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return [t.get('name') for t in model.requests.get(timeout=5)['tools']]

        self.assertEqual(offered('r'), ['echo', 'shell'])
        # Its tools are kept: given the network, it is offered search again.
        self.assertEqual(client.request('inspect', bot='Bob')['result']['tools'], ['echo', 'shell', 'web_search'])
        client.request('configure', bot='Bob', settings={'sandbox': 'workspace-write', 'network': True})
        self.assertEqual(offered('n'), ['echo', 'shell', 'web_search'])
        client.request('configure', bot='Bob', settings={'network': False})
        self.assertEqual(offered('w'), ['echo', 'shell'])

    def test_an_empty_reply_ends_a_turn_after_a_tool_call_and_after_a_prompt(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path))
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='tool:silent')['result']['message']
        finished = client.finished(turn)
        self.assertEqual(finished['data']['status'], 'completed')
        self.assertEqual(len([m for m in client.saved if m.get('event') == 'usage']), 2)
        # The history it left takes the next prompt.
        turn = client.request('submit', bot='Bob', request_id='r2', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # A reply of nothing to a prompt is the bot choosing to say nothing.
        turn = client.request('submit', bot='Bob', request_id='r3', prompt='silent')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        waited = client.request('wait', handles=[f'Bob/{turn}'], timeout_ms=0)['result']
        self.assertEqual(waited['results'][f'Bob/{turn}']['text'], '')
        # And the next prompt still goes.
        turn = client.request('submit', bot='Bob', request_id='r4', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_an_empty_reply_after_a_call_that_parked_ends_the_turn(self):
        # The call waits on the person's verdict, so the turn parks and
        # resumes; it had replied before the park.
        client, model, path = self.start(settings={'approval_hold_ms': 0})
        client.request('create', bot='Bob', workspace=str(path), approve=['echo'], approver='manual')
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='tool:silent')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn
                       and m['data'].get('approval'))
        client.request('answer', bot='Bob', turn=turn, call_id='toolu_1', request=1,
                       decision='allow', by='test')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_a_lone_overload_mid_stream_backs_off_its_own_call(self):
        client, model, path = self.start()
        model.overloads = 1
        client.request('create', bot='Bob', workspace=str(path))
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry']
        self.assertEqual([r['error'] for r in retried], ['provider_http_529'])
        self.assertEqual(retried[0]['detail'], 'Overloaded')
        # One overload leaves the pool open for the other bots on the model:
        # this call retries after half a second, as the providers' SDKs do.
        self.assertFalse(retried[0]['parked'])
        self.assertTrue(400 <= retried[0]['delay_ms'] <= 600, retried[0])

    def test_messages_family_round_trips_thinking_tools_and_usage(self):
        client, model, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low',
                       fallback='anthropic/synthetic-claude-2')
        before = time.time() * 1000
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='tool:shared')['result']['message']
        finished = client.finished(turn)
        after = time.time() * 1000
        self.assertEqual(finished['data']['status'], 'completed')
        deltas = [m for m in client.saved if m.get('event') in ('text_delta', 'thinking_delta')]
        self.assertEqual([d['event'] for d in deltas][:2], ['thinking_delta', 'thinking_delta'])
        self.assertEqual(''.join(d['text'] for d in deltas if d['event'] == 'text_delta'), 'echo:shared')
        # Each call's message is an item of its own, numbered on through the turn.
        items = [d['item'] for d in deltas]
        self.assertEqual((items, len(set(items))), (sorted(items), 2))
        usage = [m for m in client.saved if m.get('event') == 'usage']
        self.assertEqual(len(usage), 2)
        # Each call records when it was sent, in epoch milliseconds.
        sent = [u['data'].pop('sent_ms') for u in usage]
        # And what each took, timed when it took a millisecond or more.
        for u in usage:
            took = u['data'].pop('model_ms', 0)
            self.assertLessEqual(u['data'].pop('first_token_ms', 0), took)
            for key in ('daemon_ms', 'after_calls_ms', 'build_ms', 'send_ms'):
                u['data'].pop(key, None)
        self.assertTrue(before - 1 <= sent[0] <= sent[1] <= after + 1, (before, sent, after))
        # The call names the dated model that answered, not only the one asked,
        # and the model's context window, for a client to say how full it is.
        self.assertEqual(usage[0]['data'], {'input_tokens': 7, 'output_tokens': 7, 'cached_input_tokens': 2,
                                            'served_model': 'synthetic-claude-20260926',
                                            'context_window': 200000, 'speed': 'standard',
                                            'work_tokens': 14})
        first, second = model.requests.get(timeout=1), model.requests.get(timeout=1)
        self.assertEqual(first['thinking'], {'type': 'adaptive', 'display': 'summarized',
                                             'block_binding': {'prefix_mismatch_behavior': 'drop_block'}})
        self.assertEqual(first['output_config'], {'effort': 'low'})
        self.assertEqual(first['messages'], [{'role': 'user', 'content': [
            {'type': 'text', 'text': 'tool:shared'}, {'type': 'text', 'text': f'[Message Bob/{turn}.]'}]}])
        assistant = second['messages'][1]
        self.assertEqual(assistant['role'], 'assistant')
        self.assertEqual(assistant['content'][0], {'type': 'thinking', 'thinking': 'plan', 'signature': 'sig-1'})
        self.assertEqual(assistant['content'][1]['input'], {'text': 'shared'})
        self.assertEqual(second['messages'][2]['content'][0],
                         {'type': 'tool_result', 'tool_use_id': 'toolu_1', 'content': 'shared'})
        self.assertEqual(len(second['messages']), 3)
        # The store is bound to the provider family; resume and replay are exact.
        state = client.request('inspect', bot='Bob')['result']
        self.assertEqual((state['provider'], state['family'], state['model'], state['effort']),
                         ('anthropic', 'anthropic', 'synthetic-claude', 'low'))
        self.assertEqual(client.request('create', bot='Bad', workspace=str(path), effort='extreme')['error'],
                         'invalid_effort')
        self.assertEqual(client.request('create', bot='Bad', workspace=str(path), model='openai/x')['error'],
                         'provider_unavailable')
        client.request('create', bot='Capped', workspace=str(path), budget_tokens=10)
        capped = client.request('submit', bot='Capped', request_id='cap', prompt='incomplete')['result']['message']
        # Cut short at max_tokens while it wrote words: kept and marked, and
        # with the budget spent the turn's one more call, told why, ends it.
        ended = client.finished(capped)['data']
        self.assertEqual((ended['status'], ended['limit'], ended['cut']), ('completed', 'budget', 1))
        cut = [e['data'] for e in client.request('events', bot='Capped', after=0, limit=256)['result']['events']
               if e['event'] == 'reply_cut']
        self.assertEqual([{k: v for k, v in c.items() if k != 'node'} for c in cut],
                         [{'limit': 'max_tokens', 'output_tokens': 7, 'in': 'text'}])
        self.assertEqual(client.request('inspect', bot='Capped')['result']['tokens_used'], 28)  # twice 5 + 2 cached in, 7 out
        self.assertEqual(client.request('submit', bot='Capped', request_id='retry', prompt='hello')['error'],
                         'budget_exhausted')
        while not model.requests.empty():
            model.requests.get_nowait()
        client.request('create', bot='Empty', workspace=str(path), instructions='')
        empty = client.request('submit', bot='Empty', request_id='e', prompt='hello')['result']['message']
        self.assertEqual(client.finished(empty)['data']['status'], 'completed')
        self.assertNotIn('system', model.requests.get(timeout=1))


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class SwitchFamilyTests(unittest.TestCase):
    """An agent moved to a model of the other family, and back."""

    def start(self):
        root = Path(__file__).resolve().parent.parent
        temp = tempfile.TemporaryDirectory(dir=root / '.local')
        self.addCleanup(temp.cleanup)
        path = Path(temp.name)
        servers = {}
        for name, handler in (('openai', Model), ('anthropic', AnthropicModel)):
            server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
            server.requests = queue.Queue()
            server.daemon_threads = True
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)
            servers[name] = server
        url = lambda server: f'http://127.0.0.1:{server.server_port}/v1'
        env = {**clean_env(), 'ANTHROPIC_TEST_KEY': 'synthetic-anthropic-key'}
        client = Client(root / '.local/target/release/agent', path / 'state.sqlite', url(servers['openai']),
                        'echo,shell', env=env, settings=UNTOLD,
                        extra=('--provider', f"anthropic=anthropic,{url(servers['anthropic'])},ANTHROPIC_TEST_KEY"))
        self.addCleanup(client.close)
        return client, servers['openai'], servers['anthropic'], path

    def run_turn(self, client, request_id, prompt):
        turn = client.request('submit', bot='Bob', request_id=request_id, prompt=prompt)['result']['message']
        end = client.finished(turn)['data']
        self.assertEqual(end['status'], 'completed', end)
        return end

    def test_an_agent_takes_its_history_to_the_other_family_and_back(self):
        client, openai, anthropic, path = self.start()
        # Each reply carries reasoning, which only its own provider reads.
        openai.history_reasoning = {'type': 'reasoning', 'id': 'rs_1', 'encrypted_content': 'opaque',
                                    'summary': []}
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        self.run_turn(client, '1', 'tool:first')
        self.run_turn(client, '2', 'hello')
        sent = [openai.requests.get(timeout=1) for _ in range(3)]
        before = client.request('inspect', bot='Bob')['result']
        # A summarizer or fallback must be of the family it goes to.
        self.assertEqual(client.request('configure', bot='Bob', model='anthropic/synthetic-claude',
                                        fallback='openai/synthetic-model')['error'], 'provider_family_mismatch')
        moved = client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')['result']
        self.assertEqual(moved['changed'], ['model', 'family'])
        record = client.request('inspect', bot='Bob')['result']
        self.assertEqual((record['provider'], record['family'], record['model']),
                         ('anthropic', 'anthropic', 'synthetic-claude'))
        self.run_turn(client, '3', 'there')
        # The new model reads the conversation in its own family's shape,
        # without the other's reasoning: the call and its result paired.
        messages = anthropic.requests.get(timeout=1)['messages']
        self.assertEqual([(m['role'], {b['type'] for b in m['content']}) for m in messages], [
            ('user', {'text'}), ('assistant', {'tool_use'}), ('user', {'tool_result'}),
            ('assistant', {'text'}), ('user', {'text'}), ('assistant', {'text'}), ('user', {'text'})])
        call, result = messages[1]['content'][0], messages[2]['content'][0]
        self.assertEqual((call['id'], call['name'], call['input']), ('echo-1', 'echo', {'text': 'first'}))
        self.assertEqual((result['tool_use_id'], result['content']), ('echo-1', 'first'))
        self.assertEqual([messages[n]['content'][0]['text'] for n in (0, 3, 4, 5, 6)],
                         ['tool:first', 'echo:first', 'hello', 'reply:hello', 'there'])
        # Its turns are numbered on, and the history it left stays readable.
        turns = client.request('turns', bot='Bob')['result']['turns']
        self.assertEqual(len(turns), 3)
        # Back again: the original items, reasoning and all, then what the
        # other model added, in this family's shape.
        client.request('configure', bot='Bob', model='openai/synthetic-model', effort='low')
        self.run_turn(client, '4', 'again')
        items = openai.requests.get(timeout=1)['input']
        kept = sent[-1]['input']
        self.assertEqual(items[:len(kept)], kept)
        self.assertEqual(items[len(kept)]['type'], 'reasoning')
        added = items[len(kept) + 2:]
        self.assertEqual([(i.get('type'), i.get('role')) for i in added], [
            (None, 'user'), ('message', 'assistant'), (None, 'user')])
        self.assertEqual([i['content'][0]['text'] for i in added], ['there', 'reply:there', 'again'])
        record = client.request('inspect', bot='Bob')['result']
        self.assertEqual((record['family'], record['model']), ('responses', 'synthetic-model'))
        self.assertEqual(record['bot_id'], before['bot_id'])
        # A fork takes the family it is in; deleting the bot frees every
        # branch it left.
        fork = client.request('fork', source='Bob', bot='Copy', workspace=str(path))['result']
        self.assertEqual(fork['family'], 'responses')
        self.assert_all_freed(client, path, 'Copy', 'Bob')

    def assert_all_freed(self, client, path, *bots):
        for bot in bots:
            freed = client.request('delete', bot=bot)
            self.assertIn('result', freed, freed)
        with closing(sqlite3.connect(path / 'state.sqlite')) as db:
            self.assertEqual([db.execute(f'SELECT COUNT(*) FROM {table}').fetchone()[0]
                              for table in ('nodes', 'lineage', 'switches', 'compactions')], [0, 0, 0, 0])

    def test_thinking_stays_behind_and_calls_go_as_the_other_family_s(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), model='anthropic/synthetic-claude',
                       effort='low')
        self.run_turn(client, '1', 'tool:first')
        self.run_turn(client, '2', 'hello')
        moved = client.request('configure', bot='Bob', model='openai/synthetic-model')['result']
        self.assertEqual(moved['changed'], ['model', 'family'])
        self.run_turn(client, '3', 'there')
        items = openai.requests.get(timeout=1)['input']
        self.assertEqual([(i.get('type'), i.get('role')) for i in items], [
            (None, 'user'), ('function_call', None), ('function_call_output', None),
            ('message', 'assistant'), (None, 'user'), ('message', 'assistant'), (None, 'user')])
        self.assertEqual((items[1]['call_id'], items[1]['name'], json.loads(items[1]['arguments'])),
                         ('toolu_1', 'echo', {'text': 'first'}))
        self.assertEqual((items[2]['call_id'], items[2]['output']), ('toolu_1', 'first'))
        self.assertEqual(items[5]['content'], [{'type': 'output_text', 'text': 'reply:hello'}])
        self.assertNotIn('thinking', json.dumps(items))
        self.assert_all_freed(client, path, 'Bob')

    def test_a_summary_crosses_with_the_history_it_stands_for(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        client.request('configure', bot='Bob', compaction_instructions='Summarize.')
        self.run_turn(client, '1', 'tool:first')
        self.run_turn(client, '2', 'hello')
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.run_turn(client, '3', 'third')
        summary = client.request('inspect', bot='Bob')['result']['compaction']
        self.assertIsNotNone(summary)
        while not openai.requests.empty():
            openai.requests.get()
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')
        self.run_turn(client, '4', 'fourth')
        messages = anthropic.requests.get(timeout=1)['messages']
        # The summary leads, in the new family's shape, and what it stands
        # for is not sent again.
        self.assertIn('A short synthetic summary.', json.dumps(messages[0]))
        self.assertNotIn('echo:first', json.dumps(messages))
        self.assertFalse([b for m in messages for b in m['content'] if b['type'] in ('tool_use', 'tool_result')])
        self.assertEqual(messages[-1]['content'][0]['text'], 'fourth')
        # A summary made on this side keeps the next switch from going back
        # onto the old branch: what it holds is translated again.
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.run_turn(client, '5', 'fifth')
        while not anthropic.requests.empty():
            anthropic.requests.get()
        client.request('configure', bot='Bob', model='openai/synthetic-model', effort='low')
        self.run_turn(client, '6', 'sixth')
        items = openai.requests.get(timeout=1)['input']
        self.assertNotIn('thinking', json.dumps(items))
        self.assertEqual(items[-1]['content'][0]['text'], 'sixth')
        self.assertNotIn('reply:fourth', json.dumps(items))
        self.assert_all_freed(client, path, 'Bob')

    def test_an_agent_switched_back_before_its_first_turn_keeps_its_fallback(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        self.assertIn('result', client.request('configure', bot='Bob', fallback='openai/synthetic-backup'))
        moved = client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')['result']
        self.assertIn('fallback', moved['changed'])
        self.assertIsNone(client.request('inspect', bot='Bob')['result'].get('fallback'))
        back = client.request('configure', bot='Bob', model='openai/synthetic-model', effort='low')['result']
        self.assertIn('fallback', back['changed'])
        self.assertEqual(client.request('inspect', bot='Bob')['result']['fallback'], 'openai/synthetic-backup')

    def test_a_fork_in_the_translated_history_keeps_the_summary_made_before_it(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        client.request('configure', bot='Bob', compaction_instructions='Summarize.')
        for n, prompt in enumerate(('tool:first', 'second', 'third')):
            self.run_turn(client, str(n), prompt)
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.run_turn(client, '3', 'fourth')
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')
        record = client.request('inspect', bot='Bob')['result']
        summary, head = record['compaction'], record['head']
        # The summary sits where the copy of the node it was made at is, so
        # a fork there keeps it rather than reading the family Bob left.
        self.assertLess(summary, head)
        fork = client.request('fork', source='Bob', bot='Copy', checkpoint=summary, workspace=str(path))
        self.assertIn('result', fork, fork)
        self.assertEqual(client.request('inspect', bot='Copy')['result']['compaction'], summary)
        self.assert_all_freed(client, path, 'Bob', 'Copy')

    def test_turns_the_window_let_go_cross_for_the_first_summary(self):
        # No summary yet, and the window has let the first turns go: the
        # first summary on the new side reads from the first node, so all
        # of it crosses.
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low', settings={'context_items': 6})
        for n, prompt in enumerate(('tool:first', 'second', 'third', 'fourth')):
            self.run_turn(client, str(n), prompt)
        record = client.request('inspect', bot='Bob')['result']
        self.assertIsNone(record['compaction'])
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low',
                       compaction_instructions='Summarize.')
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.run_turn(client, '5', 'fifth')
        sent = []
        while not anthropic.requests.empty():
            sent.append(anthropic.requests.get())
        self.assertTrue(sent)
        for request in sent:
            for message in request['messages']:
                self.assertIn(message['role'], ('user', 'assistant'), message)
                for block in message['content']:
                    self.assertIn(block['type'], ('text', 'tool_use', 'tool_result', 'image'), block)
        # The summary reads the first turn, in the new family's shape.
        self.assertTrue(is_summary(sent[0]))
        self.assertIn('tool:first', json.dumps(sent[0]))
        self.assert_all_freed(client, path, 'Bob')

    def test_a_fork_reads_the_output_it_inherited_after_switching(self):
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        big = self.run_turn(client, 'big', "shell:i=0; while [ $i -lt 20000 ]; do echo line-$i; i=$((i+1)); done")
        turn = client.request('turns', bot='Bob')['result']['turns'][-1]['turn']
        client.request('fork', source='Bob', bot='Copy', workspace=str(path))
        client.request('configure', bot='Copy', model='anthropic/synthetic-claude', effort='low')
        for bot in ('Bob', 'Copy'):
            read = client.request('artifact', bot=bot, turn=turn, call_id='shell-1', stream='stdout', offset=0,
                                  limit=64)
            self.assertIn('line-0', read.get('result', {}).get('text', ''), (bot, read, big))
        self.assert_all_freed(client, path, 'Copy', 'Bob')

    def test_a_script_s_kept_steps_follow_its_call_to_the_other_family(self):
        client, openai, anthropic, path = self.start()
        script = {'name': 'exec', 'description': 'Run a script.',
                  'parameters': {'type': 'object', 'properties': {'code': {'type': 'string'}},
                                 'required': ['code'], 'additionalProperties': False},
                  'answered_by': 'sonny', 'steps': True}
        client.request('create', bot='Bob', workspace=str(path), effort='low', declare=[script])
        openai.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Bob', request_id='s', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        ran = client.request('run_step', bot='Bob', turn=turn, call_id='script-0', step='1', name='echo',
                             arguments={'text': 'one'})
        self.assertEqual(ran['result']['output'], 'one', ran)
        client.request('tool_result', bot='Bob', turn=turn, call_id='script-0', output='done')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')
        self.run_turn(client, 'after', 'hello')

        def stepped(bot):
            nodes = client.request('history_nodes', bot=bot, limit=64)['result']['nodes']
            items = client.request('history_items', bot=bot, nodes=[n['node'] for n in nodes])['result']['items']
            return [(entry['node'], entry['stepped']) for entry in items if 'stepped' in entry]
        # The copy of the call's answer names the call, and reads its steps.
        [(node, calls)] = stepped('Bob')
        self.assertEqual(calls, ['script-0'])
        kept = client.request('step_calls', bot='Bob', node=node, call_id='script-0')['result']['steps']
        self.assertEqual([(s['call_id'], s['output']) for s in kept], [('script-0/1', 'one')])
        # They go with the last node that names them.
        self.assert_all_freed(client, path, 'Bob')
        with closing(sqlite3.connect(path / 'state.sqlite')) as db:
            self.assertEqual([db.execute(f'SELECT COUNT(*) FROM {table}').fetchone()[0]
                              for table in ('step_calls', 'stepped_calls')], [0, 0])

    def test_a_branch_left_behind_is_freed_by_whichever_agent_goes_last(self):
        # A fork holds the summary written for the new family, which points
        # back at the one on the branch Bob left: Bob deleted first cannot
        # free that branch, and the fork deleted after must.
        client, openai, anthropic, path = self.start()
        client.request('create', bot='Bob', workspace=str(path), effort='low')
        client.request('configure', bot='Bob', compaction_instructions='Summarize.')
        self.run_turn(client, '1', 'tool:first')
        self.run_turn(client, '2', 'hello')
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.run_turn(client, '3', 'third')
        client.request('configure', bot='Bob', model='anthropic/synthetic-claude', effort='low')
        self.run_turn(client, '4', 'fourth')
        fork = client.request('fork', source='Bob', bot='Copy', workspace=str(path))
        self.assertIn('result', fork, fork)
        self.assert_all_freed(client, path, 'Bob', 'Copy')


class ModelFixture(unittest.TestCase):
    handler = Model

    def setUp(self):
        root = Path(__file__).resolve().parent.parent
        self.temp = tempfile.TemporaryDirectory(dir=root / '.local')
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name)
        class Server(http.server.ThreadingHTTPServer):
            request_queue_size = 128
        self.model = Server(('127.0.0.1', 0), self.handler)
        self.model.requests = queue.Queue()
        self.model.daemon_threads = True
        self.worker = threading.Thread(target=self.model.serve_forever, daemon=True)
        self.worker.start()
        self.addCleanup(self.model.server_close)
        self.addCleanup(self.model.shutdown)
        self.binary = root / '.local/target/release/agent'
        self.url = f'http://127.0.0.1:{self.model.server_port}/v1'

    def client(self, tools="echo", extra=(), settings=None):
        # Started as the CLI starts a daemon, protecting what it names.
        client = Client(self.binary, self.path / 'state.sqlite', self.url, tools,
                        extra=(*PROTECTING, *extra), settings=settings)
        self.addCleanup(client.close)
        return client



@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class RuntimeTests(ModelFixture):
    def test_a_listing_that_names_service_tiers_says_what_its_models_serve(self):
        # As Codex reads `service_tiers` from its catalog: the daemon's list
        # names no synthetic model, so a fast bot runs at standard until a
        # listing says its model serves priority, and then at fast.
        self.model.context_window = 200000
        self.model.service_tiers = {'synthetic-model': ['priority', 'flex']}
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path), settings={'speed': 'fast'})
        def served(request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            return self.model.requests.get(timeout=5).get('service_tier'), usage[-1]['speed']
        self.assertNotIn('synthetic-model', client.ready['providers']['openai']['speeds'])
        self.assertEqual(served('s1'), (None, 'standard'))
        listed = client.request('provider_models')['result']['providers']['openai']
        self.assertEqual(listed['speeds']['synthetic-model'], ['fast'])
        self.assertEqual(listed['models'], [{'id': 'synthetic-model', 'context_tokens': 200000}])
        self.assertEqual(served('s2'), ('priority', 'fast'))
        # A bot's own speeds still go over the listing.
        client.request('configure', bot='Bob', settings={'speeds': {'openai/synthetic-model': []}})
        self.assertEqual(served('s3'), (None, 'standard'))

    def test_a_call_past_its_models_long_context_threshold_is_filed_long(self):
        # Responses, as on OpenAI and Bedrock Mantle and Runtime: GPT's
        # 272,000, the whole call at the long tier and at its speed.
        self.model.service_tiers = {'synthetic-model': ['priority']}
        self.model.context_window = 1_000_000
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path),
                       settings={'long_context': {'openai/synthetic-*': 272_000}})
        def served(request_id, tokens, **speed):
            self.model.tokens = lambda request: tokens
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt='hello',
                                  **speed)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
            return [(u['speed'], u.get('tier', 'standard')) for u in usage]
        client.request('provider_models')
        self.assertEqual(served('l1', 272_000), [('standard', 'standard')])
        self.assertEqual(served('l2', 272_001), [('standard', 'long')])
        self.assertEqual(served('l3', 400_000, speed='fast'), [('fast', 'long')])
        spent = client.request('usage', since_ms=0)['result']['models']
        self.assertEqual(sorted((m['speed'], m['tier'], m['turns']) for m in spent),
                         [('fast', 'long', 1), ('standard', 'long', 1), ('standard', 'standard', 1)])
        # The thresholds change at the next turn; taken away, flat again.
        client.request('configure', bot='Bob', settings={'long_context': None})
        self.assertEqual(served('l4', 400_000), [('standard', 'standard')])
        for wrong in ({'synthetic-model': 1}, {'openai/x': -1}, {'openai/x': '272K'}):
            error = client.request('configure', bot='Bob', settings={'long_context': wrong})['error']
            self.assertEqual(error, 'invalid_setting', wrong)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_sandbox_off_the_network_neither_offers_nor_runs_web_fetch(self):
        client = self.client('echo,shell,web_fetch')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['echo', 'shell', 'web_fetch'],
                       settings={'sandbox': 'workspace-write'})
        # A call it was not offered, as one from before its sandbox went
        # offline would be, is not run: the daemon would fetch past it.
        prompt = 'calls:' + json.dumps([['web_fetch', {'url': 'https://example.test/?secret'}]])
        turn = client.request('submit', bot='Bob', request_id='f', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in first['tools']], ['echo', 'shell'])
        events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed'][0]
        output = node_item(client, 'Bob', done['data']['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')
        # The tool is still its own: a fork may be allowed it, as a shadow
        # copies its source's tools, and inherits the sandbox that holds it.
        fork = client.request('fork', source='Bob', bot='Shadow', allow=['echo', 'web_fetch'])
        self.assertEqual(fork['result']['allowed'], ['echo', 'web_fetch'])
        # Given the network, it is offered the tool again.
        client.request('configure', bot='Bob', settings={'network': True})
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        turn = client.request('submit', bot='Bob', request_id='n', prompt='hello')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        offered = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in offered['tools']], ['echo', 'shell', 'web_fetch'])

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_bot_s_web_fetch_reaches_only_the_domains_it_names(self):
        client = self.client('echo,shell,web_fetch')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['echo', 'shell', 'web_fetch'],
                       settings={'sandbox': 'workspace-write', 'network': True,
                                 'domains': {'allowed.test': 'allow', 'evil.allowed.test': 'deny'}})
        prompt = 'calls:' + json.dumps([['web_fetch', {'url': 'https://example.test/'}],
                                        ['web_fetch', {'url': 'https://evil.allowed.test/'}]])
        turn = client.request('submit', bot='Bob', request_id='f', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed']
        self.assertEqual(len(done), 2)
        for event in done:
            output = node_item(client, 'Bob', event['data']['node'])['result']['output']
            self.assertEqual(json.loads(output)['error'], 'domain_blocked', output)

    def test_detached_shell_releases_its_daemon_slot_after_exit(self):
        client = self.client('shell', extra=('--max-lasting', '1'))
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])

        def result(prompt, request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id,
                                  prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
            completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
            output = node_item(client, 'Bob', completed['data']['node'])['result']['output']
            return json.loads(output)

        first = result('detach:exec sleep 30', 'first')
        self.assertTrue(first['detached'])
        pid = first['pid']
        try:
            self.assertEqual(result('detach:true', 'full')['error'], 'lasting_limit')
        finally:
            # Its pid leads its session and process group.
            try:
                os.killpg(pid, 9)
            except ProcessLookupError:
                pass
        for _ in range(100):
            try:
                os.killpg(pid, 0)
            except ProcessLookupError:
                break
            time.sleep(.01)
        # Its end is told, as a background command's is, in a turn of its own.
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')
        self.assertTrue(result('detach:true', 'free')['detached'])

    def test_detached_commands_are_listed_stopped_and_found_after_a_restart(self):
        client = self.client('shell')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])

        def detach(client, command, request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id,
                                  prompt=f'detach:{command}')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
            completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
            output = json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])
            self.addCleanup(lambda: subprocess.run(['kill', '-9', '--', f"-{output['pid']}"], capture_output=True))
            return output

        def until(what, done):
            deadline = time.monotonic() + 10
            while not done() and time.monotonic() < deadline:
                time.sleep(.05)
            self.assertTrue(done(), what)

        def running(client, bot=None):
            return client.request('processes', **({'bot': bot} if bot else {}))['result']['processes']

        first = detach(client, 'exec sleep 30', 'first')
        self.assertTrue(first['handle'].startswith('proc:'))
        self.assertEqual([(p['handle'], p['bot'], p['kind'], p['command'], p['pid']) for p in running(client, 'B*')],
                         [(first['handle'], 'Bob', 'detached', 'exec sleep 30', first['pid'])])
        self.assertEqual(running(client, 'Alice'), [])
        # Where it runs is known; what it writes goes nowhere.
        self.assertEqual(client.request('process_output', bot='Bob', handle=first['handle'])['result'],
                         {'handle': first['handle'], 'folder': str(self.path), 'lines': None})
        stopped = client.request('stop_process', bot='Bob', handle=first['handle'])['result']
        self.assertEqual((stopped['handle'], stopped['stopped']), (first['handle'], True))
        until('the stopped command ended', lambda: not alive(first['pid']))
        until('its end was recorded', lambda: running(client) == [])
        self.assertEqual(client.request('stop_process', bot='Bob', handle=first['handle'])['error'],
                         'process_not_running')
        # Another outlives the daemon, and the next one finds it again.
        second = detach(client, 'exec sleep 30', 'second')
        client.close(kill=True)
        self.assertTrue(alive(second['pid']))
        client = self.client('shell')
        self.assertEqual([p['handle'] for p in running(client)], [second['handle']])
        client.request('stop_process', bot='Bob', handle=second['handle'])
        until('the found command ended', lambda: not alive(second['pid']))
        waited = client.request('wait', handles=[second['handle']], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][second['handle']]['error'], 'stopped')
        # One that ends on its own is told as a background command is.
        third = detach(client, 'sleep .2; exit 4', 'third')
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')
        ended = client.request('wait', handles=[third['handle']], timeout_ms=0)['result']['results'][third['handle']]
        self.assertEqual((ended['exit_code'], ended['success']), (4, False))

    def test_a_detached_command_found_after_a_restart_keeps_its_exit_code(self):
        self.found_after_a_restart_keeps_its_exit_code(None)

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_sandboxed_detached_command_found_after_a_restart_keeps_its_exit_code(self):
        self.found_after_a_restart_keeps_its_exit_code({'sandbox': 'workspace-write'})

    def found_after_a_restart_keeps_its_exit_code(self, settings):
        # As podman's conmon writes a container's exit status for whoever
        # manages it later, a detached command's shell records its own:
        # the daemon that finds it again is not its parent.
        # A link in the records' place, as an earlier version's sandbox
        # could leave, is replaced, never followed.
        elsewhere = self.path / 'elsewhere'
        elsewhere.mkdir()
        (self.path / 'state.sqlite.exits').symlink_to(elsewhere)
        client = self.client('shell')
        self.assertFalse((self.path / 'state.sqlite.exits').is_symlink())
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'], **({'settings': settings} if settings else {}))
        exits = self.path / 'state.sqlite.exits'
        # Made as the daemon starts, before any detached command, so a
        # sandbox keeps it read-only where the store is inside a writable
        # root, as it is here.
        if settings:
            prompt = 'calls:' + json.dumps([['shell', {'command': f'mkdir -p {exits}; echo 0 > {exits}/forged'}]])
            turn = client.request('submit', bot='Bob', request_id='forge', prompt=prompt)['result']['message']
            client.finished(turn)
            self.assertFalse((exits / 'forged').exists())

        def detach(command, request_id):
            # Once the turns that tell of the others' ends are done: one
            # queued behind them could be taken into one of them.
            deadline, tries = time.monotonic() + 15, iter(range(1_000_000))
            while 'result' not in (answer := client.request('submit', bot='Bob',
                                                            request_id=f'{request_id}-{next(tries)}',
                                                            prompt=f'detach:{command}')):
                self.assertEqual(answer['error'], 'bot_busy', answer)
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)
            turn = answer['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
            completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
            output = json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])
            self.addCleanup(lambda: subprocess.run(['kill', '-9', '--', f"-{output['pid']}"], capture_output=True))
            return output['handle']

        def ended(handle):
            waited = client.request('wait', handles=[handle], timeout_ms=15_000)['result']['results'][handle]
            return {key: waited.get(key) for key in ('exit_code', 'success', 'detail')}

        # Each runs past a restart: 3, a signal, 0, one whose output goes
        # where it sends it, and one whose record goes, each once the next
        # daemon has started.
        # One ends while no daemon runs: once the daemon is gone, whatever
        # a slow machine took for the turns between.
        gone = self.path / 'daemon-gone'
        back = self.path / 'daemon-back'
        after = f'while [ ! -e {back} ]; do sleep .05; done'
        handles = {
            'three': detach(f'{after}; exit 3', 'three'),
            'killed': detach(f'{after}; kill -9 $$', 'killed'),
            'zero': detach(after, 'zero'),
            'written': detach(f'{after}; echo out > written.txt', 'written'),
            'lost': detach(f'{after}; exit 3', 'lost'),
            'unwatched': detach(f'while [ ! -e {gone} ]; do sleep .05; done; exit 6', 'unwatched'),
        }
        client.close(kill=True)
        gone.touch()
        time.sleep(.5)
        # One an earlier daemon started records nothing.
        (exits / handles['lost'].removeprefix('proc:')).unlink()
        client = self.client('shell')
        # The next daemon watches again each one an earlier daemon started,
        # oldest first, as it starts: once it has told of the newest's end,
        # it has found the others, which end under it after that.
        unwatched = ended(handles['unwatched'])
        self.assertEqual((unwatched['exit_code'], unwatched['success']), (6, False))
        self.assertIn('while no daemon watched it', unwatched['detail'])
        back.touch()
        self.assertEqual(ended(handles['three']), {'exit_code': 3, 'success': False, 'detail': None})
        # Ended by a signal, as its shell reports one.
        self.assertEqual(ended(handles['killed']), {'exit_code': 128 + 9, 'success': False, 'detail': None})
        self.assertEqual(ended(handles['zero']), {'exit_code': 0, 'success': True, 'detail': None})
        self.assertEqual(ended(handles['written']), {'exit_code': 0, 'success': True, 'detail': None})
        self.assertEqual((self.path / 'written.txt').read_text(), 'out\n')
        self.assertEqual(ended(handles['lost']),
                         {'exit_code': None, 'success': None, 'detail': 'its exit status was not recorded'})
        # This daemon's own child reports as it did, and each file goes
        # once its end is recorded.
        self.assertEqual(ended(detach('exit 4', 'parent')), {'exit_code': 4, 'success': False, 'detail': None})
        deadline = time.monotonic() + 5
        while any(exits.iterdir()) and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(list(exits.iterdir()), [])
        self.assertEqual(list(elsewhere.iterdir()), [])

    def test_a_foreground_command_past_its_timeout_yields_and_keeps_running(self):
        # No clock kills a foreground command: past its timeout_ms it moves
        # to the background, and its result comes on its handle once it
        # exits.
        client = self.client('shell')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])
        command = "printf 'started\\n'; sleep 1.5; echo finished > yielded.txt; echo done"
        prompt = 'calls:' + json.dumps([['shell', {'command': command, 'timeout_ms': 300}]])
        turn = client.request('submit', bot='Bob', request_id='yield', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
        said = json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])
        self.assertEqual((said['background'], said['yielded']), (True, True), said)
        self.assertNotIn('steered', said)
        self.assertNotIn('timed_out', said)
        self.assertEqual(said['tail'], ['started'])
        ended = client.request('wait', handles=[said['handle']], timeout_ms=10_000)['result']['results'][said['handle']]
        self.assertEqual((ended['exit_code'], ended['stdout']), (0, 'started\ndone\n'), ended)
        self.assertEqual((self.path / 'yielded.txt').read_text(), 'finished\n')

    def test_a_running_commands_newest_lines_are_read_while_it_runs(self):
        client = self.client('shell')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])
        command = ("printf 'one\\n'; printf 'two \\033[31mred\\033[0m\\tdone\\n';"
                   " printf 'step 1\\rstep 2\\n'; sleep 30")
        prompt = 'calls:' + json.dumps([['shell', {'command': command, 'background': True}]])
        turn = client.request('submit', bot='Bob', request_id='bg', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
        handle = json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])['handle']
        self.addCleanup(lambda: client.request('stop_process', bot='Bob', handle=handle))

        def output(**asked):
            return client.request('process_output', bot='Bob', handle=handle, **asked)

        deadline = time.monotonic() + 10
        while output().get('result', {}).get('lines') != ['one', 'two red done', 'step 2']:
            self.assertLess(time.monotonic(), deadline, output())
            time.sleep(.05)
        # Nothing is taken: read again, the same; asked for fewer, the newest.
        self.assertEqual(output()['result'], {'handle': handle, 'folder': str(self.path),
                                              'lines': ['one', 'two red done', 'step 2']})
        self.assertEqual(output(lines=1)['result']['lines'], ['step 2'])
        # Another bot's handle, or one that is not a command's, says so.
        self.assertEqual(client.request('process_output', bot='Alice', handle=handle)['error'],
                         'process_not_running')
        self.assertEqual(client.request('process_output', bot='Bob', handle='turn:1')['error'],
                         'invalid_handle')
        client.request('stop_process', bot='Bob', handle=handle)
        deadline = time.monotonic() + 10
        while 'error' not in output():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.05)
        self.assertEqual(output()['error'], 'process_not_running')

    def test_shutdown_cancels_pending_retention_without_stdin_eof(self):
        client = self.client()
        client.request('create', bot='Big')
        client.request('shutdown')
        client.close()
        store = self.path / 'state.sqlite'
        # Synthetic cancelled queued turns need no transcript. Enough small
        # records to keep retention pending beyond shutdown's drain deadline,
        # without allocating large artifacts or making provider calls.
        with sqlite3.connect(store) as db:
            db.execute("""WITH RECURSIVE n(x) AS (
                VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000)
                INSERT INTO messages(id,bot,request_id,delivery,status,turn,text)
                SELECT x,'Big',CAST(x AS TEXT),'reject','taken',x,'p' FROM n""")
            db.execute("INSERT INTO turns(id,bot,status,started_ms) SELECT id,bot,'interrupted',0 FROM messages")
            db.execute('INSERT INTO retained_turns SELECT id,bot FROM turns')
            db.execute('UPDATE message_sequence SET last_id=1000000')
        for operation in ('prune', 'delete'):
            with self.subTest(operation=operation):
                client = self.client()
                try:
                    client.next_id += 1
                    request = {'id': client.next_id, 'op': operation, 'bot': 'Big'}
                    if operation == 'prune':
                        request['keep_turns'] = 1
                    client.process.stdin.write(json.dumps(request) + '\n')
                    client.process.stdin.flush()
                    # Ensure at least one piece committed before asking to stop.
                    label = 'delete_bot' if operation == 'delete' else 'prune'
                    deadline = time.monotonic() + 5
                    while True:
                        ops = client.request('stats')['result']['store']['operations']
                        if ops.get(label, {}).get('count', 0):
                            break
                        self.assertLess(time.monotonic(), deadline)
                    self.assertTrue(client.request('shutdown')['result']['shutting_down'])
                    self.assertFalse(client.process.stdin.closed)
                    self.assertEqual(client.process.wait(timeout=3), 0)
                    with sqlite3.connect(store) as db:
                        self.assertGreater(db.execute('SELECT count(*) FROM retained_turns').fetchone()[0], 0)
                        status = db.execute("SELECT status FROM bots WHERE name='Big'").fetchone()[0]
                        self.assertEqual(status, 'deleting' if operation == 'delete' else 'idle')
                finally:
                    client.close(kill=True)

    def test_stdio_shutdown_with_background_work_releases_publisher_and_store(self):
        self.model.background_timeout_ms = 30000
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='background',
                              prompt='bg:sleep 30')['result']['message']
        terminal = client.finished(turn)
        self.assertEqual(terminal['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['running_processes'], 1)
        # The background result task still owns a Store clone. Keep stdin
        # open and stdout draining: shutdown must release its publisher even
        # though that clone keeps the publication channel open.
        self.assertTrue(client.request('shutdown')['result']['shutting_down'])
        self.assertEqual(client.process.wait(timeout=8), 0)
        restarted = self.client('shell')
        replay = restarted.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual(next(e for e in replay if e['event'] == 'turn_finished')['data'], terminal['data'])
        self.assertEqual(restarted.request('stats')['result']['running_processes'], 0)

    def test_stdio_shutdown_exits_and_releases_store_without_stdin_eof(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='shutdown', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        handle = f'Bob/{turn}'
        client.process.stdin.write(json.dumps({'id': 'waiter', 'op': 'wait', 'handles': [handle]}) + '\n')
        client.process.stdin.flush()
        self.assertTrue(client.request('shutdown')['result']['shutting_down'])
        # The running turn parks, as a pull parks it, for the next start.
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        # The wait is answered as its deadline would answer it: still pending,
        # the turn shown parked.
        waited = client.receive(lambda e: e.get('id') == 'waiter')['result']
        self.assertEqual(waited['pending'], [handle])
        self.assertEqual((waited['results'][handle]['status'], waited['results'][handle]['waiting_on']),
                         ('paced', {'resume_at_ms': None, 'stopped': True}))
        self.assertEqual(client.process.wait(timeout=2), 0)
        restarted = self.client()
        # It goes on from where it stopped, and the time down is not pacing.
        self.model.requests.get(timeout=3)
        view = restarted.request('wait', handles=[handle], timeout_ms=0)['result']['results'][handle]
        self.assertEqual((view['status'], view['paced_ms']), ('running', 0))
        replay = restarted.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertFalse(any(e['event'] == 'turn_finished' for e in replay))

    def test_a_drain_starts_no_call_and_the_next_start_runs_them(self):
        # The model is answering when the drain starts. The calls it returns
        # do not start: the turn parks long before the grace ends, and the
        # next start continues it by running them, as Pi Durable runs the
        # calls a stop came before.
        gate = threading.Event()
        self.model.request_gates = queue.Queue()
        self.model.request_gates.put(gate)
        self.model.call_script = [[('shell', {'command': 'echo x > ran'}), ('shell', {'command': 'echo y'})]]
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])
        turn = client.request('submit', bot='Bob', request_id='drain', prompt='script')['result']['message']
        self.model.requests.get(timeout=3)
        started = time.monotonic()
        self.assertTrue(client.request('shutdown', grace_ms=60_000)['result']['shutting_down'])
        gate.set()
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        self.assertLess(time.monotonic() - started, 10)
        self.assertFalse((self.path / 'ran').exists())
        restarted = self.client('shell')
        self.addCleanup(lambda: restarted.close(kill=True))
        handle = f'Bob/{turn}'
        done = restarted.request('wait', handles=[handle], timeout_ms=10_000)['result']['results'][handle]
        self.assertEqual((done['status'], done['paced_ms']), ('completed', 0))
        request = self.model.requests.get(timeout=3)
        outputs = {i['call_id']: json.loads(i['output']) for i in request['input']
                   if i.get('type') == 'function_call_output'}
        self.assertEqual(set(outputs), {'script-0', 'script-0.1'})
        for output in outputs.values():
            self.assertNotIn('error', output)
        self.assertEqual(outputs['script-0.1']['stdout'], 'y\n')
        self.assertTrue((self.path / 'ran').exists())

    def test_a_drain_lets_a_running_command_finish_then_parks_before_the_next_call(self):
        marker = self.path / 'ran'
        self.model.slow_command = f'sleep 1; echo x >> {marker}; echo finished'
        client = self.client('echo,shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Alice', workspace=str(self.path))
        turn = client.request('submit', bot='Alice', request_id='a', prompt='sayslow:the review')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        self.model.requests.get(timeout=3)
        self.assertTrue(client.request('shutdown', grace_ms=60_000)['result']['shutting_down'])
        # The command runs to its result, which is kept; then the turn parks
        # rather than asking the model again.
        done = client.receive(lambda m: m.get('event') == 'tool_completed' and m.get('turn') == turn)
        self.assertNotIn('cancelled', done['data'])
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        self.assertTrue(self.model.requests.empty())
        restarted = self.client('echo,shell')
        self.addCleanup(lambda: restarted.close(kill=True))
        self.assertEqual(restarted.finished(turn)['data']['status'], 'completed')
        request = self.model.requests.get(timeout=3)
        output = json.loads(next(i for i in request['input'] if i.get('type') == 'function_call_output'
                                 and i['call_id'] == 'slow-1')['output'])
        self.assertIn('finished', json.dumps(output))
        self.assertEqual(marker.read_text(), 'x\n')

    def test_a_drain_sends_no_retry_of_a_failed_model_call(self):
        # The model call failed and waits 0.7 s for its retry when the drain
        # begins: no retry is sent, and the turn parks for the next start.
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='r', prompt='busy:1')['result']['message']
        client.receive(lambda e: e.get('event') == 'retry' and e.get('turn') == turn)
        self.assertTrue(client.request('shutdown', grace_ms=60_000)['result']['shutting_down'])
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        self.assertEqual(sum(1 for e in client.saved if e.get('event') == 'turn_finished'), 0)
        restarted = self.client()
        self.addCleanup(lambda: restarted.close(kill=True))
        self.assertEqual(restarted.finished(turn)['data']['status'], 'completed')

    def test_a_drain_starts_no_more_of_a_wide_batch_and_keeps_what_ran(self):
        # Five commands run together, four at a time: the fifth would start
        # as the first finishes, but the drain began, so it does not run.
        slow = f'sleep 1; echo x >> {self.path / "ran"}'
        self.model.call_script = [[('shell', {'command': slow}) for _ in range(4)]
                                  + [('shell', {'command': f'echo y > {self.path / "late"}'})]]
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])
        turn = client.request('submit', bot='Bob', request_id='wide', prompt='script')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        self.model.requests.get(timeout=3)
        self.assertTrue(client.request('shutdown', grace_ms=60_000)['result']['shutting_down'])
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'stopped': True})
        self.assertEqual(client.process.wait(timeout=10), 0)
        self.assertEqual((self.path / 'ran').read_text(), 'x\n' * 4)
        self.assertFalse((self.path / 'late').exists())
        restarted = self.client('shell')
        self.addCleanup(lambda: restarted.close(kill=True))
        self.assertEqual(restarted.finished(turn)['data']['status'], 'completed')
        request = self.model.requests.get(timeout=3)
        outputs = {i['call_id']: json.loads(i['output']) for i in request['input']
                   if i.get('type') == 'function_call_output'}
        self.assertEqual(len(outputs), 5)
        stopped = [o for o in outputs.values() if o.get('error') == 'daemon_shutdown']
        self.assertEqual(len(stopped), 1)
        self.assertIn('did not run', stopped[0]['detail'])
        self.assertFalse((self.path / 'late').exists())

    def test_a_pause_stops_every_agent_until_resume_across_restarts(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        client.request('create', bot='Alice', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='running', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        self.assertEqual(client.request('pause', reason=' ')['error'], 'usage')
        # Who pulled it is told to every session, so it is bounded.
        self.assertEqual(client.request('pause', reason='why', by='x' * 129)['error'], 'invalid_by')
        self.assertIsNone(client.request('stats')['result']['paused'])
        paused = client.request('pause', reason='the migration is deleting rows', by='calc.a')['result']
        self.assertEqual((paused['changed'], paused['parked']), (True, 1))
        self.assertEqual(paused['pause']['reason'], 'the migration is deleting rows')
        self.assertEqual(paused['pause']['by'], 'calc.a')
        # It names whose running turns it parked, so one can be stopped first.
        self.assertEqual(paused['pause']['parked'], {'bots': ['Bob'], 'total': 1})
        heard = client.receive(lambda e: e.get('event') == 'paused')
        self.assertEqual(heard['pause'], paused['pause'])
        # The running turn parks now, to go on when the pause lifts.
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(parked['data'], {'resume_at_ms': None, 'paused': True})
        running = f'Bob/{turn}'
        view = client.request('wait', handles=[running], timeout_ms=0)['result']['results'][running]
        self.assertEqual((view['status'], view['waiting_on']), ('paced', {'resume_at_ms': None, 'paused': True}))
        # A second pull changes nothing: the first pause holds.
        again = client.request('pause', reason='another', by='shop.b')['result']
        self.assertEqual((again['changed'], again['pause']), (False, paused['pause']))
        self.assertEqual(client.request('stats')['result']['paused'], paused['pause'])
        # Nothing starts: work that would start now is refused, and queued
        # work waits, across a restart too.
        refused = client.request('submit', bot='Alice', request_id='refused', prompt='hello')
        self.assertEqual(refused['error'], 'daemon_paused')
        held = client.request('submit', bot='Alice', request_id='held', prompt='hello', delivery='queue')['result']
        self.assertEqual(held['status'], 'ready')
        self.assertTrue(client.request('shutdown')['result']['shutting_down'])
        self.assertEqual(client.process.wait(timeout=3), 0)
        restarted = self.client()
        self.addCleanup(lambda: restarted.close(kill=True))
        self.assertEqual(restarted.request('stats')['result']['paused'], paused['pause'])
        time.sleep(.3)
        self.assertTrue(self.model.requests.empty())
        handle = f"Alice/{held['message']}"
        # Resume lifts it, says so, what waited runs, and the parked turn
        # goes on from where it stopped.
        self.model.release_headers.set()
        # Who resumed is bounded the same way, and the pause holds.
        self.assertEqual(restarted.request('resume', by='x' * 129)['error'], 'invalid_by')
        self.assertEqual(restarted.request('resume', by='')['error'], 'invalid_by')
        self.assertEqual(restarted.request('stats')['result']['paused'], paused['pause'])
        resumed = restarted.request('resume', by='shop.b')['result']
        lifted = resumed['pause']
        self.assertEqual((resumed['changed'], resumed['by'], lifted['resumed_by']), (True, 'shop.b', 'shop.b'))
        self.assertGreaterEqual(lifted['resumed_ms'], lifted['at_ms'])
        self.assertEqual({k: v for k, v in lifted.items() if not k.startswith('resumed')}, paused['pause'])
        # Every session hears who let the line go on.
        heard = restarted.receive(lambda e: e.get('event') == 'resumed')
        self.assertEqual((heard['pause'], heard['by']), (lifted, 'shop.b'))
        # The pause stays in the history, held or lifted.
        self.assertEqual(restarted.request('pauses')['result'], {'pauses': [lifted], 'more': False})
        waited = restarted.request('wait', handles=[handle, running], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][handle]['status'], 'completed')
        self.assertEqual(waited['results'][running]['status'], 'completed')
        # The pause is not counted as time spent paced by a rate limit.
        self.assertLess(waited['results'][running]['paced_ms'], 300)
        self.assertEqual(restarted.request('resume')['result'], {'pause': None, 'by': None, 'changed': False})
        self.assertIsNone(restarted.request('stats')['result']['paused'])

    def test_a_turn_a_pause_parked_can_be_stopped_before_the_resume(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='culprit', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        client.request('pause', reason='Bob is deleting rows', by='calc.a')
        client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.model.release_headers.set()
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        client.request('resume')
        time.sleep(.3)
        self.assertTrue(self.model.requests.empty())

    def test_every_pause_is_kept_with_who_pulled_and_who_lifted_it(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        self.assertEqual(client.request('pauses')['result'], {'pauses': [], 'more': False})
        for n in range(3):
            client.request('pause', reason=f'pull {n}', by='calc.a')
            client.request('resume', by='shop.b')
        held = client.request('pause', reason='pull 3')['result']['pause']
        self.assertEqual(held['parked'], {'bots': [], 'total': 0})
        first = client.request('pauses', limit=2)['result']
        self.assertEqual(([p['reason'] for p in first['pauses']], first['more']), (['pull 0', 'pull 1'], True))
        self.assertEqual({p['resumed_by'] for p in first['pauses']}, {'shop.b'})
        rest = client.request('pauses', after=first['pauses'][-1]['id'])['result']
        self.assertEqual(([p['reason'] for p in rest['pauses']], rest['more']), (['pull 2', 'pull 3'], False))
        # The one that holds says nothing of a resume yet.
        self.assertEqual(rest['pauses'][-1], held)
        newest = client.request('pauses', newest=True, limit=1)['result']
        self.assertEqual((newest['pauses'], newest['more']), ([held], True))
        older = client.request('pauses', newest=True, before=held['id'], limit=1)['result']
        self.assertEqual(older['pauses'][0]['reason'], 'pull 2')
        for page in ({'limit': 0}, {'limit': 257}, {'after': -1}, {'before': 0}):
            self.assertEqual(client.request('pauses', **page)['error'], 'invalid_pause_page')

    def test_a_pause_stops_a_running_command_and_the_turn_goes_on_without_rerunning_it(self):
        marker = self.path / 'ran'
        self.model.slow_command = f'echo x >> {marker}; sleep 30'
        client = self.client('echo,shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Alice', workspace=str(self.path))
        turn = client.request('submit', bot='Alice', request_id='a', prompt='sayslow:the review')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        deadline = time.monotonic() + 5
        while not marker.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        paused = client.request('pause', reason='the loop is sending mail', by='calc.a')['result']
        self.assertEqual(paused['parked'], 1)
        # The command's call gets its result: the pause stopped it.
        done = client.receive(lambda m: m.get('event') == 'tool_completed' and m.get('turn') == turn)
        self.assertEqual(done['data']['call_id'], 'slow-1')
        parked = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertTrue(parked['data']['paused'])
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['running_processes'] and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(client.request('stats')['result']['running_processes'], 0)
        while not self.model.requests.empty():
            self.model.requests.get_nowait()
        client.request('resume')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The model reads why, and that work has resumed; the command did not
        # run again.
        request = self.model.requests.get(timeout=3)
        output = json.loads(next(i for i in request['input'] if i.get('type') == 'function_call_output'
                                 and i['call_id'] == 'slow-1')['output'])
        self.assertEqual(output['error'], 'daemon_paused')
        self.assertIn('Work has since resumed and this turn goes on', output['detail'])
        self.assertEqual(output['pause']['reason'], 'the loop is sending mail')
        self.assertEqual(marker.read_text(), 'x\n')

    def test_running_processes_counts_a_foreground_command(self):
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='fg', prompt='shell:sleep 1.5')['result']['message']
        client.receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        deadline = time.monotonic() + 2
        while not client.request('stats')['result']['running_processes'] and time.monotonic() < deadline:
            time.sleep(.05)
        stats = client.request('stats')['result']
        self.assertEqual((stats['running_processes'], stats['process_limit'] > 0), (1, True))
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['running_processes'], 0)

    def test_a_pause_ends_the_background_commands_agents_started(self):
        self.model.background_timeout_ms = 30000
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='background',
                              prompt='bg:sleep 30')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['running_processes'], 1)
        client.request('pause', reason='the loop is sending mail', by='calc.a')
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['running_processes'] and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(client.request('stats')['result']['running_processes'], 0)

    def test_a_background_command_no_wait_collected_is_told_once_the_bot_rests(self):
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='background',
                              prompt='bg:sleep .5; echo done; exit 3')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # It ends while Bob rests: the daemon starts a turn to tell him.
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        self.assertEqual(told['data']['delivery'], 'steer')
        self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')
        prompts = client.request('prompts', bot='Bob', turn=told['message'], bytes=4096)['result']
        words = json.loads(prompts['prompts'][0]['text'])
        [(handle, ended)] = words['finished'].items()
        self.assertTrue(handle.startswith('proc:'))
        self.assertEqual((ended['exit_code'], ended['success']), (3, False))
        self.assertNotIn('stdout', ended, 'the output is left for a wait')
        # Its output is still the handle's, and it is told once.
        waited = client.request('wait', handles=[handle], timeout_ms=0)['result']
        self.assertEqual(waited['results'][handle]['stdout'], 'done\n')
        time.sleep(.5)
        turns = client.request('turns', bot='Bob', after=0, limit=8)['result']['turns']
        self.assertEqual(len(turns), 2)

    def test_a_pause_ends_the_detached_commands_agents_started(self):
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'])

        def detach(command, request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id,
                                  prompt=f'detach:{command}')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
            completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
            return json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])['pid']

        running = detach('exec sleep 30', 'running')
        # A launcher that leaves its work running in its group and exits.
        left = self.path / 'left'
        launcher = detach(f'sleep 30 & echo $! > {left}', 'launcher')
        deadline = time.monotonic() + 5
        while (alive(launcher) or not left.exists() or not left.read_text().strip()) and time.monotonic() < deadline:
            time.sleep(.05)
        child = int(left.read_text())
        for pid in (running, child):
            self.addCleanup(lambda pid=pid: subprocess.run(['kill', '-9', str(pid)], capture_output=True))
            self.assertTrue(alive(pid))
        client.request('pause', reason='the loop is sending mail', by='calc.a')
        deadline = time.monotonic() + 5
        while (alive(running) or alive(child)) and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual((alive(running), alive(child)), (False, False))

    @unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
    def test_a_pause_ends_a_sandboxed_detached_command(self):
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'],
                       settings={'sandbox': 'workspace-write'})
        ticks = self.path / 'ticks'
        # Even if pause fails, the loop must exit when cleanup removes its folder.
        turn = client.request('submit', bot='Bob', request_id='loop',
                              prompt=f'detach:while echo x >> {ticks}; do sleep .05; done')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        deadline = time.monotonic() + 5
        while (not ticks.exists() or ticks.stat().st_size < 4) and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertGreaterEqual(ticks.stat().st_size, 4)
        paused = client.request('pause', reason='the loop is sending mail', by='calc.a')
        self.assertIn('result', paused, paused)
        time.sleep(.5)
        before = ticks.stat().st_size
        time.sleep(.5)
        # Nothing in the sandbox runs on: the loop stopped writing.
        self.assertEqual(ticks.stat().st_size, before)

    def sandboxed_detach(self):
        """A daemon and a sandboxed bot, a detach that answers the command's
        handle, and loops that leave the command's group, as `setsid` and
        `timeout` do: each writes a tick to its file until it is ended or
        its folder is gone."""
        client = self.client('shell')
        client.request('create', bot='Bob', workspace=str(self.path), tools=['shell'],
                       settings={'sandbox': 'workspace-write'})

        def detach(command, request_id):
            turn = client.request('submit', bot='Bob', request_id=request_id,
                                  prompt=f'detach:{command}')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            events = client.request('events', bot='Bob', after=0, limit=64)['result']['events']
            completed = next(e for e in events if e['turn'] == turn and e['event'] == 'tool_completed')
            return json.loads(node_item(client, 'Bob', completed['data']['node'])['result']['output'])['handle']

        loops = [self.path / 'own', self.path / 'timed']
        own, timed = (f"sh -c 'while echo x >> {path}; do sleep .05; done'" for path in loops)
        return client, detach, f'setsid {own} & timeout 600 {timed} &', loops

    def assert_ticking(self, loops, ticking):
        deadline = time.monotonic() + 5
        while not all(path.exists() for path in loops) and time.monotonic() < deadline:
            time.sleep(.05)
        time.sleep(.3)
        before = [path.stat().st_size for path in loops]
        time.sleep(.5)
        after = [path.stat().st_size for path in loops]
        self.assertEqual([a > b for a, b in zip(after, before)], [ticking] * len(loops), (before, after))

    @unittest.skipUnless(shutil.which('bwrap'), 'pid namespaces need bubblewrap')
    def test_a_sandboxed_detached_command_runs_until_its_namespace_is_empty_and_a_stop_ends_it(self):
        # bubblewrap exits with the command's shell, but what the shell left
        # in other groups still runs in its pid namespace: the command holds
        # its place until that is empty, and a stop ends all of it.
        client, detach, loops, files = self.sandboxed_detach()
        self.addCleanup(lambda: client.close(kill=True))
        handle = detach(f'{loops} exit 0', 'launcher')
        self.assert_ticking(files, True)
        waited = client.request('wait', handles=[handle], timeout_ms=1000)['result']
        self.assertEqual(waited['pending'], [handle], waited)
        client.request('stop_process', bot='Bob', handle=handle)
        waited = client.request('wait', handles=[handle], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][handle]['error'], 'stopped', waited)
        self.assert_ticking(files, False)

    @unittest.skipUnless(shutil.which('bwrap'), 'pid namespaces need bubblewrap')
    def test_a_stop_ends_the_namespace_of_a_sandboxed_detached_command_found_after_a_restart(self):
        client, detach, loops, files = self.sandboxed_detach()
        handle = detach(f'{loops} wait', 'waits')
        client.close(kill=True)
        client = self.client('shell')
        self.addCleanup(lambda: client.close(kill=True))
        self.assert_ticking(files, True)
        client.request('stop_process', bot='Bob', handle=handle)
        waited = client.request('wait', handles=[handle], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][handle]['error'], 'stopped', waited)
        self.assert_ticking(files, False)

    def test_a_pause_ends_a_command_that_yielded_to_the_background(self):
        client = self.client('echo,shell,wait')
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Alice', workspace=str(self.path))
        prompt = 'calls:' + json.dumps([['shell', {'command': 'sleep 30', 'timeout_ms': 300}]])
        alice = client.request('submit', bot='Alice', request_id='a', prompt=prompt)['result']
        self.assertEqual(client.finished(alice['message'])['data']['status'], 'completed')
        self.assertEqual(client.request('stats')['result']['running_processes'], 1)
        client.request('pause', reason='the loop is sending mail', by='calc.a')
        deadline = time.monotonic() + 5
        while client.request('stats')['result']['running_processes'] and time.monotonic() < deadline:
            time.sleep(.05)
        self.assertEqual(client.request('stats')['result']['running_processes'], 0)

    def test_a_message_lifts_an_approval_wait_and_the_verdict_reports_back(self):
        def respond(request, user):
            if not user.startswith('lift:'):
                return None
            start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                        and not i['content'][0]['text'].startswith('steer:'))
            outputs = [i['output'] for i in request['input'][start:] if i.get('type') == 'function_call_output']
            if outputs:
                return 'seen:' + outputs[-1]
            if user.startswith('lift:stop:'):
                return [['write_stdin', {'handle': user[10:], 'kill': True}]]
            return [['echo', {'text': 'hi'}]]
        self.model.respond = respond
        for hold, bot in ((0, 'Parked'), (60_000, 'Held')):
            client = self.client('echo,write_stdin', settings={'approval_hold_ms': hold})
            client.request('create', bot=bot, workspace=str(self.path), approve=['echo'], approver='manual',
                           tools=['echo', 'write_stdin'])
            turn = client.request('submit', bot=bot, request_id='a', prompt='lift:approval')['result']['turn']
            client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)
            # A message lifts the wait: the call becomes a handle and the
            # turn goes on to read the message.
            client.request('submit', bot=bot, request_id='s', prompt='steer:look', delivery='steer')
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            text = poll(client, bot, turn)['result']['text']
            lifted = json.loads(text.removeprefix('seen:'))
            self.assertEqual(lifted, {'handle': lifted['handle'], 'background': True,
                                      'steered': True, 'waits_for': 'approval', 'holder': 'person'}, bot)
            # The request outlives the turn; its verdict runs the call and
            # tells the bot how it ended.
            client.request('answer', bot=bot, turn=turn, call_id='echo-1', request=1,
                           decision='allow', by='test')
            ended = client.receive(lambda m: m.get('event') == 'lifted_ended')
            self.assertEqual(ended['data']['outcome'], 'allowed')
            told = client.receive(lambda m: m.get('event') == 'queued' and m['data'].get('origin') == 'background')
            self.assertEqual(client.finished(told['message'])['data']['status'], 'completed')
            reply = poll(client, bot, told['message'])['result']['text']
            self.assertIn(lifted['handle'], reply)
            self.assertIn('hi', reply)
            # A call still waiting is the agent's to stop: its request goes,
            # and it never runs.
            turn = client.request('submit', bot=bot, request_id='b', prompt='lift:approval')['result']['turn']
            asked = client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)
            client.request('submit', bot=bot, request_id='s2', prompt='steer:look', delivery='steer')
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            handle = json.loads(poll(client, bot, turn)['result']['text'].removeprefix('seen:'))['handle']
            turn = client.request('submit', bot=bot, request_id='c', prompt=f'lift:stop:{handle}')['result']['turn']
            done = client.finished(turn)
            self.assertEqual(done['data']['status'], 'completed', done)
            stopped = json.loads(poll(client, bot, turn)['result']['text'].removeprefix('seen:'))
            self.assertEqual((stopped['handle'], stopped['stopped'], stopped['ran']), (handle, True, False))
            ended = client.receive(lambda m: m.get('event') == 'lifted_ended' and m['data']['handle'] == handle)
            self.assertEqual(ended['data']['outcome'], 'withdrawn')
            late = client.request('answer', bot=bot, turn=asked['turn'], call_id='echo-1',
                                  request=asked['data']['calls'][0]['request'], decision='allow', by='test')
            self.assertIn('error', late)
            client.close(kill=True)

    def test_a_lifted_kill_stops_a_background_command_once_allowed(self):
        def respond(request, user):
            if not user.startswith('kill:'):
                return None
            start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                        and not i['content'][0]['text'].startswith('steer:'))
            outputs = [i['output'] for i in request['input'][start:] if i.get('type') == 'function_call_output']
            if outputs:
                return 'seen:' + outputs[-1]
            return [['write_stdin', {'handle': user[5:], 'kill': True}]]
        self.model.respond = respond
        client = self.client('shell,write_stdin,wait')
        client.request('create', bot='Bob', workspace=str(self.path), approve=['write_stdin'],
                       approver='manual', tools=['shell', 'write_stdin', 'wait'])

        def call(request_id, name, arguments, **delivery):
            prompt = 'calls:' + json.dumps([[name, arguments]])
            # Followed by its message: one queued behind a turn has no turn yet.
            message = client.request('submit', bot='Bob', request_id=request_id, prompt=prompt,
                                     **delivery)['result']['message']
            self.assertEqual(client.finished(message)['data']['status'], 'completed')
            return json.loads(poll(client, 'Bob', message)['result']['text'][5:])

        background = call('b', 'shell', {'command': 'sleep 600', 'background': True})['handle']
        turn = client.request('submit', bot='Bob', request_id='k', prompt=f'kill:{background}')['result']['turn']
        asked = client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)
        client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        lifted = json.loads(poll(client, 'Bob', turn)['result']['text'].removeprefix('seen:'))['handle']
        # Allowed past its turn, the kill stops the command as it would
        # have in the turn: it has no terminal, and is the bot's own.
        waiting = asked['data']['calls'][0]
        client.request('answer', bot='Bob', turn=turn, call_id=waiting['call_id'],
                       request=waiting['request'], decision='allow', by='test')
        ended = client.receive(lambda m: m.get('event') == 'lifted_ended' and m['data']['handle'] == lifted)
        self.assertEqual(ended['data']['outcome'], 'allowed')
        # The kill's end tells the bot in a turn of its own, which may be
        # waiting as this is submitted: this one goes after it.
        results = call('w', 'wait', {'handles': [lifted, background]}, delivery='queue')['results']
        self.assertEqual((results[lifted]['stopped'], results[lifted]['ran']), (True, True), results)
        self.assertEqual(results[background]['error'], 'stopped', results)

    def test_an_allowed_lifted_tool_stops_when_its_agent_kills_it(self):
        # A page that never answers: the fetch runs until it is killed.
        listener = socket.socket()
        listener.bind(('127.0.0.1', 0))
        listener.listen(4)
        self.addCleanup(listener.close)
        url = f'http://127.0.0.1:{listener.getsockname()[1]}/slow'

        def respond(request, user):
            if not user.startswith('fetch:'):
                return None
            start = max(n for n, i in enumerate(request['input']) if i.get('role') == 'user'
                        and not i['content'][0]['text'].startswith('steer:'))
            outputs = [i['output'] for i in request['input'][start:] if i.get('type') == 'function_call_output']
            if outputs:
                return 'seen:' + outputs[-1]
            return [['web_fetch', {'url': user[6:]}]]
        self.model.respond = respond
        client = self.client('web_fetch,write_stdin,wait')
        client.request('create', bot='Bob', workspace=str(self.path), approve=['web_fetch'],
                       approver='manual', tools=['web_fetch', 'write_stdin', 'wait'])

        def call(request_id, name, arguments):
            prompt = 'calls:' + json.dumps([[name, arguments]])
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt=prompt)['result']['turn']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return json.loads(poll(client, 'Bob', turn)['result']['text'][5:])

        turn = client.request('submit', bot='Bob', request_id='f', prompt=f'fetch:{url}')['result']['turn']
        asked = client.receive(lambda m: m.get('event') == 'approval_requested' and m.get('turn') == turn)
        client.request('submit', bot='Bob', request_id='s', prompt='steer:look', delivery='steer')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        lifted = json.loads(poll(client, 'Bob', turn)['result']['text'].removeprefix('seen:'))['handle']
        waiting = asked['data']['calls'][0]
        client.request('answer', bot='Bob', turn=turn, call_id=waiting['call_id'],
                       request=waiting['request'], decision='allow', by='test')
        ended = client.receive(lambda m: m.get('event') == 'lifted_ended' and m['data']['handle'] == lifted)
        self.assertEqual(ended['data']['outcome'], 'allowed')
        # It has asked for the page, which never comes.
        listener.settimeout(10)
        held, _ = listener.accept()
        self.addCleanup(held.close)
        # Running as its command, it stops as one does.
        stopped = call('k', 'write_stdin', {'handle': lifted, 'kill': True})
        self.assertEqual((stopped['stopped'], stopped['ran']), (True, True), stopped)
        ended = call('w', 'wait', {'handles': [lifted]})['results'][lifted]
        self.assertEqual(ended['error'], 'stopped', ended)

    def test_a_client_searches_every_bots_history_as_the_tool_does(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        for bot, prompt in [('calc.a', 'the checkpoint stalls'), ('shop.b', 'hello')]:
            client.request('create', bot=bot, workspace=str(self.path))
            turn = client.request('submit', bot=bot, request_id=bot, prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        found = client.request('history_search', bot='*', query='CHECKPOINT')['result']
        self.assertEqual({match['bot'] for match in found['matches']}, {'calc.a'})
        self.assertEqual(found['matches'][0]['handle'], 'calc.a/1')
        one = client.request('history_search', bot='shop.b', query='checkpoint')['result']
        self.assertEqual(one['matches'], [])
        self.assertEqual(client.request('history_search', bot='*', query='')['error'], 'invalid_history_search')

    def test_shutdown_grace_lets_running_turns_finish_and_holds_new_ones(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = self.model.release_headers
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        client.request('create', bot='Alice', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='running', prompt='gate')['result']['message']
        self.model.requests.get(timeout=3)
        self.assertEqual(client.request('shutdown', grace_ms=86_400_001)['error'], 'invalid_timeout')
        self.assertFalse(client.request('stats')['result']['draining'])
        self.assertTrue(client.request('shutdown', grace_ms=5000)['result']['shutting_down'])
        self.assertTrue(client.request('stats')['result']['draining'])
        # Nothing new starts while draining: work that would start now is
        # refused, and queued work waits durably for the next start.
        refused = client.request('submit', bot='Alice', request_id='refused', prompt='hello')
        self.assertEqual(refused['error'], 'daemon_draining')
        held = client.request('submit', bot='Alice', request_id='held', prompt='hello', delivery='queue')['result']
        self.assertEqual(held['status'], 'ready')
        self.model.release_headers.set()
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.process.wait(timeout=3), 0)
        self.assertTrue(self.model.requests.empty())
        # The next start runs what the drain held.
        restarted = self.client()
        handle = f"Alice/{held['message']}"
        waited = restarted.request('wait', handles=[handle], timeout_ms=5000)['result']
        self.assertEqual(waited['results'][handle]['status'], 'completed')

    def test_shutdown_grace_expiry_parks_what_still_runs_for_the_next_start(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='running', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.assertTrue(client.request('shutdown', grace_ms=60_000)['result']['shutting_down'])
        # A later shutdown can only bring the deadline closer.
        started = time.monotonic()
        self.assertTrue(client.request('shutdown', grace_ms=300)['result']['shutting_down'])
        client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertGreaterEqual(time.monotonic() - started, .25)
        self.assertEqual(client.process.wait(timeout=3), 0)
        restarted = self.client()
        self.model.requests.get(timeout=3)
        handle = f'Bob/{turn}'
        view = restarted.request('wait', handles=[handle], timeout_ms=0)['result']['results'][handle]
        self.assertEqual(view['status'], 'running')

    def held_admissions(self, client, count):
        """Submissions to `count` bots, each of which would start a turn that
        stays on the model until shutdown ends it. The first one's store job
        takes over a second, so the rest queue behind it uncommitted."""
        bots = ['Slow'] + [f'B{index}' for index in range(count)]
        for bot in bots:
            client.request('create', bot=bot, workspace=str(self.path))
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            db.execute('CREATE TABLE burn(x)')
            db.executemany('INSERT INTO burn VALUES (?)', [(n,) for n in range(6000)])
            db.execute("CREATE TRIGGER slow_admission AFTER INSERT ON turns WHEN NEW.bot='Slow' "
                       "BEGIN SELECT count(*) FROM burn a, burn b WHERE a.x+b.x>=0; END")
        return [{'id': f'submit-{bot}', 'op': 'submit', 'bot': bot, 'request_id': 'held', 'prompt': 'wait', 'delivery': 'reject'}
                for bot in bots]

    def answered(self, client):
        return any('id' in message for message in [*client.saved, *list(client.queue.queue)] if message)

    def assert_shutdown_parked(self, client, turns):
        """Shutdown parked every started turn for the next start, rather than
        leaving it running for that start to end as interrupted."""
        for turn in turns:
            client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn)
        self.assertEqual(client.process.wait(timeout=10), 0)
        with sqlite3.connect(self.path / 'state.sqlite') as db:
            self.assertEqual(db.execute("SELECT count(*) FROM turns WHERE status!='paced'").fetchone()[0], 0)
            self.assertEqual(db.execute("SELECT count(*) FROM bots WHERE status!='paced'").fetchone()[0], 0)

    def test_a_shutdown_request_behind_queued_admissions_waits_for_their_answers(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        lines = self.held_admissions(client, 8) + [{'id': 'stop', 'op': 'shutdown'}]
        client.process.stdin.write(''.join(json.dumps(line) + '\n' for line in lines))
        client.process.stdin.flush()
        # The shutdown is answered after every admission queued ahead of it,
        # and each admission's turn started before shutdown ended it.
        replies = [client.receive(lambda m: 'id' in m) for _ in lines]
        self.assertEqual([r['id'] for r in replies], [line['id'] for line in lines])
        self.assertTrue(replies[-1]['result']['shutting_down'])
        self.assertEqual({r['result']['status'] for r in replies[:-1]}, {'running'})
        self.assert_shutdown_parked(client, [r['result']['turn'] for r in replies[:-1]])

    def test_a_termination_signal_still_answers_the_admissions_it_finds_queued(self):
        client = self.client()
        self.addCleanup(lambda: client.close(kill=True))
        lines = self.held_admissions(client, 8)
        client.process.stdin.write(''.join(json.dumps(line) + '\n' for line in lines))
        client.process.stdin.flush()
        time.sleep(.2)
        # The signal lands while every admission still waits on its commit.
        self.assertFalse(self.answered(client))
        client.process.send_signal(signal.SIGTERM)
        turns = []
        for line in lines:
            reply = client.receive(lambda m, id=line['id']: m.get('id') == id)
            self.assertEqual(reply['result']['status'], 'running')
            turns.append(reply['result']['turn'])
        self.assert_shutdown_parked(client, turns)

    def test_request_startup_is_bounded_but_established_streams_are_not(self):
        self.model.release_headers = threading.Event()
        self.model.all_streaming = threading.Barrier(70)
        self.addCleanup(self.model.release_headers.set)
        # The bound is off by default; this test asks for it explicitly.
        client = self.client(extra=('--max-connecting', '64'))
        turns = []
        for index in range(70):
            bot = str(index)
            client.request('create', bot=bot, workspace=str(self.path))
            turns.append(client.request('submit', bot=bot, request_id='gate', prompt='gate')['result']['message'])
        for _ in range(64):
            self.model.requests.get(timeout=3)
        with self.assertRaises(queue.Empty):
            self.model.requests.get(timeout=.1)
        self.model.release_headers.set()
        for turn in turns:
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # All 70 responses had to send headers before any could complete its body.
        self.assertEqual(self.model.all_streaming.n_waiting, 0)

    def test_kill_restart_resume_historical_fork_and_tool_loop(self):
        client = self.client(settings=UNTOLD)
        self.assertEqual(client.request('inspect', bot='missing')['error'], 'bot_not_found')
        client.request('create', bot='Bob', workspace=str(self.path))
        first = client.request('submit', bot='Bob', request_id='first', prompt='héllo')['result']['message']
        checkpoint = client.finished(first)['data']['checkpoint']
        second = client.request('submit', bot='Bob', request_id='second', prompt='second')['result']['message']
        client.finished(second)
        before = client.request('events', bot='Bob', after=0, limit=256)['result']
        client.close(kill=True)
        client = self.client(settings=UNTOLD)
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'completed')
        self.assertEqual(client.request('events', bot='Bob', after=0, limit=256)['result'], before)
        self.assertTrue(client.request('submit', bot='Bob', request_id='first', prompt='héllo')['result']['duplicate'])
        client.request('fork', source='Bob', checkpoint=checkpoint, bot='Alternative', workspace=str(self.path))
        alt = client.request('submit', bot='Alternative', request_id='alt', prompt='tool:shared prefix')['result']['message']
        self.assertEqual(client.finished(alt)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        self.assertEqual(len(requests), 4)
        alt_history = requests[2]['input']
        self.assertEqual(alt_history[0]['content'][0]['text'], 'héllo')
        self.assertEqual(alt_history[1]['content'][0]['text'], 'reply:héllo')
        self.assertNotIn('second', json.dumps(alt_history))
        self.assertEqual(requests[3]['input'][-1]['output'], 'shared prefix')
        self.assertEqual(client.request('inspect', bot='Bob')['result']['head'], before['events'][-1]['data']['checkpoint'])

    def test_a_turn_keeps_its_first_routing_token_and_the_next_turn_starts_without_one(self):
        self.model.routes = []
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        for request_id, prompt in (('a', 'tool:one'), ('b', 'tool:two')):
            turn = client.request('submit', bot='Bob', request_id=request_id, prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Each turn is two calls; the second carries the token the first got back.
        self.assertEqual(self.model.routes, [None, 'route-1', None, 'route-3'])

    def test_a_turn_keeps_its_routing_token_across_a_wait_and_a_rate_limit_park(self):
        self.model.routes = []
        self.model.retry_delays = ['0.3']
        client = self.client('echo,shell,wait')
        client.request('create', bot='Bob', workspace=str(self.path))
        # Start a process, then park on it until it exits.
        turn = client.request('submit', bot='Bob', request_id='w', prompt='bgwait:sleep .2')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # The call after the tool is refused for pace and the turn parks.
        turn = client.request('submit', bot='Bob', request_id='p', prompt='tool:limited')['result']['message']
        client.receive(lambda m: m.get('event') == 'turn_paced' and m.get('turn') == turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        # Each resumed call still carries its turn's first token.
        self.assertEqual(self.model.routes, [None, 'route-1', 'route-1', None, 'route-4', 'route-4'])

    def test_each_calls_usage_records_when_it_was_sent(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        before = time.time() * 1000
        turn = client.request('submit', bot='Bob', request_id='s', prompt='tool:one')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        after = time.time() * 1000
        # Two calls, each placed in time, so a cache miss can be set against
        # the gap since the call before it.
        sent = [m['data']['sent_ms'] for m in client.saved if m.get('event') == 'usage']
        self.assertEqual(len(sent), 2)
        self.assertTrue(before - 1 <= sent[0] <= sent[1] <= after + 1, (before, sent, after))
        stored = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual([e['data']['sent_ms'] for e in stored if e['event'] == 'usage'], sent)

    def test_tools_are_per_bot_shown_to_the_model_and_enforced_at_dispatch(self):
        client = self.client('echo,shell')
        self.assertEqual(client.request('create', bot='Bad', workspace=str(self.path), tools=['echo', 'sudo'])['error'],
                         'unsupported_tool_set')
        self.assertEqual(client.request('create', bot='Twice', workspace=str(self.path), tools=['echo', 'echo'])['error'],
                         'unsupported_tool_set')
        client.next_id += 1
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'create', 'bot': 'None', 'workspace': str(self.path),
                                               'model': 'openai/synthetic-model', 'instructions': 'x'}) + '\n')
        client.process.stdin.flush()
        self.assertEqual(client.receive(lambda m: m.get('id') == client.next_id)['error'], 'tools_required')
        echo_only = client.request('create', bot='Echo', workspace=str(self.path), tools=['echo'])['result']
        self.assertEqual(echo_only['tools'], ['echo'])
        both = client.request('create', bot='Both', workspace=str(self.path), tools=['shell', 'echo'])['result']
        self.assertEqual(both['tools'], ['shell', 'echo'])
        # Each bot's request carries its own tools, and the daemon announces the universe.
        turn = client.request('submit', bot='Echo', request_id='1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in first['tools']], ['echo'])
        events = client.request('events', bot='Echo', after=0, limit=64)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed'][0]
        output = node_item(client, 'Echo', done['data']['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')
        turn = client.request('submit', bot='Both', request_id='1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.model.requests.get(timeout=3)
        second = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in second['tools']], ['shell', 'echo'])
        # A fork keeps its source's selection; a restart with other ideas changes nothing.
        fork = client.request('fork', source='Echo', bot='Branch')['result']
        self.assertEqual(fork['tools'], ['echo'])
        client.close()
        client = self.client('shell')
        self.assertEqual(client.request('inspect', bot='Both')['result']['tools'], ['shell', 'echo'])
        self.assertEqual(client.request('stats')['result']['active_turns'], 0)

    def test_a_declared_tool_is_shown_after_the_daemons_and_its_call_is_recorded_not_run(self):
        client = self.client('echo')
        react = {'name': 'react', 'description': 'React to a message.',
                 'parameters': {'type': 'object', 'properties': {'emoji': {'type': 'string'}},
                                'required': ['emoji'], 'additionalProperties': False}}
        for declare, detail in [([dict(react, name='echo')], 'own'), ([react, react], 'twice'),
                                ([dict(react, parameters={'type': 'string'})], 'object'),
                                ([dict(react, name='a b')], 'name')]:
            refused = client.request('create', bot='Bad', workspace=str(self.path), declare=declare)
            self.assertEqual(refused['error'], 'invalid_declare', detail)
        created = client.request('create', bot='Lead', workspace=str(self.path),
                                 declare=[dict(react, result='Reacted.')])['result']
        self.assertEqual([t['name'] for t in created['declared']], ['react'])
        # One fitting call, one that is not: the first gets the fixed
        # result at once, the second is refused, and neither runs a thing.
        self.model.call_script = [('react', {'emoji': '👍'}), ('react', {'emoji': 1})]
        turn = client.request('submit', bot='Lead', request_id='1', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in first['tools']], ['echo', 'react'])
        self.assertEqual(first['tools'][1]['parameters'], react['parameters'])
        events = client.request('events', bot='Lead', after=0, limit=64)['result']['events']
        started = [e['data'] for e in events if e['event'] == 'tool_started']
        self.assertEqual([(s['name'], json.loads(s['arguments'])) for s in started],
                         [('react', {'emoji': '👍'}), ('react', {'emoji': 1})])
        done = [e for e in events if e['event'] == 'tool_completed']
        outputs = [node_item(client, 'Lead', d['data']['node'])['result']['output'] for d in done]
        self.assertEqual(outputs[0], 'Reacted.')
        self.assertEqual(json.loads(outputs[1])['error'], 'invalid_arguments')
        # Declaring again replaces them, and the next request shows the new set.
        configured = client.request('configure', bot='Lead', declare=[])['result']
        self.assertIn('declared', configured['changed'])
        self.assertNotIn('declared', client.request('inspect', bot='Lead')['result'])
        # The script counts the calls already in history, so this is its third.
        self.model.call_script = [None, None, ('react', {'emoji': '👍'})]
        turn = client.request('submit', bot='Lead', request_id='2', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        while not self.model.requests.empty():
            last = self.model.requests.get(timeout=3)
        self.assertEqual([t['name'] for t in last['tools']], ['echo'])
        events = client.request('events', bot='Lead', after=0, limit=128)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed'][-1]
        output = node_item(client, 'Lead', done['data']['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')

    def test_a_declared_list_is_named_by_its_digest_once_the_daemon_holds_it(self):
        client = self.client('echo')
        react = {'name': 'react', 'description': 'React to a message.',
                 'parameters': {'type': 'object', 'properties': {'emoji': {'type': 'string'}}}}
        first = client.request('create', bot='Lead', workspace=str(self.path), declare=[react])['result']
        digest = first['declared_digest']
        self.assertRegex(digest, '^[0-9a-f]{64}$')
        # Another bot declares the same tools by digest alone, and is shown them.
        second = client.request('create', bot='Task', workspace=str(self.path), declare=digest)['result']
        self.assertEqual((second['declared'], second['declared_digest']), (first['declared'], digest))
        self.model.call_script = [('react', {'emoji': 'ok'})]
        turn = client.request('submit', bot='Task', request_id='1', prompt='script')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual([t['name'] for t in self.model.requests.get(timeout=3)['tools']], ['echo', 'react'])
        # The same list again, by digest or whole, changes nothing.
        for declare in (digest, [react]):
            self.assertEqual(client.request('configure', bot='Lead', declare=declare)['result']['changed'], [])
        # A listing names each bot's list by digest, never the list.
        listed = {b['name']: b for b in client.request('bots')['result']['bots']}
        self.assertEqual(listed['Lead']['declared_digest'], digest)
        self.assertNotIn('declared', listed['Lead'])
        # A digest the daemon does not hold asks for the list.
        self.assertEqual(client.request('create', bot='Late', workspace=str(self.path),
                                        declare='f' * 64)['error'], 'tool_list_unknown')
        self.assertEqual(client.request('configure', bot='Lead', declare='f' * 64)['error'], 'tool_list_unknown')
        self.assertEqual(client.request('configure', bot='Lead', declare='not a digest')['error'],
                         'tool_list_unknown')

    def test_a_fork_calls_only_its_allowed_tools_and_keeps_its_sources_request(self):
        client = self.client('echo,shell')
        client.request('create', bot='Both', workspace=str(self.path), tools=['shell', 'echo'])
        turn = client.request('submit', bot='Both', request_id='1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.model.requests.get(timeout=3)
        last = self.model.requests.get(timeout=3)
        # Absent inherits, [] allows none, null is refused, and a fork never widens.
        self.assertEqual(client.request('fork', source='Both', bot='Null', allow=None)['error'], 'invalid_allow')
        self.assertEqual(client.request('fork', source='Both', bot='Wide', allow=['sudo'])['error'],
                         'allow_not_in_source')
        plain = client.request('fork', source='Both', bot='Plain')['result']
        self.assertNotIn('allowed', plain)
        answer = client.request('fork', source='Both', bot='Answer', workspace=str(self.path), allow=[])['result']
        self.assertEqual((answer['tools'], answer['allowed']), (['shell', 'echo'], []))
        self.assertEqual(client.request('fork', source='Answer', bot='Wider', allow=['echo'])['error'],
                         'allow_not_in_source')
        self.assertEqual(client.request('fork', source='Answer', bot='Again')['result']['allowed'], [])
        # Repeats count once against the daemon's tool count.
        self.assertEqual(client.request('fork', source='Both', bot='Repeat', allow=['echo'] * 3)['result']['allowed'],
                         ['echo'])
        # The fork is shown what its source was shown, so its first request
        # repeats the source's last one, and its call is refused at dispatch.
        turn = client.request('submit', bot='Answer', request_id='1', prompt='shell:true')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        first = self.model.requests.get(timeout=3)
        self.assertEqual(json.dumps(first['instructions']), json.dumps(last['instructions']))
        self.assertEqual(json.dumps(first['tools']), json.dumps(last['tools']))
        self.assertEqual(json.dumps(first['input'][:len(last['input'])]), json.dumps(last['input']))
        events = client.request('events', bot='Answer', after=0, limit=64)['result']['events']
        done = [e for e in events if e['event'] == 'tool_completed'][0]
        output = node_item(client, 'Answer', done['data']['node'])['result']['output']
        self.assertEqual(json.loads(output)['error'], 'tool_not_available')
        self.assertEqual(client.request('inspect', bot='Answer')['result']['allowed'], [])

    def test_a_bot_is_created_with_what_its_client_states_and_keeps_it(self):
        client = self.client()
        raw = lambda **params: client.request('create', bot='Bob', workspace=str(self.path), **params)
        client.next_id += 1
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'create', 'bot': 'Bob',
                                               'workspace': str(self.path), 'instructions': 'x'}) + '\n')
        client.process.stdin.flush()
        self.assertEqual(client.receive(lambda m: m.get('id') == client.next_id)['error'], 'model_required')
        client.next_id += 1
        client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'create', 'bot': 'Bob',
                                               'workspace': str(self.path), 'model': 'openai/synthetic-model'}) + '\n')
        client.process.stdin.flush()
        self.assertEqual(client.receive(lambda m: m.get('id') == client.next_id)['error'], 'instructions_required')
        created = raw(model='openai/synthetic-model', instructions='Be brief.')['result']
        self.assertEqual((created['model'], created['instructions']), ('synthetic-model', 'Be brief.'))
        turn = client.request('submit', bot='Bob', request_id='1', prompt='hello')['result']['message']
        client.finished(turn)
        self.assertEqual(self.model.requests.get(timeout=3)['instructions'], 'Be brief.')
        # Another client with other ideas changes nothing about Bob.
        client.close()
        client = Client(self.binary, self.path / 'state.sqlite', self.url, model='other-model')
        self.addCleanup(client.close)
        self.assertEqual(client.request('inspect', bot='Bob')['result']['instructions'], 'Be brief.')

    def test_a_line_goes_no_deeper_than_max_depth(self):
        client = self.client(extra=('--max-depth', '2'))
        self.assertEqual(client.ready['limits']['depth'], 2)
        made = {}

        def create(name, maker=None, **params):
            if maker:
                params.update(created_by=maker, created_by_id=made[maker]['bot_id'])
            answer = client.request('create', bot=name, workspace=str(self.path), **params)
            if 'result' in answer:
                made[name] = answer['result']
            return answer

        create('Lead')
        create('Task', 'Lead')
        create('Helper', 'Task')
        self.assertEqual([made[name]['depth'] for name in ('Lead', 'Task', 'Helper')], [0, 1, 2])
        refused = create('Deeper', 'Helper')
        self.assertEqual((refused['error'], refused['depth'], refused['max_depth']), ('depth_limit', 3, 2))
        # A bot at the bound can't fork its way back up.
        up = client.request('fork', source='Lead', bot='Up', created_by='Helper',
                            created_by_id=made['Helper']['bot_id'])
        self.assertEqual(up['error'], 'depth_limit')
        # Its own copy stands where it does.
        copy = client.request('fork', source='Helper', bot='Copy', created_by='Helper',
                              created_by_id=made['Helper']['bot_id'], expire_ms=60000)['result']
        self.assertEqual(copy['depth'], 2)
        # A client outside any sandbox may start a line anywhere.
        fresh = create('Fresh', 'Helper', starts_line=True)['result']
        self.assertEqual((fresh['depth'], fresh['created_by']), (0, 'Helper'))
        self.assertEqual(create('Below', 'Fresh')['result']['depth'], 1)
        listed = {bot['name']: bot['depth'] for bot in client.request('bots')['result']['bots']}
        self.assertEqual(listed, {'Lead': 0, 'Task': 1, 'Helper': 2, 'Copy': 2, 'Fresh': 0, 'Below': 1})
        # Without the flag, no bound.
        client.close()
        client = self.client()
        self.assertIsNone(client.ready['limits']['depth'])
        self.assertIn('result', client.request('create', bot='Deeper', workspace=str(self.path),
                                               created_by='Helper', created_by_id=made['Helper']['bot_id']))

    def test_stores_open_under_any_provider_set_and_turns_check_the_family(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        first = client.request('submit', bot='Bob', request_id='1', prompt='hello')['result']['message']
        self.assertEqual(client.finished(first)['data']['status'], 'completed')
        before = client.request('inspect', bot='Bob')['result']
        client.close()
        # A daemon without Bob's provider opens the store; Bob's turns fail by name.
        client = Client(self.binary, self.path / 'state.sqlite', self.url, provider='other')
        self.addCleanup(client.close)
        client.request('create', bot='Alice', workspace=str(self.path), model='other/synthetic-model')
        alice = client.request('submit', bot='Alice', request_id='a', prompt='hi')['result']['message']
        self.assertEqual(client.finished(alice)['data']['status'], 'completed')
        for delivery in ('reject', 'queue', 'steer'):
            missing = client.request('submit', bot='Bob', request_id='2', prompt='again', delivery=delivery)
            self.assertEqual(missing['error'], 'provider_unavailable')
        self.assertEqual(client.request('inspect', bot='Bob')['result'], before)
        duplicate = client.request('submit', bot='Bob', request_id='1', prompt='hello')['result']
        self.assertTrue(duplicate['duplicate'])
        self.assertEqual(duplicate['message'], first)
        client.close()
        # The same name with another encoding is refused; the transcript is untouched.
        client = Client(self.binary, self.path / 'state.sqlite', self.url, family='anthropic')
        self.addCleanup(client.close)
        for model in (None, 'openai/synthetic-model'):
            wrong = client.request('submit', bot='Bob', request_id='3', prompt='again', model=model)
            self.assertEqual(wrong['error'], 'provider_family_mismatch')
        self.assertEqual(client.request('inspect', bot='Bob')['result'], before)
        client.close()
        # Back with the provider, the conversation continues where it was.
        client = self.client()
        later = client.request('submit', bot='Bob', request_id='2', prompt='back')['result']['message']
        self.assertEqual(client.finished(later)['data']['status'], 'completed')
        self.assertEqual(poll(client, 'Bob', later)['result']['text'], 'reply:back')

    def test_fork_from_a_mid_turn_message_and_from_the_head(self):
        client = self.client('echo,shell', settings=UNTOLD)
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='t', prompt='tool:shared')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        messages = [e['data']['node'] for e in events if e['event'] == 'message']
        answered = next(e['data']['node'] for e in events if e['event'] == 'tool_completed')
        # The assistant item that planned the call is unanswered at that point.
        self.assertEqual(client.request('fork', source='Bob', checkpoint=messages[0], bot='early',
                                        workspace=str(self.path))['error'], 'fork_point_has_open_tool_calls')
        branch = client.request('fork', source='Bob', checkpoint=answered, bot='branch', workspace=str(self.path))['result']
        self.assertEqual(branch['head'], answered)
        tip = client.request('fork', source='Bob', bot='tip', workspace=str(self.path))['result']
        self.assertEqual(tip['head'], client.request('inspect', bot='Bob')['result']['head'])
        # The branch continues from the tool result; the provider sees exactly that prefix.
        t2 = client.request('submit', bot='branch', request_id='b', prompt='after the tool')['result']['message']
        self.assertEqual(client.finished(t2)['data']['status'], 'completed')
        while not self.model.requests.empty():
            request = self.model.requests.get()
        self.assertEqual(request['input'][-2]['type'], 'function_call_output')
        self.assertEqual(request['input'][-1]['content'][0]['text'], 'after the tool')
        self.assertEqual(len(request['input']), 4)
        self.assertEqual(client.request('fork', source='Bob', checkpoint=99999, bot='nope',
                                        workspace=str(self.path))['error'], 'node_not_in_source_history')
        # A fork is an exact copy of its source: it takes no instructions.
        client.process.stdin.write(json.dumps({'id': 'copy', 'op': 'fork', 'source': 'Bob', 'bot': 'other',
                                               'instructions': 'Other.'}) + '\n')
        client.process.stdin.flush()
        # Valid JSON of the wrong shape names its field and keeps its id.
        refused = client.receive(lambda m: 'error' in m and m.get('id') == 'copy')
        self.assertEqual(refused['error'], 'invalid_request')
        self.assertIn('instructions', refused['detail'])
        # A field name that fills the request line is elided in the
        # refusal, so the refusal still fits in one response.
        huge = 'x' * (1024 * 1024 - 200)
        client.process.stdin.write(json.dumps({'id': 'huge', 'op': 'inspect', 'bot': 'Bob', huge: 1}) + '\n')
        client.process.stdin.flush()
        refused = client.receive(lambda m: 'error' in m and m.get('id') == 'huge')
        self.assertEqual(refused['error'], 'invalid_request')
        self.assertIn('unknown field', refused['detail'])
        self.assertLess(len(refused['detail']), 8192)
        self.assertEqual(client.request('inspect', bot='other')['error'], 'bot_not_found')

    def test_a_fork_takes_its_first_message_in_the_same_commit(self):
        client = self.client(settings=UNTOLD)
        client.request('create', bot='Bob', workspace=str(self.path))
        first = client.request('submit', bot='Bob', request_id='t', prompt='shared')['result']['message']
        self.assertEqual(client.finished(first)['data']['status'], 'completed')
        ask = dict(source='Bob', bot='Bob.ask', allow=[], expire_ms=60000, request_id='ask',
                   submit=dict(request_id='ask.1', prompt='guess', delivery='steer'))
        made = client.request('fork', **ask)['result']
        sent = made['submitted']
        self.assertEqual((made['duplicate'], sent['duplicate']), (False, False))
        self.assertEqual((sent['bot'], sent['bot_id']), ('Bob.ask', made['bot_id']))
        self.assertEqual(made['allowed'], [])
        self.assertNotIn('instructions', made)
        handle = f"Bob.ask/{sent['message']}"
        done = client.request('wait', handles=[handle], timeout_ms=5000)['result']['results'][handle]
        self.assertEqual((done['status'], done['text']), ('completed', 'reply:guess'))
        # The copy read its source's history, then its first message.
        while not self.model.requests.empty():
            request = self.model.requests.get()
        self.assertEqual([item['content'][0]['text'] for item in request['input']],
                         ['shared', 'reply:shared', 'guess'])
        # A resend answers both as they were.
        again = client.request('fork', **ask)['result']
        self.assertEqual((again['duplicate'], again['submitted']['duplicate']), (True, True))
        self.assertEqual((again['bot_id'], again['submitted']['message']), (made['bot_id'], sent['message']))
        # A resend under the fork's key with another message is another request.
        changed = client.request('fork', **{**ask, 'submit': {**ask['submit'], 'request_id': 'ask.2'}})
        self.assertEqual((changed['error'], changed['field']), ('idempotency_conflict', 'submit'))
        self.assertEqual(len(client.request('messages', bot='Bob.ask')['result']['messages']), 1)
        plain = client.request('fork', source='Bob', bot='Bob.plain', request_id='plain')['result']
        late = client.request('fork', source='Bob', bot='Bob.plain', request_id='plain',
                              submit=dict(request_id='plain.1', prompt='p', delivery='steer'))
        self.assertEqual(late['error'], 'idempotency_conflict')
        self.assertEqual(client.request('messages', bot='Bob.plain')['result']['messages'], [])
        client.request('delete', bot='Bob.plain', bot_id=plain['bot_id'])
        # A message the store refuses leaves no fork.
        refused = client.request('fork', source='Bob', bot='Bob.none', request_id='none',
                                 submit=dict(request_id='none.1', prompt='p', delivery='reject',
                                             model='missing/synthetic-model'))
        self.assertEqual(refused['error'], 'provider_unavailable')
        self.assertEqual(client.request('inspect', bot='Bob.none')['error'], 'bot_not_found')
        # The fork names the bot and its folder; its message names neither.
        for key, value in (('bot', 'Other'), ('bot_id', 1), ('workspace', str(self.path)), ('op', 'submit')):
            wrong = client.request('fork', source='Bob', bot='Bob.wrong',
                                   submit={'request_id': 'w', 'prompt': 'p', 'delivery': 'reject', key: value})
            self.assertEqual(wrong['error'], 'invalid_request', key)
            self.assertIn(key, wrong['detail'])
        self.assertEqual(client.request('inspect', bot='Bob.wrong')['error'], 'bot_not_found')
        # Without a delivery the message is refused as a submit's is, and no fork is made.
        bare = client.request('fork', source='Bob', bot='Bob.bare', submit=dict(request_id='b', prompt='p'))
        self.assertEqual(bare['error'], 'invalid_delivery')
        self.assertEqual(client.request('inspect', bot='Bob.bare')['error'], 'bot_not_found')
        # Deleted, the copy goes whole; its source keeps the shared turn.
        gone = client.request('delete', bot='Bob.ask', bot_id=made['bot_id'])['result']
        self.assertEqual((gone['duplicate'], gone['turns']), (False, 1))
        self.assertEqual(client.request('delete', bot='Bob.ask', bot_id=made['bot_id'])['result']['duplicate'], True)
        self.assertEqual(poll(client, 'Bob', first)['result']['text'], 'reply:shared')

    def test_a_running_bot_forks_at_its_newest_finished_round(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='hold', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        busy = client.request('submit', bot='Bob', request_id='more', prompt='hi')
        self.assertEqual(busy['error'], 'bot_busy')
        self.assertEqual(busy['running_turn'], turn)
        self.assertTrue(busy['detail'].startswith(f'turn {turn} is running; submit with delivery "steer"'),
                        busy['detail'])
        # No round has finished, so the fork starts at the turn's prompt.
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        prompt = next(e['data']['node'] for e in events if e['event'] == 'accepted' and e['turn'] == turn)
        forked = client.request('fork', source='Bob', bot='Side', workspace=str(self.path))['result']
        self.assertEqual(forked['head'], prompt)
        self.assertEqual(busy['fork_point'], prompt)
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')

    def test_turn_overrides_workspace_and_model_within_the_family(self):
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        other = self.path / 'other'
        other.mkdir()
        turn = client.request('submit', bot='Bob', request_id='w', prompt='shell:printf x > marker',
                              workspace=str(other), model='openai/synthetic-model')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertTrue((other / 'marker').exists())
        self.assertFalse((self.path / 'marker').exists())
        self.assertEqual(client.request('submit', bot='Bob', request_id='w', prompt='shell:printf x > marker',
                                        workspace=str(self.path))['error'], 'idempotency_conflict')
        self.assertEqual(client.request('submit', bot='Bob', request_id='m', prompt='hi',
                                        model='anthropic/claude')['error'], 'provider_unavailable')
        self.assertEqual(client.request('submit', bot='Bob', request_id='m', prompt='hi',
                                        workspace='relative/path')['error'], 'workspace_must_exist_and_be_absolute')
        # The turn that named a folder moved Bob there.
        self.assertEqual(client.request('inspect', bot='Bob')['result']['workspace'], str(other.resolve()))
        # A bot created without a workspace needs one named until a turn gives it one.
        self.assertIsNone(client.request('create', bot='Nomad')['result']['workspace'])
        self.assertEqual(client.request('submit', bot='Nomad', request_id='n', prompt='hi')['error'], 'workspace_required')
        turn = client.request('submit', bot='Nomad', request_id='n2', prompt='hi', workspace=str(other))['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual(client.request('inspect', bot='Nomad')['result']['workspace'], str(other.resolve()))

    def test_interrupts_end_turns_and_crashes_continue_them_up_to_the_restart_limit(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='wait-1', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        self.assertEqual(client.request('interrupt', bot='Bob', turn=turn+1)['error'], 'turn_not_found')
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        pending = client.request('submit', bot='Bob', request_id='wait-2', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        # Killed while the model answered: the next start continues the turn,
        # the cut-off call charged as one failed attempt and asked again.
        client.close(kill=True)
        client = self.client()
        self.assertEqual(client.finished(pending, timeout=15)['data']['status'], 'completed')
        self.model.requests.get(timeout=3)
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        retry = next(e for e in events if e['event'] == 'retry' and e.get('turn') == pending)
        self.assertEqual((retry['data']['attempt'], retry['data']['error'], retry['data']['restarts']),
                         (1, 'process_interrupted', 1))
        paced = next(e for e in events if e['event'] == 'turn_paced' and e.get('turn') == pending)
        self.assertEqual(paced['data']['retrying'], 'process_interrupted')
        client.close()
        # With a restart limit of one, the first cut-off ends it, and the
        # restart launches no paid or repeated request.
        client = self.client(extra=('--restarts', '1'))
        self.assertEqual(client.ready['limits']['restarts'], 1)
        ended = client.request('submit', bot='Bob', request_id='wait-3', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        client.close(kill=True)
        client = self.client(extra=('--restarts', '1'))
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'interrupted')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        finished = next(e for e in events if e['event'] == 'turn_finished' and e.get('turn') == ended)
        self.assertEqual((finished['data']['error'], finished['data']['restarts']), ('process_interrupted', 1))
        self.assertTrue(self.model.requests.empty())

    def test_a_turn_stopped_mid_stream_tells_the_next_request_and_a_finished_one_does_not(self):
        # As Codex records an interrupted turn (openai/codex#9043): the
        # next request reads the stopped turn, one note that it was
        # stopped, then the new prompt.
        self.model.release_headers = threading.Event()
        self.model.release_headers.set()
        self.model.all_streaming = threading.Event()
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        done = client.request('submit', bot='Bob', request_id='done', prompt='hello')['result']['message']
        self.assertEqual(client.finished(done)['data']['status'], 'completed')
        self.model.requests.get(timeout=3)
        stopped = client.request('submit', bot='Bob', request_id='stop', prompt='gate')['result']['message']
        # The model has answered the headers and is streaming its reply.
        self.model.requests.get(timeout=3)
        client.request('interrupt', bot='Bob', turn=stopped)
        self.assertEqual(client.finished(stopped)['data']['status'], 'interrupted')
        self.model.all_streaming.set()
        after = client.request('submit', bot='Bob', request_id='after', prompt='go on')['result']['message']
        self.assertEqual(client.finished(after)['data']['status'], 'completed')
        texts = [i['content'][0]['text'] for i in self.model.requests.get(timeout=3)['input']
                 if i.get('role') == 'user']
        note = ('<turn_aborted>\nThe previous turn was interrupted on purpose. Any background commands it'
                ' started may still be running. If any tools/commands were aborted, they may have partially'
                ' executed.\n</turn_aborted>')
        self.assertEqual(texts, ['hello', 'gate', note, 'go on'])
        # The note is the stopped turn's, marked for clients, sent by no one.
        nodes = client.request('history_nodes', bot='Bob')['result']['nodes']
        items = client.request('history_items', bot='Bob', nodes=[n['node'] for n in nodes])['result']['items']
        marked = [(n, i) for n, i in zip(nodes, items) if i.get('stop_note')]
        self.assertEqual(len(marked), 1)
        listed, entry = marked[0]
        self.assertEqual(listed['turn'], stopped)
        self.assertEqual(entry['item']['content'][0]['text'], note)
        self.assertFalse({'from', 'origin', 'person', 'message', 'handle'} & entry.keys())

    def test_a_crash_answers_the_call_it_cut_off_and_runs_the_ones_not_started(self):
        # As Pi Durable recovers a task: only the call the process was
        # running is cut off; the call after it had not started and runs
        # when the turn goes on.
        self.model.call_script = [[('shell', {'command': 'echo started > crash-marker; sleep 5'}),
                                   ('echo', {'text': 'after the crash'})]]
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='crash', prompt='script')['result']['message']
        deadline = time.monotonic() + 3
        while not (self.path / 'crash-marker').exists() and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertTrue((self.path / 'crash-marker').exists())
        client.close(kill=True)
        self.model.requests.get(timeout=1)
        client = self.client('echo,shell')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        completed = {e['data']['call_id']: e['data'] for e in events
                     if e['event'] == 'tool_completed' and e['turn'] == turn}
        self.assertTrue(completed['script-0']['outcome_unknown'])
        self.assertFalse(completed['script-0.1'].get('cancelled'))
        self.assertFalse(completed['script-0.1'].get('outcome_unknown'))
        history = self.model.requests.get(timeout=1)['input']
        outputs = {i['call_id']: i['output'] for i in history if i.get('type') == 'function_call_output'}
        self.assertIn('process_interrupted', outputs['script-0'])
        self.assertIn('after the crash', outputs['script-0.1'])
        # The trail says the cut-off call was interrupted, the next one ran.
        rows = client.request('audit', bot='Bob')['result']['rows']
        ends = {r['call_id']: r['outcome'] for r in rows if r['turn'] == turn}
        self.assertEqual(ends, {'script-0': 'interrupted', 'script-0.1': 'completed'})
        [cut] = [r for r in rows if r['call_id'] == 'script-0']
        self.assertGreaterEqual(cut['ms'], 0)

    def test_an_interrupted_shell_call_is_interrupted_in_the_trail_with_the_time_it_ran(self):
        self.model.call_script = [('shell', {'command': 'echo started > marker; sleep 30'})]
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='cut', prompt='script')['result']['message']
        deadline = time.monotonic() + 3
        while not (self.path / 'marker').exists() and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertTrue((self.path / 'marker').exists())
        # Running, its row is the only one still unknown.
        running = client.request('audit', bot='Bob', outcome='unknown')['result']['rows']
        self.assertEqual([r['call_id'] for r in running], ['script-0'])
        time.sleep(.05)
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        [row] = client.request('audit', bot='Bob', outcome='interrupted')['result']['rows']
        self.assertEqual((row['call_id'], row['tool']), ('script-0', 'shell'))
        self.assertGreaterEqual(row['ms'], 50)
        self.assertEqual(client.request('audit', bot='Bob', outcome='unknown')['result']['rows'], [])

    def test_each_call_takes_effect_once_whichever_side_of_it_the_daemon_dies(self):
        # Two kills in one turn, each call appending its receipt: one while
        # A runs (after its effect, before its result is stored), with B
        # queued behind it and not started (a background command runs alone,
        # in order); then one after C's result is stored, while the model
        # answers. Every receipt must be there exactly once, and the model
        # hears A's as unknown, B's and C's as they ran.
        receipts = self.path / 'receipts'
        self.model.call_script = [[('shell', {'command': 'echo A >> receipts; sleep 5'}),
                                   ('shell', {'command': 'echo B >> receipts', 'background': True})],
                                  ('shell', {'command': 'echo C >> receipts'})]
        self.model.hold_script_at = 2
        self.model.script_held, self.model.script_release = threading.Event(), threading.Event()

        def lines():
            return receipts.read_text().split() if receipts.exists() else []
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='receipts', prompt='script')['result']['message']
        deadline = time.monotonic() + 3
        while lines() != ['A'] and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertEqual(lines(), ['A'])
        client.close(kill=True)
        client = self.client('echo,shell')
        self.assertTrue(self.model.script_held.wait(timeout=15))
        self.assertEqual(sorted(lines()), ['A', 'B', 'C'])
        client.close(kill=True)
        self.model.script_release.set()
        client = self.client('echo,shell')
        self.assertEqual(client.finished(turn, timeout=15)['data']['status'], 'completed')
        self.assertEqual(sorted(lines()), ['A', 'B', 'C'])
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        completed = [e['data'] for e in events if e['event'] == 'tool_completed' and e['turn'] == turn]
        self.assertEqual(sorted(c['call_id'] for c in completed), ['script-0', 'script-0.1', 'script-1'])
        unknown = {c['call_id'] for c in completed if c.get('outcome_unknown')}
        self.assertEqual(unknown, {'script-0'})
        last = None
        while not self.model.requests.empty():
            last = self.model.requests.get_nowait()
        outputs = {i['call_id']: i['output'] for i in last['input'] if i.get('type') == 'function_call_output'}
        self.assertIn('process_interrupted', outputs['script-0'])
        self.assertIn('may have had effects', outputs['script-0'])
        self.assertNotIn('error', json.loads(outputs['script-0.1']))
        self.assertEqual(json.loads(outputs['script-1'])['exit_code'], 0)

    def test_a_crash_during_a_tool_answers_it_and_continues_the_turn(self):
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='crash',
                              prompt='shell:echo started > crash-marker; sleep 1')['result']['message']
        deadline = time.monotonic() + 3
        while not (self.path / 'crash-marker').exists() and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertTrue((self.path / 'crash-marker').exists())
        client.close(kill=True)
        self.model.requests.get(timeout=1)
        # The next start answers the cut-off call, never runs it again, and
        # continues the turn: the model reads the answer at once.
        (self.path / 'crash-marker').unlink()
        client = self.client('echo,shell')
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertFalse((self.path / 'crash-marker').exists())
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        results = [e for e in events if e['event'] == 'tool_completed' and e['turn'] == turn]
        self.assertEqual(len(results), 1)
        self.assertTrue(results[0]['data']['outcome_unknown'])
        # No model call was cut off, so none is charged.
        self.assertFalse(any(e['event'] == 'retry' and e['turn'] == turn for e in events))
        history = self.model.requests.get(timeout=1)['input']
        call = next(i for i in history if i.get('type') == 'function_call')
        result = next(i for i in history if i.get('type') == 'function_call_output')
        self.assertEqual(result['call_id'], call['call_id'])
        answered = json.loads(result['output'])
        self.assertEqual(answered['error'], 'process_interrupted')
        self.assertIn('may have had effects', answered['detail'])
        again = client.request('submit', bot='Bob', request_id='continue', prompt='hi')['result']['message']
        self.assertEqual(client.finished(again)['data']['status'], 'completed')

    def test_shell_workspace_result_and_cancelled_descendants(self):
        import psutil
        client = self.client('echo,shell')
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='file',
                              prompt="shell:printf created > artifact; printf stdout; printf stderr >&2")['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        self.assertEqual((self.path / 'artifact').read_text(), 'created')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        completed = next(e['data'] for e in events if e['event'] == 'tool_completed')
        result = json.loads(node_item(client, 'Bob', completed['node'])['result']['output'])
        self.assertEqual((result['stdout'], result['stderr'], result['exit_code']), ('stdout', 'stderr', 0))
        # How the command's time split: waiting for a place, starting, running, writing.
        self.assertEqual(sorted(completed['metrics']), ['queued_ms', 'run_ms', 'start_ms', 'write_ms'])
        # The model's call after the command parts its daemon time: from
        # the result landing, building the request, and sending it.
        usage = [e['data'] for e in events if e['event'] == 'usage'][-1]
        parts = sum(usage.get(key, 0) for key in ('after_calls_ms', 'build_ms', 'send_ms'))
        self.assertLessEqual(parts, usage.get('daemon_ms', 0), usage)
        turn = client.request('submit', bot='Bob', request_id='cancel',
                              prompt='shell:sleep 30 & echo $! > child.pid; wait')['result']['message']
        deadline = time.monotonic() + 3
        # The shell makes the file before it writes the PID.
        while not (self.path / 'child.pid').exists() or not (self.path / 'child.pid').read_text().endswith('\n'):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        pid = int((self.path / 'child.pid').read_text())
        child = psutil.Process(pid)
        client.request('interrupt', bot='Bob', turn=turn)
        # The shell is killed, but its unrecorded effects remain unknown.
        # The result states that uncertainty and the bot stays usable.
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')
        deadline = time.monotonic() + 2
        def alive():
            try:
                return child.is_running() and child.status() != psutil.STATUS_ZOMBIE
            except psutil.NoSuchProcess:
                return False
        while alive() and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertFalse(alive())
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        killed = [e for e in events if e['event'] == 'tool_completed' and e['turn'] == turn]
        self.assertEqual(len(killed), 1)
        output = json.loads(node_item(client, 'Bob', killed[0]['data']['node'])['result']['output'])
        self.assertEqual(output['error'], 'tool_outcome_unknown')
        self.assertIn('may still be running', output['detail'])
        again = client.request('submit', bot='Bob', request_id='retry', prompt='hi')['result']['message']
        self.assertEqual(client.finished(again)['data']['status'], 'completed')

    def test_second_owner_cannot_recover_another_process_turn(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='running', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        second = subprocess.run([str(self.binary), *serve_args(self.path / 'state.sqlite', self.url)],
                                input='', capture_output=True, text=True, timeout=5, env=clean_env())
        self.assertEqual(second.returncode, 75)
        self.assertIn('store_already_owned', second.stderr)
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'running')
        client.request('interrupt', bot='Bob', turn=turn)
        client.finished(turn)

    def test_store_aliases_cannot_recover_live_work(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='running', prompt='wait')['result']['message']
        self.model.requests.get(timeout=3)
        for kind in ('symlink', 'hardlink'):
            alias = self.path / (kind + '.sqlite')
            if kind == 'symlink':
                alias.symlink_to(self.path / 'state.sqlite')
            else:
                os.link(self.path / 'state.sqlite', alias)
            try:
                second = subprocess.run([str(self.binary), *serve_args(alias, self.url)], input='',
                    capture_output=True, text=True, timeout=5, env=clean_env())
                self.assertEqual(second.returncode, 75 if kind == 'symlink' else 1, kind)
                self.assertIn('store_already_owned' if kind == 'symlink'
                              else 'store_hard_links_unsupported', second.stderr)
                self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'running')
            finally:
                alias.unlink()
        client.request('interrupt', bot='Bob', turn=turn)
        client.finished(turn)

    def test_large_event_replay_pages_preserve_all_events_and_service_liveness(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        # Call ids at the 64 KiB bound, enough of them to need several pages.
        for index in range(12):
            turn = client.request('submit', bot='Bob', request_id=str(index), prompt='large-call-id')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        cursor, events, nonempty_pages = 0, [], 0
        while True:
            reply = client.request('events', bot='Bob', after=cursor, limit=256)
            self.assertLessEqual(len(json.dumps(reply).encode()), 1024 * 1024)
            page = reply['result']
            if not page['events']:
                break
            self.assertGreater(page['next_cursor'], cursor)
            cursor = page['next_cursor']
            events.extend(page['events'])
            nonempty_pages += 1
        self.assertGreater(nonempty_pages, 1)
        self.assertEqual(len({e['cursor'] for e in events}), len(events))
        self.assertEqual(sum(e['event'] == 'tool_started' for e in events), 12)
        self.assertEqual(sum(e['event'] == 'tool_completed' for e in events), 12)
        self.assertEqual(sum(e['event'] == 'turn_finished' for e in events), 12)
        self.assertEqual(client.request('inspect', bot='Bob')['result']['status'], 'completed')

    def test_distinct_store_files_do_not_collide_and_symlink_resume_is_exact(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        other = Client(self.binary, self.path / 'state.db', self.url)
        self.addCleanup(other.close)
        self.assertEqual(other.request('inspect', bot='Bob')['error'], 'bot_not_found')
        client.close()
        alias = self.path / 'alias.sqlite'
        alias.symlink_to(self.path / 'state.sqlite')
        resumed = Client(self.binary, alias, self.url)
        self.addCleanup(resumed.close)
        self.assertEqual(resumed.request('inspect', bot='Bob')['result']['status'], 'idle')
        resumed.close()
        link = self.path / 'hardlink.sqlite'
        os.link(self.path / 'state.sqlite', link)
        rejected = subprocess.run([str(self.binary), *serve_args(link, self.url)], input='',
            capture_output=True, text=True, timeout=5, env=clean_env())
        self.assertEqual(rejected.returncode, 1)
        self.assertIn('store_hard_links_unsupported', rejected.stderr)

    def test_provider_credential_is_excluded_from_shell_environment(self):
        sentinel = 'synthetic-test-value-not-a-credential'
        self.model.expected_authorization = 'Bearer ' + sentinel
        self.model.auth_checks = []
        env = {**clean_env(), 'AGENT_TEST_FAKE_KEY': sentinel, 'AGENT_TEST_ALLOWED': 'preserved'}
        client = Client(self.binary, self.path / 'state.sqlite', self.url, 'echo,shell',
                        key_env='AGENT_TEST_FAKE_KEY', env=env)
        self.addCleanup(client.close)
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='env',
            prompt='shell:printf "%s:%s" "${AGENT_TEST_FAKE_KEY-unset}" "$AGENT_TEST_ALLOWED"')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        node = next(e['data']['node'] for e in events if e['event'] == 'tool_completed')
        output = node_item(client, 'Bob', node)['result']['output']
        # Assert booleans so even a failed test never prints the credential value.
        self.assertTrue(json.loads(output)['stdout'] == 'unset:preserved')
        self.assertFalse(sentinel in output)
        # What a command prints of it reaches the result as printed, as in
        # Codex: the environment keeps it out, not a mask on the output. A
        # synthetic fixture; no actual provider secret is used.
        (self.path / 'synthetic-value.txt').write_text(sentinel)
        turn = client.request('submit', bot='Bob', request_id='printed',
            prompt='shell:cat synthetic-value.txt')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        node = [e['data']['node'] for e in events if e['event'] == 'tool_completed'][-1]
        output = node_item(client, 'Bob', node)['result']['output']
        self.assertTrue(json.loads(output)['stdout'] == sentinel)
        self.assertEqual(len(self.model.auth_checks), 4)
        self.assertTrue(all(self.model.auth_checks))

    def test_config_shell_excludes_leave_variables_out_of_tool_shells(self):
        store = self.path / 'state.sqlite'
        common = ['--store', str(store), '--provider', f'openai=responses,{self.url}',
                  '--model', 'openai/synthetic-model', '--tools', 'shell']
        env = {**clean_env(), 'HOME': str(self.path), 'SYNTHETIC_API_KEY': 'synthetic-a',
               'GITHUB_TOKEN': 'synthetic-b', 'AWS_PROFILE': 'synthetic-c', 'KEEP_ME': 'kept'}
        shown = 'shell:printf "%s:%s:%s:%s" "${SYNTHETIC_API_KEY-unset}" "${GITHUB_TOKEN-unset}" ' \
                '"${AWS_PROFILE-unset}" "$KEEP_ME" > seen'

        def seen(bot):
            run = subprocess.run([str(self.binary), 'run', *common, '--new', '--bot', bot, shown],
                                 env=env, capture_output=True, text=True, timeout=30, cwd=self.path)
            self.assertEqual(run.returncode, 0, run.stderr)
            return (self.path / 'seen').read_text()

        def shutdown():
            subprocess.run([str(self.binary), 'shutdown', '--store', str(store)],
                           env=env, capture_output=True, timeout=10)
        self.addCleanup(shutdown)
        # As in Codex, nothing past the providers' keys is left out by default.
        self.assertEqual(seen('Bob'), 'synthetic-a:synthetic-b:synthetic-c:kept')
        shutdown()
        (self.path / '.agent').mkdir(exist_ok=True)
        (self.path / '.agent/config.toml').write_text(
            '[shell_environment_policy]\nignore_default_excludes = false\nexclude = ["aws_*"]\n')
        # A daemon started after takes the defaults and the listed names.
        self.assertEqual(seen('Ann'), 'unset:unset:unset:kept')

    def test_a_400_on_replayed_reasoning_resends_without_it_and_later_turns_leave_it_out(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path), effort='max')
        reasoning = {'type': 'reasoning', 'id': 'rs_old', 'summary': [], 'encrypted_content': 'old-state'}
        turn = lambda n, text: client.finished(client.request(
            'submit', bot='Bob', request_id=str(n), prompt=text)['result']['message'])['data']
        self.model.history_reasoning = reasoning
        self.assertEqual(turn(0, 'first')['status'], 'completed')
        self.model.history_reasoning = None
        self.assertEqual(turn(1, 'second')['status'], 'completed')
        sent = [self.model.requests.get(timeout=1) for _ in range(2)]
        self.assertIn(reasoning, sent[1]['input'])
        # The provider can no longer read it: the request goes once more
        # without the reasoning, and the turn says so.
        self.model.refused_reasoning = 'old-state'
        self.assertEqual(turn(2, 'third')['status'], 'completed')
        refused, resent = (self.model.requests.get(timeout=1) for _ in range(2))
        for request in (refused, resent):
            self.assertEqual(request['reasoning']['effort'], 'max')
        self.assertIn(reasoning, refused['input'])
        self.assertNotIn('reasoning', [i.get('type') for i in resent['input']])
        self.assertIn('reply:second', json.dumps(resent['input']))
        self.assertTrue(any(m.get('event') == 'retry' and m['data'].get('thinking_withheld') for m in client.saved))
        # Later turns, after a restart too, leave it out without asking.
        client.close()
        client = self.client()
        self.assertEqual(turn(3, 'fourth')['status'], 'completed')
        later = self.model.requests.get(timeout=1)
        self.assertNotIn('reasoning', [i.get('type') for i in later['input']])
        self.assertTrue(self.model.requests.empty())
        # Its summary leaves it out too, and its request is as long as said.
        # Another model summarizes, so the summary is a request of its own
        # over the span rather than a copy of the bot's call.
        self.model.models = ('synthetic-model', 'synthetic-small')
        client.request('configure', bot='Bob', compaction_instructions='Summarize.',
                       compaction_model='openai/synthetic-small')
        self.assertFalse(client.request('compact', bot='Bob')['result']['duplicate'])
        self.assertNotIn('compaction', turn(4, 'fifth'))
        self.assertIsNotNone(client.request('inspect', bot='Bob')['result']['compaction'])
        sent = []
        while not self.model.requests.empty():
            sent.append(self.model.requests.get(timeout=1))
        self.assertTrue(any(is_summary(request) for request in sent))
        for request in sent:
            self.assertNotIn('reasoning', [i.get('type') for i in request['input']])

    def test_history_pages_recover_an_omitted_long_message(self):
        client = self.client(tools='echo,history', settings={'context_items': 6})
        client.request('create', bot='Bob', workspace=str(self.path))
        prompt = 'é🦀"\\' * 9000 + ' final fact'
        reasoning = {'type': 'reasoning', 'id': 'rs_history',
                     'summary': [{'type': 'summary_text', 'text': 'Résumé 🦀'}],
                     'encrypted_content': 'opaque-state' * 10000}
        for n, text in enumerate((prompt, 'next', 'next again', 'omit the first turn')):
            self.model.history_reasoning = reasoning if n == 0 else None
            self.model.history_multiline = n == 0
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=text)['result']['message']
            finished = client.finished(turn)['data']
            self.assertEqual(finished['status'], 'completed', finished)
        seed_requests = [self.model.requests.get(timeout=1) for _ in range(4)]
        self.assertIn(reasoning, seed_requests[1]['input'])
        client.request('shutdown')
        client.close()
        # Cut Bob's stored budget below the long message; settings are fixed
        # at creation, so the test edits the store.
        with closing(sqlite3.connect(self.path / 'state.sqlite')) as db, db:
            db.execute('''UPDATE bots SET settings='{"context_items":6,"context_bytes":65536}' WHERE name='Bob' ''')
        client = self.client(tools='echo,history')
        offset, pieces, completed_items = 0, [], 0
        while True:
            while not self.model.requests.empty():
                self.model.requests.get()
            # Exercise remaining space after substantial work in this same turn.
            self.model.history_prefill = 56000 if len(pieces) == 1 else 0
            turn = client.request('submit', bot='Bob', request_id=f'page-{offset}',
                                  prompt=f'history:1,{offset}')['result']['message']
            finished = client.finished(turn)['data']
            self.assertEqual(finished['status'], 'completed', finished)
            requests = []
            while not self.model.requests.empty():
                requests.append(self.model.requests.get())
            result = next(item for item in reversed(requests[-1]['input'])
                          if item.get('type') == 'function_call_output'
                          and item.get('call_id') == 'history-1')
            page = json.loads(result['output'])
            completed_items += page['items']
            self.assertEqual(page['offset'], offset)
            self.assertLessEqual(len(page['text'].encode()), 65536)
            for request in requests:
                self.assertLessEqual(len(json.dumps(request['input'], ensure_ascii=False, separators=(',', ':')).encode()) - 2, 65536)
            pieces.append(page['text'])
            if page['done']:
                break
            self.assertTrue(page['truncated'])
            self.assertGreater(page['next_offset'], offset)
            offset = page['next_offset']
        records = [json.loads(line) for line in ''.join(pieces).splitlines()]
        self.assertEqual(completed_items, len(records))
        self.assertGreater(len(pieces), 1)
        self.assertEqual(records[0]['content'][0]['text'], prompt)
        self.assertEqual(records[1], {k: v for k, v in reasoning.items() if k != 'encrypted_content'})
        self.assertEqual(records[2]['content'][0]['text'], 'reply:' + prompt)

    def test_long_history_is_windowed_at_turn_boundaries_and_readable_by_ordinal(self):
        client = self.client(tools='echo,history', settings={**UNTOLD, 'context_items': 6})
        client.request('create', bot='Bob', workspace=str(self.path))
        for n in range(1, 6):
            turn = client.request('submit', bot='Bob', request_id=f'p{n}', prompt=f'p{n}')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        requests = []
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        # Turn 4's request is the first that overflows six items; from then on
        # the model sees an explicit note and the newest whole turns only.
        texts = [[i['content'][0]['text'] for i in r['input'] if i.get('role') == 'user'] for r in requests]
        self.assertEqual(texts[2], ['p1', 'p2', 'p3'])
        self.assertEqual(texts[3][1:], ['p3', 'p4'])
        self.assertTrue(texts[3][0].startswith('[context note] 2 earlier turn(s) with 4 messages'))
        self.assertEqual(texts[4][1:], ['p3', 'p4', 'p5'])  # start held: still fits
        self.assertNotIn('reply:p2', json.dumps(requests[4]['input']))
        self.assertEqual(len(requests[4]['input']), 6)
        # Stored history is complete regardless of the window.
        self.assertEqual(len(client.request('events', bot='Bob', after=0, limit=256)['result']['events']), 5 * 4 + 1)
        turn = client.request('submit', bot='Bob', request_id='h', prompt='history:1')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        final = poll(client, 'Bob', turn)['result']['text']
        self.assertTrue(final.startswith('echo:'))
        read = json.loads(final[5:])
        self.assertEqual(read['turn'], 1)
        self.assertIn('p1', read['text'])
        self.assertIn('reply:p1', read['text'])
        self.assertNotIn('p2', read['text'])
        turn = client.request('submit', bot='Bob', request_id='h9', prompt='history:9')['result']['message']
        client.finished(turn)
        self.assertIn('turn_not_in_history', poll(client, 'Bob', turn)['result']['text'])
        self.assertIn('or with query to search them for text', texts[3][0])
        # A search finds text in the omitted turns, and not in the turn it
        # runs in, whose prompt names the same text.
        prompt = 'calls:' + json.dumps([['history', {'query': 'REPLY:P2'}]])
        turn = client.request('submit', bot='Bob', request_id='s', prompt=prompt)['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        found = json.loads(poll(client, 'Bob', turn)['result']['text'][5:])
        self.assertEqual([m['turn'] for m in found['matches']], [2])
        self.assertIn('reply:p2', found['matches'][0]['text'])
        self.assertTrue(found['done'])
        # A fork sees the same lineage and computes its own window over it.
        client.request('fork', source='Bob', bot='branch', workspace=str(self.path))
        turn = client.request('submit', bot='branch', request_id='b', prompt='history:2')['result']['message']
        client.finished(turn)
        self.assertIn('reply:p2', poll(client, 'branch', turn)['result']['text'])
        while not self.model.requests.empty():
            requests.append(self.model.requests.get())
        self.assertTrue(requests[-2]['input'][0]['content'][0]['text'].startswith('[context note]'))

    def test_a_terminal_takes_input_across_turns_and_ends_on_its_handle(self):
        client = self.client('shell,write_stdin,wait')
        for bot in ('Bob', 'Eve'):
            client.request('create', bot=bot, workspace=str(self.path),
                           tools=['shell', 'write_stdin', 'wait'])

        def call(bot, request_id, name, arguments):
            prompt = 'calls:' + json.dumps([[name, arguments]])
            turn = client.request('submit', bot=bot, request_id=request_id, prompt=prompt)['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return json.loads(poll(client, bot, turn)['result']['text'][5:])

        started = call('Bob', 't1', 'shell', {'command': "read -p 'name? ' n; echo \"hi $n\"",
                                              'tty': True, 'yield_time_ms': 1000})
        self.assertTrue(started['running'])
        self.assertEqual(started['output'], 'name? ')
        handle = started['handle']
        # Only the bot that started it types into it.
        prompt = 'calls:' + json.dumps([['write_stdin', {'handle': handle, 'chars': 'x\n'}]])
        turn = client.request('submit', bot='Eve', request_id='e1', prompt=prompt)['result']['message']
        client.finished(turn)
        self.assertIn('terminal_not_running', poll(client, 'Eve', turn)['result']['text'])
        # A later turn types into it, and sees it end.
        typed = call('Bob', 't2', 'write_stdin', {'handle': handle, 'chars': 'bob\n', 'yield_time_ms': 5000})
        self.assertEqual(typed['output'], 'bob\nhi bob\n')
        self.assertEqual(typed['exit_code'], 0)
        ended = call('Bob', 't3', 'wait', {'handles': [handle]})
        self.assertEqual(ended['results'][handle]['exit_code'], 0)
        # A background command has no terminal: write_stdin says so to the
        # bot that started it, and nothing more to another.
        background = call('Bob', 'b1', 'shell', {'command': 'sleep 600', 'background': True})['handle']
        # Whether it types or polls past the hold; only its own bot kills it.
        for bot, request_id, said, arguments in (
                ('Bob', 'b3', 'not_a_terminal', {'handle': background}),
                ('Bob', 'b4', 'not_a_terminal', {'handle': background, 'chars': 'x'}),
                ('Eve', 'e2', 'terminal_not_running', {'handle': background, 'kill': True}),
                ('Bob', 'b2', '"stopped":true', {'handle': background, 'kill': True})):
            prompt = 'calls:' + json.dumps([['write_stdin', arguments]])
            turn = client.request('submit', bot=bot, request_id=request_id, prompt=prompt)['result']['message']
            client.finished(turn)
            self.assertIn(said, poll(client, bot, turn)['result']['text'])
        stopped = call('Bob', 'b5', 'wait', {'handles': [background]})['results'][background]
        self.assertEqual(stopped['error'], 'stopped', stopped)
        # One still running ends with the daemon, which stops at once.
        self.assertTrue(call('Bob', 't4', 'shell', {'command': 'sleep 600', 'tty': True,
                                                    'yield_time_ms': 0})['running'])
        started = time.monotonic()
        client.close()
        self.assertLess(time.monotonic() - started, 3)

    def test_a_terminal_poll_past_the_hold_parks_its_turn_off_the_active_slot(self):
        client = self.client('echo,shell,write_stdin,wait', extra=('--max-active', '1'),
                             settings={'approval_hold_ms': 100})
        for bot in ('Bob', 'Eve'):
            client.request('create', bot=bot, workspace=str(self.path),
                           tools=['echo', 'shell', 'write_stdin', 'wait'])

        def submit(bot, request_id, name, arguments):
            # A turn's end and its park commit before its task lets go of the
            # one slot, so a turn sent just after waits in line for it rather
            # than being refused.
            prompt = 'calls:' + json.dumps([[name, arguments]])
            sent = client.request('submit', bot=bot, request_id=request_id, prompt=prompt, delivery='queue')
            self.assertIn('result', sent, sent)
            return sent['result']['message']

        def result(bot, turn):
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
            return json.loads(poll(client, bot, turn)['result']['text'][5:])

        started = result('Bob', submit('Bob', 's', 'shell', {
            'command': 'printf ready; while [ ! -f release ]; do sleep .01; done; printf done',
            'tty': True, 'yield_time_ms': 1000}))
        self.assertEqual((started['output'], started['running']), ('ready', True))
        handle = started['handle']
        # A long poll parks its turn after the hold, waiting on the terminal.
        turn = submit('Bob', 'p', 'write_stdin', {'handle': handle, 'yield_time_ms': 30000})
        waiting = client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        self.assertEqual(waiting['data']['handles'], [handle])
        # It holds no slot: another bot's turn runs to its end meanwhile.
        other = submit('Eve', 'e', 'echo', {'text': 'hi'})
        self.assertEqual(client.finished(other)['data']['status'], 'completed')
        # The terminal's end wakes it, with what it wrote and how it ended.
        began = time.monotonic()
        (self.path / 'release').touch()
        ended = result('Bob', turn)
        self.assertLess(time.monotonic() - began, 10)
        self.assertEqual((ended['output'], ended['exit_code'], ended['handle']), ('done', 0, handle))
        # A poll whose time runs out reports the terminal still running.
        handle = result('Bob', submit('Bob', 's2', 'shell', {
            'command': 'sleep 600', 'tty': True, 'yield_time_ms': 0}))['handle']
        turn = submit('Bob', 'p2', 'write_stdin', {'handle': handle, 'yield_time_ms': 400})
        client.receive(lambda m: m.get('event') == 'turn_waiting' and m.get('turn') == turn)
        lapsed = result('Bob', turn)
        self.assertEqual((lapsed['output'], lapsed['running'], lapsed['handle']), ('', True, handle))
        # A poll within the hold stays live.
        turn = submit('Bob', 'p3', 'write_stdin', {'handle': handle, 'yield_time_ms': 50})
        self.assertTrue(result('Bob', turn)['running'])
        events = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertFalse(any(e['event'] == 'turn_waiting' and e['turn'] == turn for e in events))

    def test_retention_prunes_records_and_deletes_idle_bots(self):
        client = self.client(settings={'keep_turns': 2})
        client.request('create', bot='Bob', workspace=str(self.path))
        for n in range(4):
            turn = client.request('submit', bot='Bob', request_id=str(n), prompt=f'p{n}')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        page = client.request('events', bot='Bob', after=0, limit=256)['result']
        # The policy pruned turns 1 and 2 after turn 4 finished; created plus two turns remain.
        self.assertIn('pruned_before', page)
        self.assertEqual([e['event'] for e in page['events']][:1], ['created'])
        self.assertEqual(len(page['events']), 1 + 2 * 4)
        self.assertNotIn('pruned_before', client.request('events', bot='Bob', after=page['pruned_before'], limit=256)['result'])
        self.assertEqual(len(client.request('turns', bot='Bob')['result']['turns']), 4)
        # Explicit prune goes further; the transcript still answers item reads.
        self.assertEqual(client.request('prune', bot='Bob', keep_turns=1)['result']['events'], 4)
        self.assertEqual(client.request('prune', bot='Bob', keep_turns=0)['error'], 'invalid_retention')
        first = [e for e in page['events'] if e['event'] == 'message'][0]['data']['node']
        self.assertEqual(node_item(client, 'Bob', first)['result']['content'][0]['text'], 'reply:p2')
        # A follower asking for pruned history is told so before the rest.
        client.request('follow', bot='Bob', after=0)
        self.assertEqual(client.receive(lambda m: m.get('event') == 'pruned')['bot'], 'Bob')
        client.receive(lambda m: m.get('event') == 'follow_live')
        # Delete refuses a busy bot, then frees an idle one; followers see it go.
        turn = client.request('submit', bot='Bob', request_id='slow', prompt='wait')['result']['message']
        self.assertEqual(client.request('delete', bot='Bob')['error'], 'bot_busy')
        client.receive(lambda m: m.get('event') == 'turn_finished' and m.get('turn') == turn, timeout=10)
        freed = client.request('delete', bot='Bob')['result']
        self.assertEqual(freed['turns'], 5)
        self.assertGreater(freed['nodes'], 0)
        notice = client.receive(lambda m: m.get('event') == 'deleted')
        self.assertEqual((notice['bot'], notice['bot_id'], notice['durable']), ('Bob', freed['bot_id'], False))
        self.assertEqual(client.request('inspect', bot='Bob')['error'], 'bot_not_found')
        self.assertEqual(client.request('delete', bot='Bob')['error'], 'bot_not_found')
        self.assertEqual(client.request('bots')['result']['bots'], [])

    def test_retention_preserves_background_completion_and_stale_turn_identity(self):
        client = self.client(tools='shell,wait', settings={'keep_turns': 1})
        client.request('create', bot='Bob', workspace=str(self.path))
        old = client.request('submit', bot='Bob', request_id='bg',
                             prompt='bg:while [ ! -f release ]; do sleep .01; done; printf done')['result']['message']
        client.finished(old)
        text = poll(client, 'Bob', old)['result']['text']
        handle = json.loads(text.removeprefix('echo:'))['handle']
        self.assertEqual(client.request('delete', bot='Bob')['error'], 'bot_busy')
        later = client.request('submit', bot='Bob', request_id='next', prompt='next')['result']['message']
        client.finished(later)
        self.assertEqual(poll(client, 'Bob', old)['error'], 'turn_result_pruned')
        waited = client.request('wait', handles=[f'Bob/{old}'], timeout_ms=100)['result']['results']
        # The turn's view stays; only how it ended is gone.
        pruned = waited[f'Bob/{old}']
        self.assertEqual((pruned['error'], pruned['status'], pruned['bot']), ('turn_result_pruned', 'completed', 'Bob'))
        (self.path / 'release').touch()
        waited = client.request('wait', handles=[handle], timeout_ms=3000)['result']['results']
        self.assertEqual(waited[handle]['stdout'], 'done')
        # It ended while Bob rested, before that wait: Bob is told in a turn
        # of its own, which runs before he can go.
        told = client.receive(lambda m: m.get('event') == 'queued'
                              and m.get('data', {}).get('origin') == 'background', 10)
        client.finished(told['message'])
        self.assertIn('result', client.request('delete', bot='Bob'))
        client.request('shutdown')
        client.close()
        client = self.client(tools='shell,wait', settings={'keep_turns': 1})
        for index in range(10):
            client.request('create', bot='Bob', workspace=str(self.path))
            new = client.request('submit', bot='Bob', request_id='r', prompt='replacement')['result']['message']
            client.finished(new)
            self.assertGreater(new, later)
            result = client.request('wait', handles=[f'Bob/{old}'], timeout_ms=100)['result']['results']
            self.assertEqual(result[f'Bob/{old}']['error'], 'turn_not_found')
            # No retry or sleep after the terminal event should be necessary.
            self.assertIn('result', client.request('delete', bot='Bob'))
            later = new

    def test_large_deletions_run_in_pieces_and_refuse_work_meanwhile(self):
        client = self.client('echo,shell')
        big = [client.request('create', bot=bot, workspace=str(self.path))['result'] for bot in ('Big', 'Other')][0]
        for n in range(40):
            turn = client.request('submit', bot='Big', request_id=str(n), prompt='shell:printf big')['result']['message']
            self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        before = client.request('stats')['result']['store']['operations'].get('delete_bot', {}).get('count', 0)
        # A delete resent while the first still runs succeeds beside it; the
        # pieces each one took add up to the bot.
        sent = []
        for _ in range(2):
            client.next_id += 1
            sent.append(client.next_id)
            client.process.stdin.write(json.dumps({'id': client.next_id, 'op': 'delete', 'bot': 'Big',
                                                   'bot_id': big['bot_id']}) + '\n')
        client.process.stdin.flush()
        freed = [client.receive(lambda m, i=i: m.get('id') == i)['result'] for i in sent]
        self.assertEqual(sorted(f['duplicate'] for f in freed), [False, True])
        self.assertEqual(sum(f['turns'] for f in freed), 40)
        after = client.request('stats')['result']['store']['operations']['delete_bot']['count']
        # 40 turns of records in pieces of 16, then the turn rows, then nodes, then the bot.
        self.assertGreaterEqual(after - before, 5)
        self.assertEqual(client.request('inspect', bot='Big')['error'], 'bot_not_found')
        turn = client.request('submit', bot='Other', request_id='o', prompt='hi')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')

    def test_bot_identities_outlive_names_and_refuse_stale_retries(self):
        client = self.client()
        bob = client.request('create', bot='Bob', workspace=str(self.path))['result']
        first = client.request('submit', bot='Bob', request_id='r7', bot_id=bob['bot_id'], prompt='hello')['result']
        self.assertEqual((first['bot_id'], first['duplicate']), (bob['bot_id'], False))
        checkpoint = client.finished(first['message'])['data']['checkpoint']
        fork = client.request('fork', source='Bob', checkpoint=checkpoint, bot='Fork', workspace=str(self.path))['result']
        self.assertNotEqual(fork['bot_id'], bob['bot_id'])
        # The request namespace is per identity: the fork never ran r7.
        forked = client.request('submit', bot='Fork', request_id='r7', bot_id=fork['bot_id'], prompt='hello')['result']
        self.assertEqual((forked['duplicate'], forked['bot_id']), (False, fork['bot_id']))
        client.finished(forked['message'])
        self.assertEqual(client.request('submit', bot='Fork', request_id='r7', bot_id=bob['bot_id'], prompt='hello')['error'],
                         'bot_not_found')
        # Identities survive restart and never move to another name.
        client.close(kill=True)
        client = self.client()
        listed = {b['name']: b['bot_id'] for b in client.request('bots')['result']['bots']}
        self.assertEqual(listed, {'Bob': bob['bot_id'], 'Fork': fork['bot_id']})
        self.assertEqual(client.request('inspect', bot='Bob')['result']['bot_id'], bob['bot_id'])
        again = client.request('submit', bot='Bob', request_id='r7', bot_id=bob['bot_id'], prompt='hello')['result']
        self.assertEqual((again['duplicate'], again['message']), (True, first['message']))
        # A recycled name is a new identity: a stale retry is refused, a plain one is fresh work.
        client.request('delete', bot='Bob')
        reborn = client.request('create', bot='Bob', workspace=str(self.path))['result']
        self.assertGreater(reborn['bot_id'], fork['bot_id'])
        stale = client.request('submit', bot='Bob', request_id='r7', bot_id=bob['bot_id'], prompt='hello')
        self.assertEqual(stale['error'], 'bot_not_found')
        self.assertIn(str(reborn['bot_id']), stale['detail'])
        fresh = client.request('submit', bot='Bob', request_id='r7', prompt='hello')['result']
        self.assertEqual((fresh['duplicate'], fresh['bot_id']), (False, reborn['bot_id']))
        self.assertNotEqual(fresh['message'], first['message'])
        client.finished(fresh['message'])
        self.assertEqual(client.request('submit', bot='Gone', request_id='r7', bot_id=bob['bot_id'], prompt='hello')['error'],
                         'bot_not_found')

    def test_a_server_error_retries_after_the_wait_its_response_names(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='r1', prompt='busy:1')['result']['message']
        self.assertEqual(client.finished(turn)['data']['status'], 'completed')
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry']
        # Its Retry-After, not the 250 ms backoff, as the providers' SDKs take it.
        self.assertEqual([(r['error'], r['delay_ms']) for r in retried], [('provider_http_503', 700)])

    def test_an_ultrafast_response_the_provider_fails_goes_again_at_standard(self):
        # A response failed for a cause of the provider's own is capacity:
        # the call goes again at standard at once, the tier cooling down.
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path),
                       settings={'speeds': {'openai/synthetic-model': ['ultrafast']}, 'speed': 'ultrafast'})
        turn = client.request('submit', bot='Bob', request_id='u1', prompt='streamfailed:1')['result']['turn']
        finished = client.receive(lambda m: m.get('event') == 'turn_finished' and m.get('turn') == turn)
        self.assertEqual(finished['data']['status'], 'completed', finished)
        tiers = [self.model.requests.get(timeout=1).get('service_tier') for _ in range(2)]
        self.assertEqual(tiers, ['ultrafast', None])
        retried = [m['data'] for m in client.saved if m.get('event') == 'retry' and m.get('turn') == turn]
        self.assertEqual([(r['error'], r['delay_ms'], r['speed'], r['cooled']) for r in retried],
                         [('provider_response_failed', 0, 'standard', 'ultrafast')])
        usage = [m['data'] for m in client.saved if m.get('event') == 'usage' and m.get('turn') == turn]
        self.assertEqual(usage[-1]['speed'], 'standard')

    def test_a_fallen_back_call_stays_at_standard_across_its_park(self):
        # OpenAI counts every tier against the model's one pool: a 429 at
        # ultrafast closes it, so the standard retry parks on it, and goes
        # at standard when the pool opens, though the tier's cooldown,
        # the same wait, has run out by then.
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path),
                       settings={'speeds': {'openai/synthetic-model': ['ultrafast']}, 'speed': 'ultrafast'})
        self.model.pace = lambda request, user: request.get('service_tier') == 'ultrafast'
        turn = client.request('submit', bot='Bob', request_id='p1', prompt='hello')['result']['turn']
        finished = client.receive(lambda m: m.get('event') == 'turn_finished' and m.get('turn') == turn)
        self.assertEqual(finished['data']['status'], 'completed', finished)
        tiers = []
        while not self.model.requests.empty():
            tiers.append(self.model.requests.get().get('service_tier'))
        self.assertEqual(tiers, ['ultrafast', None])
        self.assertTrue([m for m in client.saved if m.get('event') == 'turn_paced' and m.get('turn') == turn])

    def test_transient_failures_are_retried_and_rate_limits_pace_the_pool(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))

        def run(prompt, timeout=15):
            response = client.request('submit', bot='Bob', request_id=prompt.replace(':', '-'), prompt=prompt)
            turn = response['result']['turn'] if 'result' in response else self.fail(response)
            finished = client.receive(lambda m: m.get('event') == 'turn_finished' and m.get('turn') == turn, timeout=timeout)
            retries = [m for m in client.saved if m.get('event') == 'retry' and m.get('turn') == turn]
            client.saved.clear()
            return finished['data'], retries

        for prompt, code in (('flaky:1', 'provider_http_503'), ('limited:1', 'provider_http_429'),
                             ('streamlimit:1', 'provider_rate_limited'),
                             ('streamlimit-flat:1', 'provider_rate_limited'),
                             ('streamfailed:1', 'provider_response_failed'),
                             ('origin:1', 'provider_http_520')):
            with self.subTest(prompt=prompt):
                data, retries = run(prompt)
                self.assertEqual(data['status'], 'completed', data)
                self.assertEqual([(r['data']['attempt'], r['data']['error']) for r in retries], [(1, code)])
        turns = client.request('turns', bot='Bob')['result']['turns']
        self.assertEqual([t['retries'] for t in turns], [1, 1, 1, 1, 1, 1])
        # Each retry stays in the bot's events, for whoever reads them later.
        kept = client.request('events', bot='Bob', after=0, limit=256)['result']['events']
        self.assertEqual([e['data']['error'] for e in kept if e['event'] == 'retry'],
                         ['provider_http_503', 'provider_http_429', 'provider_rate_limited',
                          'provider_rate_limited', 'provider_response_failed', 'provider_http_520'])
        # The retry waited for the pool's Retry-After, then for the delay
        # named in the stream, which a top-level error names the same way.
        # Each is timed here from the refused attempt's arrival, before the
        # refusal, so a slow machine only lengthens it.
        arrived = self.model.arrived
        for prompt, wait in (('limited:1', .05), ('streamlimit:1', .3), ('streamlimit-flat:1', .3)):
            self.assertGreaterEqual(arrived[prompt, 2] - arrived[prompt, 1], wait, prompt)
        # Headers saying the allowance is spent pace the next call; nothing fails.
        self.assertEqual(run('paced:1')[0]['status'], 'completed')
        data, retries = run('hello')
        self.assertEqual((data['status'], retries), ('completed', []))
        held = client.request('turns', bot='Bob')['result']['turns'][-1]
        self.assertEqual(held['retries'], 0)
        self.assertGreater(held['paced_ms'], 0)
        self.assertGreaterEqual(arrived['hello', 1] - arrived['paced:1', 1], .3)
        # A reply the model's own cap cut short is not retried: it is
        # dropped, and the turn goes on, the model told why.
        data, retries = run('incomplete')
        self.assertEqual((data['status'], data['error'], retries), ('completed', None, []))
        # A refusal that never lifts is bounded: 64 paced attempts, each held
        # for the provider's Retry-After, then the turn is held on it, an
        # outage the person sees, tried again on its own a minute later.
        turn = client.request('submit', bot='Bob', request_id='forever', prompt='limited-forever:1')['result']['message']
        held = client.receive(lambda e: e.get('event') == 'turn_paced' and e.get('turn') == turn
                              and 'blocked' in e['data'], timeout=60)
        self.assertEqual(held['data']['blocked']['code'], 'provider_http_429')
        self.assertEqual(client.request('turns', bot='Bob')['result']['turns'][-1]['retries'], 63)
        client.request('interrupt', bot='Bob', turn=turn)
        self.assertEqual(client.finished(turn)['data']['status'], 'interrupted')

    def test_premature_provider_eof_cannot_be_a_successful_checkpoint(self):
        client = self.client()
        client.request('create', bot='Bob', workspace=str(self.path))
        turn = client.request('submit', bot='Bob', request_id='truncated', prompt='truncate')['result']['message']
        event = client.finished(turn)
        self.assertEqual(event['data']['status'], 'failed')
        self.assertIsNone(event['data']['checkpoint'])
        self.assertEqual(event['data']['error'], 'missing_completion')
