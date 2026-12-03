//! PROTOTYPE, not for merge: a trigram index over history items, so
//! `history_search` finds text without reading the history.
//!
//! The index is derived data in a file of its own beside the store
//! (`STORE-index`), with its own lock and WAL, so writing it never holds
//! the store's write lock: a turn's commit is what it is without it. A
//! thread of its own (`run`) indexes nodes in id order, old ones and new
//! ones alike, and keeps `indexed_to`: every node up to it is in the
//! index. A search reads the nodes past it as the scan does and asks the
//! index for the rest. A store that has never been indexed is indexed
//! this way too, in the background, while searches scan.
//!
//! FTS5's `trigram` tokenizer, without positions (`detail=none`): every
//! three characters of a query must be in an item, and the item's view
//! then decides, as the scan does. Queries under three characters scan.
//! A freed node's row stays until a rebuild: a search skips a node that is
//! gone, and node ids are never reused.
use crate::Result;
use rusqlite::{Connection, params};
use std::sync::atomic::{AtomicBool, Ordering};

/// For measuring: searches read the history as before, index or not.
pub static SCAN_ONLY: AtomicBool = AtomicBool::new(false);

/// The index file of the store `conn` has open; None for one in memory.
pub fn path_of(conn: &Connection) -> Option<String> {
    conn.path()
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}-index"))
}

/// Make the index readable from `conn` as schema `search`.
pub fn attach(conn: &Connection) -> Result<()> {
    if let Some(path) = path_of(conn) {
        conn.execute("ATTACH DATABASE ? AS search", [path])?;
    }
    Ok(())
}

/// How far the index reaches: every node up to this id is in it. None
/// when there is no index to read.
pub fn indexed_to(conn: &Connection) -> Option<i64> {
    if SCAN_ONLY.load(Ordering::Relaxed) {
        return None;
    }
    conn.prepare_cached("SELECT indexed_to FROM search.history_index")
        .and_then(|mut s| s.query_row([], |r| r.get(0)))
        .ok()
}

/// The index's tables, in schema `search`.
pub fn create(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA search.journal_mode=WAL; PRAGMA search.synchronous=NORMAL;
         CREATE VIRTUAL TABLE IF NOT EXISTS search.history_trigrams USING fts5(view,
            content='', contentless_delete=1, tokenize='trigram', detail=none);
         CREATE TABLE IF NOT EXISTS search.history_index(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), indexed_to INTEGER NOT NULL,
            merged INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO search.history_index(singleton,indexed_to) VALUES (1,0);",
    )?;
    Ok(())
}

/// The FTS5 query for `query`: every three characters of it, or None
/// under three.
pub fn query(query: &str) -> Option<String> {
    let chars: Vec<char> = query.chars().collect();
    if chars.len() < 3 {
        return None;
    }
    let mut grams: Vec<String> = chars
        .windows(3)
        .map(|w| format!("\"{}\"", w.iter().collect::<String>().replace('"', "\"\"")))
        .collect();
    grams.sort();
    grams.dedup();
    Some(grams.join(" AND "))
}

/// Index the views of nodes after `indexed_to`, read by `views` (id order,
/// at most `bytes` of text), in one write of the index file. The nodes
/// indexed.
pub fn step(
    conn: &Connection,
    bytes: usize,
    views: impl FnOnce(&Connection, i64, usize) -> Result<Vec<(i64, String)>>,
) -> Result<usize> {
    let from: i64 = conn.query_row("SELECT indexed_to FROM search.history_index", [], |r| {
        r.get(0)
    })?;
    // Read the store first, in a read of its own, so the store's snapshot
    // is not held while the index is written.
    let read = conn.unchecked_transaction()?;
    let views = views(conn, from, bytes)?;
    read.commit()?;
    let Some(&(last, _)) = views.last() else {
        return Ok(0);
    };
    let write = conn.unchecked_transaction()?;
    {
        let mut insert =
            conn.prepare_cached("INSERT INTO search.history_trigrams(rowid,view) VALUES (?,?)")?;
        for (id, view) in &views {
            insert.execute(params![id, view])?;
        }
        conn.prepare_cached("UPDATE search.history_index SET indexed_to=?")?
            .execute([last])?;
    }
    write.commit()?;
    Ok(views.len())
}

/// Once the index first reaches the newest node, merge it into one
/// segment, a step at a time, each a write of its own: a build of a long
/// history leaves it in many, and a search looks each of its trigrams up
/// in every one. Later writes are merged as FTS5 merges them. True while
/// there is merging left.
pub fn merge_step(conn: &Connection) -> Result<bool> {
    let merged: bool = conn.query_row("SELECT merged FROM search.history_index", [], |r| {
        r.get(0)
    })?;
    if merged {
        return Ok(false);
    }
    let before = conn.total_changes();
    conn.execute(
        "INSERT INTO search.history_trigrams(history_trigrams, rank) VALUES('merge', -4000)",
        [],
    )?;
    if conn.total_changes() - before < 2 {
        conn.execute("UPDATE search.history_index SET merged=1", [])?;
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_query_is_its_trigrams() {
        assert_eq!(query("ab"), None);
        assert_eq!(query("abcab").unwrap(), "\"abc\" AND \"bca\" AND \"cab\"");
        assert_eq!(query("a\"bc").unwrap(), "\"\"\"bc\" AND \"a\"\"b\"");
    }
}
