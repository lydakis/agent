"""Measure file calls across links served by one Sonny tool host on Linux.

python -m bench.link_fanout --links 4 --bulk 3
One bulk peer drains the lender's output at --rate MiB/s. Other peers run
unthrottled. Each uses a real link relay in a separate temporary home.
"""
import argparse
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
from contextlib import ExitStack
import json
import multiprocessing
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

import psutil

from bench.events import nearest_rank
from bench.link_wire import encode_binary, encode_json, read_frame
from bench.socket_client import SocketClient
from bench.targets import clean_env


# This local stand-in for SSH runs the real remote command. Its pipe pacing
# throttles all lender-to-relay bytes on peer 0, including control traffic.
PEER = '''
import os, shlex, subprocess, sys, time
from pathlib import Path
peer = sys.argv[sys.argv.index('--') + 1]
home = Path(os.environ['PEER_ROOT']) / peer
os.environ['HOME'] = str(home)
# As over SSH, nothing of the lender's environment reaches the peer.
os.environ.pop('AGENT_HOME', None)
args = shlex.split(sys.argv[-1])
pidfile = home / 'relay.pid'
if peer != 'peer0':
    pidfile.write_text(str(os.getpid()))
    os.execv(args[0], args)
rate = int(os.environ['PEER_RATE'])
with subprocess.Popen(args, stdin=subprocess.PIPE, bufsize=0) as relay:
    pidfile.write_text(str(relay.pid))
    due = time.monotonic()
    while chunk := os.read(0, 64 << 10):
        due = max(due, time.monotonic()) + len(chunk) / rate
        time.sleep(max(0, due - time.monotonic()))
        view = memoryview(chunk)
        while view:
            view = view[os.write(relay.stdin.fileno(), view):]
    relay.stdin.close()
'''


def message(tool, payload, body=b''):
    meta = {'call': {'tool': tool, 'payload': payload}}
    return encode_binary(meta, body) if body else encode_json(meta)


def call(peer, request, expected_meta, expected_bin=b''):
    links = peer / '.sonny/links'
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(60)
        conn.connect(str(links / 'lender.sock'))
        with conn.makefile('rb') as reader:
            challenge = read_frame(reader)[0]['challenge']
            (links / '.proof' / challenge).touch(exist_ok=False)
            conn.sendall(encode_json({'proof': challenge}))
            conn.sendall(request)
            while (frame := read_frame(reader)) is not None:
                meta, body = frame
                if meta == expected_meta and body == expected_bin:
                    return
                if meta not in ({'queued': True}, {'sent': True}, {'ack': True}):
                    raise ValueError(f'unexpected reply: {meta!r} ({len(body)} binary bytes)')
            raise EOFError('link closed before the reply')


def bulk_calls(root, index, mib, rounds):
    peer = root / f'peer{index}'
    name = f'bulk{index}.pdf'
    raw = bytes([index + 1]) * (mib << 20)
    upload = message('open', {'file': {'name': name}}, raw)
    opened = root / 'lender/.sonny/linked/opened'
    (peer / 'ready').touch()
    wait_for(root / 'go')
    ends = []
    while not (root / 'stop').exists():
        call(peer, upload, {'done': {'output': f'opened {name}'}})
        path, = opened.glob(f'*-{name}')
        call(peer, message('file', {'path': str(path)}), {'done': {'output': {'file': True}}}, raw)
        path.unlink()
        ends.append(time.monotonic())
        if index == 0 and len(ends) == rounds:
            (root / 'stop').touch()
    return ends


def wait_for(path):
    until = time.monotonic() + 30
    while not path.exists():
        if time.monotonic() >= until:
            raise TimeoutError(f'timed out waiting for {path}')
        time.sleep(.01)


def executable(path, code):
    path.write_text(code)
    path.chmod(0o700)


