"""Time `sonny ask list` over a store of many agents, on two builds against
the same store: one page of the newest 20, every page down the week, and
(new build) `--open`, every question still open from one read of the week,
which is the read the `ask` tool makes when called with no question.

Synthetic provider, no spend. Every agent gets a turn of work, so each has
history to look through; some of them ask questions (the `ask` tool
declared with a fixed result, as no tool host runs here), most of which
the person answers, and the very first question asked stays open, so only
the last page shows it. The base build seeds the store, and each build in
turn runs its own daemon on it and times its own Sonny, each run several
times.

    python3 -m bench.ask_list_scale --base DIR --new DIR --agents 5000 --askers 100 --out FILE

DIR holds a build's `agent` and `sonny`. Prints and writes a JSON summary.
"""
import argparse
import http.server
import json
import os
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.runtime_client import Client  # noqa: E402

RUNS = 3
ASK = {'name': 'ask', 'description': 'Put a decision in front of the person.',
       'parameters': {'type': 'object', 'additionalProperties': True}, 'result': '{"id": "asked"}'}
# A turn's words, about the size of a lead's reply.
WORDS = 'Done. ' + 'The change is in and the tests pass. ' * 50


class Model(http.server.BaseHTTPRequestHandler):
    """`ask:Q` asks Q, then says it waits; anything else is a reply."""
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        items = request['input']
        user = [i for i in items if i.get('role') == 'user'][-1]['content'][0]['text']
        text, output = WORDS, []
        if user.startswith('ask:') and items[-1].get('type') != 'function_call_output':
            arguments = {'question': user[4:], 'why': 'It decides when the release goes out.',
                         'options': [{'label': 'Now', 'explanation': 'It goes within the hour.'},
                                     {'label': 'Later', 'explanation': 'It waits until Monday.'}],
                         'recommended': 1, 'one_way': True}
            text, output = '', [{'type': 'function_call', 'name': 'ask', 'call_id': 'c1',
                                 'arguments': json.dumps(arguments)}]
        if text:
            output.insert(0, {'type': 'message', 'role': 'assistant',
                              'content': [{'type': 'output_text', 'text': text}]})
        events = [{'type': 'response.created', 'response': {'id': 'r'}},
                  {'type': 'response.completed', 'response': {
                      'model': request['model'], 'status': 'completed', 'output': output,
                      'usage': {'input_tokens': 100, 'output_tokens': 10,
                                'input_tokens_details': {'cached_tokens': 0}}}}]
        body = b''.join(('data: ' + json.dumps(e) + '\n\n').encode() for e in events)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def model():
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f'http://127.0.0.1:{server.server_address[1]}/v1'


def name(n):
    return f'p{n % 50}.a{n}'


def seed(binary, store, url, agents, askers):
    client = Client(binary, store, url, tools='echo', extra=('--max-active', '64'))
    asked, askers = 0, min(askers, agents - 1)
    try:
        workspace = str(store.parent)

        def turns(prompts):
            # Each (bot, prompt), 64 at a time; the turn each started.
            started, pending = [], []
            for at, (bot, prompt) in enumerate(prompts):
                answer = client.request('submit', bot=bot, request_id=f'r{time.monotonic_ns()}',
                                        prompt=prompt, delivery='queue')
                # A message that opens a turn is numbered as the turn.
                pending.append((bot, answer['result']['message']))
                started.append((bot, answer['result']['message']))
                if len(pending) >= 64 or at == len(prompts) - 1:
                    for _, message in pending:
                        client.finished(message, timeout=120)
                    pending.clear()
            return started

        for n in range(agents):
            made = client.request('create', bot=name(n), workspace=workspace, declare=[ASK])
            assert 'result' in made, made
        # The first question of all, never answered: the oldest open one.
        turns([(name(0), 'ask:Ship the first build?')])
        asked += 1
        turns([(name(n), 'work') for n in range(agents)])
        # Three rounds: each asker asks, and the person answers all but the
        # last round's every tenth.
        for round_ in range(3):
            started = turns([(name(n), f'ask:Round {round_}: ship {name(n)}?') for n in range(1, askers + 1)])
            asked += len(started)
            answers = [(bot, f'You asked (ask:{turn}/c1): Round {round_}: ship {bot}?\n\nLater')
                       for at, (bot, turn) in enumerate(started) if round_ < 2 or at % 10]
            turns(answers)
        return asked
    finally:
        client.close()


