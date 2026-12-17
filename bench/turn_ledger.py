"""The turn ledger: who started each finished turn in a window and what it
left behind, read from a store as it is, so it costs the daemon nothing.

Every label comes from rows the daemon and Lookout already keep:

  started by    the message that started the turn (its id is the turn's):
                its `origin` (lookout, automation, commons, ...), else
                `agent` when another agent sent it, else `person` (a person
                or the CLI)
  left behind   the first of these that holds:
                wrote    a file tool wrote (`audit` access write)
                ran      a command or an outside tool ran (`audit` kind
                         shell, mcp, browser or desktop, not a read): what
                         it changed the store can't see
                passed   it sent a message to another agent (`messages`
                         whose from_turn is the turn)
                replied  it ended with a reply (`turns.reply_node`)
                looked   it called only tools that read, or Sonny's own
                         tools (memory, commons, margin, ...) without
                         sending anyone a message
                nothing  none of these
                A call that failed or was denied counts for nothing, and
                so does `end_turn`, which only ends the turn. A call that
                ran steps (a script's calls) counts by its steps alone.

A turn Lookout started is tied to the sources whose events woke it by the
note's request ID, from Lookout's log beside the store
(`STORE.lookout.jsonl`). A source's wake yield is the share of the tokens
spent on the turns it alone woke that went to turns which wrote, ran or
passed work on; notes that carried several sources are their own row.
A note steered into a turn already running starts no turn, so it is not
here.

The ledger ranks things for a person to look at. A low yield can be a
safety net that rightly finds nothing.

    python3 -m bench.turn_ledger STORE [--days 3 | --since MS --until MS]
        [--lookout-log PATH] [--top 10] [--json]

The store is opened read-only. The window's turns are found by their start
time (indexed); audit rows by the first ID at or after the window's start
(IDs run in time order), then read once to the end.
"""
import argparse
import json
import sqlite3
import sys
import time
from collections import defaultdict
from pathlib import Path

LABELS = ('wrote', 'ran', 'passed', 'replied', 'looked', 'nothing')
# Labels that changed something or moved work on: what counts for yield.
YIELDS = {'wrote', 'ran', 'passed'}
# Tool kinds whose effects happen where the store can't see.
OUTSIDE = ('shell', 'mcp', 'browser', 'desktop')
# Sonny's tool that only ends the turn it is called in.
ENDS = 'end_turn'


def effect(kind, access):
    """What one call that ran left, by what its audit row says."""
    if access == 'write':
        return 'wrote'
    if kind in OUTSIDE and access != 'read':
        return 'ran'
    return 'looked'


def first_audit_id(db, since_ms):
    """The first audit ID at or after `since_ms`, by halving the ID range:
    IDs run in time order, and `at_ms` has no index."""
    low, high = db.execute('SELECT MIN(id), MAX(id) FROM audit').fetchone()
    if low is None:
        return None
    while low < high:
        middle = (low + high) // 2
        row = db.execute('SELECT id, at_ms FROM audit WHERE id>=? ORDER BY id LIMIT 1', (middle,)).fetchone()
        if row[1] < since_ms:
            low = row[0] + 1
        else:
            high = middle
    return low


def woken_by(log):
    """Each (lead, request ID) of a Lookout note to the sources it carried,
    from the whole log: a note sent before the window can start a turn in
    it, when the daemon took it to run later."""
    notes = {}
    if not log or not Path(log).exists():
        return notes
    with open(log, encoding='utf-8', errors='replace') as lines:
        for line in lines:
            try:
                entry = json.loads(line)
            except ValueError:
                continue
            if 'woke' not in entry:
                continue
            sources = sorted({key.split('/', 1)[0] for key in entry['woke']})
            notes[(entry.get('lead'), entry.get('request_id'))] = sources
    return notes


