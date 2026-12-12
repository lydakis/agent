"""Sustained live load: N bots take turns back to back for M minutes through one daemon.

A paid check against a real provider, never part of the test suite. Each bot
resubmits as soon as its previous turn finishes, whatever the outcome, so the
provider sees a steady stream rather than one burst. The driver records
throughput, latency, and failures by error code per window, daemon RSS,
threads, and open files over time, and store growth. Context is bounded with
--context-items so requests stay the same size as histories grow. The key
comes from the caller's environment and is never printed or stored.

    .local/venv/bin/python -m bench.sustained --bots 64 --minutes 5 \
        --model openai/gpt-6-luna --out .local/bench/sustained-luna-64
"""
import argparse
import json
import math
import os
import queue
import sqlite3
import sys
import time
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path

import psutil

from .events import percentiles
from .runtime_client import Client
from .targets import file_hash

PROMPT = 'Run wc -l notes.txt with the shell tool and report just the number.'
ENDPOINTS = {'openai': ('responses', 'https://api.openai.com/v1', 'OPENAI_API_KEY'),
             'anthropic': ('anthropic', 'https://api.anthropic.com/v1', 'ANTHROPIC_API_KEY')}


def run(agent, out, bots, minutes, model, context_items, window_seconds, keep_turns=None):
    if window_seconds <= 0:
        raise ValueError('--window-seconds must be positive')
    store = out / 'state.sqlite'
    workspace = out / 'workspace'
    workspace.mkdir(parents=True)
    (workspace / 'notes.txt').write_text('alpha\nbeta\ngamma\n')
    provider, name = model.split('/', 1)
    family, url, key_env = ENDPOINTS[provider]
    if key_env not in os.environ:
        raise SystemExit(f'{key_env} is not set')
    client = Client(agent, store, url, 'shell,read,write,edit,wait', model=name, key_env=key_env,
                    env=os.environ.copy(), provider=provider, family=family,
                    settings={'context_items': context_items,
                              **({'keep_turns': keep_turns} if keep_turns else {})})
    try:
        result = measure(client, agent, out, workspace, bots, minutes, model, context_items, window_seconds, keep_turns)
    except BaseException:
        client.close(kill=True)
        raise
    client.close()
    # Read retained usage after shutdown so reporting cannot prolong paid work.
    # A turn unfinished at the cutoff might have finished during shutdown.
    unfinished = set(result['unfinished'].values())
    totals = dict(completed=0, failed={}, input_tokens=0, output_tokens=0, turns=0)
    with closing(sqlite3.connect(f'{store.resolve().as_uri()}?mode=ro', uri=True)) as db:
        for turn, status, inputs, outputs in db.execute(
                'SELECT id, status, input_tokens, output_tokens FROM turns WHERE finished_ms IS NOT NULL'):
            if turn in unfinished:
                continue
            totals['turns'] += 1
            totals['input_tokens'] += inputs
            totals['output_tokens'] += outputs
            if status == 'completed':
                totals['completed'] += 1
            else:
                totals['failed'][status] = totals['failed'].get(status, 0) + 1
    result['totals'] = totals
    return result


