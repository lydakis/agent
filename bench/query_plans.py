"""EXPLAIN QUERY PLAN for runtime statement literals in the store modules.

Run from the repository root against a store at the current schema (open it
once with the current binary to migrate a copy). Flags full scans on growing
tables and temporary B-trees. Structural cases are listed, not counted:
`SCAN CONSTANT ROW` from EXISTS subqueries, the recursive-CTE step scans that
are bounded by a window or one turn, or by one bot's descendants (`kin`,
each step found by the `bots_maker` index), the `held` turns (each half
found by the `turns_ready` or `turns_paced` index), the bounded device
page (two indexed range seeks, not scans of the probe table), and per-turn sorts over a turn's tool
rows, plus schema metadata (`sqlite_sequence` holds one row per
autoincrement table), the tool sets, read whole once at open: a row for
each set a client declares, which no turn or bot adds to, the keys a page
of history reads relations by (`keys`): each node of the page and its
switch copies, and the sets kept
for turns a set changed under (`turn_sets`): a row for each such turn
still running, read at open and when a list is let go, and the forks
(`forks`), read whole by a page of the relations a prefixless pattern
names (patterns with a literal prefix seek `bots(name)` and probe
`forks(bot_id)`). Statements inside
the one-time migration function are skipped. Exit
status 1 when any runtime statement scans a table by an unindexed column.

    .local/venv/bin/python -m bench.query_plans .local/bench/some/state.sqlite
"""
import re
import sqlite3
import sys
from pathlib import Path

# Clauses a listing formats in by name, each planned with every value it
# takes: keep in step with `page`, `usage`, `turns` and `messages` in
# src/store/db.rs.
OPTIONAL = {'{glob}': ('', " AND t.bot GLOB :pattern AND t.bot >= :prefix AND t.bot < :prefix || CAST(x'ff' AS TEXT)",
                       " AND t.bot GLOB :pattern AND t.bot >= :prefix AND t.bot < :prefix || CAST(x'ff' AS TEXT)"
                       ' AND t.started_ms < :until',
                       ' AND t.bot IN (SELECT value FROM json_each(:names)) AND +t.started_ms < :until'),
            '{from}': ('name > ?1', "name >= max(?1 || char(1), ?5) AND name < ?5 || CAST(x'ff' AS TEXT) AND name GLOB ?3",
                       'name > ?1 AND name IN (SELECT value FROM json_each(?6))'),
            '{filter}': ('', 'AND h.bot_id=?2'),
            '{maker}': ('', ' AND created_by_id = ?4'),
            '{activity}': ('', ' AND closed_ms IS NULL', ' AND running_turn IS NOT NULL',
                           ' AND running_turn IS NOT NULL AND +closed_ms IS NULL'),
            '{ran}': ('', ' AND (running_turn IS NOT NULL OR COALESCE(last_finished_ms,last_started_ms) >= ?7)'),
            '{record}': ('', ',settings,fallback,compaction_model'),
            '{order}': ('ASC', 'DESC'),
            '{line}': ('', "AND m.id IN (SELECT id FROM messages WHERE {pick} AND status='queued' "
                           "UNION ALL SELECT id FROM messages WHERE {pick} AND status='ready')"),
            '{pick}': ('bot=?1', 'bot GLOB ?1'),
            '{kinds}': ('', ' AND m.from_bot IS NULL AND m.origin IS NULL', ' AND m.from_bot IS NOT NULL'),
            '{quiet}': ('', ' AND running_turn IS NULL AND COALESCE(last_finished_ms,last_started_ms,-1) < ?5'),
            '{text}': ('',),
            '{text_node}': ('',)}

STRUCTURAL_SCANS = {'SCAN CONSTANT ROW', 'SCAN c', 'SCAN chain', 'SCAN held', 'SCAN keys', 'SCAN kin', 'SCAN sqlite_master',
                    'SCAN forks', 'SCAN sqlite_sequence', 'SCAN tool_sets', 'SCAN turn_sets'}


