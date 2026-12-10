"""Attribute a stopped daemon's SQLite store without printing its contents.

Run against snapshots at successive workload boundaries to separate retained
working sets from accumulating history. No writes, VACUUM, or checkpointing.
"""
import argparse
from contextlib import closing
import json
import sqlite3
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.store_packing import columns  # noqa: E402


def source_nodes(db):
    """Expose the original node bytes for both the profiler and corpus exporter."""
    item = 'item'
    if 'packed' in columns(db, 'nodes') and db.execute(
            'SELECT EXISTS(SELECT 1 FROM nodes WHERE packed IS NOT NULL)').fetchone()[0]:
        try:
            from compression import zstd
        except ImportError:
            try:
                import zstandard
            except ImportError:
                raise ValueError('packed nodes need Python 3.14 or the zstandard module') from None
            decompress = zstandard.ZstdDecompressor().decompress
        else:
            decompress = zstd.decompress

        def unpack(data, size):
            raw = decompress(data)
            if len(raw) != size:
                raise ValueError('packed node length mismatch')
            return raw

        db.create_function('unpack_node', 2, unpack, deterministic=True)
        item = 'CASE WHEN packed IS NULL THEN item ELSE unpack_node(item, packed) END'
    db.execute(f'CREATE TEMP VIEW source_nodes AS SELECT id, {item} AS item FROM nodes')


def file_backed_artifacts(db):
    if 'file' not in columns(db, 'artifacts'):
        return 0
    return db.execute('SELECT count(*) FROM artifacts WHERE file IS NOT NULL').fetchone()[0]


def profile(path):
    path = Path(path).resolve()
    with closing(sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)) as db:
        db.execute('BEGIN')
        source_nodes(db)
        page_size = db.execute('PRAGMA page_size').fetchone()[0]
        result = {
            'schema': 'storage_profile_v1',
            'sqlite_version': sqlite3.sqlite_version,
            'schema_version': db.execute('PRAGMA user_version').fetchone()[0],
            'database_bytes': db.execute('PRAGMA page_count').fetchone()[0] * page_size,
            'free_bytes': db.execute('PRAGMA freelist_count').fetchone()[0] * page_size,
            'wal_file_bytes': (path.with_name(path.name + '-wal').stat().st_size
                               if path.with_name(path.name + '-wal').exists() else 0),
            'rows': {},
        }
        for table in ('nodes', 'messages', 'retained_turns', 'artifacts', 'events', 'compactions'):
            result['rows'][table] = db.execute(f'SELECT count(*) FROM {table}').fetchone()[0]
        result['node_payloads'] = [dict(kind=kind, rows=count, bytes=size) for kind, count, size in db.execute(
            "SELECT coalesce(json_extract(CAST(item AS TEXT),'$.type'),"
            "json_extract(CAST(item AS TEXT),'$.role'),'other'),count(*),sum(length(item)) "
            'FROM source_nodes GROUP BY 1')]
        result['stored_node_bytes'] = db.execute('SELECT coalesce(sum(length(item)),0) FROM nodes').fetchone()[0]
        result['stored_artifact_bytes'] = db.execute('SELECT coalesce(sum(length(data)),0) FROM artifacts').fetchone()[0]
        result['file_backed_artifacts'] = file_backed_artifacts(db)
        result['payload_bytes'] = {
            'nodes': sum(group['bytes'] for group in result['node_payloads']),
            'message_texts': db.execute('SELECT coalesce(sum(length(CAST(text AS BLOB))),0) FROM messages').fetchone()[0],
            'artifacts': None if result['file_backed_artifacts'] else db.execute(
                'SELECT coalesce(sum(CASE WHEN raw_bytes>0 THEN raw_bytes ELSE length(data) END),0) FROM artifacts'
            ).fetchone()[0],
        }
        # Count only exact duplicate text: a message whose words its own
        # item holds too, not all messages or guessed JSON overhead.
        result['duplicate_prompt_bytes'] = db.execute(
            "SELECT coalesce(sum(length(CAST(m.text AS BLOB))),0) FROM messages m "
            "JOIN source_nodes n ON n.id=m.node "
            "WHERE json_extract(CAST(n.item AS TEXT),'$.role')='user' AND m.text=coalesce("
            "json_extract(CAST(n.item AS TEXT),'$.content[0].text'),"
            "json_extract(CAST(n.item AS TEXT),'$.content'))").fetchone()[0]
        try:
            result['objects'] = [dict(name=name, bytes=size, payload_bytes=payload, unused_bytes=unused)
                                 for name, size, payload, unused in db.execute(
                                     'SELECT name,sum(pgsize),sum(payload),sum(unused) FROM dbstat '
                                     'GROUP BY name ORDER BY sum(pgsize) DESC')]
        except sqlite3.OperationalError as error:
            if 'no such table: dbstat' not in str(error):
                raise
            result['objects'] = None
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--store', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    result = profile(args.store)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open('x') as output:
        output.write(json.dumps(result, indent=2) + '\n')
    print(json.dumps({key: result[key] for key in ('database_bytes', 'free_bytes', 'payload_bytes',
                                                'duplicate_prompt_bytes')}))


if __name__ == '__main__':
    main()