def measure(client, agent, out, workspace, bots, minutes, model, context_items, window_seconds, keep_turns):
    daemon = psutil.Process(client.process.pid)
    for index in range(bots):
        created = client.request('create', bot=f'b{index}', workspace=str(workspace), effort='low')
        if 'error' in created:
            raise RuntimeError(f"create failed: {created['error']}")
    started = time.monotonic()
    elapsed = minutes * 60
    deadline = started + elapsed
    in_flight, sequence = {}, {}
    samples = []
    windows = [dict(start_s=i * window_seconds, completed=0, failed={}, latency_ms=[])
               for i in range(math.ceil(elapsed / window_seconds))]

    def submit(bot):
        sent = time.monotonic()
        if sent >= deadline:
            return
        sequence[bot] = sequence.get(bot, 0) + 1
        reply = client.request('submit', bot=bot, request_id=f's{sequence[bot]}', prompt=PROMPT)
        if 'error' in reply:
            # A refused submission has no terminal event to wait for.
            raise RuntimeError(f"submit failed: {reply['error']}")
        in_flight[bot] = (sent, reply['result']['message'])

    def sample():
        try:
            samples.append(dict(t_s=round(time.monotonic() - started, 1), rss_mib=round(daemon.memory_info().rss / 2**20, 2),
                                threads=daemon.num_threads(), fds=daemon.num_fds(),
                                store_mib=round(sum(p.stat().st_size for p in out.glob('state.sqlite*')) / 2**20, 2)))
        except psutil.Error:
            pass

    def handle(message):
        if message is None:
            raise RuntimeError('daemon exited')
        if message.get('event') != 'turn_finished':
            return
        bot = message['bot']
        data = message['data']
        received = message['_received_at']
        if received >= deadline:
            return
        current = windows[int((received - started) // window_seconds)]
        sent, _ = in_flight.pop(bot)
        latency = (received - sent) * 1000
        if data['status'] == 'completed':
            current['completed'] += 1
            current['latency_ms'].append(latency)
        else:
            code = data.get('error') or data['status']
            current['failed'][code] = current['failed'].get(code, 0) + 1
        submit(bot)

    sample()
    for index in range(bots):
        submit(f'b{index}')
    next_sample = started + 10
    while in_flight:
        now = time.monotonic()
        if now >= deadline:
            break
        if now >= next_sample:
            sample()
            next_sample += 10
        elif client.saved:
            saved, client.saved = client.saved, []
            for message in saved:
                handle(message)
        else:
            try:
                handle(client.queue.get(timeout=min(next_sample, deadline) - now))
            except queue.Empty:
                pass
    sample()
    # The shutdown reply follows all events already queued by the reader.
    # Count those received before the cutoff, even if handled after it.
    client.request('shutdown')
    for message in client.saved:
        handle(message)
    unfinished = {bot: message for bot, (_, message) in in_flight.items()}
    for window in windows:
        latency = window.pop('latency_ms')
        times = percentiles(latency)
        duration = min(window_seconds, elapsed - window['start_s'])
        window.update(p50_ms=round(times['p50'] or 0), p95_ms=round(times['p95'] or 0),
                      max_ms=round(max(latency, default=0)),
                      turns_per_s=round(window['completed'] / duration, 2) if duration > 0 else None)
    failed_by_code = {}
    for window in windows:
        for code, count in window['failed'].items():
            failed_by_code[code] = failed_by_code.get(code, 0) + count
    return dict(schema='sustained_v2', created_at=datetime.now(timezone.utc).isoformat(), model=model, bots=bots,
                minutes=minutes, context_items=context_items, keep_turns=keep_turns, prompt=PROMPT,
                binary_sha256=file_hash(agent),
                elapsed_seconds=round(elapsed, 1), window_seconds=window_seconds, windows=windows,
                failed_by_code=failed_by_code, unfinished=unfinished, samples=samples,
                host=dict(system=os.uname().sysname, machine=os.uname().machine))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', required=True, type=Path)
    parser.add_argument('--binary', type=Path, default=Path('.local/target/release/agent'))
    parser.add_argument('--bots', type=int, default=64)
    parser.add_argument('--minutes', type=float, default=5)
    parser.add_argument('--model', required=True)
    parser.add_argument('--context-items', type=int, default=8)
    parser.add_argument('--window-seconds', type=int, default=30)
    parser.add_argument('--keep-turns', type=int, default=None, help="each bot's retention; none by default")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    out = args.out.resolve()
    if Path.cwd() != root or not out.is_relative_to(root / '.local') or out.exists():
        parser.error('run from the repository root with a new output directory under .local')
    if not (1 <= args.bots <= 1024) or not (0.1 <= args.minutes <= 60):
        parser.error('--bots must be 1 to 1024 and --minutes 0.1 to 60')
    if args.window_seconds <= 0:
        parser.error('--window-seconds must be positive')
    result = run(args.binary.resolve(), out, args.bots, args.minutes, args.model, args.context_items,
                 args.window_seconds, args.keep_turns)
    (out / 'result.json').write_text(json.dumps(result, indent=2))
    print(json.dumps({k: v for k, v in result.items() if k not in ('windows', 'samples')}))
    return 0 if not result['failed_by_code'] else 1


if __name__ == '__main__':
    sys.exit(main())
