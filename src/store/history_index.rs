//! The history index: a trigram index over history items, so
//! `history_search` finds text without reading the history it searches.
//!
//! The index is derived data in a file of its own beside the store
//! (`STORE-index`), with its own lock and WAL. One thread writes it, woken
//! after the store's commits, so a turn's commit never writes it and never
//! waits on it. The thread indexes nodes in ID order, old and new alike, and
//! keeps `indexed_to`: every node up to that ID is in the index. A search
//! reads the nodes past `indexed_to` as it always has and asks the index
//! for the rest. A store with no index yet is indexed the same way, in the
//! background, while its searches read as before.
//!
//! Searches stay exact. The index uses FTS5's `trigram` tokenizer without
//! positions (`detail=none`): it names the items that hold every three
//! characters of a query (every third three of a long one, see
//! [`LONG_QUERY`]), folding case at least as far as a search does,
//! and each item's view then decides, as it does without the index. A
//! query under three characters is searched as before. A node's view never
//! changes once written and a node ID is never used twice, so an indexed
//! row stays true. A freed node's row stays until the index is built again,
//! and a search passes over it.
//!
//! Each write of the index adds a part, and FTS5's own merging (its
//! `automerge`, on by default) folds parts together as writes come, so the
//! parts stay few however long the history. Nothing asks FTS5 to merge every
//! part into one: such a merge holds back that merging until it ends, and on
//! a store whose bots keep writing it rewrites the whole index again and
//! again while a part is added for each write, up to FTS5's most (2,000),
//! where every write fails.
use crate::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The index's layout. A file with another is built again from the start:
/// layout 1 asked FTS5 to merge every part into one, which a busy store can
/// leave stuck with too many parts to write another.
const VERSION: i32 = 2;
/// View bytes indexed in one write of the index file; a few in unit
/// tests, so a small history takes many.
const STEP_BYTES: usize = if cfg!(test) { 1 << 10 } else { 4 << 20 };
/// The least time between two rounds of indexing, and how long the index
/// stays open after one for the next.
const IDLE: Duration = Duration::from_secs(1);

/// The index file of the store at `store`.
pub fn path(store: &Path) -> PathBuf {
    let mut path = store.as_os_str().to_os_string();
    path.push("-index");
    path.into()
}

/// Move an index SQLite can't read (its header damaged) aside, with its
/// WAL and shared memory, as `STORE-index.damaged-MS`, kept as it was, so
/// a fresh index is built in its place. Run as the store opens, before
/// anything attaches the index. Any other failure, or a move that fails,
/// leaves it where it is, and readers walk the store past it.
pub(super) fn set_aside_if_damaged(store: &Path) {
    let index = path(store);
    // A link is never opened (see `attach`), and a missing index is made.
    if !std::fs::symlink_metadata(&index).is_ok_and(|found| found.is_file()) {
        return;
    }
    let read = Connection::open_with_flags(&index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|conn| conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(())));
    let Err(error) = read else {
        return;
    };
    if !matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
    ) {
        return;
    }
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut aside = index.clone().into_os_string();
    aside.push(format!(".damaged-{at}"));
    // The file last, and only once the others moved, so no old WAL is
    // left beside a new index.
    for suffix in ["-wal", "-shm", ""] {
        let (mut from, mut to) = (index.clone().into_os_string(), aside.clone());
        from.push(suffix);
        to.push(suffix);
        match std::fs::rename(&from, &to) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return,
            _ => {}
        }
    }
}

/// A failed ATTACH leaves the index unattached. A reader can walk the
/// primary instead, but only after confirming its own schema still reads.
/// The indexer uses strict `attach`: never initialize over unreadable data.
pub(super) fn attach_reader(conn: &Connection) -> Result<()> {
    if let Err(error) = attach(conn) {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
                conn.query_row(
                    "SELECT identity FROM main.store WHERE singleton=1",
                    [],
                    |row| row.get::<_, i64>(0),
                )?;
            }
            _ => return Err(error.into()),
        }
    }
    Ok(())
}

