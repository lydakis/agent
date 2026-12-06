"""A synthetic Responses endpoint shaped like a coding agent's turns, for the
store-growth and packing screens (`bench.grow_store`, `bench.packing_busy`).

Prompt `run:SEED:ROUNDS:` followed by prose: the model answers ROUNDS rounds,
each a reasoning item (random encrypted content, as real reasoning is) and a
shell call reading a slice of a source file, then a reasoning item and a
reply. Prompt `ask:SEED:1:` makes one round a call of `ask`, a tool its
client declares, instead. Compaction requests get a ~4 KB summary.
"""
import base64
import hashlib
import http.server
import json
import os
import random
import threading

CORPUS = []  # (path, lines)
WORDS = ("the agent reads the failing test and checks the store schema before it changes "
         "anything because the migration must go forward and back cleanly while the daemon "
         "keeps running every other bot and the window draws each reply as it lands").split()


def load(root):
    for dirpath, _, files in os.walk(root):
        for f in files:
            if f.endswith(('.rs', '.py', '.md')):
                p = os.path.join(dirpath, f)
                try:
                    n = sum(1 for _ in open(p, errors='ignore'))
                except OSError:
                    continue
                if n > 80:
                    CORPUS.append((p, n))


def prose(rng, size):
    out = []
    while sum(len(w) + 1 for w in out) < size:
        out.append(rng.choice(WORDS))
    return ' '.join(out)


def reasoning(rng, i):
    enc = base64.b64encode(rng.randbytes(rng.randint(600, 2200))).decode()
    return {'type': 'reasoning', 'id': f'rs_{i}', 'encrypted_content': enc,
            'summary': [{'type': 'summary_text', 'text': prose(rng, rng.randint(80, 400))}]}


class Model(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def do_POST(self):
        length = int(self.headers['Content-Length'])
        request = json.loads(self.rfile.read(length))
        users = [i for i in request['input'] if i.get('role') == 'user']
        user = users[-1]['content'][0]['text'] if users else ''
        last = request['input'][-1]
        done = sum(1 for i in request['input'] if i.get('type') == 'function_call_output'
                   and i.get('call_id', '').startswith('t' + str(len(users)) + '-'))
        if user.startswith('[compaction request]') or 'summar' in (request.get('instructions') or '')[:200].lower() and not user.startswith(('run:', 'ask:')):
            rng = random.Random(length)
            output = [{'type': 'message', 'role': 'assistant',
                       'content': [{'type': 'output_text', 'text': prose(rng, 4000)}]}]
        else:
            head = user.split(':', 3)
            seed, rounds = (int(head[1]), int(head[2])) if user.startswith(('run:', 'ask:')) else (length, 0)
            rng = random.Random(seed * 1000 + done)
            # Only count calls of this turn: ids carry the user-message count.
            if done < rounds and user.startswith('ask:'):
                output = [{'type': 'function_call', 'name': 'ask', 'call_id': f't{len(users)}-{done}',
                           'arguments': json.dumps({'question': prose(rng, 120)})}]
            elif done < rounds:
                path, n = rng.choice(CORPUS)
                a = rng.randint(1, max(1, n - 60))
                b = a + rng.randint(25, 110)
                cid = f't{len(users)}-{done}'
                output = [reasoning(rng, done),
                          {'type': 'function_call', 'name': 'shell', 'call_id': cid,
                           'arguments': json.dumps({'command': f"sed -n '{a},{b}p' {path}",
                                                    'timeout_ms': 10000})}]
            else:
                output = [reasoning(rng, 99),
                          {'type': 'message', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': prose(rng, rng.randint(200, 1500))}]}]
        text = ''.join(c['text'] for o in output if o['type'] == 'message' for c in o['content'])
        events = [{'type': 'response.created', 'response': {'id': 'r'}},
                  *([{'type': 'response.output_text.delta', 'delta': text}] if text else []),
                  {'type': 'response.completed', 'response': {'status': 'completed', 'output': output,
                   'usage': {'input_tokens': length // 4, 'output_tokens': 300,
                             'input_tokens_details': {'cached_tokens': length // 5}}}}]
        body = b''.join(('data: ' + json.dumps(e) + '\n\n').encode() for e in events)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def start(root):
    load(root)

    class Server(http.server.ThreadingHTTPServer):
        request_queue_size = 1024
        daemon_threads = True
    server = Server(('127.0.0.1', 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f'http://127.0.0.1:{server.server_port}/v1'
