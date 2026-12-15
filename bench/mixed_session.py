"""Real Sonny PTYs sharing a synthetic fleet. See docs/BENCHMARKS.md."""
import argparse
import json
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path

from .ends import need
from .events import percentiles
from .lead_switch import enrich, newest
from .lookout_scale import cpu_seconds, rss_mib
from .project_workspace import project_workspace
from .socket_client import Connection
from .targets import file_hash
from .ui_loads import (DOWN, ENTER, LEFT, UP, Fleet, both, composer_reads, has,
                       lacks, picked, sky_counted, title)


def summary(values):
    return dict(percentiles(values), count=len(values), max=max(values))


def audit(turns, events):
    """One accepted and one finish per submitted turn, including across the gap."""
    kinds = ('accepted', 'turn_finished')
    expected = Counter((turn, kind) for turn in turns for kind in kinds)
    seen = Counter((e['turn'], e['event']) for e in events if e['event'] in kinds)
    return dict(expected=expected.total(), missing=(expected - seen).total(),
                extra=(seen - expected).total(), duplicates=sum(n - 1 for n in seen.values()))


def follow(stack, fleet, bot, after):
    connection = Connection(fleet.sock)
    stack.callback(connection.close)
    need(connection.request('follow', bot=bot, after=after), 'follow')
    connection.receive(lambda e: e.get('event') == 'follow_live')
    return connection


def traffic(fleet, bots, ready, reconnect, resumed, stop):
    """One batch of held requests, then staggered delayed replies, resubmitting
    on wait results. Only this worker uses the control socket during measurement."""
    control = fleet.control
    watched = bots[0]
    pending, turns, failed = {}, [], []
    completed = 0

    def submit(bot, prompt):
        turn = need(control.request('submit', bot=bot, request_id=f'mix-{bot}-{completed + len(failed)}',
                                    prompt=prompt), 'submit')['message']
        pending[f'{bot}/{turn}'] = bot
        if bot == watched:
            turns.append(turn)

    with ExitStack() as stack:
        stream = follow(stack, fleet, watched, 0)
        baseline = stream.durable[-1]['cursor']
        fleet.server.arrivals = []
        for bot in bots:
            submit(bot, f'hold:{bot}')
        deadline = time.monotonic() + 30
        while not {f'hold:{b}' for b in bots} <= {p for _, _, p in list(fleet.server.arrivals)}:
            if time.monotonic() > deadline or stop.wait(.01):
                raise RuntimeError('initial fleet did not reach the provider')
        ready.set()
        fleet.server.release.set()
        before = []
        draining = None
        while pending:
            if stop.is_set() and draining is None:
                draining = time.monotonic() + 10
            if draining and time.monotonic() >= draining:
                break
            results = need(control.request('wait', handles=list(pending), timeout_ms=50), 'wait')['results']
            for handle, result in results.items():
                if result.get('pending'):
                    continue
                bot = pending.pop(handle)
                if result['status'] == 'completed':
                    completed += 1
                else:
                    failed.append(handle)
                if stop.is_set():
                    continue
                prompt = f'delay:{200 + 10 * (completed % 17)}'
                if bot == watched and reconnect.is_set() and not before:
                    stream.close()
                    before = stream.durable
                    # The submission is acknowledged while disconnected.
                    submit(bot, prompt)
                    stream = follow(stack, fleet, watched, before[-1]['cursor'])
                    resumed.set()
                else:
                    submit(bot, prompt)
        replay = []
        after = baseline
        while True:
            page = need(control.request('events', bot=watched, after=after, limit=256), 'events')
            if not page['events']:
                break
            replay.extend(page['events'])
            after = page['next_cursor']
        deadline = time.monotonic() + 5
        while (not stream.durable or stream.durable[-1]['cursor'] < after) and time.monotonic() < deadline:
            time.sleep(.01)
        stream.close()
        seen = [e for e in before + stream.durable if e['cursor'] > baseline]
        return dict(completed=completed, failed=failed, unfinished=list(pending),
                    follower=dict(bot=watched, reconnected=bool(before), replay_match=seen == replay,
                                  **audit(turns, seen)))


