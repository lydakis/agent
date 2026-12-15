"""How soon the store's write-ahead log is copied back after a long read.

One daemon holds AGENTS stored bots, of which ACTIVE take turns back to back
against a synthetic model, each prompt PROMPT_KB long, so the log grows as a
busy store's does. A reader bot holds a history of about 2,000 nodes, which a
second connection reads whole, one read after another, as a reviewer does.

For STEADY seconds nothing else happens. Then a reader outside the daemon
holds one snapshot for PIN seconds, as a nightly backup does, which keeps
every frame after it in the log; then it lets go, and the run goes on for
AFTER seconds. Sampled every half second: the log's size and what the
daemon's checkpoints found (`stats`).

Reported: the first checkpoint after the release that copied frames, the
log starting over (its frames below a quarter of its peak), the peak log;
checkpoints a minute with nothing held; the writer's own tries while the
log is held and how long each took; commit and history read p50, p99 and
p999 before the hold and after the release, and the reads' p50 every ten
seconds. Reads are slower while checkpoints copy, so the two sides' reads
compare at the same phase, not over the whole time after the release.

    python -m bench.pinned_log --binary .local/target/release/agent \\
        --agents 50 --pin 120 --out result.json
"""
import argparse
import json
import sqlite3
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.held_reads import daemon  # noqa: E402
from bench.socket_client import Connection  # noqa: E402
from bench.synthetic_model import start  # noqa: E402
from bench.targets import clean_env  # noqa: E402


def finish(connection, bot, prompt):
    """Submit `prompt` to `bot` and wait for its turn to end."""
    connection.sent = getattr(connection, 'sent', 0) + 1
    message = connection.request('submit', bot=bot, prompt=prompt,
                                 request_id=f'{bot}-{connection.sent}')['result']['message']
    handle = f'{bot}/{message}'
    answer = connection.request('wait', handles=[handle], timeout_ms=60000)
    assert 'result' in answer, answer
    found = answer['result']['results'][handle]
    assert not found.get('pending') and found.get('status') == 'completed', found


def histogram_quantiles(operation, buckets_us, which=('answered',)):
    """p50/p99/p999 in ms from a stats histogram, by bucket upper bound."""
    counts = operation[which[0]]
    total = sum(counts)
    out = {}
    if not total:
        return out
    for name, q in (('p50', .5), ('p99', .99), ('p999', .999)):
        need, seen = q * total, 0
        for bound, count in zip(list(buckets_us) + [float('inf')], counts):
            seen += count
            if seen >= need:
                out[name] = bound / 1000
                break
    return out


def minus(after, before, which='answered'):
    return {**after, which: [a - b for a, b in zip(after[which], before[which])],
            'count': after['count'] - before['count']}