def ledger(store, since_ms, until_ms, log=None, top=10):
    db = sqlite3.connect(f'file:{store}?mode=ro', uri=True)
    started = time.monotonic()
    turns = {}
    for turn, bot, tokens, replied, from_bot, origin, request in db.execute(
            'SELECT t.id, t.bot, t.input_tokens + t.output_tokens, t.reply_node IS NOT NULL,'
            ' m.from_bot, m.origin, m.request_id'
            ' FROM turns t JOIN messages m ON m.id = t.id'
            ' WHERE t.started_ms >= ? AND t.started_ms < ? AND t.finished_ms IS NOT NULL',
            (since_ms, until_ms)):
        turns[turn] = {'bot': bot, 'tokens': tokens, 'by': origin or ('agent' if from_bot else 'person'),
                       'request': request, 'left': {'replied'} if replied else set()}
    if turns:
        first = first_audit_id(db, since_ms)
        if first is not None:
            # A call that ran steps (a script's calls) is judged by its
            # steps alone: the call itself only carries them.
            calls, stepped = {}, set()
            for turn, call, step, kind, access, outcome in db.execute(
                    'SELECT turn, call_id, step, kind, access, outcome FROM audit WHERE id >= ? AND tool <> ?',
                    (first, ENDS)):
                if turn not in turns:
                    continue
                left = None if outcome in ('failed', 'denied') else effect(kind, access)
                if step is None:
                    calls[(turn, call)] = left
                    continue
                stepped.add((turn, call))
                if left:
                    turns[turn]['left'].add(left)
            for (turn, call), left in calls.items():
                if left and (turn, call) not in stepped:
                    turns[turn]['left'].add(left)
        for sender, turn in db.execute(
                'SELECT from_bot, from_turn FROM messages WHERE id > ? AND from_turn IS NOT NULL', (min(turns),)):
            row = turns.get(turn)
            if row is not None and row['bot'] == sender:
                row['left'].add('passed')
    read_s = time.monotonic() - started
    db.close()

    def tally():
        return {'turns': 0, 'tokens': 0, **{label: {'turns': 0, 'tokens': 0} for label in LABELS}}

    def count(into, row, label):
        into['turns'] += 1
        into['tokens'] += row['tokens']
        into[label]['turns'] += 1
        into[label]['tokens'] += row['tokens']

    notes = woken_by(log)
    by_starter, by_source, quiet = defaultdict(tally), defaultdict(tally), defaultdict(int)
    total = tally()
    for row in turns.values():
        label = next(label for label in LABELS if label == 'nothing' or label in row['left'])
        count(total, row, label)
        count(by_starter[row['by']], row, label)
        if row['by'] == 'lookout':
            sources = notes.get((row['bot'], row['request']))
            source = 'unlogged' if sources is None else sources[0] if len(sources) == 1 else 'several'
            count(by_source[source], row, label)
        if label in ('looked', 'nothing'):
            quiet[row['bot']] += row['tokens']

    def yielded(group):
        return round(sum(group[label]['tokens'] for label in YIELDS) / group['tokens'], 3) if group['tokens'] else None

    sources = {name: {**group, 'yield': yielded(group)} for name, group in by_source.items()}
    return {
        'since_ms': since_ms, 'until_ms': until_ms, 'read_s': round(read_s, 2),
        'total': {**total, 'yield': yielded(total)},
        'started_by': {name: {**group, 'yield': yielded(group)} for name, group in by_starter.items()},
        'lookout_sources': sources,
        'quiet_tokens_by_agent': sorted(quiet.items(), key=lambda pair: -pair[1])[:top],
    }


def share(part, whole):
    return f'{100 * part / whole:.0f}%' if whole else '-'


def table(title, groups):
    lines = [title, f"{'':24}{'turns':>9}{'tokens':>15}{'yield':>7}  " + '  '.join(f'{label:>7}' for label in LABELS)]
    for name, group in sorted(groups.items(), key=lambda pair: -pair[1]['tokens']):
        lines.append(f"{name[:24]:24}{group['turns']:>9,}{group['tokens']:>15,}"
                     f"{share(group['yield'], 1) if group['yield'] is not None else '-':>7}  "
                     + '  '.join(f"{share(group[label]['tokens'], group['tokens']):>7}" for label in LABELS))
    return '\n'.join(lines)


def text(report):
    parts = [
        f"Turns started {time.strftime('%Y-%m-%d %H:%M', time.localtime(report['since_ms'] / 1000))}"
        f" to {time.strftime('%Y-%m-%d %H:%M', time.localtime(report['until_ms'] / 1000))}"
        f" (read in {report['read_s']} s). Shares are of tokens; yield = wrote + ran + passed.",
        table('By who started them', {'all': report['total'], **report['started_by']}),
        table('Turns Lookout started, by source', report['lookout_sources']),
        '\n'.join(['Agents by tokens on turns that only looked or left nothing',
                   *(f'{bot[:40]:40}{tokens:>15,}' for bot, tokens in report['quiet_tokens_by_agent'])]),
    ]
    return '\n\n'.join(parts)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('store', type=Path)
    parser.add_argument('--days', type=float, default=3)
    parser.add_argument('--since', type=int, help='window start, ms since the epoch (overrides --days)')
    parser.add_argument('--until', type=int, help='window end, ms since the epoch (default now)')
    parser.add_argument('--lookout-log', type=Path, help='default: STORE.lookout.jsonl')
    parser.add_argument('--top', type=int, default=10)
    parser.add_argument('--json', action='store_true')
    args = parser.parse_args(argv)
    until = args.until or int(time.time() * 1000)
    since = args.since if args.since is not None else until - int(args.days * 86_400_000)
    log = args.lookout_log or Path(f'{args.store}.lookout.jsonl')
    report = ledger(args.store, since, until, log, args.top)
    print(json.dumps(report, indent=1) if args.json else text(report))
    return 0


if __name__ == '__main__':
    sys.exit(main())