def timed(build, store, socket, url):
    daemon = subprocess.Popen([str(build / 'agent'), 'serve', '--store', str(store), '--socket', str(socket),
                               '--provider', f'openai=responses,{url}'],
                              stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    env = {**os.environ, 'AGENT_SOCKET': str(socket), 'AGENT_STORE': str(store), 'HOME': str(store.parent)}
    env.pop('AGENT_BOT', None)

    def run(*args):
        before = time.monotonic()
        done = subprocess.run([str(build / 'sonny'), 'ask', 'list', '--all', '--json', *args], env=env,
                              capture_output=True, text=True, timeout=1800)
        # Main has no `--open`.
        if done.returncode == 2 and '--open' in args:
            return None, {}
        assert done.returncode == 0, done.stderr
        return (time.monotonic() - before) * 1000, json.loads(done.stdout)

    try:
        deadline = time.monotonic() + 30
        while not socket.exists() and time.monotonic() < deadline:
            time.sleep(.05)
        page, every, open_ = [], [], []
        listed = {}
        for _ in range(RUNS):
            ms, first = run()
            page.append(ms)
            # Every page down the week, as an agent pages for an old one.
            total, pages, seen, before = ms, 1, len(first['asks']), first['next_before']
            open_seen = sum(a['state'] == 'open' for a in first['asks'])
            while before is not None:
                ms, more = run('--before', str(before))
                total, pages = total + ms, pages + 1
                seen += len(more['asks'])
                open_seen += sum(a['state'] == 'open' for a in more['asks'])
                before = more['next_before']
            every.append(total)
            listed = {'first_page': len(first['asks']), 'pages': pages, 'listed_paging': seen,
                      'open_paging': open_seen}
            ms, opened = run('--open')
            if ms is not None:
                assert all(a['state'] == 'open' for a in opened['asks'])
                open_.append(ms)
                listed['open_at_once'] = len(opened['asks'])
        summary = {'page_ms': round(statistics.median(page), 1), 'every_page_ms': round(statistics.median(every), 1),
                   **listed}
        if open_:
            summary['open_ms'] = round(statistics.median(open_), 1)
        return summary
    finally:
        daemon.terminate()
        daemon.wait(timeout=30)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--base', type=Path, required=True)
    parser.add_argument('--new', type=Path, required=True)
    parser.add_argument('--agents', type=int, nargs='+', default=[5000])
    parser.add_argument('--askers', type=int, default=100)
    parser.add_argument('--out', type=Path)
    args = parser.parse_args()
    server, url = model()
    results = []
    try:
        for agents in args.agents:
            with tempfile.TemporaryDirectory() as tmp:
                seeded = Path(tmp) / 'seeded.sqlite'
                started = time.monotonic()
                asked = seed(args.base / 'agent', seeded, url, agents, args.askers)
                result = {'agents': agents, 'asked': asked, 'seed_s': round(time.monotonic() - started, 1)}
                # Both builds only read it, one after the other.
                for label, build in [('base', args.base), ('new', args.new)]:
                    result[label] = timed(build, seeded, Path(tmp) / f'{label}.sock', url)
                print(json.dumps(result), flush=True)
                results.append(result)
    finally:
        server.shutdown()
    if args.out:
        args.out.write_text(json.dumps(results, indent=2) + '\n')


if __name__ == '__main__':
    main()
