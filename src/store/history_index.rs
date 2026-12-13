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
//! characters of a query, folding case at least as far as a search does,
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
use std::sync::mpsc;
use std::time::Duration;

/// The index's layout. A file with another is built again from the start:
/// layout 1 asked FTS5 to merge every part into one, which a busy store can
/// leave stuck with too many parts to write another.
const VERSION: i32 = 2;
/// View bytes indexed in one write of the index file.
const STEP_BYTES: usize = 4 << 20;
/// The least time between two rounds of indexing, and how long the index
/// stays open after one for the next.
const IDLE: Duration = Duration::from_secs(1);

/// The index file of the store at `store`.
pub fn path(store: &Path) -> PathBuf {
    let mut path = store.as_os_str().to_os_string();
    path.push("-index");
    path.into()
}

/// `base` with `end` after it, byte for byte.
fn named(base: &Path, end: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(end);
    name.into()
}

/// Whether `place` is absent: only `NotFound` says so. Anything else
/// found, or a look that fails otherwise, is `None` (unknown).
fn absent(place: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(place) {
        Ok(_) => Some(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

/// Whether the store at `store` may open its index as it opens, after
/// moving aside one SQLite can't read (its header damaged), or the WAL or
/// shared memory left of one without its file. They go together into a
/// folder made for them alone, `STORE-index.damaged-N`, kept as they were,
/// and a fresh index is built in their place.
///
/// While they move, `STORE-index.aside` records the store (its device and
/// inode) and the folder; one found as the store opens is finished first,
/// so a set is never split. A record that isn't this store's own regular
/// file naming a folder of the store's owner, a part that isn't a regular
/// file of the store's owner (a healthy index's too), a destination
/// already taken, a look that fails, or a move that fails leaves
/// everything where it is, modes included, and the index unopened: no
/// fresh index beside what is left, and searches walk.
pub(super) fn set_aside_if_damaged(store: &Path) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let index = path(store);
    let parts = ["-wal", "-shm", ""].map(|end| named(&index, end));
    let record = named(&index, ".aside");
    let Ok(found) = std::fs::metadata(store) else {
        return false;
    };
    let (owner, this) = (found.uid(), format!("{} {}", found.dev(), found.ino()));
    let private = |place: &Path, mode| {
        std::fs::set_permissions(place, std::fs::Permissions::from_mode(mode)).is_ok()
    };
    // Each step is on disk before the next: a record never outlives a
    // crash without its folder, nor its removal come back after one.
    let beside = match index.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let synced = |dir: &Path| {
        std::fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .is_ok()
    };
    let aside = match absent(&record) {
        None => return false,
        // A move a stop cut short: finish it, if it is plainly this one's.
        Some(false) => {
            // Never a link, and never a wait on a pipe: what is opened is
            // what is checked.
            let Ok(mut file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&record)
            else {
                return false;
            };
            let Ok(found) = file.metadata() else {
                return false;
            };
            if !found.is_file() || found.uid() != owner {
                return false;
            }
            // A record is one short line; anything longer isn't one.
            let mut text = String::new();
            if std::io::Read::read_to_string(&mut std::io::Read::take(&mut file, 64), &mut text)
                .is_err()
            {
                return false;
            }
            let Some((store_was, n)) = text.strip_suffix('\n').and_then(|t| t.rsplit_once(' '))
            else {
                return false;
            };
            let Ok(n) = n.parse::<u64>() else {
                return false;
            };
            if store_was != this {
                return false;
            }
            let aside = named(&index, &format!(".damaged-{n}"));
            let folder = std::fs::symlink_metadata(&aside);
            if !folder.is_ok_and(|folder| folder.is_dir() && folder.uid() == owner) {
                return false;
            }
            aside
        }
        Some(true) => {
            // Each part is absent or a regular file of the store's owner
            // before the index opens and is made the owner's alone.
            let ours = |place: &Path| match std::fs::symlink_metadata(place) {
                Ok(found) => found.is_file() && found.uid() == owner,
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            };
            match std::fs::symlink_metadata(&index) {
                // A link or anything else not plainly the owner's file is
                // never opened (see `attach`), nor its mode changed.
                Ok(found) if !found.is_file() || found.uid() != owner => return false,
                Ok(_) => {
                    // Immutable: the look makes no WAL or shared memory. A
                    // path SQLite can't be given as a URI is left as it is.
                    let Some(uri) = index.to_str() else {
                        return parts.iter().all(|part| ours(part));
                    };
                    let uri = uri
                        .replace('%', "%25")
                        .replace('?', "%3f")
                        .replace('#', "%23");
                    let read = Connection::open_with_flags(
                        format!("file:{uri}?immutable=1"),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                            | rusqlite::OpenFlags::SQLITE_OPEN_URI,
                    )
                    .and_then(|conn| {
                        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
                    });
                    if !read.is_err_and(|error| {
                        matches!(
                            error.sqlite_error_code(),
                            Some(
                                rusqlite::ErrorCode::NotADatabase
                                    | rusqlite::ErrorCode::DatabaseCorrupt
                            )
                        )
                    }) {
                        return parts.iter().all(|part| ours(part));
                    }
                }
                // No index: made fresh, unless a WAL or shared memory is left.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match (absent(&parts[0]), absent(&parts[1])) {
                        (Some(true), Some(true)) => return true,
                        (Some(_), Some(_)) => {}
                        _ => return false,
                    }
                }
                Err(_) => return false,
            }
            let mut n = 1u64;
            let aside = loop {
                let aside = named(&index, &format!(".damaged-{n}"));
                match std::fs::DirBuilder::new().mode(0o700).create(&aside) {
                    Ok(()) if synced(&beside) => break aside,
                    Ok(()) => return false,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                    Err(_) => return false,
                }
            };
            // Written whole in the new folder, a file made there alone, then
            // linked to its name, which must still be free: a stop midway
            // leaves no record, never part of one, and nothing else is
            // opened or replaced.
            let draft = aside.join(record.file_name().unwrap_or_default());
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&draft)
                .and_then(|mut file| {
                    std::io::Write::write_all(&mut file, format!("{this} {n}\n").as_bytes())?;
                    file.sync_all()
                })
                .and_then(|()| std::fs::hard_link(&draft, &record))
                .and_then(|()| std::fs::remove_file(&draft));
            if written.is_err() || !synced(&beside) {
                return false;
            }
            aside
        }
    };
    // The store's user's alone, as the index was meant to be, before
    // anything moves in: what it holds is conversation text.
    if !private(&aside, 0o700) {
        return false;
    }
    // The file last: until it moves, the set stays readable as #1815 reads it.
    for part in &parts {
        let found = match std::fs::symlink_metadata(part) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
            Ok(found) => found,
        };
        let Some(name) = part.file_name() else {
            return false;
        };
        let to = aside.join(name);
        if !found.is_file()
            || found.uid() != owner
            || absent(&to) != Some(true)
            || !private(part, 0o600)
            || std::fs::rename(part, &to).is_err()
        {
            return false;
        }
    }
    synced(&aside) && synced(&beside) && std::fs::remove_file(&record).is_ok() && synced(&beside)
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
pub(super) fn indexed_to(conn: &Connection) -> Result<Option<i64>> {
    let attached = conn
        .prepare_cached("SELECT 1 FROM pragma_database_list WHERE name='history_index'")?
        .exists([])?;
    // The file is made into an index by the indexer, after readers attach it.
    if !attached
        || !conn
            .prepare_cached("SELECT 1 FROM history_index.sqlite_schema WHERE name='progress'")?
            .exists([])?
    {
        return Ok(None);
    }
    Ok(conn
        .prepare_cached("SELECT indexed_to FROM history_index.progress")?
        .query_row([], |r| r.get(0))
        .optional()?)
}

