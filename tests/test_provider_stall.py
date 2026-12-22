"""A provider stream that only sends keepalives is retried, not held forever, and
the bot listing says how long the model has been silent meanwhile, what it was
writing and how much."""
import http.server
import json
import os
from pathlib import Path
import tempfile
import threading
import time
import unittest

from bench.runtime_client import Client


class Stalling(http.server.BaseHTTPRequestHandler):
    """Anthropic Messages: the first call writes a little, then only pings; later calls finish."""
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def send(self, frame):
        self.wfile.write(f'{len(frame):x}\r\n'.encode() + frame + b'\r\n')
        self.wfile.flush()

    def event(self, kind, **body):
        self.send(f'event: {kind}\ndata: {json.dumps({"type": kind, **body})}\n\n'.encode())

    def do_POST(self):
        self.rfile.read(int(self.headers['Content-Length']))
        with self.server.lock:
            self.server.calls += 1
            stall = self.server.calls == 1
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        try:
            self.event('message_start', message={'usage': {'input_tokens': 5}})
            self.event('content_block_start', index=0, content_block={'type': 'text', 'text': ''})
            if stall:
                self.event('content_block_delta', index=0, delta={'type': 'text_delta', 'text': 'hello'})
                # Keepalives well inside the bound, until the client gives up.
                while True:
                    self.event('ping')
                    self.send(b': keepalive\n\n')
                    time.sleep(.2)
            self.event('content_block_delta', index=0, delta={'type': 'text_delta', 'text': 'done'})
            self.event('content_block_stop', index=0)
            self.event('message_delta', delta={'stop_reason': 'end_turn'}, usage={'output_tokens': 1})
            self.event('message_stop')
            self.wfile.write(b'0\r\n\r\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'requires built Rust runtime')
class ProviderStallTests(unittest.TestCase):
    def test_a_stream_of_only_keepalives_fails_the_attempt_and_the_retry_completes(self):
        root = Path(__file__).resolve().parent.parent
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Stalling)
        server.daemon_threads = True
        server.calls, server.lock = 0, threading.Lock()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with tempfile.TemporaryDirectory(dir=root/'.local') as directory:
            client = Client(root/'.local/target/release/agent', Path(directory)/'agent.db',
                            f'http://127.0.0.1:{server.server_port}/v1', family='anthropic',
                            provider='fixture', extra=['--stall-timeout', '1s'])
            self.addCleanup(client.close)
            client.request('create', bot='Bob', workspace=directory)
            started = time.monotonic()
            turn = client.request('submit', bot='Bob', request_id='r', prompt='hello')['result']['message']
            time.sleep(.6)
            bob, = client.request('bots')['result']['bots']
            # The stream's first frames were the model's last output.
            self.assertTrue(300 <= bob['silent_ms'] < 1000, bob)
            self.assertEqual((bob['writing'], bob['written_bytes']), ('text', 5))
            retry = client.receive(lambda e: e.get('event') == 'retry' and e.get('turn') == turn)
            self.assertEqual((retry['data']['attempt'], retry['data']['error']), (1, 'provider_stream_stalled'))
            self.assertTrue(retry['data']['detail'].startswith('no model output for 1 s (other events: '))
            self.assertEqual((retry['data']['writing'], retry['data']['written_bytes']), ('text', 5))
            # The bound runs from the last content frame, not the last byte.
            self.assertGreaterEqual(time.monotonic() - started, 1)
            finished = client.finished(turn)
            self.assertEqual(finished['data']['status'], 'completed')
            self.assertEqual(server.calls, 2)
            self.assertEqual(client.request('turns', bot='Bob')['result']['turns'][0]['retries'], 1)
            bob, = client.request('bots')['result']['bots']
            self.assertFalse({'silent_ms', 'writing', 'written_bytes'} & bob.keys(), bob)
            # The model's pool counts the call that stalled.
            (pool,) = client.request('stats')['result']['providers']['fixture']['pools'].values()
            self.assertEqual(pool['stalls'], 1, pool)

    def test_a_turn_interrupted_during_a_call_says_what_the_call_wrote(self):
        root = Path(__file__).resolve().parent.parent
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Stalling)
        server.daemon_threads = True
        server.calls, server.lock = 0, threading.Lock()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        with tempfile.TemporaryDirectory(dir=root/'.local') as directory:
            client = Client(root/'.local/target/release/agent', Path(directory)/'agent.db',
                            f'http://127.0.0.1:{server.server_port}/v1', family='anthropic',
                            provider='fixture')
            self.addCleanup(client.close)
            client.request('create', bot='Bob', workspace=directory)
            turn = client.request('submit', bot='Bob', request_id='r', prompt='hello')['result']['message']
            deadline = time.monotonic() + 10
            while client.request('bots')['result']['bots'][0].get('written_bytes') != 5:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.02)
            client.request('interrupt', bot='Bob')
            data = client.finished(turn)['data']
            self.assertEqual((data['status'], data['error']), ('interrupted', 'cancelled'))
            self.assertEqual((data['writing'], data['written_bytes']), ('text', 5))
