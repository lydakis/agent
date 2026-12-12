"""Compare a pull request's daemon with its base's, as the Perf workflow runs them.

Reads `NAME-SIDE-ROUND/result.json` under one folder, where NAME is a bench
(admission, completion, footprint, lifecycle, sonny), SIDE is `base` or `head`,
and ROUND counts alternating runs. Store work per turn is counted, not
timed, so it is the same on every run: more of it on the head fails. CPU,
latency and memory move with the runner, so they only warn, and only when
the head's best run is worse than the base's worst and its median rises
by more than 15% or goes from zero to positive. Prints a Markdown table; with
GITHUB_STEP_SUMMARY set, also writes it there.

Each round must have the same number of measured runs on both sides
after warmups are excluded.

Usage: python -m bench.perf_gate DIR
"""
import json
import os
import statistics
import sys
from pathlib import Path

# A median this far past the base's is worth a look.
WARN = 0.15
# Store work whose count depends on timing: how jobs fell into group
# commits, how often the scheduler looked for ready turns, and how often
# the log was checkpointed, by the checkpointer or the writer itself,
# which waits on what readers still hold.
TIMED = {'commit', 'next_ready', 'checkpoint', 'writer_checkpoint'}


def measured(path):
    return [run for run in json.loads(path.read_text())['runs'] if not run.get('warmup')]


def rounds(root, name, side):
    prefix = f'{name}-{side}-'
    return {path.parent.name.removeprefix(prefix): measured(path)
            for path in sorted(root.glob(f'{prefix}*/result.json'))}


def counts(name, run):
    """What a run did in the store, by kind; the same on every run."""
    if name == 'admission':
        return {f'{phase} {kind}': value
                for phase in ('lone_submit', 'burst_create', 'burst_submit')
                for kind, value in [('jobs', run[phase]['groups']['jobs']),
                                    *((op, n) for op, n in run[phase]['operations'].items() if op not in TIMED)]}
    if name == 'completion':
        return {op: value['count'] for op, value in run['operations'].items() if op not in TIMED}
    if name == 'footprint':
        return {op: value['count'] for op, value in run['operations'].items() if op not in TIMED}
    return {}


def peak_counts(name, measured_runs):
    peak = {}
    for run in measured_runs:
        for kind, count in counts(name, run).items():
            peak[kind] = max(peak.get(kind, 0), count)
    return peak


def untold(base, head):
    """Turns no note told by the end of the settle: a lost note is not
    timing noise, so the head telling fewer than every one fails where the
    base told them all."""
    failed = []
    shapes = sorted({shape for run in head for shape in run.get('lookout', {})})
    for shape in shapes:
        was = [run['lookout'].get(shape, {}).get('untold') for run in base]
        now = [run['lookout'][shape].get('untold') for run in head if shape in run['lookout']]
        if None in was or None in now:
            continue
        if max(now) > 0 and max(was) == 0:
            failed.append(f'sonny: lookout at {shape} left {max(now)} ended turns untold, where the base told every one')
    return failed


# What each bench's runs say that moves with the runner: (label, value).
TIMINGS = {
    'admission': [('lone submit CPU, ms', lambda r: r['lone_submit']['cpu_ms']),
                  ('burst submit p99, ms', lambda r: r['burst_submit']['reply_ms']['p99'])],
    # Its CPU is read in 10 ms ticks, too coarse for one burst.
    'completion': [('release to terminal p99, ms', lambda r: r['release_to_terminal_ms']['p99'])],
    'footprint': [('idle RSS, MiB', lambda r: r['idle_rss_mib']),
                  ('per idle bot, KiB', lambda r: r['per_idle_bot_kib']),
                  ('RSS after a turn each, MiB', lambda r: r['turns_rss_mib']),
                  ('CPU per turn, ms', lambda r: r['cpu_ms_per_turn']),
                  # Group commits fold turns together by timing, so this moves
                  # with the runner too.
                  ('written to disk per turn, KiB', lambda r: r['written_kib_per_turn'])],
    # bench.sonny_screen: Sonny's own paths that grow with the fleet.
    # Lookout shapes are subscribing leads x tasks each.
    'sonny': [*((f'lookout CPU per 1k deltas at {n}, ms', lambda r, n=n: r['lookout'][n]['cpu_ms_per_1k_deltas'])
                for n in ('10x1', '10x10', '10x100', '100x10')),
              ('lookout seated at 100x10, s', lambda r: r['lookout']['100x10']['start']['seated_s']),
              *((f'lookout note p95 at {n}, ms', lambda r, n=n: r['lookout'][n]['note_delay_ms_p95'])
                for n in ('10x100', '100x10')),
              ('quiet window CPU, ms/s', lambda r: r['window']['cpu_ms_per_s']),
              ('quiet window reads, KiB/s', lambda r: r['window']['read_kib_per_s']),
              ('quiet window requests, /s', lambda r: r['window']['requests_per_s']),
              ('quiet window RSS, MiB', lambda r: r['window']['peak_rss_mib']),
              # Per line the daemon sent, as its hour differs with its speed.
              ('sky replay CPU per 1k lines, ms', lambda r: r['sky']['cpu_ms_per_1k_lines']),
              ('sky replay RSS, MiB', lambda r: r['sky']['peak_rss_mib'])],
    'lifecycle': [('CPU, s', lambda r: r['target_observed_cpu_seconds']),
                  ('p95 turn, ms', lambda r: r['turn_ms']['p95']),
                  ('peak RSS, MiB', lambda r: r['daemon_peak_rss_bytes'] / 2**20)],
}


