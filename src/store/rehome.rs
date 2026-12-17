//! `agent store rehome`: the store's paths follow a folder that moved.
use super::{Database, owner_lock, single_link};
use crate::{Error, Result, fail_with};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The rows a rehome rewrote, by table.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct Rehomed {
    pub bots: usize,
    pub turns: usize,
    pub messages: usize,
    pub artifacts: usize,
    pub companions: usize,
}

/// Point every path the store at `store` keeps that is `from`, or inside
/// it, at the same place under `to`, for a client that moved a folder its
/// agents use, such as the home it keeps them in. It rewrites where things
/// are: the folder of each bot, turn and message, the file a tool's output
/// was kept in, the folders a bot's settings name (`writable`, `outputs`,
/// `unix_sockets`, in a `configure` still waiting too) and a companion's
/// folder and program. What history says (prompts, tool calls, their
/// output) stays as it was written.
///
/// Offline, in one transaction, holding the store as a daemon would: a
/// daemon that has it refuses it (`store_already_owned`), and one that
/// starts meanwhile waits; a store with a second hard link is refused as a
/// daemon refuses it. An older store is migrated first, as a daemon's
/// start would. A second run changes nothing. `from` and `to` are absolute,
/// as the store keeps them (real paths), and neither is inside the other,
/// so a run can be undone by swapping them.
pub fn rehome(store: &Path, from: &Path, to: &Path) -> Result<Rehomed> {
    let (from, to) = (folder(from)?, folder(to)?);
    if Path::new(&from).starts_with(&to) || Path::new(&to).starts_with(&from) {
        return fail_with("usage", "--from and --to must not be or hold each other");
    }
    let store = std::fs::canonicalize(store).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Error::with(
            "store_not_found",
            format!("no store at {}", store.display()),
        ),
        _ => error.into(),
    })?;
    let lock = owner_lock(&store)?;
    if lock.try_lock().is_err() {
        return fail_with(
            "store_already_owned",
            "a daemon has this store open; stop it first",
        );
    }
    single_link(&store)?;
    let mut conn = Connection::open(&store)?;
    // A store from before 112 has turns its daemon's next start ends
    // rather than continues (`Database::initialize`), which knows to only
    // while the store is still that old: so it is left as it is.
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if (1..112).contains(&version) {
        return fail_with(
            "store_schema_unsupported",
            "start a daemon on this store once, then rehome it",
        );
    }
    Database::upgrade(&conn)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut rehomed = Rehomed::default();
    for (table, column, count) in [
        ("turns", "workspace", &mut rehomed.turns),
        ("messages", "workspace", &mut rehomed.messages),
        ("artifacts", "file", &mut rehomed.artifacts),
    ] {
        // As `Move::path`, in one pass over the table, a row at a time: one
        // statement that changes many rows keeps the old copy of every
        // page it changes until it ends (SQLite's statement journal),
        // gigabytes of memory on a large store. Each row keeps its rowid,
        // so the scan goes on past it.
        let mut found = tx.prepare(&format!(
            "SELECT rowid FROM {table} WHERE {column}=?1 OR substr({column},1,length(?1)+1)=?1||'/'"
        ))?;
        let mut update = tx.prepare(&format!(
            "UPDATE {table} SET {column}=?2||substr({column},length(?1)+1) WHERE rowid=?3"
        ))?;
        let mut rows = found.query([&from])?;
        while let Some(row) = rows.next()? {
            *count += update.execute((&from, &to, row.get::<_, i64>(0)?))?;
        }
    }
    let moving = Move { from, to };
    let settings = |json: Option<String>, at| match json {
        Some(json) => moving.json(&json, at, &["outputs"], SETTINGS_LISTS),
        None => Ok(None),
    };
    {
        let mut bots = tx.prepare("SELECT id,workspace,settings,configure_pending FROM bots")?;
        let mut rows = bots.query([])?;
        while let Some(row) = rows.next()? {
            let workspace = (row.get::<_, Option<String>>(1)?).and_then(|path| moving.path(&path));
            let own = settings(row.get(2)?, None)?;
            let pending = settings(row.get(3)?, Some("settings"))?;
            if workspace.is_some() || own.is_some() || pending.is_some() {
                tx.execute(
                    "UPDATE bots SET workspace=coalesce(?2,workspace),settings=coalesce(?3,settings),
                     configure_pending=coalesce(?4,configure_pending) WHERE id=?1",
                    (row.get::<_, i64>(0)?, workspace, own, pending),
                )?;
                rehomed.bots += 1;
            }
        }
    }
    {
        let mut companions = tx.prepare("SELECT name,spec FROM companions")?;
        let mut rows = companions.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(spec) =
                moving.json(&row.get::<_, String>(1)?, None, &["cwd", "command"], &[])?
            {
                tx.execute(
                    "UPDATE companions SET spec=?2 WHERE name=?1",
                    (row.get::<_, String>(0)?, spec),
                )?;
                rehomed.companions += 1;
            }
        }
    }
    tx.commit()?;
    Ok(rehomed)
}

