"""Where a command step's time goes, on a bare socket (no Sonny): from
`run_step` sent to its reply's first byte (the daemon), first byte to
last (the transfer), and the client's `json.loads` of the reply and its
output. Medians of `N` steps a case. Synthetic model; needs a release
build.

    AGENT_TEST_RUNTIME=1 BINARY=PATH [OUT=result.json] python3 -m bench.step_stages
"""
import json
import os
import socket
import statistics
import sys
import time
import unittest
from pathlib import Path

from bench.socket_client import SocketClient
from tests.test_runtime import PROTECTING
from tests.test_steps import DaemonStepTests

N = int(os.environ.get('N', '30'))
CASES = [('seq_349KB', 'seq 1 60000'), ('a_700KB', 'head -c 700000 /dev/zero | tr "\\0" a'),
         ('small_10KB', 'head -c 10000 /dev/zero | tr "\\0" a')]

class Probe(DaemonStepTests):
    def client(self, tools="echo", extra=(), settings=None):
        c = SocketClient(Path(os.environ.get('BINARY', self.binary)), self.path / 'state.sqlite', self.url, tools,
                         extra=(*PROTECTING, *extra), settings=settings)
        self.addCleanup(c.close)
        self.sock_path = c.socket_path
        return c

    def test_probe(self):
        from tests.test_steps import EXEC
        client = self.client('echo,shell')
        assert 'result' in client.request('create', bot='Lead', workspace=str(self.path), declare=[EXEC])
        self.model.call_script = [('exec', {'code': 'run()'})]
        turn = client.request('submit', bot='Lead', request_id='t', prompt='script')['result']['message']
        client.followers['Lead'].receive(lambda m: m.get('event') == 'tool_started' and m.get('turn') == turn)
        s = socket.socket(socket.AF_UNIX); s.connect(str(self.sock_path))
        buf = b''
        def line():
            nonlocal buf
            first = None
            while b'\n' not in buf:
                chunk = s.recv(1 << 20)
                if first is None: first = time.perf_counter()
                buf += chunk
            i = buf.index(b'\n'); out, buf = buf[:i], buf[i+1:]
            return out, first, time.perf_counter()
        line()  # ready
        res = {}
        n = 0
        for name, cmd in CASES:
            rows = []
            for i in range(N + 3):
                n += 1
                req = dict(id=n, op='run_step', bot='Lead', turn=turn, call_id='script-0', step=f's{n}',
                           name='shell', arguments={'command': cmd})
                t0 = time.perf_counter(); s.sendall((json.dumps(req) + '\n').encode())
                raw, first, last = line()
                t1 = time.perf_counter(); json.loads(json.loads(raw)['result']['output']); t2 = time.perf_counter()
                if i >= 3: rows.append(((first - t0) * 1e3, (last - first) * 1e3, (t2 - t1) * 1e3, len(raw)))
            med = lambda k: round(statistics.median(r[k] for r in rows), 2)
            res[name] = {'to_first_byte_ms': med(0), 'transfer_ms': med(1), 'client_parse_ms': med(2), 'bytes': rows[-1][3]}
        print(json.dumps(res))
        if os.environ.get('OUT'):
            Path(os.environ['OUT']).write_text(json.dumps(res))

if __name__ == '__main__':
    unittest.main(argv=[sys.argv[0], 'Probe.test_probe'])