def compare(root, benches=TIMINGS):
    """The table's rows, the count rises that fail, and the timing warnings."""
    rows, failed, warned = [], [], []
    for name in benches:
        base_rounds, head_rounds = (rounds(root, name, side) for side in ('base', 'head'))
        base = [run for batch in base_rounds.values() for run in batch]
        head = [run for batch in head_rounds.values() for run in batch]
        problem_count = len(failed)
        for side, measured_runs in [('base', base), ('head', head)]:
            if not measured_runs:
                failed.append(f'{name}: no measured {side} runs')
            elif name == 'lifecycle':
                failures = sum(r.get('status') != 'ok' for r in measured_runs)
                if failures:
                    failed.append(f'{name}: {failures} of {len(measured_runs)} {side} runs unsuccessful')
        if base and head:
            for index in sorted(base_rounds.keys() | head_rounds.keys()):
                base_count = len(base_rounds.get(index, ()))
                head_count = len(head_rounds.get(index, ()))
                for side, count in [('base', base_count), ('head', head_count)]:
                    if not count:
                        failed.append(f'{name}: no measured {side} runs in round {index}')
                if base_count and head_count and base_count != head_count:
                    failed.append(f'{name}: unequal measured runs in round {index} '
                                  f'(base {base_count}, head {head_count})')
        if len(failed) > problem_count:
            continue
        if name == 'sonny':
            failed += untold(base, head)
        before, after = peak_counts(name, base), peak_counts(name, head)
        for kind in sorted(set(before) | set(after)):
            was, now = before.get(kind, 0), after.get(kind, 0)
            if now > was:
                failed.append(f'{name}: {kind} rose from {was} to {now}')
            if now != was:
                rows.append((name, f'{kind} (count)', was, now, ''))
        for label, value in TIMINGS[name]:
            try:
                was_all, now_all = [value(r) for r in base], [value(r) for r in head]
            except (KeyError, TypeError):
                # A measure one side's runs lack, as a bench run smaller.
                continue
            if None in was_all + now_all:
                # No note told on a side has no delay: say so, never read it as fast.
                rows.append((name, label, 'none' if None in was_all else statistics.median(was_all),
                             'none' if None in now_all else statistics.median(now_all), ''))
                continue
            was, now = statistics.median(was_all), statistics.median(now_all)
            if was == 0 and now > 0:
                change_text = warning = 'new'
            else:
                change = (now - was) / was if was else 0.0
                change_text = f'{change:+.1%}'
                warning = f'{change:+.0%}' if change > WARN else None
            if warning and min(now_all) > max(was_all):
                warned.append(f'{name}: {label} {was:.3g} -> {now:.3g} ({warning})')
            rows.append((name, label, round(was, 3), round(now, 3), change_text))
    return rows, failed, warned


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__.strip().splitlines()[-1])
    rows, failed, warned = compare(Path(sys.argv[1]))
    table = ['| Bench | Measure | Base | Head | Change |', '| --- | --- | ---: | ---: | ---: |']
    table += [f'| {b} | {m} | {was} | {now} | {change} |' for b, m, was, now, change in rows]
    text = '\n'.join(['## Daemon and Sonny screen, base against head', '', *table, ''])
    if failed:
        text += '\nPerformance screen failures:\n'
        text += ''.join(f'- {line}\n' for line in failed)
    print(text)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as summary:
            summary.write(text + '\n')
    for line in warned:
        print(f'::warning title=Daemon screen::{line}')
    for line in failed:
        print(f'::error title=Daemon screen::{line}')
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    main()
