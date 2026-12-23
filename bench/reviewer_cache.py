"""What the call reviewer's checks cost in cached and uncached tokens.

One agent runs turns of gated shell calls; `sonny reviewer` judges each on
a local stand-in that caches as the providers document it (every OpenAI,
Anthropic and Bedrock route sends one of the two bodies, Messages or
Responses):

- `claude`: an entry at each breakpoint, read back through 20 blocks, kept
  five minutes from its last use, or the hour asked for.
- `gpt`, GPT-5.6 and later: an entry at the end of the request's last
  message, read back at the ends of the developer block and of the 20
  messages before it, never inside one; from 1,024 tokens, kept half an
  hour from its last use.
- `gpt-5.5`, and earlier: any prefix sent before, in steps of 2,048 tokens;
  it bills no writes.

Tokens are counted at four characters each. Reported per check: tokens
read from the cache, written to it, and neither; the cost in units of one
uncached input token (a write 1.25, a read 0.1); the reviewer's own time;
and the reviewer's conversations left in the store. All of it synthetic.
"""
import argparse
import http.server
import json
import os
import queue
import statistics
import subprocess
import tempfile
import threading
import time
from pathlib import Path

from .socket_client import SocketClient, clean_env

LOOKBACK, WRITE, READ = 20, 1.25, .1
LIFE = {'claude': 300, 'gpt': 1800, 'gpt-5.5': 600}


def tokens(text):
    return len(text) // 4


class Cache:
    """The prefixes a provider holds, each as `(text, expiry)`."""

    def __init__(self, model):
        self.model, self.held, self.lock = model, {}, threading.Lock()

    def bill(self, request):
        """`(read, written, uncached)` tokens for one request."""
        with self.lock:
            now = time.monotonic()
            self.held = {text: until for text, until in self.held.items() if until > now}
            bill = {'claude': self.claude, 'gpt': self.gpt, 'gpt-5.5': self.gpt_5_5}[self.model]
            return bill(request, now)

    def claude(self, request, now):
        prefixes, points, text = [], [], ''
        for block, point in blocks(request):
            text += block
            points += [len(prefixes)] if point else []
            prefixes.append(text)
        read = max((len(prefixes[at]) for point in points for at in range(point, max(-1, point - LOOKBACK), -1)
                    if prefixes[at] in self.held), default=0)
        life = 3600 if (request.get('cache_control') or {}).get('ttl') == '1h' else LIFE['claude']
        for point in points:
            self.held[prefixes[point]] = now + life
        written = max(len(prefixes[points[-1]]) - read, 0)
        return read // 4, written // 4, (len(text) - read - written) // 4

    def gpt(self, request, now):
        text = json.dumps([request.get('tools'), request.get('text'), request.get('instructions')])
        ends = []
        for item, after in zip(request['input'], [*request['input'][1:], {}]):
            text += json.dumps(item)
            role = item.get('role')
            if role == 'user' or role == 'developer' != after.get('role') and not ends:
                ends.append(text)
        ends = [end for end in (ends[:1] + ends[1:][-21:]) if tokens(end) >= 1024]
        read = max((tokens(end) for end in ends if end in self.held), default=0)
        for end in ends:
            if end in self.held:
                self.held[end] = now + LIFE['gpt']
        self.held[ends[-1]] = self.held[ends[0]] = now + LIFE['gpt']
        return read, tokens(text) - read, 0

    def gpt_5_5(self, request, now):
        text = json.dumps([request.get('tools'), request.get('text'), request.get('instructions'), request['input']])
        shared = max((tokens(os.path.commonprefix([text, held])) for held in self.held), default=0)
        read = shared // 2048 * 2048
        self.held[text] = now + LIFE['gpt-5.5']
        return read, 0, tokens(text) - read


def blocks(request):
    """A Messages request's blocks in the order it is cached, each as its
    text, the same with a breakpoint on it or not, and whether it has one."""
    listed = [('tools', b) for b in request.get('tools') or []] + [('system', b) for b in request.get('system') or []]
    for message in request['messages']:
        content = message['content']
        content = [{'type': 'text', 'text': content}] if isinstance(content, str) else content
        listed += [(message['role'], b) for b in content]
    out = [(json.dumps([kind, {k: v for k, v in b.items() if k != 'cache_control'}]), 'cache_control' in b)
           for kind, b in listed]
    if 'cache_control' in request:
        out[-1] = (out[-1][0], True)
    return out