/// Make the index of the store `conn` has open readable from `conn`, as
/// schema `history_index`. A store in memory has none, and an index that
/// is a link is not attached: the store's searches walk instead.
fn attach(conn: &Connection) -> rusqlite::Result<()> {
    if let Some(store) = conn.path().filter(|p| !p.is_empty()) {
        let index = path(Path::new(store));
        if std::fs::symlink_metadata(&index).is_ok_and(|found| found.file_type().is_symlink()) {
            return Ok(());
        }
        conn.execute(
            "ATTACH DATABASE ? AS history_index",
            [index.to_string_lossy()],
        )?;
    }
    Ok(())
}

/// Every node up to this ID is in the index; None when `conn` has no index
/// to read (a store in memory, or an index not made yet).
///
/// Read in one snapshot, the caller's or its own: the index may be emptied
/// and made again between its statements.
pub(super) fn indexed_to(conn: &Connection) -> Result<Option<i64>> {
    let _read = match conn.is_autocommit() {
        true => Some(conn.unchecked_transaction()?),
        false => None,
    };
    let attached = conn
        .prepare_cached("SELECT 1 FROM pragma_database_list WHERE name='history_index'")?
        .exists([])?;
    // The file is made into an index by the indexer, after readers attach
    // it; an index of another layout (one this daemon has yet to build
    // again) reaches nothing.
    if !attached
        || !conn
            .prepare_cached("SELECT 1 FROM history_index.sqlite_schema WHERE name='progress'")?
            .exists([])?
    {
        return Ok(None);
    }
    let version: i32 = conn
        .prepare_cached("PRAGMA history_index.user_version")?
        .query_row([], |r| r.get(0))?;
    if version != VERSION {
        return Ok(None);
    }
    race(Moment::Reading);
    Ok(conn
        .prepare_cached("SELECT indexed_to FROM history_index.progress")?
        .query_row([], |r| r.get(0))
        .optional()?)
}

/// Where a unit test may empty or build the index again, to race a search.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Moment {
    /// In [`indexed_to`], once it has found an index of this layout and
    /// before it reads how far that index reaches.
    Reading,
    /// As a search hands its older nodes to the index, before the read that
    /// asks it.
    HandingOff,
    /// Inside that read.
    Asking,
}

type Race = Option<Box<dyn FnMut(Moment)>>;
thread_local! {
    /// What a unit test does at each [`Moment`].
    pub(super) static RACE: std::cell::RefCell<Race> = const { std::cell::RefCell::new(None) };
}

/// Runs a unit test's [`RACE`] at `at`; nothing outside unit tests.
pub(super) fn race(at: Moment) {
    if cfg!(test) {
        RACE.with(|race| {
            if let Some(race) = race.borrow_mut().as_mut() {
                race(at)
            }
        });
    }
}

/// The characters from which a search of one bot's history asks for every
/// third piece of its text: less of the index to read, for more items named
/// that don't hold it. Most are other bots', passed over by ID, but they
/// count toward a page, which a shorter text's can fill. A search of many
/// bots reads whose each is, so it asks for every piece.
pub(super) const LONG_QUERY: usize = 30;

/// The FTS5 query that finds the items holding `query`: its three-character
/// pieces, quoted, one starting every `apart` characters (at most 3, so
/// they hold all of it) and one ending it. None under three characters.
pub(super) fn query(query: &str, apart: usize) -> Option<String> {
    let chars: Vec<char> = query.chars().collect();
    let last = chars.len().checked_sub(3)?;
    let mut pieces: Vec<String> = (0..last)
        .step_by(apart)
        .chain([last])
        .map(|at| String::from_iter(&chars[at..at + 3]).replace('"', "\"\""))
        .map(|piece| format!("\"{piece}\""))
        .collect();
    pieces.sort();
    pieces.dedup();
    Some(pieces.join(" AND "))
}