def unpacked(name=''):
    """What `unpacked!` in src/store/db.rs writes: a node's item, read
    through `unpack` when it is packed."""
    n = f'{name}.' if name else ''
    return f'CASE WHEN {n}packed IS NULL THEN {n}item ELSE unpack({n}item,{n}packed) END'


def expanded(source):
    """`source` with the SQL its macros build written out: each one-argument
    `macro_rules!` whose body is a `concat!` of literals, `unpacked!`, and
    every `concat!` of literals then joined into one literal."""
    for name, arg, body in re.findall(
            r'macro_rules! (\w+) \{\s*\(\$(\w+):expr\) => \{\s*concat!\((.*?)\)\s*\};\s*\}', source, re.S):
        source = re.sub(name + r'!\(((?:[^()]|\([^()]*\))*)\)',
                        lambda m, body=body, arg=arg: 'concat!(' + body.replace('$' + arg, m.group(1)) + ')', source)
    source = re.sub(r'unpacked!\((\w*)\)', lambda m: '"' + unpacked(m.group(1)) + '"', source)

    def joined(match):
        parts = re.findall(r'"((?:[^"\\]|\\.)*)"', match.group(1))
        return '"' + ''.join(parts) + '"'
    return re.sub(r'concat!\(\s*((?:"(?:[^"\\]|\\.)*"\s*,?\s*)+)\)', joined, source)


def statements(source):
    source = expanded(source)
    constants = {name: value.replace('\\"', '"') for name, value in re.findall(
        r'const (COLUMNS|RELATION|AUTHOR|READING_ITEM|TURN_VIEW|PICTURELESS|REPLY_NODE|HELD|MESSAGE_FROM|MESSAGE_TEXT|MESSAGE_NODE|'
        r'PREVIEW|PREVIEW_NODE|N_ITEM|WOKEN|KEYS): &str =\s*"((?:[^"\\]|\\.)*)";', source, re.S)}
    literals = re.findall(r'r?#?"((?:[^"\\]|\\.)*)"#?', source, re.S)
    for literal in literals:
        text = re.sub(r'\s+', ' ', literal.replace('\\n', ' ')).strip()
        if not re.match(r'(WITH|SELECT|INSERT|UPDATE|DELETE)\b', text) or ';' in text:
            continue
        for name, value in constants.items():
            text = text.replace('{}' if name == 'COLUMNS' else '{' + name + '}', value)
        # Both delete_bot and prune generate one statement for each table.
        # Only prune's processes variant excludes still-running commands.
        tables = ('artifacts', 'processes', 'tools') if '{table}' in text else (None,)
        for table in tables:
            variant = text
            if table is not None:
                variant = variant.replace('{table}', table).replace('{key}', 'turn')
                variant = variant.replace('{finished}', "AND status!='running'" if table == 'processes' else '')
            variants = [variant]
            for placeholder, values in OPTIONAL.items():
                variants = [v.replace(placeholder, value) for v in variants for value in values]
            for variant in dict.fromkeys(variants):
                yield re.sub(r'\s+', ' ', variant).strip()


def connect(path):
    """A connection that plans as the daemon's do: with the query planner
    stability guarantee (`plan_stably` in src/store/db.rs), so no plan reads
    a bound value, and with foreign keys on, to include the daemon's
    constraint-check plans."""
    conn = sqlite3.connect(path)
    # The history index beside the store, as the daemon's readers attach
    # it, made from its own statements in src/store/history_index.rs.
    conn.execute("ATTACH DATABASE ':memory:' AS history_index")
    index = (Path(__file__).resolve().parent.parent / 'src/store/history_index.rs').read_text()
    for table in re.findall(r'CREATE (?:VIRTUAL )?TABLE history_index\.\w+.*?\);', index, re.S):
        conn.execute(table)
    # The daemon's `unpack`, for planning: what it returns does not matter.
    conn.create_function('unpack', 2, lambda item, _: item, deterministic=True)
    conn.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_QPSG, True)
    conn.execute('PRAGMA foreign_keys=ON')
    return conn