def stop_host(host):
    # The shims and relays share this private process group.
    try:
        os.killpg(host.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    host.wait()


def run(args):
    binary = args.sonny.resolve()
    with tempfile.TemporaryDirectory(prefix='link-fanout-') as tmp, ExitStack() as stack:
        root = Path(tmp)
        home = root / 'lender'
        (home / '.sonny').mkdir(parents=True)
        peers = [root / f'peer{i}' for i in range(args.links)]
        for peer in peers:
            peer.mkdir()
        (home / '.sonny/config.toml').write_text('\n'.join(
            f'[sonny.links.{p.name}]\nhost="{p.name}"\nmachine="lender"\ncommand={json.dumps(str(binary))}'
            for p in peers))
        executable(root / 'ssh', f'#!{sys.executable}\n' + PEER)
        # Only the synthetic PDF viewer is stubbed. Sonny writes and reads the
        # real file for every round trip over binary PROTOCOL = 2 frames.
        executable(root / 'xdg-open', '#!/bin/sh\nexit 0\n')
        env = dict(clean_env(), HOME=str(home), AGENT_BIN=str(args.agent.resolve()),
                   SONNY_LINK_SSH=str(root / 'ssh'), PEER_ROOT=tmp,
                   PEER_RATE=str(args.rate << 20), PATH=f'{root}:{os.environ["PATH"]}')
        store = home / 'state.sqlite'
        daemon = SocketClient(args.agent.resolve(), store, 'http://127.0.0.1:1', 'echo', env=env)
        stack.callback(daemon.close)
        host = subprocess.Popen([binary, 'tool-host', '--store', store, '--socket', daemon.socket_path],
                                env=env, start_new_session=True, stdout=subprocess.DEVNULL)
        stack.callback(stop_host, host)
        small = home / 'small'
        small_bytes = b's' * 1024
        small.write_bytes(small_bytes)
        request = message('file', {'path': str(small)})
        expected_meta = {'done': {'output': {'file': True}}}
        for peer in peers:
            wait_for(peer / '.sonny/links/lender.json')
            call(peer, request, expected_meta, small_bytes)
        procs = [psutil.Process(int((p / 'relay.pid').read_text())) for p in peers]
        lender = psutil.Process(host.pid)
        probe_peer = peers[-1]

        def probe():
            start = time.monotonic()
            call(probe_peer, request, expected_meta, small_bytes)
            return (time.monotonic() - start) * 1000

        def sample():
            return (time.monotonic(), lender.memory_info().rss / 2**20,
                    sum(p.memory_info().rss for p in procs) / 2**20)

        def cpu():
            times = lender.cpu_times()
            main = next(t for t in lender.threads() if t.id == lender.pid)
            return times.user + times.system, main.user_time + main.system_time

        def observe():
            readings = []
            while not (root / 'finished').exists():
                readings.append(sample())
                time.sleep(.01)
            return readings

        with ProcessPoolExecutor(args.bulk, mp_context=multiprocessing.get_context('spawn')) as pool:
            tasks = [pool.submit(bulk_calls, root, i, args.mib, args.rounds) for i in range(args.bulk)]
            try:
                for peer in peers[:args.bulk]:
                    wait_for(peer / 'ready')
                idle = []
                until = time.monotonic() + args.idle
                while time.monotonic() < until:
                    idle.append(probe())
                    time.sleep(.01)
                before_rss = sample()[1:]
                before_cpu = cpu()
                with ThreadPoolExecutor(1) as watcher:
                    observation = watcher.submit(observe)
                    try:
                        start = time.monotonic()
                        (root / 'go').touch()
                        loaded = []
                        while not tasks[0].done():
                            for task in tasks[1:]:
                                if task.done():
                                    task.result()
                            loaded.append(probe())
                            time.sleep(.01)
                        slow = tasks[0].result()
                        ends = [task.result(timeout=90) for task in tasks]
                    finally:
                        (root / 'finished').touch()
                    readings = observation.result()
            finally:
                (root / 'stop').touch()
                (root / 'go').touch()
        after_cpu = cpu()
        duration = max(end for times in ends for end in times) - start
        waves = []
        for lo, hi in zip([start] + slow[:-1], slow):
            samples = [r for r in readings if lo <= r[0] <= hi]
            waves.append([round(max(r[i] for r in samples), 1) for i in (1, 2)])

        def p99(values):
            return round(nearest_rank(sorted(values), 99), 3)

        return dict(links=args.links, bulk=args.bulk, raw_MiB=args.mib, rate_MiB_s=args.rate,
                    cycles=[len(t) for t in ends], elapsed_s=round(duration, 3),
                    raw_MiB_s=round(2 * args.mib * sum(map(len, ends)) / duration, 2),
                    idle_n=len(idle), idle_p99_ms=p99(idle), loaded_n=len(loaded),
                    loaded_p99_ms=p99(loaded), loaded_max_ms=round(max(loaded), 3),
                    idle_MiB_host_relays=[round(x, 1) for x in before_rss],
                    host_CPU_s=round(after_cpu[0] - before_cpu[0], 3),
                    host_main_CPU_s=round(after_cpu[1] - before_cpu[1], 3),
                    wave_peak_MiB_host_relays=waves,
                    host_peak_MiB=round(max(r[1] for r in readings), 1),
                    relays_peak_MiB=round(max(r[2] for r in readings), 1))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--links', type=int, choices=(1, 4), default=4)
    parser.add_argument('--bulk', type=int, choices=(1, 3),
                        help='bulk peers, default 1 for one link and 3 for four links')
    parser.add_argument('--mib', type=int, default=30, help='raw file MiB per direction')
    parser.add_argument('--rounds', type=int, default=6, help='completed slow-peer cycles')
    parser.add_argument('--idle', type=int, default=4, help='idle probe duration in seconds')
    parser.add_argument('--rate', type=int, default=8, help='slow receiver cap in wire MiB/s')
    parser.add_argument('--sonny', type=Path, default=Path('.local/target/release/sonny'))
    parser.add_argument('--agent', type=Path, default=Path('.local/target/release/agent'))
    args = parser.parse_args()
    if args.bulk is None:
        args.bulk = 1 if args.links == 1 else 3
    if (not sys.platform.startswith('linux') or args.bulk > args.links or
            not 1 <= args.mib <= 32 or min(args.rounds, args.idle, args.rate) < 1):
        parser.error('requires Linux, a link per bulk peer, 1–32 MiB and positive timings')
    print(json.dumps(run(args)), flush=True)
