"""Daemon steps whose commands write a lot, through the daemon's socket
alone (no Sonny): one bot's script call runs `N` steps of each case one
after another, each case on a fresh daemon. Reports each step's time from
`run_step` sent to its reply parsed (p50, p90, max), the reply's size, and
the daemon's peak and final memory. Synthetic model, no spend; needs a
release build.

    AGENT_TEST_RUNTIME=1 [N=30] [BINARY=PATH] [OUT=result.json] \\
        python3 -m bench.big_steps
"""
import json
import os
import shutil
import sys
import tempfile
import time
import unittest
from pathlib import Path

from bench.events import nearest_rank
from tests.test_steps import ROOT, DaemonStepTests

N = int(os.environ.get('N', '30'))
CASES = [
    ('echo', 'echo', {'text': 'hi'}, False),
    ('seq_349KB', 'shell', {'command': 'seq 1 60000'}, False),
    ('a_700KB', 'shell', {'command': 'head -c 700000 /dev/zero | tr "\\0" a'}, False),
    ('ab_700KB_each', 'shell', {'command': 'head -c 700000 /dev/zero | tr "\\0" a; head -c 700000 /dev/zero | tr "\\0" b >&2'}, False),
    ('a_3MB', 'shell', {'command': 'head -c 3000000 /dev/zero | tr "\\0" a'}, False),
    ('seq_349KB_outputs', 'shell', {'command': 'seq 1 60000'}, True),
    ('a_3MB_outputs', 'shell', {'command': 'head -c 3000000 /dev/zero | tr "\\0" a'}, True),
]

def memory(pid):
    """The daemon's peak and current resident memory, KiB (Linux)."""
    for line in open(f'/proc/{pid}/status'):
        if line.startswith(('VmHWM', 'VmRSS')):
            yield line.split()[0][:-1], int(line.split()[1])

class Bench(DaemonStepTests):
    def test_big(self):
        if os.environ.get('BINARY'):
            self.binary = Path(os.environ['BINARY'])
        results = {}
        for name, tool, args, outputs in CASES:
            settings = None
            if outputs:
                (ROOT / '.local').mkdir(exist_ok=True)
                parent = Path(tempfile.mkdtemp(dir=ROOT / '.local'))
                self.addCleanup(shutil.rmtree, parent)
                settings = {'outputs': str(parent / 'outputs')}
            client, turn = self.script(bot_settings=settings)
            times, sizes = [], []
            for i in range(N + 3):
                began = time.perf_counter()
                reply = self.step(client, turn, step=str(i), name=tool, arguments=args)
                took = time.perf_counter() - began
                self.assertIn('result', reply, str(reply)[:300])
                if i >= 3:
                    times.append(took * 1000)
                    sizes.append(len(json.dumps(reply)))
            pid = client.process.pid
            mem = dict(memory(pid))
            times.sort()
            results[name] = {'p50_ms': round(nearest_rank(times, 50), 2),
                             'p90_ms': round(nearest_rank(times, 90), 2),
                             'max_ms': round(times[-1], 2), 'reply_bytes': sizes[-1], **mem}
            self.answer(client, turn)
            client.finished(turn)
            client.request('delete', bot='Lead')
            client.close()
        print(json.dumps(results, indent=1))
        if os.environ.get('OUT'):
            Path(os.environ['OUT']).write_text(json.dumps(results, indent=1))

if __name__ == '__main__':
    unittest.main(argv=[sys.argv[0], 'Bench.test_big'])