/// The folder lists of a bot's settings.
const SETTINGS_LISTS: &[&str] = &["writable", "unix_sockets"];

/// `path` as the store spells a folder: absolute, with no `.`, doubled
/// or trailing `/`.
fn folder(path: &Path) -> Result<String> {
    let path: PathBuf = path.components().collect();
    match path.to_str() {
        Some(path) if Path::new(path).is_absolute() => Ok(path.to_owned()),
        _ => fail_with(
            "usage",
            format!("{} is not an absolute UTF-8 path", path.display()),
        ),
    }
}

/// A folder's move, from one path to the other.
struct Move {
    from: String,
    to: String,
}

impl Move {
    /// `path` under `to` if it is `from` or inside it.
    fn path(&self, path: &str) -> Option<String> {
        let rest = path.strip_prefix(&self.from)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{}{rest}", self.to))
    }

    /// The JSON object `json`, or the one under its key `at`, with the
    /// paths it holds moved: each of `paths`, and each string of `lists`.
    /// None when none moved.
    fn json(
        &self,
        json: &str,
        at: Option<&str>,
        paths: &[&str],
        lists: &[&str],
    ) -> Result<Option<String>> {
        let mut value: Value = serde_json::from_str(json)?;
        let object = match at {
            Some(key) => value.get_mut(key),
            None => Some(&mut value),
        };
        let Some(object) = object.and_then(Value::as_object_mut) else {
            return Ok(None);
        };
        let mut changed = false;
        let mut moving = |entry: &mut Value| {
            if let Some(path) = entry.as_str().and_then(|path| self.path(path)) {
                *entry = path.into();
                changed = true;
            }
        };
        for (key, entry) in object.iter_mut() {
            match entry {
                Value::Array(list) if lists.contains(&key.as_str()) => {
                    list.iter_mut().for_each(&mut moving)
                }
                _ if paths.contains(&key.as_str()) => moving(entry),
                _ => {}
            }
        }
        Ok(changed.then(|| value.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A store at this schema in a fresh folder, holding one bot of each
    /// kind of path: one inside `/h/.agent`, one in `/h/.agentx`, whose
    /// name only starts the same, and one outside.
    fn store(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-rehome-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.sqlite");
        let conn = Connection::open(&path).unwrap();
        Database::upgrade(&conn).unwrap();
        for (id, workspace) in [
            (1, "/h/.agent/worktrees/a"),
            (2, "/h/.agentx/b"),
            (3, "/src/c"),
        ] {
            let settings = json!({"writable": [workspace, "/h/.agent"], "outputs": "/h/.agent/outputs",
                "unix_sockets": ["/h/.agent/run/x.sock"], "env": {"KEEP": "/h/.agent"}});
            let pending = json!({"settings": {"writable": ["/h/.agent/w"]}});
            conn.execute(
                "INSERT INTO bots(name,id,workspace,status,provider,family,model,settings,configure_pending)
                 VALUES(?1,?2,?3,'idle','p','responses','m',?4,?5)",
                (format!("bot{id}"), id, workspace, settings.to_string(), pending.to_string()),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages(id,bot,request_id,delivery,status,text,workspace)
                 VALUES(?1,?2,'r','queue','taken','cd /h/.agent/worktrees/a',?3)",
                (id, format!("bot{id}"), workspace),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns(id,bot,status,workspace,started_ms) VALUES(?1,?2,'finished',?3,0)",
                (id, format!("bot{id}"), workspace),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO artifacts(turn,call_id,stream,data,file) VALUES(?1,'c','stdout',x'',?2)",
                (id, format!("{workspace}/out")),
            )
            .unwrap();
        }
        let spec = json!({"command": "/h/.agent/bin/helper", "args": ["/h/.agent"], "env": {}, "cwd": "/h/.agent"});
        conn.execute(
            "INSERT INTO companions(name,spec) VALUES('helper',?1)",
            [spec.to_string()],
        )
        .unwrap();
        path
    }

    fn column(path: &Path, sql: &str) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let mut statement = conn.prepare(sql).unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn run(path: &Path, from: &str, to: &str) -> Result<Rehomed> {
        rehome(path, Path::new(from), Path::new(to))
    }

    #[test]
    fn moves_every_kept_path_inside_the_folder_and_nothing_else() {
        let path = store("moves");
        let rows = run(&path, "/h/.agent/", "/h/.sonny").unwrap();
        assert_eq!(
            rows,
            Rehomed {
                bots: 3,
                turns: 1,
                messages: 1,
                artifacts: 1,
                companions: 1
            }
        );
        let moved = ["/h/.sonny/worktrees/a", "/h/.agentx/b", "/src/c"];
        for table in ["bots", "turns", "messages"] {
            let sql = format!("SELECT workspace FROM {table} ORDER BY rowid");
            assert_eq!(column(&path, &sql), moved, "{table}");
        }
        assert_eq!(
            column(&path, "SELECT file FROM artifacts ORDER BY turn"),
            moved.map(|folder| format!("{folder}/out"))
        );
        let settings: Value =
            serde_json::from_str(&column(&path, "SELECT settings FROM bots WHERE id=2")[0])
                .unwrap();
        assert_eq!(
            settings,
            json!({"writable": ["/h/.agentx/b", "/h/.sonny"], "outputs": "/h/.sonny/outputs",
                "unix_sockets": ["/h/.sonny/run/x.sock"], "env": {"KEEP": "/h/.agent"}})
        );
        assert_eq!(
            column(&path, "SELECT configure_pending FROM bots WHERE id=3")[0],
            json!({"settings": {"writable": ["/h/.sonny/w"]}}).to_string()
        );
        let spec: Value =
            serde_json::from_str(&column(&path, "SELECT spec FROM companions")[0]).unwrap();
        assert_eq!(
            spec,
            json!({"command": "/h/.sonny/bin/helper", "args": ["/h/.agent"], "env": {}, "cwd": "/h/.sonny"})
        );
        // History says what it said.
        assert_eq!(
            column(&path, "SELECT text FROM messages WHERE id=1"),
            ["cd /h/.agent/worktrees/a"]
        );
        // Done once, a second run finds nothing, and swapping undoes it.
        assert_eq!(
            run(&path, "/h/.agent", "/h/.sonny").unwrap(),
            Rehomed::default()
        );
        run(&path, "/h/.sonny", "/h/.agent").unwrap();
        assert_eq!(
            column(&path, "SELECT workspace FROM turns ORDER BY id"),
            ["/h/.agent/worktrees/a", "/h/.agentx/b", "/src/c"]
        );
    }

    #[tokio::test]
    async fn refuses_a_store_a_daemon_holds() {
        let path = store("held");
        let (store, _publications) = super::super::Store::open(&path).await.unwrap();
        let refused = run(&path, "/h/.agent", "/h/.sonny").unwrap_err();
        assert_eq!(refused.code, "store_already_owned");
        drop(store);
    }

    #[test]
    fn a_failure_changes_nothing() {
        let path = store("rollback");
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE bots SET settings='{' WHERE id=3", [])
            .unwrap();
        // The bots come after the turns, which were rewritten by then.
        assert!(run(&path, "/h/.agent", "/h/.sonny").is_err());
        assert_eq!(
            column(&path, "SELECT workspace FROM turns WHERE id=1"),
            ["/h/.agent/worktrees/a"]
        );
    }

    #[test]
    fn refuses_a_store_reached_by_a_hard_link() {
        let path = store("linked");
        let alias = path.with_extension("alias");
        std::fs::hard_link(&path, &alias).unwrap();
        for name in [&path, &alias] {
            let refused = run(name, "/h/.agent", "/h/.sonny").unwrap_err();
            assert_eq!(refused.code, "store_hard_links_unsupported");
        }
    }

    #[test]
    fn leaves_a_store_from_before_112_as_it_was() {
        let dir = std::env::temp_dir().join(format!("agent-rehome-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version=111")
            .unwrap();
        let refused = run(&path, "/h/.agent", "/h/.sonny").unwrap_err();
        assert_eq!(refused.code, "store_schema_unsupported");
        let version: i32 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 111);
    }

    #[test]
    fn refuses_folders_that_hold_each_other_or_are_relative() {
        let path = store("usage");
        for (from, to) in [
            ("/h/.agent", "/h/.agent/new"),
            ("/h/.agent/old", "/h/.agent"),
            ("/h/.agent", "/h/.agent/"),
            ("h/.agent", "/h/.sonny"),
        ] {
            assert_eq!(
                run(&path, from, to).unwrap_err().code,
                "usage",
                "{from} {to}"
            );
        }
    }
}
