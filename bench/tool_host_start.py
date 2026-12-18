"""Sonny's tool host starting on a fleet, through the daemon's socket: N
agents that each hold one of Sonny's tools, then the tool host's first
start on the store (which brings every agent to this build's tools) and a
second start on the same store, as after a restart or an upgrade of the
same build. Each start is timed from spawn to the host's first `pass` line,
with the CPU the host and the daemon spent on it. With IN_USE, that share
of the agents stays open, spread through the names, and the rest are
closed: the first start also says when the last open one was configured,
and how long a cheap read took another client meanwhile. Synthetic model,
no spend; needs a release build of both binaries.

    AGENT_TEST_RUNTIME=1 AGENTS=50,5000,10000 [IN_USE=0.015] \\
        [BINARY=PATH SONNY=PATH] python3 -m bench.tool_host_start
"""
import json
import os
import subprocess
import threading
import time
import unittest
from pathlib import Path

from bench.socket_client import Connection, SocketClient
from tests.test_runtime import ModelFixture, PROTECTING, clean_env

AGENTS = [int(n) for n in os.environ.get('AGENTS', '50,2000').split(',')]
ROUNDS = int(os.environ.get('ROUNDS', '3'))
IN_USE = float(os.environ.get('IN_USE', '1'))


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

    def start(self, sonny, store, daemon, env, probe=None):
        """One start of the tool host: until its first pass, the seconds it
        took, the CPU the host and the daemon spent, the host's RSS and the
        lines it printed, each with when, in ms from its spawn. With `probe`,
        a connection reads one bot every 50 ms meanwhile; the reads' ms go
        in the list it holds."""
        daemon_cpu = cpu_s(daemon.process.pid)
        stop = threading.Event()
        if probe:
            connection, reads = probe

            def read():
                while not stop.wait(0.05):
                    began = time.perf_counter()
                    connection.request('bots', names=['p.b0'], limit=1)
                    reads.append((time.perf_counter() - began) * 1000)
            reader = threading.Thread(target=read)
            reader.start()
        started = time.perf_counter()
        spawned_ms = time.time() * 1000
        host = subprocess.Popen([sonny, 'tool-host', '--store', str(store), '--socket', str(daemon.socket_path)],
                                env=env, stdout=subprocess.PIPE, text=True)
        try:
            events = []
            for line in host.stdout:
                event = json.loads(line)
                event['since_ms'] = event.get('at_ms', spawned_ms) - spawned_ms
                events.append(event)
                if event['event'] == 'pass':
                    break
            took = time.perf_counter() - started
            result = (round(took, 3), round(cpu_s(host.pid), 3),
                      round(cpu_s(daemon.process.pid) - daemon_cpu, 3), rss_mib(host.pid), events)
        finally:
            stop.set()
            if probe:
                reader.join()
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
            every = max(1, round(1 / IN_USE))
            in_use = {f'p.b{i}' for i in range(0, agents, every)}
            done = [f'p.b{i}' for i in range(agents) if f'p.b{i}' not in in_use]
            for at in range(0, len(done), 256):
                closed = client.request('close', names=done[at:at + 256])
                assert 'result' in closed, closed
            reads = []
            first = self.start(sonny, store, daemon, env, (client, reads))
            client.close()
            again = [self.start(sonny, store, daemon, env) for _ in range(ROUNDS)]
            rss = rss_mib(daemon.process.pid)
        finally:
            daemon.close()
        median = lambda values: sorted(values)[len(values) // 2]
        passed = [e for e in first[4] if e['event'] == 'pass']
        applied = [e['since_ms'] for e in first[4]
                   if e['event'] == 'config_applied' and e.get('bot') in in_use]
        reads.sort()
        return {
            'agents': agents, 'in_use': len(in_use),
            'first_in_use_s': round(max(applied) / 1000, 3) if len(applied) == len(in_use) else None,
            'first_read_ms': reads and {'p50': round(reads[len(reads) // 2], 2),
                                        'p99': round(reads[len(reads) * 99 // 100], 2),
                                        'max': round(reads[-1], 2), 'n': len(reads)},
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