/// The FTS5 query that finds the items holding `query`: each of its
/// three-character pieces, quoted. None under three characters.
pub(super) fn query(query: &str) -> Option<String> {
    let chars: Vec<char> = query.chars().collect();
    let mut pieces: Vec<String> = chars
        .windows(3)
        .map(|w| format!("\"{}\"", w.iter().collect::<String>().replace('"', "\"\"")))
        .collect();
    pieces.sort();
    pieces.dedup();
    (!pieces.is_empty()).then(|| pieces.join(" AND "))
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
        let ahead = version == VERSION && {
            let indexed: i64 =
                conn.query_row("SELECT indexed_to FROM history_index.progress", [], |r| {
                    r.get(0)
                })?;
            indexed >= super::db::next_node(&conn)?
        };
        if version != VERSION || ahead {
            conn.execute_batch(&format!(
                "BEGIN;
                 DROP TABLE IF EXISTS history_index.trigrams;
                 DROP TABLE IF EXISTS history_index.progress;
                 CREATE VIRTUAL TABLE history_index.trigrams USING fts5(view,
                    content='', tokenize='trigram', detail=none);
                 CREATE TABLE history_index.progress(
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    indexed_to INTEGER NOT NULL);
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

/// The thread keeping a store's index; it stops when this is dropped.
pub(super) struct Running(Option<(mpsc::SyncSender<()>, std::thread::JoinHandle<()>)>);

impl Running {
    /// No index kept: the store left it unopened.
    pub fn none() -> Self {
        Self(None)
    }

    /// Start keeping the index of the store at `store`, whose index file
    /// exists already with the store's own permissions. It indexes what the
    /// store holds now, then what each [`Running::wake`] brings. Each write
    /// of the index is counted in `counters` as `history_index`, failed or
    /// not, so `stats` shows an index that cannot be written.
    pub fn start(store: PathBuf, counters: std::sync::Arc<super::Counters>) -> Result<Self> {
        let (wake, woken) = mpsc::sync_channel(1);
        let _ = wake.try_send(());
        let thread = std::thread::Builder::new()
            .name("agent-history-index".into())
            .spawn(move || keep(&store, &woken, &counters))?;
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
/// holds no connection for it and does nothing on a timer. A step that
/// fails (a busy or full disk) is tried again in the next round.
fn keep(store: &Path, woken: &mpsc::Receiver<()>, counters: &super::Counters) {
    while woken.recv().is_ok() {
        let mut indexer = None;
        loop {
            if indexer.is_none() {
                indexer = Indexer::open(store).ok();
            }
            if let Some(indexer) = &indexer {
                loop {
                    let started = std::time::Instant::now();
                    let stepped = indexer.step();
                    if let Ok(false) = stepped {
                        break;
                    }
                    counters.record("history_index", None, started, started, stepped.is_err());
                    if stepped.is_err() {
                        break;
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
        assert_eq!(query("ab"), None);
        assert_eq!(query("abcab").unwrap(), "\"abc\" AND \"bca\" AND \"cab\"");
        assert_eq!(query("a\"bc").unwrap(), "\"\"\"bc\" AND \"a\"\"b\"");
        assert_eq!(query("été").unwrap(), "\"été\"");
    }
}
