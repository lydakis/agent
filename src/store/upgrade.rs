//! How far a store's upgrade has come, for the clients that wait on it: a
//! daemon stops for as long as it takes, and says so as it goes.
//!
//! What makes an upgrade long is an index new to the store, which SQLite
//! builds by reading its whole table. A build is one statement, so what it
//! has done is counted in SQLite's own operations, against what building
//! the same index over a sample of the rows took. Reading is what it waits
//! on, so of several indexes each counts by the size of its table.
use super::db::Database;
use crate::Result;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering::Relaxed},
};
use std::time::{Duration, Instant};

/// The rows of a table one build is measured on.
const SAMPLE: i64 = 1000;

/// SQLite's operations between two counts of them: a sample's build is a
/// few thousand.
const COUNTED: u8 = 50;

/// An upgrade as the daemon opening the store makes it, read by whoever
/// tells the clients that wait.
#[derive(Default)]
pub struct Upgrade {
    /// The schema it began from, and when.
    began: Mutex<Option<(i32, Instant)>>,
    /// The indexes being built, in order: empty while there is no telling.
    builds: Mutex<Vec<Build>>,
    /// The operations done, of those `builds` take.
    done: Arc<AtomicU64>,
}

/// What building an index takes: SQLite's operations, and the bytes of the
/// table it reads.
struct Build {
    operations: u64,
    bytes: u64,
}

impl Upgrade {
    /// The upgrade as a `starting` line tells it: none when the store
    /// needs none. `percent` is there only while indexes are built.
    pub fn json(&self) -> Option<serde_json::Value> {
        let (from, since) = (*self.began.lock().unwrap_or_else(|e| e.into_inner()))?;
        let mut told = serde_json::json!({"from": from, "to": Database::SCHEMA,
            "elapsed_ms": since.elapsed().as_millis() as u64});
        let builds = self.builds.lock().unwrap_or_else(|e| e.into_inner());
        let mut left = self.done.load(Relaxed);
        let (mut read, mut all) = (0.0, 0.0);
        for build in builds.iter() {
            let done = left.min(build.operations);
            left -= done;
            read += build.bytes as f64 * done as f64 / build.operations as f64;
            all += build.bytes as f64;
        }
        if all > 0.0 {
            // An estimate can fall short; only `ready` says it is done.
            told["percent"] = ((read / all * 100.0) as u64).min(99).into();
        }
        Some(told)
    }

    /// Counts the operations of `conn`, until [`Upgrade::end`].
    pub(super) fn begin(&self, conn: &mut Connection, from: i32) -> Result<()> {
        *self.began.lock().unwrap_or_else(|e| e.into_inner()) = Some((from, Instant::now()));
        let done = self.done.clone();
        conn.progress_handler(
            COUNTED.into(),
            Some(move || {
                done.fetch_add(COUNTED.into(), Relaxed);
                false
            }),
        )?;
        Ok(())
    }

    /// The indexes `conn`'s store lacks are built from here to
    /// [`Upgrade::indexed`].
    pub(super) fn indexing(&self, conn: &Connection) -> Result<()> {
        let builds = (missing(conn)?.iter())
            .filter_map(|index| self.measure(conn, index).transpose())
            .collect::<Result<_>>()?;
        self.done.store(0, Relaxed);
        *self.builds.lock().unwrap_or_else(|e| e.into_inner()) = builds;
        Ok(())
    }

    pub(super) fn indexed(&self) {
        (self.builds.lock().unwrap_or_else(|e| e.into_inner())).clear();
    }

    pub(super) fn end(&self, conn: &mut Connection) -> Result<()> {
        Ok(conn.progress_handler(0, None::<fn() -> bool>)?)
    }

