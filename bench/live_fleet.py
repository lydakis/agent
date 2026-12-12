"""Bounded live fleet: N bots submitted at once through one daemon, then waited on.

This is a paid check against a real provider, never part of the test suite.
It reports achieved concurrency from turn timestamps, per-turn latency,
outcomes, tokens, and daemon RSS/thread samples. The provider key comes from
the caller's environment and is never printed or stored.

    .local/venv/bin/python -m bench.live_fleet --bots 32 --model anthropic/claude-sonnet-5 \
        --out .local/bench/fleet-sonnet-32
"""
import argparse
import json
import os
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

import psutil

from .events import percentiles
from .targets import file_hash

PROMPT = 'Run wc -l notes.txt with the shell tool and report just the number.'


def turn_times(turns):
    """Count overlap on [start, finish). Only a finished turn has a latency."""
    events, latencies = [], []
    for turn in turns:
        start, end = turn['started_ms'], turn['finished_ms']
        if start is None:
            continue
        events.append((start, 1))
        if end is not None:
            events.append((end, -1))
            latencies.append(end - start)
    current = peak = 0
    for _, delta in sorted(events):
        current += delta
        peak = max(peak, current)
    if not latencies:
        return peak, None
    times = percentiles(latencies)
    return peak, dict(p50=times['p50'], p95=times['p95'], max=max(latencies))


def run(agent, out, bots, model, max_connecting, reasoning):
    store = out / 'state.sqlite'
    workspace = out / 'workspace'
    workspace.mkdir(parents=True)
    (workspace / 'notes.txt').write_text('alpha\nbeta\ngamma\n')
    provider = model.split('/', 1)[0]
    env = os.environ.copy()
    tools = 'shell,read,write,edit,wait'
    common = ['--store', str(store), '--model', model, '--effort', reasoning,
              '--tools', tools, '--workspace', str(workspace)]
    startup = ['--provider', provider]
    if max_connecting is not None:
        startup.extend(['--max-connecting', str(max_connecting)])
    # One detached turn starts the daemon so every fleet submission races a live one.
    subprocess.run([str(agent), 'run', *common, *startup, '--new', '--bot', 'warm', '--detach',
                    'reply with the single word ready'], check=True, capture_output=True, env=env)
    done = threading.Event()
    try:
        return measure(agent, store, bots, model, max_connecting, reasoning, common, env, done)
    finally:
        done.set()
        subprocess.run([str(agent), 'shutdown', '--store', str(store)], capture_output=True, env=env)


def measure(agent, store, bots, model, max_connecting, reasoning, common, env, done):
    daemon = next(p for p in psutil.process_iter(['cmdline'])
                  if p.info['cmdline'] and 'serve' in p.info['cmdline'] and str(store) in p.info['cmdline'])
    samples = []

    def sample():
        while not done.is_set():
            try:
                samples.append((daemon.memory_info().rss, daemon.num_threads()))
            except psutil.Error:
                break
            done.wait(.2)

    threading.Thread(target=sample, daemon=True).start()
    started = time.monotonic()
    handles, failures, results = [], [], {}

    def submit(i):
        r = subprocess.run([str(agent), 'run', *common, '--new', '--bot', f'f{i}', '--detach', PROMPT],
                           capture_output=True, text=True, env=env)
        if r.returncode == 0:
            return json.loads(r.stdout)['handle'], None
        return None, r.stderr.strip()[:200]

    def waiter(chunk):  # wait accepts at most 64 handles per request
        r = subprocess.run([str(agent), 'wait', '--store', str(store), '--timeout', '10m', *chunk],
                           capture_output=True, text=True, env=env)
        return json.loads(r.stdout)['results'] if r.stdout.strip() else {
            h: {'error': 'wait_failed', 'detail': r.stderr.strip()[:120]} for h in chunk}

    # Preserve the simultaneous burst, but propagate worker exceptions to
    # the caller instead of reporting an incomplete run as successful.
    with ThreadPoolExecutor(max_workers=bots) as pool:
        for handle, error in pool.map(submit, range(bots)):
            if handle is not None:
                handles.append(handle)
            else:
                failures.append(error)
        submit_seconds = time.monotonic() - started
        chunks = (handles[i:i + 64] for i in range(0, len(handles), 64))
        for got in pool.map(waiter, chunks):
            results.update(got)
    total_seconds = time.monotonic() - started
    done.set()
    turns = []
    for i in range(bots):
        out_text = subprocess.run([str(agent), 'turns', '--store', str(store), '--bot', f'f{i}'],
                                  capture_output=True, text=True, env=env).stdout
        turns.extend(json.loads(out_text) if out_text.strip() else [])
    peak, latency = turn_times(turns)
    statuses = {}
    for t in turns:
        statuses[t['status']] = statuses.get(t['status'], 0) + 1
    errors = {h: v.get('error') or 'pending' for h, v in results.items() if v.get('error') or v.get('pending')}
    rss = [s[0] for s in samples]
    return dict(schema='live_fleet_v1', created_at=datetime.now(timezone.utc).isoformat(), model=model, bots=bots,
                max_connecting=max_connecting, reasoning=reasoning, prompt=PROMPT, binary_sha256=file_hash(agent),
                submitted=len(handles), submit_failures=failures[:5], statuses=statuses, errors=errors,
                peak_overlapping_turns=peak, submit_seconds=round(submit_seconds, 2),
                total_seconds=round(total_seconds, 2),
                turn_ms=latency,
                input_tokens=sum(t['input_tokens'] for t in turns), output_tokens=sum(t['output_tokens'] for t in turns),
                daemon_rss_mib=dict(start=round(rss[0] / 2**20, 2), peak=round(max(rss) / 2**20, 2)) if rss else None,
                daemon_threads_max=max(s[1] for s in samples) if samples else None,
                host=dict(system=os.uname().sysname, machine=os.uname().machine))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', required=True, type=Path)
    parser.add_argument('--binary', type=Path, default=Path('.local/target/release/agent'))
    parser.add_argument('--bots', type=int, default=32)
    parser.add_argument('--model', required=True)
    parser.add_argument('--max-connecting', type=int, default=None, help='daemon default (unbounded) when omitted')
    parser.add_argument('--reasoning', default='low')
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    out = args.out.resolve()
    if Path.cwd() != root or not out.is_relative_to(root / '.local') or out.exists():
        parser.error('run from the repository root with a new output directory under .local')
    if not (1 <= args.bots <= 1024):
        parser.error('--bots must be between 1 and 1024')
    result = run(args.binary.resolve(), out, args.bots, args.model, args.max_connecting, args.reasoning)
    (out / 'result.json').write_text(json.dumps(result, indent=2))
    print(json.dumps(result))
    return 0 if result['statuses'].get('completed') == args.bots and not result['errors'] else 1


if __name__ == '__main__':
    sys.exit(main())
