"""Screen the Sonny link relay under bulk traffic on a local machine.

python -m bench.link_transfer BEFORE AFTER AFTER BEFORE

Each fresh release binary relays a synthetic browser upload and save through
its real local socket and SSH stdio framing. A separate process asks for a
fresh socket challenge every millisecond. The peer and files are synthetic.
"""
import argparse
import json
import math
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

from bench.targets import clean_env


def probes(path, stop, pipe):
    samples = []
    with pipe:
        while not stop.is_set():
            with socket.socket(socket.AF_UNIX) as conn:
                conn.settimeout(10)
                start = time.perf_counter()
                conn.connect(path)
                with conn.makefile('rb') as reader:
                    assert 'challenge' in json.loads(reader.readline())
                samples.append(1000 * (time.perf_counter() - start))
            if len(samples) == 1:
                pipe.send('ready')
            stop.wait(.001)
        pipe.send(sorted(samples))


def run(binary, mib, calls):
    data = b'Y' * (mib << 20)
    call = b'{"call":{"payload":{"uploads":[{"data":"' + data + b'"}]},"tool":"browser"}}'
    done = b'{"output":{"files":[{"data":"' + data + b'"}]}}'
    with tempfile.TemporaryDirectory(prefix='sonny-link-') as home:
        link = Path(home) / '.agent/links'
        path = str(link / 'm.sock')
        with subprocess.Popen([binary, 'link', 'serve', 'm'], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, env={**clean_env(), 'HOME': home}) as server:
            def transfer(n):
                which = str(n).encode()
                with socket.socket(socket.AF_UNIX) as conn:
                    conn.settimeout(30)
                    conn.connect(path)
                    with conn.makefile('rb') as reader:
                        proof = json.loads(reader.readline())['challenge']
                        (link / '.proof' / proof).touch(exist_ok=False)
                        conn.sendall(json.dumps({'proof': proof}).encode() + b'\n')
                        conn.sendall(call + b'\n')
                        assert json.loads(reader.readline()) == {'queued': True}
                        assert json.loads(reader.readline()) == {'sent': True}
                        assert server.stdout.readline() == call[:-1] + b',"id":' + which + b'}\n'
                        server.stdin.write(b'{"id":' + which + b',"done":' + done + b'}\n')
                        server.stdin.flush()
                        assert reader.readline() == b'{"done":' + done + b'}\n'

            ctx = multiprocessing.get_context('spawn')
            stop = ctx.Event()
            results, child = ctx.Pipe(duplex=False)
            probe = ctx.Process(target=probes, args=(path, stop, child))
            try:
                assert 'hello' in json.loads(server.stdout.readline())
                server.stdin.write(b'{"hello":{"protocol":1,"lends":{"calls":16}}}\n')
                server.stdin.flush()
                while not (link / 'm.json').exists():
                    time.sleep(.001)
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
            finally:
                stop.set()
                if probe.pid:
                    probe.join(3)
                    if probe.is_alive():
                        probe.kill()
                        probe.join()
                child.close()
                results.close()
                server.terminate()
                _, status, usage = os.wait4(server.pid, 0)
                server.returncode = os.waitstatus_to_exitcode(status)
    return dict(binary=str(binary), payload_MiB=mib, calls=calls, seconds=elapsed,
                cpu_seconds=end.user + end.system - cpu.user - cpu.system,
                peak_MiB=usage.ru_maxrss / ((1 << 20) if sys.platform == 'darwin' else 1024),
                probes=len(samples), p99_ms=samples[math.ceil(.99 * len(samples)) - 1],
                max_ms=samples[-1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', nargs='+', type=Path)
    parser.add_argument('--mib', type=int, default=40, choices=range(1, 48))
    parser.add_argument('--calls', type=int, default=5)
    args = parser.parse_args()
    if args.calls < 1:
        parser.error('--calls must be positive')

    def timed_out(*_):
        raise TimeoutError('link transfer screen exceeded its deadline')

    signal.signal(signal.SIGALRM, timed_out)
    for binary in args.binary:
        signal.alarm(60 + 30 * args.calls)
        print(json.dumps(run(binary.resolve(), args.mib, args.calls)), flush=True)
        signal.alarm(0)


if __name__ == '__main__':
    main()