    /// About what building `index` takes, told from building it over a
    /// random [`SAMPLE`] of its table's IDs: none for an empty table. Rows
    /// deleted leave gaps in the IDs, which the sample meets as often as
    /// the table has them.
    fn measure(&self, conn: &Connection, index: &Index) -> Result<Option<Build>> {
        let Index { table, of, names } = index;
        let columns: Vec<String> = (conn.prepare("SELECT name FROM pragma_table_info(?1)")?)
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // An item can be megabytes: only what the index names is copied,
        // and a length is read without its value.
        let bytes: Vec<String> = (columns.iter())
            .map(|column| format!("ifnull(octet_length(\"{column}\"),0)"))
            .collect();
        let (first, last): (Option<i64>, Option<i64>) = conn.query_row(
            &format!("SELECT (SELECT MIN(rowid) FROM {table}),(SELECT MAX(rowid) FROM {table})"),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (Some(first), Some(last)) = (first, last) else {
            return Ok(None);
        };
        let ids = last - first + 1;
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE sampled AS SELECT {},{} AS \"row bytes\" FROM main.{table} WHERE rowid IN (
                WITH RECURSIVE at(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM at WHERE i<{SAMPLE}-1)
                SELECT {first}+abs(random()%{ids}) FROM at)",
            names.join(","),
            bytes.join("+")
        ))?;
        let before = self.done.load(Relaxed);
        conn.execute_batch(&format!("CREATE INDEX temp.sampling ON sampled{of}"))?;
        let took = self.done.load(Relaxed) - before;
        let bytes: i64 = conn.query_row(
            "SELECT ifnull(SUM(\"row bytes\"),0) FROM temp.sampled",
            [],
            |r| r.get(0),
        )?;
        conn.execute_batch("DROP TABLE temp.sampled")?;
        let all = |sampled: u64| (sampled * ids.max(SAMPLE) as u64 / SAMPLE as u64).max(1);
        Ok(Some(Build {
            operations: all(took),
            bytes: all(bytes as u64),
        }))
    }
}

/// How many places of a table its reading is timed at, and the IDs read in
/// a row at each.
const PLACES: usize = 10;
const RUN: i64 = 1000;
const SAMPLED: f64 = PLACES as f64 * RUN as f64;

/// About how long a daemon of this build would take to upgrade the store
/// at `path`, told from the store as it is with nothing written: its
/// schema, and none for one that needs no upgrade.
///
/// What is timed, at random places, is what an upgrade waits on: for each
/// new index, reading its table and building it; and for the copy taken
/// before a step that does more than add (copied, checked and packed), or
/// for a rewrite of the file, reading the whole store three times.
pub fn estimate(path: &Path) -> Result<(i32, Duration)> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let from: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if from == 0 || from >= Database::SCHEMA {
        return Ok((from, Duration::ZERO));
    }
    conn.execute_batch("PRAGMA temp_store=MEMORY")?;
    let mut takes = Duration::ZERO;
    for index in missing(&conn)? {
        takes += reading(&conn, &index.table, "COUNT(*)")? + building(&conn, &index)?;
    }
    let rewritten = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))? != 2;
    let passes = 3 * (u32::from(!Database::only_adds(from)) + u32::from(rewritten));
    if passes > 0 {
        let mut tables = conn.prepare(
            "SELECT t.name,(SELECT group_concat('MAX(\"'||name||'\")') FROM pragma_table_info(t.name))
             FROM pragma_table_list t
             WHERE t.schema='main' AND t.type='table' AND NOT t.wr AND t.name NOT LIKE 'sqlite_%'",
        )?;
        let tables = tables.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        for table in tables {
            let (table, every): (String, String) = table?;
            takes += reading(&conn, &table, &every)? * passes;
        }
    }
    Ok((from, takes))
}

/// How many IDs `table` spans, and [`PLACES`] random ones of its rows:
/// none for an empty table.
fn places(conn: &Connection, table: &str) -> Result<Option<(i64, Vec<i64>)>> {
    let (first, last): (Option<i64>, Option<i64>) = conn.query_row(
        &format!("SELECT (SELECT MIN(rowid) FROM {table}),(SELECT MAX(rowid) FROM {table})"),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(None);
    };
    let ids = last - first + 1;
    let mut place = conn.prepare(&format!(
        "SELECT rowid FROM {table} WHERE rowid>=?1+abs(random()%?2) ORDER BY rowid LIMIT 1"
    ))?;
    let places = (0..PLACES)
        .map(|_| place.query_row([first, (ids - RUN).max(1)], |r| r.get(0)))
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some((ids, places)))
}

