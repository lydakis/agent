"""The 10,000-bot shape: many bots exist, a bounded set is active, most wait.

Runs through the daemon's stdio protocol, never CLI processes. Phases, each
with daemon RSS, threads, and open files sampled from outside:

1. create N bots;
2. submit every bot once with --max-active bounding the live set; submissions
   the daemon refuses at capacity are retried as turns finish, so the screen
   records acceptance, refusals, throughput at the bound, and latency;
3. park: P bots wait on one anchor turn the synthetic model holds open, then
   the anchor is released and the parked turns drain through the bound;
4. restart: submit a bounded wave held open by the synthetic provider, kill
   the daemon, confirm its exit, and time recovery on the same store: until
   it is ready, and until every turn the kill cut off has completed.

Synthetic by default (no spend). With --model PROVIDER/MODEL it runs phase 2
against a real provider with the key from the environment; the shell-tool
prompt from the fleet check is used there.

    .local/venv/bin/python -m bench.fleet_screen --bots 10000 --max-active 1024 \
        --out .local/bench/fleet-screen-10k
"""
import argparse
import json
import math
import os
import queue
import signal
import sys
import time
from collections import deque
from datetime import datetime, timezone
from pathlib import Path

import psutil

from .events import percentiles
from .runtime_client import Client
from .synthetic_model import start
from .targets import clean_env, file_hash

LIVE_PROMPT = 'Run wc -l notes.txt with the shell tool and report just the number.'
ENDPOINTS = {'openai': ('responses', 'https://api.openai.com/v1', 'OPENAI_API_KEY'),
             'anthropic': ('anthropic', 'https://api.anthropic.com/v1', 'ANTHROPIC_API_KEY')}


