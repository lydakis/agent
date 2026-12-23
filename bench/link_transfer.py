"""Screen the Sonny link relay under bulk traffic on a local machine.

python -m bench.link_transfer BEFORE AFTER AFTER BEFORE

Each fresh release binary relays a synthetic browser upload and save through
its real local socket and SSH stdio framing (`PROTOCOL = 2`). A separate
process asks for a fresh socket challenge every millisecond. The peer and
files are synthetic.
"""
import argparse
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
from bench.link_wire import PROTOCOL, encode_binary, encode_json, read_frame
from bench.targets import clean_env


def serving(links):
    """The one of `links` the relay serves from, once it does."""
    return next((link for link in links if (link / 'm.json').exists()), None)


def probes(links, stop, pipe):
    path = str(serving(links) / 'm.sock')
    samples = []
    with pipe:
        while not stop.is_set():
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(10)
                start = time.perf_counter()
                conn.connect(path)
                with conn.makefile('rb') as reader:
                    frame = read_frame(reader)
                    assert frame is not None and 'challenge' in frame[0]
                samples.append(1000 * (time.perf_counter() - start))
            if len(samples) == 1:
                pipe.send('ready')
            stop.wait(.001)
        pipe.send(sorted(samples))


def run(binary, size, calls):
    with tempfile.TemporaryDirectory(prefix='sonny-link-') as home:
        # Where the build keeps its links: `~/.sonny`, or `~/.agent` for one
        # from before Sonny had a home of its own. Known once it serves.
        links = [Path(home) / name / 'links' for name in ('.sonny', '.agent')]
        with subprocess.Popen([binary, 'link', 'serve', 'm'], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, env={**clean_env(), 'HOME': home}) as server:
            # wait4 includes the child's pre-exec footprint. Start the relay
            # before allocating the synthetic peer's file-shaped messages.
            data = b'Y' * size
            call_meta = {
                'call': {
                    'payload': {'uploads': [{'path': 'f', 'name': 'f', 'offset': 0, 'len': size}]},
                    'tool': 'browser',
                }
            }
            call_frame = encode_binary(call_meta, data)
            done_output = [{'type': 'file', 'path': 'f', 'offset': 0, 'len': size}]

            def transfer(n):
                with socket.socket(socket.AF_UNIX) as conn:
                    conn.settimeout(30)
                    conn.connect(path)
                    with conn.makefile('rb') as reader:
                        proof = read_frame(reader)[0]['challenge']
                        (link / '.proof' / proof).touch(exist_ok=False)
                        conn.sendall(encode_json({'proof': proof}))
                        conn.sendall(call_frame)
                        assert read_frame(reader) == ({'queued': True}, b'')
                        assert read_frame(reader) == ({'sent': True}, b'')
                        got_meta, got_bin = read_frame(server.stdout)
                        assert got_meta['id'] == n and got_meta['call'] == call_meta['call']
                        assert got_bin == data
                        reply = encode_binary({'id': n, 'done': {'output': done_output}}, data)
                        server.stdin.write(reply)
                        server.stdin.flush()
                        back_meta, back_bin = read_frame(reader)
                        assert back_meta == {'done': {'output': done_output}}
                        assert back_bin == data

            ctx = multiprocessing.get_context('spawn')
            stop = ctx.Event()
            results, child = ctx.Pipe(duplex=False)
            probe = ctx.Process(target=probes, args=(links, stop, child))
            try:
                assert 'hello' in read_frame(server.stdout)[0]
                server.stdin.write(encode_json({'hello': {'protocol': PROTOCOL, 'lends': {'calls': 16}}}))
                server.stdin.flush()
                while not serving(links):
                    time.sleep(.001)
                link = serving(links)
                path = str(link / 'm.sock')
                transfer(1)
                probe.start()
                child.close()
                assert results.recv() == 'ready'
                process = psutil.Process(server.pid)
                cpu = process.cpu_times()
                start = time.monotonic()
                for n in range(2, calls + 2):
                    transfer(n)
                elapsed = time.monotonic() - start
                end = process.cpu_times()
                stop.set()
                samples = results.recv()
                server.stdin.close()  # EOF lets the relay finish its session.
            finally:
                stop.set()
                if probe.pid:
                    probe.join(3)
                    if probe.is_alive():
                        probe.kill()
                        probe.join()
                child.close()
                results.close()
                # Popen.terminate polls first and can reap a relay that
                # already exited. Keep its status and peak RSS for wait4.
                if not server.stdin.closed:
                    os.kill(server.pid, signal.SIGTERM)
                _, status, usage = os.wait4(server.pid, 0)
                server.returncode = os.waitstatus_to_exitcode(status)
    return dict(binary=str(binary), payload_bytes=size, calls=calls, seconds=elapsed,
                cpu_seconds=end.user + end.system - cpu.user - cpu.system,
                peak_MiB=usage.ru_maxrss / ((1 << 20) if sys.platform == 'darwin' else 1024),
                probes=len(samples), p99_ms=nearest_rank(samples, 99),
                max_ms=samples[-1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', nargs='+', type=Path)
    sizes = parser.add_mutually_exclusive_group()
    sizes.add_argument('--mib', type=int, choices=range(1, 48))
    sizes.add_argument('--kib', type=int)
    parser.add_argument('--calls', type=int, default=5)
    args = parser.parse_args()
    if args.calls < 1:
        parser.error('--calls must be positive')
    size = (args.mib or 40) << 20
    if args.kib is not None:
        if not 1 <= args.kib < 48 * 1024:
            parser.error('--kib must be positive and fit in a link frame')
        size = args.kib << 10

    def timed_out(*_):
        raise TimeoutError('link transfer screen exceeded its deadline')

    signal.signal(signal.SIGALRM, timed_out)
    if len(args.binary) > 1:
        # Each peer starts fresh so its previous run's heap cannot inflate
        # the next relay's peak RSS at fork.
        for binary in args.binary:
            subprocess.run([sys.executable, '-m', 'bench.link_transfer', '--kib', str(size >> 10),
                            '--calls', str(args.calls), binary], check=True)
        return
    signal.alarm(60 + 30 * args.calls)
    print(json.dumps(run(args.binary[0].resolve(), size, args.calls)), flush=True)
    signal.alarm(0)


if __name__ == '__main__':
    main()