/// The one writer of a store's index.
pub struct Indexer {
    pub(super) conn: Connection,
}

impl Indexer {
    /// Open the index of the store at `store` to keep it. An index of
    /// another layout, or one that reaches past the store's newest node (a
    /// store put back to an older copy), is built again from the start.
    pub fn open(store: &Path) -> Result<Self> {
        let conn = Connection::open(store)?;
        super::pack::unpacking(&conn)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        attach(&conn)?;
        conn.execute_batch(
            "PRAGMA history_index.journal_mode=WAL; PRAGMA history_index.synchronous=NORMAL;",
        )?;
        let version: i32 = conn.query_row("PRAGMA history_index.user_version", [], |r| r.get(0))?;
        let current = version == VERSION;
        let ahead = current && {
            let indexed: i64 =
                conn.query_row("SELECT indexed_to FROM history_index.progress", [], |r| {
                    r.get(0)
                })?;
            indexed >= super::db::next_node(&conn)?
        };
        if !current || ahead {
            // Emptied whole, at once whatever its size (dropping its tables
            // would read every page, and keep the file as large): its pages
            // go back to the disk at the WAL's next checkpoint, and a read
            // open meanwhile keeps the index it began with. One that begins
            // before the tables below are made finds no index.
            let reset = rusqlite::config::DbConfig::SQLITE_DBCONFIG_RESET_DATABASE;
            conn.set_db_config(reset, true)?;
            let emptied = conn.execute_batch("VACUUM history_index");
            conn.set_db_config(reset, false)?;
            emptied?;
            conn.execute_batch(&format!(
                "BEGIN; {TABLES}
                 INSERT INTO history_index.progress VALUES (1,0);
                 PRAGMA history_index.user_version={VERSION};
                 COMMIT;"
            ))?;
        }
        Ok(Self { conn })
    }

    /// Index the next nodes past `indexed_to`, up to `STEP_BYTES` of their
    /// views, in one write. False when there was nothing to do.
    pub fn step(&self) -> Result<bool> {
        let from: i64 =
            self.conn
                .query_row("SELECT indexed_to FROM history_index.progress", [], |r| {
                    r.get(0)
                })?;
        // The store is read in a read of its own, so no snapshot of it is
        // held while the index is written.
        let read = self.conn.unchecked_transaction()?;
        let views = super::db::history_views(&self.conn, from, STEP_BYTES)?;
        read.commit()?;
        let Some(&(last, _)) = views.last() else {
            return Ok(false);
        };
        let write = self.conn.unchecked_transaction()?;
        let mut insert = self
            .conn
            .prepare_cached("INSERT INTO history_index.trigrams(rowid,view) VALUES (?,?)")?;
        for (id, view) in &views {
            insert.execute(params![id, view])?;
        }
        self.conn
            .prepare_cached("UPDATE history_index.progress SET indexed_to=?")?
            .execute([last])?;
        write.commit()?;
        Ok(true)
    }
}

/// How the thread keeping the index fares, for `stats`: its writes, the
/// writes and opens that failed, and the last failure. A failure is tried
/// again in the next round, so these show an index that cannot be kept.
#[derive(Default)]
pub struct Health {
    writes: AtomicU64,
    failed_writes: AtomicU64,
    failed_opens: AtomicU64,
    last_error: Mutex<Option<crate::Error>>,
}

impl Health {
    fn failed(&self, count: &AtomicU64, error: crate::Error) {
        count.fetch_add(1, Relaxed);
        *self.last_error.lock().unwrap() = Some(error);
    }

    pub fn json(&self) -> serde_json::Value {
        let last = self.last_error.lock().unwrap();
        serde_json::json!({
            "writes": self.writes.load(Relaxed),
            "failed_writes": self.failed_writes.load(Relaxed),
            "failed_opens": self.failed_opens.load(Relaxed),
            "last_error": last.as_ref().map(|e| serde_json::json!({"code": e.code, "detail": e.detail})),
        })
    }
}