class Screen:
    def __init__(self, binary, out, bots, max_active, model, parked, delay_ms, restart=True, burst_timeout=None):
        if burst_timeout is not None and not (0 < burst_timeout < math.inf):
            raise ValueError('--burst-timeout must be a positive finite number of seconds')
        if max_active < 0 or delay_ms < 0 or parked < 0:
            raise ValueError('--max-active, --delay-ms and --parked must be nonnegative')
        if not model and parked >= bots:
            raise ValueError('--parked must be below --bots')
        if not model and parked > 0 and max_active == 1:
            raise ValueError('parking requires --max-active of at least 2 (or 0 for unbounded)')
        self.binary, self.out, self.bots, self.max_active, self.parked = binary, out, bots, max_active, parked
        self.delay_ms, self.with_restart = delay_ms, restart
        self.burst_timeout = burst_timeout
        self.store = out / 'state.sqlite'
        self.workspace = out / 'workspace'
        self.workspace.mkdir(parents=True)
        (self.workspace / 'notes.txt').write_text('alpha\nbeta\ngamma\n')
        self.model = model
        self.env = os.environ.copy() if model else clean_env()
        if model:
            provider, name = model.split('/', 1)
            self.family, self.url, key_env = ENDPOINTS[provider]
            self.provider, self.name = provider, name
            if key_env not in os.environ:
                raise SystemExit(f'{key_env} is not set')
            self.key_env, self.server = key_env, None
        else:
            if 'AGENT_HEAP_PROFILE' in os.environ:
                self.env['AGENT_HEAP_PROFILE'] = os.environ['AGENT_HEAP_PROFILE']
            self.server, self.url = start()
            self.provider, self.family, self.name, self.key_env = 'openai', 'responses', 'synthetic-model', None
        self.client = None
        self.phases = {}
        self.finished, self.waiting = {}, set()

    def daemon(self):
        extra = ['--max-active', str(self.max_active)]
        self.client = Client(self.binary, self.store, self.url, 'shell,read,write,edit,wait', model=self.name,
                             key_env=self.key_env, env=self.env, provider=self.provider, family=self.family, extra=extra,
                             settings={'context_items': 8})
        self.process = psutil.Process(self.client.process.pid)
        return self.client

    def sample(self, label):
        def size(path):
            # SQLite removes a journal it is done with, maybe between the
            # listing and this read.
            try:
                return path.stat().st_size
            except FileNotFoundError:
                return 0
        try:
            info = self.process.memory_info()
            return dict(label=label, rss_mib=round(info.rss / 2**20, 2), threads=self.process.num_threads(),
                        fds=self.process.num_fds(),
                        store_mib=round(sum(size(p) for p in self.out.glob('state.sqlite*')) / 2**20, 2))
        except psutil.Error:
            return dict(label=label)

    def absorb(self, message):
        if message is None:
            raise RuntimeError('daemon exited')
        if message.get('event') == 'turn_finished':
            self.finished[message['turn']] = message
        elif message.get('event') == 'turn_waiting':
            self.waiting.add(message['turn'])

    def pump(self, timeout):
        """Absorb every queued daemon message, blocking up to `timeout` for one."""
        for message in self.client.saved:
            self.absorb(message)
        self.client.saved.clear()
        try:
            self.absorb(self.client.queue.get(timeout=timeout))
        except queue.Empty:
            return
        # Only this thread consumes the queue. Drain a snapshot so a busy
        # stream cannot postpone the next deadline check.
        for _ in range(self.client.queue.qsize()):
            self.absorb(self.client.queue.get_nowait())

    def create_all(self):
        started = time.monotonic()
        for index in range(self.bots):
            response = self.client.request('create', bot=f'b{index}', workspace=str(self.workspace), effort='low')
            if 'error' in response:
                raise RuntimeError(f"create failed: {response['error']}")
        seconds = time.monotonic() - started
        self.phases['create'] = dict(bots=self.bots, seconds=round(seconds, 2),
                                     per_second=round(self.bots / seconds), sample=self.sample('after create'))

    def run_all(self, label, prompt, timeout=None):
        """Submit every bot once, retrying refusals until the burst deadline."""
        pending = deque(range(self.bots))
        peak = 0
        in_flight, done, completed, refused, latency, samples = {}, 0, 0, {}, [], []
        started = time.monotonic()
        deadline = started + timeout if timeout is not None else math.inf
        next_sample = started
        submission_limit = self.max_active or self.bots

        while pending or in_flight:
            while pending and len(in_flight) < submission_limit:
                submitted_at = time.monotonic()
                if submitted_at >= deadline:
                    break
                index = pending.popleft()
                bot = f'b{index}'
                response = self.client.request('submit', bot=bot, request_id=label, prompt=prompt)
                if 'error' in response:
                    if response['error'] != 'active_agent_limit':
                        raise RuntimeError(f"submission failed: {response['error']}")
                    refused[response['error']] = refused.get(response['error'], 0) + 1
                    pending.append(index)
                    break  # the bound is full; wait for a finish before trying again
                in_flight[response['result']['message']] = (bot, submitted_at)

            peak = max(peak, len(in_flight))
            # Drain queued replies once more at the cutoff without blocking.
            remaining = deadline - time.monotonic()
            self.pump(max(0, min(.05, remaining)))
            for turn in self.finished.keys() & in_flight.keys():
                event = self.finished.pop(turn)
                if event['_received_at'] >= deadline:
                    continue
                _, sent = in_flight.pop(turn)
                latency.append((event['_received_at'] - sent) * 1000)
                done += 1
                data = event['data']
                if data['status'] == 'completed':
                    completed += 1
                else:
                    code = 'finished:' + (data.get('error') or data['status'])
                    refused[code] = refused.get(code, 0) + 1
            now = min(time.monotonic(), deadline)
            if now >= next_sample:
                samples.append(dict(t_s=round(now - started, 1), in_flight=len(in_flight), done=done,
                                    **self.sample('run')))
                next_sample = now + 2
            if remaining <= 0:
                break
        seconds = min(time.monotonic(), deadline) - started
        times = percentiles(latency)
        result = {
            'seconds': round(seconds, 2), 'finished': done, 'completed': completed, 'failed': done - completed,
            'turns_per_second': round(completed / seconds, 1) if seconds else None,
            'finished_per_second': round(done / seconds, 1) if seconds else None,
            'refusals': refused, 'peak_in_flight': peak, 'samples': samples,
            'p50_ms': round(times['p50']) if latency else None,
            'p95_ms': round(times['p95']) if latency else None,
            'max_ms': round(max(latency)) if latency else None,
        }
        if timeout is not None:
            result.update(timeout_s=timeout, timed_out=bool(pending or in_flight),
                          unfinished={bot: message for message, (bot, _) in in_flight.items()},
                          unsubmitted=[f'b{i}' for i in pending])
        return result

    def park(self):
        response = self.client.request('submit', bot='b0', request_id='anchor', prompt='hold:')
        if 'error' in response:
            raise RuntimeError(f"anchor submission failed: {response['error']}")
        anchor = response['result']['message']
        started = time.monotonic()
        turns, refused = set(), {}
        pending = deque(range(1, self.parked + 1))
        # A parked turn needs an active slot for the model call that parks
        # it, so refusals at the bound are retried as earlier ones park.
        deadline = started + 300
        while pending:
            if time.monotonic() >= deadline:
                raise TimeoutError(f'{len(pending)} parking submissions still waiting for capacity')
            response = self.client.request('submit', bot=f'b{pending[0]}', request_id='park', prompt=f'wait:b0/{anchor}')
            if 'error' in response:
                if response['error'] != 'active_agent_limit':
                    raise RuntimeError(f"submission failed: {response['error']}")
                refused[response['error']] = refused.get(response['error'], 0) + 1
                self.pump(.02)
                continue
            pending.popleft()
            turns.add(response['result']['message'])
        deadline = time.monotonic() + 300
        while not turns <= self.waiting and time.monotonic() < deadline:
            self.pump(.1)
        parked = len(turns & self.waiting)
        parked_sample = self.sample('parked')
        park_seconds = time.monotonic() - started
        self.server.release.set()
        released = time.monotonic()
        wanted = turns | {anchor}
        while not wanted <= self.finished.keys() and time.monotonic() - released < 600:
            self.pump(.1)
        finished = len(wanted & self.finished.keys())
        for turn in wanted:
            self.finished.pop(turn, None)
        drain_seconds = time.monotonic() - released
        self.phases['park'] = dict(parked=parked, refused=refused, park_seconds=round(park_seconds, 2),
                                   parked_sample=parked_sample, drain_seconds=round(drain_seconds, 2),
                                   finished=finished, after=self.sample('after drain'))

    def restart(self):
        # Hold every submitted turn until after the old process exits. This
        # guarantees live recovery work even with one bot or instant replies.
        active = min(self.max_active or self.bots, self.bots)
        self.server.release.clear()
        try:
            for index in range(active):
                response = self.client.request('submit', bot=f'b{index}', request_id='restart', prompt='hold:')
                if 'error' in response:
                    raise RuntimeError(f"restart submission failed: {response['error']}")
            before_kill = self.sample('before kill')
            self.client.process.send_signal(signal.SIGKILL)
            self.client.close(kill=True)  # waits for exit and releases the store
        finally:
            self.server.release.set()
        started = time.monotonic()
        client = self.daemon()
        ready_seconds = time.monotonic() - started
        after_ready = self.sample('after restart')
        # Every turn held open at the kill should continue to completion.
        unsettled, deadline = set(range(active)), time.monotonic() + 600
        while unsettled:
            for index in sorted(unsettled):
                if client.request('inspect', bot=f'b{index}')['result']['status'] not in ('running', 'paced'):
                    unsettled.discard(index)
            if unsettled:
                if time.monotonic() > deadline:
                    raise RuntimeError(f'{len(unsettled)} turns the kill cut off never settled')
                time.sleep(.05)
        settled_seconds = time.monotonic() - started
        statuses = {}
        for index in range(self.bots):
            state = client.request('inspect', bot=f'b{index}')['result']
            statuses[state['status']] = statuses.get(state['status'], 0) + 1
        cut_off = {}
        for index in range(active):
            status = client.request('turns', bot=f'b{index}', newest=True, limit=1)['result']['turns'][0]['status']
            cut_off[status] = cut_off.get(status, 0) + 1
        if cut_off != {'completed': active}:
            raise RuntimeError(f'restart left the turns it cut off {cut_off}')
        self.phases['restart'] = dict(in_flight_at_kill=active,
                                      before_kill=before_kill, ready_seconds=round(ready_seconds, 3),
                                      settled_seconds=round(settled_seconds, 3), cut_off=cut_off,
                                      bot_statuses=statuses, sample=after_ready,
                                      settled_sample=self.sample('settled'))

    def run(self):
        try:
            return self.measure()
        finally:
            if self.server:
                self.server.release.set()
                self.server.shutdown()
                self.server.server_close()
            if self.client:
                self.client.close(kill=True)

    def measure(self):
        self.daemon()
        self.phases['start'] = self.sample('ready')
        self.create_all()
        print('created', self.phases['create'], file=sys.stderr)
        prompt = LIVE_PROMPT if self.model else f'delay:{self.delay_ms}'
        burst = self.run_all('burst', prompt, timeout=self.burst_timeout)
        self.phases['burst'] = burst
        print('burst', phase_summary(burst), file=sys.stderr)
        if not self.model and not burst.get('timed_out'):
            if self.parked:
                self.park()
                print('park', self.phases['park'], file=sys.stderr)
            if self.with_restart:
                self.restart()
                print('restart', self.phases['restart'], file=sys.stderr)
        result = dict(schema='fleet_screen_v5', created_at=datetime.now(timezone.utc).isoformat(),
                      binary_sha256=file_hash(self.binary), bots=self.bots, max_active=self.max_active,
                      model=self.model or 'synthetic', parked=self.parked if 'park' in self.phases else 0,
                      delay_ms=self.delay_ms if not self.model else None,
                      provider_requests=self.server.requests if self.server else None, phases=self.phases,
                      host=dict(system=os.uname().sysname, machine=os.uname().machine))
        self.client.request('shutdown')
        self.client.close()
        self.client = None
        return result