def switch_lead(window, target):
    projects = both(has('every project'), picked(window, title(1 - target)))
    opened = window.press(LEFT, projects=projects).wait(15)
    moved = window.press(DOWN if target else UP, selected=picked(window, title(target))).wait(15)
    paint = both(lacks('every project'), has(newest(f'p{target}.lead')))
    entered = window.press(ENTER, reply=paint, empty=composer_reads('')).wait(15)
    return opened['projects'], moved['selected'], entered['reply']


def measure(fleet, busy, switches, rich):
    # Keep task completions from scrolling either lead's reply off the screen.
    bots = [f'p{n}.t{t}' for t in range(fleet.per - 1) if t % 3
            for n in range(2, fleet.projects)][:busy]
    enrich(fleet, ['p0.lead', 'p1.lead'], rich, 3)
    keys, samples = [], []
    projects, selected, leads = [], [], []
    with ExitStack() as stack:
        window = fleet.window()
        stack.callback(window.close)
        window.expect(lead=has(newest('p0.lead')), empty=composer_reads('')).wait(30)
        other = fleet.window('p2.lead', 2)
        stack.callback(other.close)
        other.expect(empty=composer_reads('')).wait(30)
        other.press(b'/sky\r', sky=both(sky_counted, lacks('Catching up'))).wait(30)
        pids = dict(daemon=fleet.daemon.pid, sonny=window.pid, sky=other.pid)
        ready, reconnect, resumed, stop = (threading.Event() for _ in range(4))
        pool = stack.enter_context(ThreadPoolExecutor(max_workers=1))
        worker = pool.submit(traffic, fleet, bots, ready, reconnect, resumed, stop)
        stack.callback(stop.set)
        while not ready.wait(.05):
            if worker.done():
                worker.result()
        cpu = {k: cpu_seconds(pid) for k, pid in pids.items()}
        start = time.monotonic()
        for i in range(switches):
            if worker.done():
                worker.result()
                raise RuntimeError('background traffic stopped')
            if i == switches // 2:
                reconnect.set()
                if not resumed.wait(10):
                    if worker.done():
                        worker.result()
                    raise RuntimeError('follower did not reconnect')
            opened, moved, reply = switch_lead(window, 1 - i % 2)
            projects.append(opened)
            selected.append(moved)
            leads.append(reply)
            for prefix in ('a', 'ab', 'abc'):
                keys.append(window.press(prefix[-1].encode(), typed=composer_reads(prefix)).wait(15)['typed'])
            window.press(b'\x15', empty=composer_reads('')).wait(15)
            other.check('during load')
            samples.append({k: rss_mib(pid) for k, pid in pids.items()})
        stop.set()
        elapsed = time.monotonic() - start
        processes = {k: dict(cpu_s=round(cpu_seconds(pid) - cpu[k], 3),
                             sampled_max_rss_mib=round(max(s[k] for s in samples), 2))
                     for k, pid in pids.items()}
        return dict(seconds=round(elapsed, 3), processes=processes, key_ms=summary(keys),
                    projects_ms=summary(projects), selected_ms=summary(selected),
                    switch_ms=summary(leads), turns=worker.result())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--build', type=Path, required=True)
    parser.add_argument('--smoke', action='store_true')
    parser.add_argument('--size', type=int, choices=(5000, 10000), default=5000)
    args = parser.parse_args()
    build = args.build.resolve()
    size, busy, switches, rich = (50, 8, 6, 4) if args.smoke else (args.size, 64, 100, 24)
    hashes = {name: file_hash(build / name) for name in ('agent', 'sonny')}
    with project_workspace(None, None) as work:
        fleet = Fleet(build / 'agent', size, work / 'seeds', work / 'run')
        try:
            fleet.sonny = build / 'sonny'
            report = measure(fleet, busy, switches, rich)
        finally:
            fleet.close()
    print(json.dumps(dict(stored=size, initial_busy=busy, rich_turns=rich, sha256=hashes, **report), indent=2))
    turns = report['turns']
    follower = turns['follower']
    if (turns['failed'] or turns['unfinished'] or not follower['reconnected']
            or not follower['replay_match'] or follower['missing'] or follower['extra']):
        raise SystemExit(1)


if __name__ == '__main__':
    main()