def runtime_disk(source):
    """Exclude only the one-time 132 backfill. The next item is an impl,
    not a free function like the migrations in db.rs."""
    before, start, rest = source.partition('\npub(super) fn project_waits(')
    _, end, after = rest.partition('\n}')
    return before + after if start and end else source


def structural_device_page(statement, steps):
    """Only the recursive result is scanned. Both the seed and successor
    must still seek the device range in the partial head index."""
    seek = 'SEARCH disk_probes USING INDEX disk_devices (device>? AND device<?)'
    return (statement.startswith('WITH RECURSIVE devices(id) AS (')
            and statement.endswith('FROM devices WHERE id IS NOT NULL LIMIT ?3 ) '
                                   'SELECT id FROM devices WHERE id IS NOT NULL')
            and sum(s.replace('COVERING ', '') == seek for s in steps) == 2)


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    root = Path(__file__).resolve().parent.parent
    modules = ('src/store/db.rs', 'src/store/db/message_pairs.rs', 'src/store/db/relations.rs',
               'src/store/db/workspace.rs', 'src/store/artifact.rs')
    source = '\n'.join((root / name).read_text().split('#[cfg(test)]', 1)[0] for name in modules)
    source += '\n' + runtime_disk((root / 'src/store/db/disk.rs').read_text().split('#[cfg(test)]', 1)[0])
    # One-time migrations may read a whole table by design; audit the runtime
    # paths. Every `fn migrate*` is one, including the backfills it calls.
    while '\nfn migrate' in source:
        head, _, tail = source.partition('\nfn migrate')
        source = head + '\nfn ' + tail.partition('\nfn ')[2]
    # So is a shrink by hand (`store_shrink`), which reads every bot to say
    # what it will pack before its VACUUM reads the whole file: never on a
    # turn's path. Its method is `pub fn shrinkable`.
    while '\n    pub fn shrinkable' in source:
        head, _, tail = source.partition('\n    pub fn shrinkable')
        source = head + '\n    pub fn ' + tail.partition('\n    pub fn ')[2]
    conn = connect(sys.argv[1])
    seen, scans, structural = set(), [], []
    for statement in statements(source):
        if statement in seen:
            continue
        seen.add(statement)
        # As SQLite numbers them: `?N` is N, a bare `?` one past the
        # largest so far.
        count = 0
        for number in re.findall(r'\?(\d*)', statement):
            count = max(count, int(number)) if number else count + 1
        # `:name`, as `usage` names its own.
        named = {name: 1 for name in re.findall(r'(?<![\w:]):([a-z_]+)', statement)}
        try:
            rows = conn.execute('EXPLAIN QUERY PLAN ' + statement, named or tuple([1] * count)).fetchall()
        except sqlite3.Error as error:
            print(f'cannot plan: {statement[:100]} -> {error}')
            return 1
        steps = [row[3] for row in rows]
        flagged = [s for s in steps if (s.startswith('SCAN') and 'INDEX' not in s) or 'TEMP B-TREE' in s]
        if not flagged:
            continue
        if all(s in STRUCTURAL_SCANS or 'TEMP B-TREE' in s
               or (s == 'SCAN devices' and structural_device_page(statement, steps)) for s in flagged):
            structural.append((statement, steps))
        else:
            scans.append((statement, steps))
    for statement, steps in scans:
        print('SCAN:', statement[:140])
        print('     ', ' | '.join(steps))
    print(f'{len(seen)} statements planned, {len(scans)} table scans, {len(structural)} structural flags '
          f'(SQLite {sqlite3.sqlite_version}, stable plans, foreign_keys=ON)')
    return 1 if scans else 0


if __name__ == '__main__':
    sys.exit(main())