def phase_summary(phase):
    summary = {k: v for k, v in phase.items() if k != 'samples'}
    for key in ('unfinished', 'unsubmitted'):
        if key in summary:
            summary[f'{key}_count'] = len(summary.pop(key))
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--out', required=True, type=Path)
    parser.add_argument('--binary', type=Path, default=Path('.local/target/release/agent'))
    parser.add_argument('--bots', type=int, default=10000)
    parser.add_argument('--max-active', type=int, default=1024)
    parser.add_argument('--parked', type=int, default=5000, help='bots parked on one anchor (synthetic only)')
    parser.add_argument('--model', default=None, help='PROVIDER/MODEL for a paid burst; synthetic when omitted')
    parser.add_argument('--burst-timeout', type=float, metavar='SECONDS',
                        help='stop the burst after this many seconds and report unfinished work (default: unlimited)')
    parser.add_argument('--delay-ms', type=int, default=500, help='synthetic reply delay so turns overlap at the bound')
    parser.add_argument('--no-restart', action='store_true', help='skip the kill-and-recover phase (a heap profile is written only at a clean exit)')
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    out = args.out.resolve()
    if Path.cwd() != root or not out.is_relative_to(root / '.local') or out.exists():
        parser.error('run from the repository root with a new output directory under .local')
    if not 1 <= args.bots <= 100000:
        parser.error('--bots must be 1 to 100000')
    try:
        screen = Screen(args.binary.resolve(), out, args.bots, args.max_active, args.model, args.parked, args.delay_ms,
                        restart=not args.no_restart, burst_timeout=args.burst_timeout)
    except ValueError as error:
        parser.error(str(error))
    result = screen.run()
    (out / 'result.json').write_text(json.dumps(result, indent=2))
    summary = {k: v for k, v in result.items() if k != 'phases'}
    summary['phases'] = {name: phase_summary(phase) for name, phase in result['phases'].items()}
    print(json.dumps(summary))
    return 1 if result['phases']['burst'].get('timed_out') else 0


if __name__ == '__main__':
    sys.exit(main())
