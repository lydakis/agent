"""An instant synthetic Responses endpoint for daemon-shape screens.

Replies to any prompt with a short message. `hold:` prompts block until the
server's `release` event is set, which lets a screen park many bots on one
anchor turn. `shell:` prompts return one shell tool call and then a reply; `wait:` prompts
return one wait tool call on the given handles and then a reply; `call:NAME`
prompts call the tool NAME with no arguments and then reply; `ask:QUESTION`
prompts put QUESTION with Sonny's `ask` tool (`ask:{...}`, those arguments) and
then reply; `margin:ID WORDS` keeps a margin note; `steps:N`
prompts call the shell N times, a round each, and then reply; `fan:N` the
same, 200 calls a round; `delay:N`
prompts reply after N milliseconds so many turns overlap (and a summary
after the server's `summary_delay` seconds); `limited:` prompts
are refused with 429 and a one-second Retry-After every time. A reviewer's
round from `sonny reviewer` gets every call it asks about allowed, low risk.
No history validation: the daemon's request bodies are counted, not checked.
"""
import http.server
import json
import threading
import time
import zlib


class Model(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    # Headers and body go out in separate writes. With Nagle on, the second
    # waits about 40 ms for Linux's delayed ACK on a kept-alive connection,
    # which swamped the daemon time local screens measure.
    disable_nagle_algorithm = True

    def log_message(self, *_):
        pass

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError, json.JSONDecodeError):
            pass  # includes the next keep-alive read, or a body cut short, after a deliberate kill

    def do_POST(self):
        self.reply()

    def reply(self):
        length = int(self.headers['Content-Length'])
        request = json.loads(self.rfile.read(length))
        self.server.requests += 1
        self.server.request_bytes += length
        user = [i for i in request['input'] if i.get('role') == 'user'][-1]['content'][0]['text']
        last = request['input'][-1]
        if user.startswith('limited:'):
            # A provider that never lets this turn through: 429 with a short
            # Retry-After, so its pool stays closed and the turn keeps waiting.
            body = json.dumps({'error': {'message': 'try later'}}).encode()
            self.send_response(429)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.send_header('Retry-After', '1')
            self.end_headers()
            self.wfile.write(body)
            return
        if user.startswith('flaky:'):
            # One transport failure per prompt, then success: the retry path.
            with self.server.lock:
                seen = self.server.flaky_seen
                first = user not in seen
                seen.add(user)
            if first:
                body = json.dumps({'error': {'message': 'try later'}}).encode()
                self.send_response(503)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
        held = user.startswith('hold:')
        stream = 0
        delay = float(user[6:]) / 1000 if user.startswith('delay:') else 0
        # A summary takes the server's `summary_delay`, as a long one on a
        # real provider takes its time; each request's arrival is noted.
        summary = user.startswith('[compaction request]')
        if summary:
            delay = getattr(self.server, 'summary_delay', 0)
        if hasattr(self.server, 'arrivals'):
            self.server.arrivals.append((time.monotonic(), summary, user))
        if user.startswith('shell:') and last.get('type') != 'function_call_output':
            text, output = '', [{'type': 'function_call', 'name': 'shell', 'call_id': 'sh-1',
                                 'arguments': json.dumps({'command': user[6:], 'timeout_ms': 5000})}]
        elif user.startswith('steps:') and this_turn(request['input']) < int(user[6:].split()[0]):
            # `steps:N` calls the shell N times, one round each, then
            # replies: a turn of thousands of events. Only this turn's
            # calls count: an earlier turn's are history.
            n = this_turn(request['input'])
            text, output = '', [{'type': 'function_call', 'name': 'shell', 'call_id': f'st-{n}',
                                 'arguments': json.dumps({'command': f'echo {n}', 'timeout_ms': 5000})}]
        elif user.startswith('ask:') and last.get('type') != 'function_call_output':
            # `ask:QUESTION` puts QUESTION to the person with Sonny's `ask`
            # tool, two options, then replies once it is answered.
            # A JSON object after `ask:` is the call's arguments whole.
            arguments = {'question': user[4:], 'why': 'w', 'options': [{'label': 'Now'}, {'label': 'Later'}]}
            if user[4:].startswith('{'):
                arguments = json.loads(user[4:])
            text, output = '', [{'type': 'function_call', 'name': 'ask', 'call_id': 'ask-1',
                                 'arguments': json.dumps(arguments)}]
        elif user.startswith('work:') and this_turn(request['input']) < int(user[5:].split(',')[0]):
            # `work:N,MS[,BYTES]` works as a busy lead does: N rounds, each
            # writing its words a piece at a time for MS milliseconds, then
            # calling the shell (BYTES more of arguments); then a reply.
            n = this_turn(request['input'])
            given = user[5:].split()[0].split(',')
            stream = float(given[1]) / 1000
            # A third number: the call's arguments that long, as a patch's.
            pad = 'x' * int(given[2]) if len(given) > 2 else ''
            text = f'Round {n}: reading the next file and checking what it says before going on.'
            output = [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': text}]},
                      {'type': 'function_call', 'name': 'shell', 'call_id': f'wk-{n}',
                       'arguments': json.dumps({'command': f'seq 1 40 # {pad}', 'timeout_ms': 5000})}]
        elif user.startswith('fan:') and this_turn(request['input']) < int(user[4:].split()[0]):
            # `fan:N` calls the shell N times, 200 calls a round, then
            # replies: a turn of tens of thousands of items in few rounds.
            n = this_turn(request['input'])
            text, output = '', [{'type': 'function_call', 'name': 'shell', 'call_id': f'fan-{k}',
                                 'arguments': json.dumps({'command': f'echo {k}', 'timeout_ms': 5000})}
                                for k in range(n, min(n + 200, int(user[4:].split()[0])))]
        elif user.startswith('margin:') and last.get('type') != 'function_call_output':
            # `margin:ID WORDS` keeps a pinned note ID showing WORDS.
            note, _, words = user[7:].partition(' ')
            # Each prompt's call its own id, as a provider's are.
            call = f'mg-{zlib.crc32(user.encode())}'
            text, output = '', [{'type': 'function_call', 'name': 'margin', 'call_id': call,
                                 'arguments': json.dumps({'kind': 'pinned', 'id': note, 'markdown': words})}]
        elif user.startswith('follows:') and last.get('type') != 'function_call_output':
            call = f'follow-{zlib.crc32(user.encode())}'
            text, output = '', [{'type': 'function_call', 'name': 'follows', 'call_id': call,
                                 'arguments': user[8:]}]
        elif user.startswith('call:') and last.get('type') != 'function_call_output':
            # A client's declared tool, called with no arguments.
            text, output = '', [{'type': 'function_call', 'name': user[5:], 'call_id': 'c-1', 'arguments': '{}'}]
        elif user.startswith('bgwait:') and last.get('type') != 'function_call_output':
            # Start a background command, then park on its handle next round.
            text, output = '', [{'type': 'function_call', 'name': 'shell', 'call_id': 'bg-1',
                                 'arguments': json.dumps({'command': user[7:], 'timeout_ms': 30000, 'background': True})}]
        elif user.startswith('bgwait:') and last.get('call_id') == 'bg-1':
            handle = json.loads(last['output'])['handle']
            text, output = '', [{'type': 'function_call', 'name': 'wait', 'call_id': 'w-1',
                                 'arguments': json.dumps({'handles': [handle]})}]
        elif user.startswith('wait:') and last.get('type') != 'function_call_output':
            text, output = '', [{'type': 'function_call', 'name': 'wait', 'call_id': 'w-1',
                                 'arguments': json.dumps({'handles': user[5:].split(',')})}]
        elif user.startswith('{"state"'):
            # A reviewer's round from `sonny reviewer`: one assessment per
            # call asked, each low risk and allowed, in the verdict's schema.
            text = json.dumps({'assessments': [
                {'id': id, 'risk_level': 'low', 'user_authorization': 'unknown', 'outcome': 'allow',
                 'rationale': ''} for id in json.loads(user)['assess']]})
            output = [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': text}]}]
        elif user.startswith('md:'):
            # `md:N WORDS` replies as a lead writes: N sections of Markdown
            # (a heading, prose, a list, a fenced code block, a table),
            # ending with WORDS, so a window draws what a real one does.
            count, _, said = user[3:].partition(' ')
            text = markdown(int(count or 1), said)
            output = [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': text}]}]
        else:
            # `text:N` replies with N bytes, so histories grow from both sides.
            text = 'x' * int(user[5:].split()[0]) if user.startswith('text:') else 'done'
            output = [{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': text}]}]
        events = [{'type': 'response.created', 'response': {'id': 'r'}},
                  *([{'type': 'response.output_text.delta', 'delta': text}] if text else []),
                  {'type': 'response.completed', 'response': {'status': 'completed', 'output': output,
                   'usage': {'input_tokens': 1, 'output_tokens': 1, 'input_tokens_details': {'cached_tokens': 0}}}}]
        if stream and text:
            # The words a piece at a time, as a provider streams them.
            words = text.split(' ')
            pieces = [w + ' ' for w in words[:-1]] + words[-1:]
            events[1:2] = [{'type': 'response.output_text.delta', 'delta': w} for w in pieces]
        frames = [('data: ' + json.dumps(e) + '\n\n').encode() for e in events]
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        if held or delay:
            # Keep the stream open like a provider that pings while it thinks:
            # a comment line every few seconds until the screen releases it,
            # or a fixed delay that makes many turns overlap.
            self.chunk(frames[0])
            if delay:
                time.sleep(delay)
            else:
                while not self.server.release.wait(5):
                    self.chunk(b': hold\n\n')
            frames = frames[1:]
        for frame in frames:
            if stream and b'output_text.delta' in frame:
                time.sleep(stream / max(len(frames) - 2, 1))
            self.chunk(frame)
        self.wfile.write(b'0\r\n\r\n')
        self.wfile.flush()

    def chunk(self, data):
        self.wfile.write(f'{len(data):x}\r\n'.encode() + data + b'\r\n')
        self.wfile.flush()


def this_turn(items):
    """The shell outputs since the newest user message: the calls this
    turn made so far."""
    since = max((n for n, i in enumerate(items) if i.get('role') == 'user'), default=-1)
    return sum(i.get('type') == 'function_call_output' for i in items[since + 1:])


def markdown(sections, last):
    """A reply of `sections` Markdown sections, as a lead writes one, its
    last line `last`."""
    out = []
    for n in range(sections):
        out += [
            f'## Step {n + 1}: what changed',
            '',
            'The window reads the newest page of the conversation, draws it, and then reads '
            'older pages beside the loop while the person scrolls. Each **row** is laid out '
            'once, wrapped to the width, and kept; a `resize` lays them out again.',
            '',
            '- The reader keeps its place when a page comes in above it.',
            '- A fold of calls stays one row until it is opened.',
            '- Links are written once and kept while nothing under them moves.',
            '',
            '```rust',
            'fn lay_out(rows: &[Row], width: usize) -> Vec<Line> {',
            '    let mut out = Vec::with_capacity(rows.len());',
            '    for row in rows {',
            '        for line in row.wrap(width) {',
            '            out.push(line.styled(row.style()));',
            '        }',
            '    }',
            '    out',
            '}',
            '```',
            '',
            '| Size | Before | After |',
            '| ---- | -----: | ----: |',
            '| 50 | 31 ms | 29 ms |',
            '| 5,000 | 41 ms | 33 ms |',
            '',
        ]
    out.append(last)
    return '\n'.join(out)


def start():
    """A running server; `server.release` unblocks held prompts."""
    class Server(http.server.ThreadingHTTPServer):
        request_queue_size = 1024
        daemon_threads = True
    server = Server(('127.0.0.1', 0), Model)
    server.requests, server.request_bytes = 0, 0
    server.release = threading.Event()
    server.lock, server.flaky_seen = threading.Lock(), set()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f'http://127.0.0.1:{server.server_port}/v1'