class Provider(http.server.BaseHTTPRequestHandler):
    """`agent` plans a turn's calls, one a round, as its prompt asks
    (`steps:N:BYTES`); `judge` allows every call it is asked about."""
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send(b'{"data": []}', 'application/json')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if request['model'] == 'agent':
            return self.agent(request)
        turns = request.get('input') or request['messages']
        asked = next(m for m in reversed(turns) if m.get('role') == 'user')['content']
        asked = json.loads(asked if isinstance(asked, str) else asked[0]['text'])
        read, written, uncached = self.server.cache.bill(request)
        self.server.checks.append({'read': read, 'written': written, 'uncached': uncached})
        time.sleep(self.server.answer_s)
        text = json.dumps({'assessments': [{'id': id, 'risk_level': 'low', 'user_authorization': 'high',
                                            'outcome': 'allow', 'rationale': ''} for id in asked['assess']]})
        if 'messages' in request:
            return self.message(text, read, written, uncached)
        self.response([{'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': text}]}],
                      text, read + written + uncached, read)

    def agent(self, request):
        items = request['input']
        last = max(i for i, item in enumerate(items) if item.get('role') == 'user')
        prompt = next(p['text'] for p in items[last]['content'])
        done = sum(item.get('type') == 'function_call_output' for item in items[last:])
        steps, size = (int(n) for n in prompt.split()[0].split(':')[1:]) if prompt.startswith('steps:') else (0, 0)
        if done == steps:
            text = f'Done with {len(items)} items.'
            return self.response([{'type': 'message', 'role': 'assistant',
                                   'content': [{'type': 'output_text', 'text': text}]}], text, 1, 0)
        call = f'{len(items)}-{done}'
        self.response([{'type': 'function_call', 'name': 'shell', 'call_id': f'call-{call}', 'arguments': json.dumps(
            {'command': f'yes "line of check {call}" | head -c {size}'})}], '', 1, 0)

    def response(self, output, text, total, cached):
        events = [{'type': 'response.created', 'response': {'id': 'r'}},
                  *([{'type': 'response.output_text.delta', 'delta': text}] if text else []),
                  {'type': 'response.completed', 'response': {'status': 'completed', 'output': output, 'usage': {
                      'input_tokens': total, 'output_tokens': max(1, tokens(text)),
                      'input_tokens_details': {'cached_tokens': cached}}}}]
        self.send(b''.join(f'data: {json.dumps(e)}\n\n'.encode() for e in events))

    def message(self, text, read, written, uncached):
        events = [
            {'type': 'message_start', 'message': {'id': 'm', 'role': 'assistant', 'content': [], 'usage': {
                'input_tokens': uncached, 'cache_read_input_tokens': read, 'cache_creation_input_tokens': written}}},
            {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}},
            {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': text}},
            {'type': 'content_block_stop', 'index': 0},
            {'type': 'message_delta', 'delta': {'stop_reason': 'end_turn'}, 'usage': {'output_tokens': tokens(text)}},
            {'type': 'message_stop'}]
        self.send(b''.join(f'event: {e["type"]}\ndata: {json.dumps(e)}\n\n'.encode() for e in events))

    def send(self, body, kind='text/event-stream'):
        self.send_response(200)
        self.send_header('Content-Type', kind)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(binary, model, *, turns, steps, brief, output, window, gap_s, answer_s):
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Provider)
    server.daemon_threads, server.cache, server.checks, server.answer_s = True, Cache(model), [], answer_s
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f'http://127.0.0.1:{server.server_port}/v1'
    judge = 'lab/' + ('claude-judge' if model == 'claude' else 'gpt-judge')
    family = 'anthropic' if model == 'claude' else 'responses'
    lines, daemon, reviewer = queue.Queue(), None, None
    with tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent.parent / '.local') as temp:
        try:
            home = Path(temp) / 'home'
            (home / '.agent').mkdir(parents=True)
            (home / '.agent/config.toml').write_text(f'[context_windows]\n"{judge}" = {window}\n')
            env = {**clean_env(), 'HOME': str(home)}
            daemon = SocketClient(binary, Path(temp) / 'state.sqlite', url, 'shell',
                                  extra=['--provider', f'lab={family},{url}'], env=env)
            made = daemon.request('create', bot='lead', workspace=temp, model='openai/agent', instructions='Synthetic.',
                                  approve=['shell'], approver='auto', approve_expire_ms=600_000)
            assert 'result' in made, made
            reviewer = subprocess.Popen(
                [str(binary.parent / 'sonny'), 'reviewer', '--store', str(Path(temp) / 'state.sqlite'),
                 '--socket', str(daemon.socket_path), '--model', judge],
                env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            threading.Thread(target=lambda: [lines.put(json.loads(line)) for line in reviewer.stdout],
                             daemon=True).start()
            assert lines.get(timeout=30)['event'] == 'serving'

            def turn(key, prompt):
                asked = daemon.request('submit', bot='lead', request_id=key, prompt=prompt)
                assert 'result' in asked, asked
                ended = daemon.finished(asked['result']['message'], timeout=600)
                assert ended['data']['status'] == 'completed', ended
            filler = lambda size: ''.join(f'Synthetic rule {n}. ' for n in range(size // 18))[:size]
            turn('brief', filler(brief))
            reviews = []
            for n in range(turns):
                if n and gap_s:
                    time.sleep(gap_s)
                turn(f't{n}', f'steps:{steps}:{output} {filler(brief)}')
                for _ in range(steps):
                    line = lines.get(timeout=60)
                    assert line['event'] == 'reviewed' and line['calls'][0]['decision'] == 'allow', line
                    reviews.append(line)
            left = [b['name'] for b in daemon.request('bots')['result']['bots'] if b['name'].startswith('.reviewer.auto.')]
        finally:
            for stop in (reviewer and reviewer.kill, reviewer and reviewer.wait, daemon and daemon.close, server.shutdown):
                if stop:
                    stop()
    checks = server.checks
    assert len(checks) == len(reviews)
    for check, review in zip(checks, reviews):
        check['cost'] = round(check['uncached'] + WRITE * check['written'] + READ * check['read'])
        check['review_ms'] = review['review_ms']
    mean = lambda key: round(statistics.mean(check[key] for check in checks))
    return {'model': model, 'checks': len(checks), **{key: mean(key) for key in ('read', 'written', 'uncached', 'cost')},
            'most': max(c['read'] + c['written'] + c['uncached'] for c in checks),
            'review_ms_p50': statistics.median(c['review_ms'] for c in checks), 'conversations_left': len(left),
            'each': checks}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('binaries', nargs='+', type=Path, help='`agent` binaries to compare, each beside its `sonny`')
    parser.add_argument('--turns', type=int, default=1)
    parser.add_argument('--steps', type=int, default=10, help='checks a turn')
    parser.add_argument('--brief', type=int, default=45_000, help="bytes of the person's words in each prompt")
    parser.add_argument('--output', type=int, default=3_000, help='bytes each call prints')
    parser.add_argument('--window', type=int, default=400_000, help="the reviewer model's context window")
    parser.add_argument('--gap-s', type=float, default=0, help='seconds between turns')
    parser.add_argument('--answer-s', type=float, default=0, help='seconds the reviewer model takes')
    parser.add_argument('--model', choices=LIFE, action='append')
    parser.add_argument('--each', action='store_true', help='report every check')
    args = parser.parse_args()
    for model in args.model or LIFE:
        for binary in args.binaries:
            report = run(binary.resolve(), model, turns=args.turns, steps=args.steps, brief=args.brief, output=args.output,
                         window=args.window, gap_s=args.gap_s, answer_s=args.answer_s)
            if not args.each:
                del report['each']
            print(json.dumps({'binary': str(binary), **report}), flush=True)


if __name__ == '__main__':
    main()
