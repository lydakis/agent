"""Sonny's tool host starting on a fleet, through the daemon's socket: N
agents that each hold one of Sonny's tools, then the tool host's first
start on the store (which brings every agent to this build's tools) and a
second start on the same store, as after a restart or an upgrade of the
same build. Each start is timed from spawn to the host's first `pass` line,
with the CPU the host and the daemon spent on it. Synthetic model, no
spend; needs a release build of both binaries.

    AGENT_TEST_RUNTIME=1 AGENTS=50,5000,10000 [BINARY=PATH SONNY=PATH] \\
        python3 -m bench.tool_host_start
"""
import json
import os
import subprocess
import time
import unittest
from pathlib import Path

from bench.socket_client import Connection, SocketClient
from tests.test_runtime import ModelFixture, PROTECTING, clean_env

AGENTS = [int(n) for n in os.environ.get('AGENTS', '50,2000').split(',')]
ROUNDS = int(os.environ.get('ROUNDS', '3'))


def cpu_s(pid):
    """User and system time of `pid`, in seconds."""
    with open(f'/proc/{pid}/stat') as stat:
        fields = stat.read().rsplit(')', 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')


def rss_mib(pid):
    with open(f'/proc/{pid}/status') as status:
        for line in status:
            if line.startswith('VmRSS:'):
                return round(int(line.split()[1]) / 1024, 1)
    return None


@unittest.skipUnless(os.environ.get('AGENT_TEST_RUNTIME') == '1', 'set AGENT_TEST_RUNTIME=1 after a Rust release build')
class ToolHostStart(ModelFixture):
    def test_fleet(self):
        results = [self.run_fleet(agents) for agents in AGENTS]
        for result in results:
            print(json.dumps(result), flush=True)
        (self.path.parent / 'tool_host_start.json').write_text(json.dumps(results, indent=1))

    def start(self, sonny, store, daemon, env):
        """One start of the tool host: until its first pass, the seconds it
        took, the CPU the host and the daemon spent, the host's RSS and the
        lines it printed."""
        daemon_cpu = cpu_s(daemon.process.pid)
        started = time.perf_counter()
        host = subprocess.Popen([sonny, 'tool-host', '--store', str(store), '--socket', str(daemon.socket_path)],
                                env=env, stdout=subprocess.PIPE, text=True)
        try:
            events = []
            for line in host.stdout:
                event = json.loads(line)
                events.append(event)
                if event['event'] == 'pass':
                    break
            took = time.perf_counter() - started
            result = (round(took, 3), round(cpu_s(host.pid), 3),
                      round(cpu_s(daemon.process.pid) - daemon_cpu, 3), rss_mib(host.pid), events)
        finally:
            host.kill()
            host.wait()
            host.stdout.close()
        return result

    def run_fleet(self, agents):
        home = self.path / f'home-{agents}'
        (home / '.agent').mkdir(parents=True)
        store = home / 'state.sqlite'
        binary = os.environ.get('BINARY', self.binary)
        sonny = os.environ.get('SONNY', str(Path(binary).parent / 'sonny'))
        env = {**clean_env(), 'HOME': str(home), 'AGENT_BIN': str(binary)}
        daemon = SocketClient(binary, store, self.url, 'echo', extra=PROTECTING, env=env)
        try:
            client = Connection(daemon.socket_path, retain_durable=False)
            client.tools = ['echo']
            # One of Sonny's tools, as an agent Sonny made holds it.
            held = [{'name': 'memory', 'description': 'Memory.', 'answered_by': 'sonny',
                     'parameters': {'type': 'object'}}]
            for i in range(agents):
                made = client.request('create', bot=f'p.b{i}', workspace=str(home), declare=held)
                assert 'result' in made, made
            client.close()
            first = self.start(sonny, store, daemon, env)
            again = [self.start(sonny, store, daemon, env) for _ in range(ROUNDS)]
            rss = rss_mib(daemon.process.pid)
        finally:
            daemon.close()
        median = lambda values: sorted(values)[len(values) // 2]
        passed = [e for e in first[4] if e['event'] == 'pass']
        return {
            'agents': agents,
            'first_start_s': first[0], 'first_host_cpu_s': first[1], 'first_daemon_cpu_s': first[2],
            'first_pass': passed and {k: passed[0].get(k) for k in ('bots', 'read', 'configured', 'ms')},
            'first_moved_ms': next((e['ms'] for e in first[4] if e['event'] == 'moved_onto_sets'), None),
            'again_start_s': median([a[0] for a in again]),
            'again_host_cpu_s': median([a[1] for a in again]),
            'again_daemon_cpu_s': median([a[2] for a in again]),
            'again_host_rss_mib': median([a[3] for a in again]),
            'again_pass': [{k: e.get(k) for k in ('bots', 'read', 'configured', 'ms')}
                           for a in again for e in a[4] if e['event'] == 'pass'],
            'daemon_rss_mib': rss,
        }


if __name__ == '__main__':
    unittest.main()
