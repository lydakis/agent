"""`sonny mcp exec` in an agent's sandbox, through the agent's own `exec`
against the command's own servers, as before.

One sandboxed bot's foreground `shell` call runs a one-call script `RUNS`
times each way, alternating, timing each run inside the sandbox:

- through: the command's connection is bound to its call, so the script
  runs in the tool host as the agent's `exec` (the daemon's `call`), on
  the server the host keeps warm, its line streamed back;
- own: `AGENT_SOCKET_FD` unset, so the command starts the server itself,
  as `sonny mcp exec` did before.

`IDLE` other bots wait in the daemon beside it. Synthetic model, no spend;
needs release builds of `agent` and `sonny` and bubblewrap (or macOS).

    AGENT_TEST_RUNTIME=1 IDLE=0 RUNS=20 python3 -m bench.mcp_exec_through
"""
import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import time
import unittest
from pathlib import Path

from bench.targets import clean_env
from tests import test_served
from tests.test_served import ServedFixture

IDLE = int(os.environ.get('IDLE', '0'))
RUNS = int(os.environ.get('RUNS', '20'))
SCRIPT = 'text((await tools.mcp__test__echo({text: "x"})).content[0].text);'


def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(share * len(ordered)))]


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
@unittest.skipUnless(shutil.which('bwrap') or sys.platform == 'darwin', 'sandboxes need bubblewrap')
class McpExecThrough(ServedFixture):
    call = test_served.ServedToolTests.call

    def idle(self, count):
        """`count` bots that never run a turn, made in batches."""
        made = socket.socket(socket.AF_UNIX)
        made.connect(str(self.daemon.socket_path))
        lines = made.makefile('r')
        json.loads(lines.readline())
        for start in range(0, count, 500):
            batch = range(start, min(count, start + 500))
            made.sendall(''.join(json.dumps({'id': n, 'op': 'create', 'bot': f'idle.b{n}',
                                             'workspace': str(self.path), 'model': 'openai/synthetic-model',
                                             'instructions': 'Idle.', 'tools': ['echo']}) + '\n'
                                 for n in batch).encode())
            for _ in batch:
                reply = json.loads(lines.readline())
                while 'id' not in reply:
                    reply = json.loads(lines.readline())
                assert 'result' in reply, reply
        made.close()

    def test_round_trip(self):
        server = Path(__file__).resolve().parent.parent / 'tests/mcp_server.py'
        (self.path / '.agent').mkdir(exist_ok=True)
        (self.path / '.agent/config.toml').write_text(
            f'[sonny.mcp_servers.test]\ncommand = {json.dumps(sys.executable)}\nargs = [{json.dumps(str(server))}]\n')
        tool = json.loads(subprocess.run([str(self.sonny), 'mcp', 'tool'], env={**clean_env(), 'HOME': str(self.path)},
                                         check=True, capture_output=True, text=True).stdout)
        began = time.monotonic()
        self.idle(IDLE)
        made = time.monotonic() - began
        self.daemon.request('create', bot='calc.lead', workspace=str(self.path), model='openai/synthetic-model',
                            instructions='Lead.', declare=[tool], tools=['shell'],
                            settings={'sandbox': 'workspace-write'}, approve=['shell', 'exec'],
                            approver='manual')
        self.host()
        (self.path / 'probe.js').write_text(SCRIPT)
        sonny = f'HOME={self.path} {self.sonny} mcp exec - < probe.js'
        # The first of each way warms what it keeps: the host's server and
        # its listing, and the listing the command keeps in its home.
        command = (f'{sonny} >/dev/null; env -u AGENT_SOCKET_FD {sonny} >/dev/null; '
                   f'for i in $(seq {RUNS}); do '
                   f's=$(date +%s%N); {sonny} > line.txt; e=$(date +%s%N); '
                   f'echo "through $(( (e-s)/1000 )) $(cat line.txt)" >> times.txt; '
                   f's=$(date +%s%N); env -u AGENT_SOCKET_FD {sonny} > line.txt; e=$(date +%s%N); '
                   f'echo "own $(( (e-s)/1000 )) $(cat line.txt)" >> times.txt; done')
        said = json.loads(self.call('calc.lead', 'shell', {'command': command, 'timeout_ms': 600000},
                                    wait=900))
        self.assertEqual(said['exit_code'], 0, said)
        times = {'through': [], 'own': []}
        for line in (self.path / 'times.txt').read_text().splitlines():
            way, us, printed = line.split(' ', 2)
            self.assertEqual(printed, 'x', line)
            times[way].append(int(us) / 1000)
        result = {'idle': IDLE, 'runs': RUNS, 'idle_made_s': round(made, 1)}
        for way, ms in times.items():
            result[way] = {'p50_ms': round(statistics.median(ms), 1),
                           'p90_ms': round(percentile(ms, .9), 1),
                           'min_ms': round(min(ms), 1), 'max_ms': round(max(ms), 1)}
        print(json.dumps(result), flush=True)


if __name__ == '__main__':
    unittest.main()