/// What `took` for a [`RUN`] at each of [`PLACES`] takes for all `ids`.
fn whole(took: Duration, ids: i64) -> Duration {
    took.mul_f64(ids.max(RUN) as f64 / SAMPLED)
}

/// About how long reading `what` of every row of `table` takes.
fn reading(conn: &Connection, table: &str, what: &str) -> Result<Duration> {
    let Some((ids, places)) = places(conn, table)? else {
        return Ok(Duration::ZERO);
    };
    let mut run = conn.prepare(&format!(
        "SELECT {what} FROM {table} NOT INDEXED WHERE rowid BETWEEN ?1 AND ?1+{RUN}-1"
    ))?;
    // The places are found before: a build finds its way into the table
    // only once.
    let began = Instant::now();
    for at in places {
        run.query_row([at], |_| Ok(()))?;
    }
    Ok(whole(began.elapsed(), ids))
}

/// About how long building `index` takes past reading its table: sorting
/// its rows, so more for each the more there are, and writing them.
fn building(conn: &Connection, index: &Index) -> Result<Duration> {
    let Index { table, of, names } = index;
    let Some((ids, places)) = places(conn, table)? else {
        return Ok(Duration::ZERO);
    };
    // A column the upgrade adds holds nothing yet.
    let has: Vec<String> = (conn.prepare("SELECT name FROM pragma_table_info(?1)")?)
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let held: Vec<&str> = (names.iter())
        .map(|name| if has.contains(name) { name } else { "NULL" })
        .collect();
    conn.execute_batch(&format!("CREATE TEMP TABLE sampled({})", names.join(",")))?;
    let mut copy = conn.prepare(&format!(
        "INSERT INTO temp.sampled SELECT {} FROM main.{table} NOT INDEXED
         WHERE rowid BETWEEN ?1 AND ?1+{RUN}-1",
        held.join(",")
    ))?;
    for at in places {
        copy.execute([at])?;
    }
    let began = Instant::now();
    conn.execute_batch(&format!("CREATE INDEX temp.sampling ON sampled{of}"))?;
    let took = began.elapsed();
    conn.execute_batch("DROP TABLE temp.sampled")?;
    let deeper = ((ids as f64).ln() / SAMPLED.ln()).max(1.0);
    Ok(whole(took, ids).mul_f64(deeper))
}

/// An index this schema has: its table, what follows the table's name in
/// the statement that makes it, and the table's columns named there.
struct Index {
    table: String,
    of: String,
    names: Vec<String>,
}