/// This layout's tables, as the index is made.
const TABLES: &str = "CREATE VIRTUAL TABLE history_index.trigrams USING fts5(view,
                    content='', tokenize='trigram', detail=none);
                 CREATE TABLE history_index.progress(
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    indexed_to INTEGER NOT NULL);";
/// The thread keeping a store's index; it stops when this is dropped,
/// after the write it is in, if any.
pub(super) struct Running(Option<(mpsc::SyncSender<()>, std::thread::JoinHandle<()>)>);

impl Running {
    /// Start keeping the index of the store at `store`, whose index file
    /// exists already with the store's own permissions. It indexes what the
    /// store holds now, then what each [`Running::wake`] brings, and tells
    /// `counters` how it fares.
    pub fn start(store: PathBuf, counters: Arc<super::Counters>) -> Result<Self> {
        let (wake, woken) = mpsc::sync_channel(1);
        let _ = wake.try_send(());
        let thread = std::thread::Builder::new()
            .name("agent-history-index".into())
            .spawn(move || keep(&store, &woken, &counters.index))?;
        Ok(Self(Some((wake, thread))))
    }

    /// The store has new nodes, maybe: the index takes them within `IDLE`.
    pub fn wake(&self) {
        if let Some((wake, _)) = &self.0 {
            let _ = wake.try_send(());
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some((wake, thread)) = self.0.take() {
            drop(wake);
            let _ = thread.join();
        }
    }
}

/// Keep the index of the store at `store` until the sender of `woken`
/// goes. Each wake starts a round that indexes everything new, and rounds
/// come at most once each `IDLE`. Once a round has passed with no wake
/// after it, the index is let go until the next one, so a quiet daemon
/// holds no connection for it and does nothing on a timer. An open or a
/// write that fails (a busy or full disk) is told to `health` and tried
/// again in the next round.
fn keep(store: &Path, woken: &mpsc::Receiver<()>, health: &Health) {
    while woken.recv().is_ok() {
        let mut indexer = None;
        loop {
            if indexer.is_none() {
                match Indexer::open(store) {
                    Ok(opened) => indexer = Some(opened),
                    Err(error) => health.failed(&health.failed_opens, error),
                }
            }
            if let Some(indexer) = &indexer {
                loop {
                    match indexer.step() {
                        Ok(false) => break,
                        Ok(true) => {
                            health.writes.fetch_add(1, Relaxed);
                        }
                        Err(error) => {
                            health.failed(&health.failed_writes, error);
                            break;
                        }
                    }
                    if let Err(mpsc::TryRecvError::Disconnected) = woken.try_recv() {
                        return;
                    }
                }
            }
            // Rest; a wake meanwhile starts the next round after it.
            let (rested, mut again) = (std::time::Instant::now() + IDLE, false);
            loop {
                match woken
                    .recv_timeout(rested.saturating_duration_since(std::time::Instant::now()))
                {
                    Ok(()) => again = true,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            if !again {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_query_is_its_three_character_pieces() {
        assert_eq!(query("ab", 1), None);
        assert_eq!(
            query("abcab", 1).unwrap(),
            "\"abc\" AND \"bca\" AND \"cab\""
        );
        assert_eq!(query("a\"bc", 1).unwrap(), "\"\"\"bc\" AND \"a\"\"b\"");
        assert_eq!(query("été", 1).unwrap(), "\"été\"");
        assert_eq!(query("ab", 3), None);
        assert_eq!(query("abc", 3).unwrap(), "\"abc\"");
        assert_eq!(query("abcdef", 3).unwrap(), "\"abc\" AND \"def\"");
        assert_eq!(
            query("abcdefg", 3).unwrap(),
            "\"abc\" AND \"def\" AND \"efg\""
        );
    }
}