def run(binary, agents, active, prompt_kb, steady, pin, after, history):
    server, url = start()
    work = Path(tempfile.mkdtemp(prefix='pinned-log-'))
    store, sock = work / 'state.sqlite', work / 'd.sock'
    process, control = daemon(binary, store, url, sock, clean_env())
    stop = threading.Event()
    failures = []
    active = min(active, agents)
    try:
        for i in range(agents):
            assert 'result' in control.request('create', bot=f'b{i}', workspace=str(work)), i
        assert 'result' in control.request('create', bot='reader', workspace=str(work))
        for i in range(history // 2):
            finish(control, 'reader', f'line {i}')
        prompt = 'x' * (prompt_kb * 1024)
        reads = []

        def read():
            reader = Connection(sock, retain_durable=False)
            while not stop.is_set():
                began = time.monotonic()
                try:
                    # Pages of 400, the most one holds, newest first.
                    page, read_nodes = {'next_from': None}, 0
                    while read_nodes < history:
                        answer = reader.request('history_nodes', bot='reader', limit=400,
                                                **({'from': page['next_from']} if page['next_from'] else {}))
                        assert 'result' in answer, answer
                        page = answer['result']
                        read_nodes += len(page['nodes'])
                        if not page.get('next_from'):
                            break
                except (AssertionError, OSError) as error:
                    if not stop.is_set():
                        failures.append(f'reader: {error!r}')
                        stop.set()
                    break
                reads.append((began, (time.monotonic() - began) * 1000))
            reader.close()

        def turns(bot):
            own = Connection(sock, retain_durable=False)
            while not stop.is_set():
                try:
                    finish(own, bot, prompt)
                except (AssertionError, KeyError, OSError) as error:
                    # The daemon is stopped at the end mid-turn.
                    if not stop.is_set():
                        failures.append(f'{bot}: {error!r}')
                        stop.set()
            own.close()
        threading.Thread(target=read, daemon=True).start()
        for i in range(active):
            threading.Thread(target=turns, args=(f'b{i}',), daemon=True).start()

        samples = []

        def stats():
            store_stats = control.request('stats')['result']['store']
            return store_stats

        began = time.monotonic()
        marks = {}

        def sample_until(end):
            while time.monotonic() < end:
                if failures:
                    raise RuntimeError('workers failed: ' + '; '.join(failures))
                found = stats()
                samples.append((time.monotonic() - began, found['wal_bytes'], found['checkpoints']))
                time.sleep(.5)

        time.sleep(5)
        marks['steady'] = (time.monotonic(), stats())
        sample_until(time.monotonic() + steady)
        marks['pin'] = (time.monotonic(), stats())
        pinned = sqlite3.connect(store, isolation_level=None)
        pinned.execute('BEGIN')
        pinned.execute('SELECT count(*) FROM bots').fetchone()
        sample_until(time.monotonic() + pin)
        pinned.execute('COMMIT')
        pinned.close()
        released = time.monotonic()
        marks['release'] = (released, stats())
        sample_until(released + after)
        marks['end'] = (time.monotonic(), stats())
        stop.set()
        if failures:
            raise RuntimeError('workers failed: ' + '; '.join(failures))
    finally:
        stop.set()
        process.kill()
        process.wait()
        server.shutdown()

    released_at = released - began
    held = [s for s in samples if s[0] < released_at]
    later = [s for s in samples if s[0] >= released_at]
    copied_at_release = held[-1][2]['copied_frames'] if held else 0
    peak_frames = max(s[2]['log_frames'] for s in samples)
    first_move = next((s[0] - released_at for s in later
                       if s[2]['copied_frames'] > copied_at_release
                       or s[2]['log_frames'] < held[-1][2]['log_frames']), None)
    started_over = next((s[0] - released_at for s in later
                         if s[0] - released_at > 0 and s[2]['log_frames'] < peak_frames / 4), None)
    buckets = marks['end'][1]['buckets_us']
    # `stats` lists only operations that have run.
    nothing = {'count': 0, 'answered': [0] * (len(buckets) + 1), 'ran': [0] * (len(buckets) + 1)}
    operation = lambda mark, name: marks[mark][1]['operations'].get(name, nothing)
    ops = lambda name, frm, to: operation(to, name)['count'] - operation(frm, name)['count']
    steady_minutes = (marks['pin'][0] - marks['steady'][0]) / 60
    read_ms = lambda lo, hi: [ms for at, ms in reads if lo <= at < hi]
    quantiles = lambda values: {name: round(sorted(values)[min(len(values) - 1, int(len(values) * q))], 1)
                                for name, q in (('p50', .5), ('p99', .99), ('p999', .999))} if values else {}
    return {
        'agents': agents, 'active': active, 'prompt_kb': prompt_kb, 'pin_s': pin,
        'first_move_after_release_s': first_move,
        'log_started_over_after_release_s': started_over,
        'peak_wal_mib': round(max(s[1] for s in samples) / 2**20, 1),
        'peak_log_frames': peak_frames,
        'steady_checkpoints_per_min': round(ops('checkpoint', 'steady', 'pin') / steady_minutes, 1),
        'steady_writer_checkpoints_per_min': round(ops('writer_checkpoint', 'steady', 'pin') / steady_minutes, 1),
        'steady_commits_per_min': round(ops('commit', 'steady', 'pin') / steady_minutes, 1),
        'commit_steady_ms': histogram_quantiles(minus(operation('pin', 'commit'), operation('steady', 'commit')), buckets),
        'commit_after_release_ms': histogram_quantiles(minus(operation('end', 'commit'), operation('release', 'commit')), buckets),
        'writer_checkpoints_while_pinned': ops('writer_checkpoint', 'pin', 'release'),
        'writer_checkpoint_while_pinned_ms': histogram_quantiles(
            minus(operation('release', 'writer_checkpoint'), operation('pin', 'writer_checkpoint'), 'ran'),
            buckets, ('ran',)),
        'read_steady_ms': quantiles(read_ms(marks['steady'][0], marks['pin'][0])),
        'read_after_release_ms': quantiles(read_ms(released, marks['end'][0])),
        'checkpoints_end': marks['end'][1]['checkpoints'],
        'reads': [(round(lo - began), len(part), quantiles(part).get('p50'))
                  for lo in [began + 10 * i for i in range(int((marks['end'][0] - began) // 10))]
                  for part in [read_ms(lo, lo + 10)]],
        'timeline': [(round(t, 1), round(w / 2**20, 1), c['log_frames'], c['copied_frames'])
                     for t, w, c in samples[::4]],
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', required=True)
    parser.add_argument('--agents', type=int, default=50)
    parser.add_argument('--active', type=int, default=30)
    parser.add_argument('--prompt-kb', type=int, default=16)
    parser.add_argument('--steady', type=float, default=60)
    parser.add_argument('--pin', type=float, default=120)
    parser.add_argument('--after', type=float, default=180)
    parser.add_argument('--history', type=int, default=2000)
    parser.add_argument('--out')
    args = parser.parse_args()
    result = run(args.binary, args.agents, args.active, args.prompt_kb, args.steady, args.pin, args.after,
                 args.history)
    text = json.dumps(result, indent=1)
    if args.out:
        Path(args.out).write_text(text)
    print(json.dumps({k: v for k, v in result.items() if k != 'timeline'}, indent=1))


if __name__ == '__main__':
    main()