/// The indexes of this schema that `conn`'s store lacks on tables it has,
/// told from a new store. One on a table with no rowid is left out: those
/// are small.
fn missing(conn: &Connection) -> Result<Vec<Index>> {
    let mut lacks = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list(?1) WHERE schema='main' AND NOT wr)
            AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?2)",
    )?;
    let mut missing = Vec::new();
    for [name, table, of, names] in Database::indexes()? {
        if lacks.query_row([&table, &name], |r| r.get(0))? {
            let names = names.split(',').map(str::to_owned).collect();
            missing.push(Index { table, of, names });
        }
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Events with half their IDs gone, and audit rows a tenth of which an
    /// index of the script steps holds: what the build of their indexes
    /// takes is told ahead to within a fifth, past any luck of the sample.
    #[test]
    fn what_new_indexes_take_is_told_ahead() {
        let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let conn = db.connection();
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<40000)
             INSERT INTO events(id,bot,turn,kind,data) SELECT i,'a',i/9,'text','{}' FROM n;
             DELETE FROM events WHERE id%7<4 AND id>5000;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<30000)
             INSERT INTO audit(id,at_ms,bot_id,bot,turn,call_id,step,tool,approved,access,outcome,preview)
             SELECT i,0,1,'a',i/9,'c',iif(i%10,NULL,'s'),'shell','','','','' FROM n;
             DROP INDEX events_kind_bot_cursor; DROP INDEX audit_steps;",
        )
        .unwrap();
        let upgrade = Upgrade::default();
        assert_eq!(upgrade.json(), None);
        upgrade.begin(conn, 136).unwrap();
        assert!(upgrade.json().unwrap().get("percent").is_none());
        upgrade.indexing(conn).unwrap();
        assert_eq!(upgrade.json().unwrap()["percent"], 0);
        conn.execute_batch(
            "CREATE INDEX events_kind_bot_cursor ON events(kind,id,bot);
             CREATE INDEX audit_steps ON audit(turn,call_id,step) WHERE step IS NOT NULL;",
        )
        .unwrap();
        let done = upgrade.done.load(Relaxed);
        let all: u64 = (upgrade.builds.lock().unwrap().iter())
            .map(|build| build.operations)
            .sum();
        assert!(done.abs_diff(all) * 5 < all, "{done} of {all}");
        upgrade.indexed();
        let told = upgrade.json().unwrap();
        assert_eq!(
            (&told["from"], &told["to"]),
            (&136.into(), &Database::SCHEMA.into())
        );
        assert!(told.get("percent").is_none());
    }

    /// A store of this schema needs no upgrade; an older one's is told with
    /// nothing written, an index on a column still to be added included,
    /// and more for a step that needs a copy.
    #[test]
    fn an_upgrade_is_estimated_from_the_store_as_it_is() {
        let path = std::env::temp_dir().join(format!("agent-estimate-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let conn = db.connection();
        assert_eq!(estimate(&path).unwrap(), (Database::SCHEMA, Duration::ZERO));
        // Rows long enough that a copy, which reads them whole, takes many
        // times what the indexes do.
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO events(id,bot,turn,kind,data)
                 SELECT i,'a',i/9,'text',hex(zeroblob(8192)) FROM n;
             DROP INDEX events_kind_bot_cursor; DROP INDEX events_message;
             DROP INDEX events_in_line; ALTER TABLE events DROP COLUMN message;
             PRAGMA user_version=136;",
        )
        .unwrap();
        // The fastest of a few: a pause on a busy machine only adds.
        let estimated = || (0..5).map(|_| estimate(&path).unwrap()).min().unwrap();
        let (from, adds) = estimated();
        assert_eq!(from, 136);
        assert!(adds > Duration::ZERO);
        conn.execute_batch("PRAGMA user_version=113;").unwrap();
        let (_, copies) = estimated();
        assert!(copies > adds, "{copies:?} after {adds:?}");
        drop(db);
        let _ = std::fs::remove_file(&path);
    }

    /// Every index of a store is one whose build can be told ahead.
    #[test]
    fn every_index_is_measured() {
        let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let conn = db.connection();
        assert!(missing(conn).unwrap().is_empty());
        let indexes: Vec<String> = (conn.prepare(
            "SELECT i.name FROM sqlite_master i JOIN pragma_table_list t ON t.name=i.tbl_name
             WHERE i.type='index' AND i.sql IS NOT NULL AND t.schema='main' AND NOT t.wr",
        ))
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA ignore_check_constraints=ON;")
            .unwrap();
        for index in &indexes {
            conn.execute_batch(&format!("DROP INDEX {index}")).unwrap();
        }
        let missing = missing(conn).unwrap();
        assert_eq!(missing.len(), indexes.len());
        let upgrade = Upgrade::default();
        for index in &missing {
            // A row in its table, whatever it holds.
            let columns: Vec<String> = (conn.prepare("SELECT name FROM pragma_table_info(?1)"))
                .unwrap()
                .query_map([&index.table], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let values = vec!["1"; columns.len()].join(",");
            conn.execute_batch(&format!(
                "INSERT OR IGNORE INTO {} VALUES({values})",
                index.table
            ))
            .unwrap();
            assert!(upgrade.measure(conn, index).unwrap().is_some());
            assert!(building(conn, index).unwrap() > Duration::ZERO);
        }
    }
}
