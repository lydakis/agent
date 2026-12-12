//! Queued disk-intensive commands. A process with a row here has *not*
//! started. Losing the daemon after the claim, even before exec, loses
//! the process; it never puts the row back.
use super::*;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A path alone can be replaced; an inode can be reused after removal.
/// Do not queue work on a filesystem without a stable birth timestamp.
#[derive(Clone, Debug, serde::Deserialize, Serialize, PartialEq, Eq)]
pub struct DiskDirectory {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    created: std::time::SystemTime,
}

impl DiskDirectory {
    fn identify(path: &Path, file: &File) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_dir() {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            path: path.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
            created: meta.created()?,
        })
    }
    pub fn capture(path: &Path) -> std::io::Result<Self> {
        let file = open(path)?;
        Self::identify(path, &file)
    }
    pub fn reopen(&self) -> std::io::Result<File> {
        let file = open(&self.path)?;
        if &Self::identify(&self.path, &file)? != self {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok(file)
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}

/// Only the command and fixed launch context are durable. Compare a
/// digest of the bot's effective settings, including its environment;
/// never duplicate that environment in a parked handle.
#[derive(serde::Deserialize, Serialize)]
pub struct DiskCommand {
    pub command: String,
    pub timeout_ms: Option<u64>,
    pub confined: bool,
    pub model: String,
    pub effort: Option<String>,
    pub speed: Option<crate::provider::Speed>,
    pub authority: Vec<u8>,
    pub environment: Vec<u8>,
}

impl DiskCommand {
    /// Hash on a worker. Don't serialize full bot records, prices or history.
    pub fn authority(bot: &Bot) -> Result<Vec<u8>> {
        let settings = &bot.settings;
        // A step-capable declaration can delegate its own gate to
        // individual steps. Pin its authority, not its text or schema.
        let hosts = bot
            .declared
            .iter()
            .filter(|tool| tool.steps)
            .map(|tool| {
                let allowed = bot
                    .allowed
                    .as_ref()
                    .is_none_or(|tools| tools.contains(&tool.name));
                let gates = bot
                    .gates
                    .iter()
                    .filter(|gate| tool.gate_daemon_steps && bot.holds(gate, &tool.name))
                    .map(|gate| (&gate.tag, gate.expire_ms))
                    .collect::<Vec<_>>();
                (&tool.name, allowed, tool.gate_daemon_steps, gates)
            })
            .collect::<Vec<_>>();
        let shell = (
            (
                bot.bot_id,
                &bot.name,
                &bot.workspace,
                &settings.outputs,
                hosts,
            ),
            settings.sandbox,
            &settings.writable,
            &settings.unix_sockets,
            settings.network,
            &settings.domains,
            &settings.rules,
            settings.approval_policy,
            &settings.env,
            bot.gates
                .iter()
                .filter(|gate| bot.holds(gate, "shell"))
                .map(|gate| (gate.tag.clone(), gate.expire_ms))
                .collect::<Vec<_>>(),
            bot.calls("shell"),
            bot.created_by_id,
            &bot.created_by,
            bot.steps_only("shell"),
        );
        let bytes = serde_json::to_vec(&shell)?;
        Ok(
            aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes)
                .as_ref()
                .to_vec(),
        )
    }
    fn valid(&self, bot: &Bot) -> Result<bool> {
        // Host refreshes also update display and pricing settings. Only
        // a pending change to authority invalidates a queued shell.
        let pending = bot.configure_pending.as_ref().is_some_and(|change| {
            [
                "approve",
                "approver",
                "gates",
                "sets",
                "select",
                "tools",
                "allow",
                "declare",
                "workspace",
            ]
            .iter()
            .any(|key| change.get(*key).is_some())
                || [
                    "sandbox",
                    "writable",
                    "network",
                    "unix_sockets",
                    "domains",
                    "rules",
                    "approval_policy",
                    "env",
                    "outputs",
                    "steps_only",
                ]
                .iter()
                .any(|key| change["settings"].get(*key).is_some())
        });
        Ok(bot.closed_ms.is_none()
            && bot.status != "deleting"
            && !pending
            && bot.calls("shell")
            && self.authority == Self::authority(bot)?)
    }
}

pub struct DiskCandidate {
    pub process: i64,
    pub root: DiskDirectory,
    pub folder: DiskDirectory,
    pub limits: agent_client::disk::Limits,
    pub expires: i64,
    pub approval: bool,
    pub confined: bool,
}

pub struct DiskRun {
    pub turn: i64,
    pub call_id: String,
    pub bot: Bot,
    pub request: DiskCommand,
}

/// Never grow an unbounded second copy of commands while short of disk.
/// Eight MiB leaves room for ten maximum-size step arguments, rather
/// than multiplying 768 KiB by every pending slot in a large daemon.
/// This bounds live payload, not ordinary history or SQLite overhead.
const QUEUE_BYTES: usize = 8 << 20;

pub struct Page {
    pub heads: Vec<DiskCandidate>,
    pub after: Option<(i64, i64)>,
}

// Process ids increase. Only the first of each distinct set of limits
// is runnable; the delete trigger promotes the next, even on a cascade.
const INSERT: &str =
    "INSERT INTO disk_waits(process,bot,root,folder,limits,expires,request,size,approval,confined,head)
    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,NOT EXISTS(SELECT 1 FROM disk_waits WHERE limits=?5))";

impl Database {
    /// Read in the first decision job, before any gate or path lookup.
    /// Closing even a lifted call's owner revokes this generation.
    pub fn disk_generation(&self, name: &str) -> Result<i64> {
        self.conn
            .prepare_cached(
                "SELECT coalesce(last_close_cursor,0) FROM bots WHERE name=? AND closed_ms IS NULL",
            )?
            .query_row([name], |r| r.get(0))
            .optional()?
            .ok_or_else(|| Error::new("disk_authority_changed"))
    }

    /// Zero takes a different path through the launch worker. A concurrent
    /// settings change must not silently change either path into the other.
    pub fn disk_owner(&self, turn: i64, generation: i64, expected_hold: u64) -> Result<Bot> {
        let name: String = self
            .conn
            .prepare_cached(
                "SELECT t.bot FROM turns t JOIN bots b ON b.name=t.bot
             WHERE t.id=? AND coalesce(b.last_close_cursor,0)=?",
            )?
            .query_row(params![turn, generation], |r| r.get(0))
            .optional()?
            .ok_or_else(|| Error::new("disk_authority_changed"))?;
        let bot = self.inspect(&name)?;
        if bot.settings.hold_ms() != expected_hold
            || bot
                .configure_pending
                .as_ref()
                .is_some_and(|change| change["settings"].get("hold_ms").is_some())
        {
            return fail("disk_authority_changed");
        }
        Ok(bot)
    }

    /// With zero hold, register a running command only with an immediate
    /// grant. Do not overtake an existing head with identical limits.
    #[allow(clippy::too_many_arguments)]
    pub fn disk_now(
        &mut self,
        turn: i64,
        parent: &str,
        call: &str,
        limits: agent_client::disk::Limits,
        request: DiskCommand,
        approval: Option<u64>,
        generation: i64,
        available: bool,
    ) -> Result<(i64, DiskRun)> {
        let bot = self.disk_owner(turn, generation, 0)?;
        if !request.valid(&bot)? {
            return fail("disk_authority_changed");
        }
        if approval.is_some_and(|at| at <= epoch_ms() as u64) {
            return fail("approval_expired");
        }
        if !available
            || self
                .conn
                .prepare_cached("SELECT 1 FROM disk_waits WHERE limits=? LIMIT 1")?
                .exists([serde_json::to_string(&limits)?])?
        {
            return fail("disk_not_started");
        }
        let id = self.step_process_start(
            turn,
            parent,
            call,
            ProcessKind::Background,
            &request.command,
        )?;
        Ok((
            id,
            DiskRun {
                turn,
                call_id: call.to_owned(),
                bot,
                request,
            },
        ))
    }

    /// One transaction accounts for capacity, creates the handle and
    /// registers its wait. As for Registry::queue, zero removes the
    /// count ceiling. Cascading deletes release usage too.
    #[allow(clippy::too_many_arguments)]
    pub fn disk_enqueue(
        &mut self,
        turn: i64,
        parent: &str,
        call: &str,
        limits: agent_client::disk::Limits,
        root: &DiskDirectory,
        folder: &DiskDirectory,
        request: &DiskCommand,
        launch_until: Option<u64>,
        generation: i64,
        expected_hold: u64,
        budget: usize,
    ) -> Result<(i64, u64)> {
        let bot = self.disk_owner(turn, generation, expected_hold)?;
        let name = &bot.name;
        if !request.valid(&bot)? {
            return fail("disk_authority_changed");
        }
        let (root, folder, limits, body) = (
            serde_json::to_string(root)?,
            serde_json::to_string(folder)?,
            serde_json::to_string(&limits)?,
            serde_json::to_string(request)?,
        );
        let size = root.len() + folder.len() + limits.len() + body.len() + name.len();
        let now = epoch_ms() as u64;
        let held_until = now.saturating_add(bot.settings.hold_ms());
        let approval = launch_until.is_some_and(|at| at <= held_until);
        let expires = held_until.min(launch_until.unwrap_or(u64::MAX));
        if expires <= now {
            return fail(if approval {
                "approval_expired"
            } else {
                "disk_not_started"
            });
        }
        let tx = Quick::savepoint(&self.conn)?;
        if size > QUEUE_BYTES
            || tx.execute(
                "INSERT INTO disk_usage VALUES(1,1,?1) ON CONFLICT(id) DO UPDATE
                SET pending=pending+1,bytes=bytes+?1
                WHERE (?2=0 OR pending<?2) AND bytes+?1<=?3",
                params![size as i64, budget as i64, QUEUE_BYTES as i64],
            )? == 0
        {
            return fail("capacity_exhausted");
        }
        let id = self.register_process(turn, Some(parent), call, "disk", &request.command)?;
        tx.execute(
            INSERT,
            params![
                id,
                name,
                root,
                folder,
                limits,
                expires as i64,
                body,
                size as i64,
                approval,
                request.confined
            ],
        )?;
        tx.commit()?;
        Ok((id, expires))
    }

    pub fn disk_deadline(&self) -> Result<Option<u64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT min(expires) FROM disk_waits")?
            .query_row([], |r| r.get(0))?)
    }

    /// Expire in index order, including non-heads, independently of any
    /// filesystem probe or slot. Close revocations sort first.
    pub fn disk_due(&self, now: i64) -> Result<Vec<(i64, &'static str)>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT process,closed IS NOT NULL,approval FROM disk_waits
             WHERE expires<=? ORDER BY expires LIMIT ?",
        )?;
        let rows = statement.query_map(params![now, PROCESSES_PAGE], |row| {
            let why = if row.get::<_, bool>(1)? {
                "disk_authority_changed"
            } else if row.get::<_, bool>(2)? {
                "approval_expired"
            } else {
                "disk_hold_expired"
            };
            Ok((row.get(0)?, why))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Only confined candidates need a policy before a probe. Construct
    /// it from an authorized snapshot. Claim rechecks the same authority.
    pub fn disk_sandbox(&self, process: i64) -> Result<Option<(Settings, i64)>> {
        let row: Option<(String, String)> = self
            .conn
            .prepare_cached(
                "SELECT bot,request FROM disk_waits WHERE process=? AND head AND confined",
            )?
            .query_row([process], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((name, bytes)) = row else {
            return Ok(None);
        };
        let bot = self.inspect(&name)?;
        let request: DiskCommand = serde_json::from_str(&bytes)?;
        if !request.confined || !request.valid(&bot)? {
            return fail("disk_authority_changed");
        }
        Ok(Some((bot.settings, bot.bot_id)))
    }

    /// Page by ascending process id over indexed heads, ending at the
    /// last id when the sweep began. Never read waiting command bodies.
    pub fn disk_candidates(&self, after: Option<(i64, i64)>) -> Result<Page> {
        let mut page = Page {
            heads: Vec::new(),
            after: None,
        };
        let (after, until) = match after {
            Some(range) => range,
            None => (
                0,
                self.conn.query_row(
                    "SELECT coalesce(max(process),0) FROM disk_waits",
                    [],
                    |r| r.get(0),
                )?,
            ),
        };
        let mut first = self.conn.prepare_cached(
            "SELECT process,root,folder,expires,limits,approval,confined FROM disk_waits INDEXED BY disk_heads
             WHERE head AND process>? AND process<=? ORDER BY process LIMIT ?",
        )?;
        let mut rows = first.query(params![after, until, PROCESSES_PAGE])?;
        while let Some(row) = rows.next()? {
            page.heads.push(DiskCandidate {
                process: row.get(0)?,
                root: serde_json::from_str(&row.get::<_, String>(1)?)?,
                folder: serde_json::from_str(&row.get::<_, String>(2)?)?,
                expires: row.get(3)?,
                approval: row.get(5)?,
                confined: row.get(6)?,
                limits: serde_json::from_str(&row.get::<_, String>(4)?)?,
            });
        }
        if page.heads.len() == PROCESSES_PAGE as usize
            && let Some(last) = page.heads.last()
            && last.process < until
        {
            page.after = Some((last.process, until));
        }
        Ok(page)
    }

    /// Recheck owner and authority in the storage job that consumes the
    /// row and installs the live stopper. A cancellation orders either
    /// before the claim (no row) or after it (the stopper is present).
    pub fn disk_claim(
        &mut self,
        process: i64,
        environment: &[u8],
        confined: bool,
    ) -> Result<Option<DiskRun>> {
        type Row = (String, i64, String, String, bool, i64, bool);
        let mut statement = self.conn.prepare_cached(
            "SELECT d.bot,p.turn,p.call_id,d.request,d.closed IS NOT NULL,d.expires,d.approval
             FROM disk_waits d JOIN processes p ON p.id=d.process WHERE d.process=? AND p.status='running'",
        )?;
        let row: Option<Row> = statement
            .query_row([process], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .optional()?;
        drop(statement);
        let Some((name, turn, call_id, bytes, closed, expires, approval)) = row else {
            return Ok(None);
        };
        if closed {
            return fail("disk_authority_changed");
        }
        if expires <= epoch_ms() {
            return fail(if approval {
                "approval_expired"
            } else {
                "disk_hold_expired"
            });
        }
        let bot = self.inspect(&name)?;
        let request: DiskCommand = serde_json::from_str(&bytes)?;
        if request.confined != confined
            || request.environment != environment
            || !request.valid(&bot)?
        {
            return fail("disk_authority_changed");
        }
        let tx = self.conn.savepoint()?;
        tx.execute("DELETE FROM disk_waits WHERE process=?", [process])?;
        tx.execute(
            "UPDATE processes SET kind='background',started_ms=? WHERE id=?",
            params![epoch_ms(), process],
        )?;
        tx.commit()?;
        Ok(Some(DiskRun {
            turn,
            call_id,
            bot,
            request,
        }))
    }

    /// Cancel only a demonstrably unstarted command. Do not wake a
    /// closed owner by sending it an unsolicited completion.
    pub fn disk_end(
        &mut self,
        process: i64,
        owner: Option<&str>,
        why: &str,
    ) -> Result<Option<Lifted>> {
        let row: Option<(String, bool)> = self.conn
            .prepare_cached("SELECT bot,closed IS NOT NULL FROM disk_waits WHERE process=?1 AND (?2 IS NULL OR bot=?2)")?
            .query_row(params![process, owner], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((bot, closed)) = row else {
            return Ok(None);
        };
        let result = if why == "disk_hold_expired" {
            json!({"error":why,"ran":false,"retryable":true,
                "detail":"Launch hold expired before disk and process capacity were both available. Nothing ran."})
        } else {
            json!({"error":why,"ran":false,"detail":"stopped before it ran while waiting for disk"})
        };
        // No child, output files or lifted call exist yet. Release both
        // the workspace and the queue line in this savepoint, or neither.
        let tx = Quick::savepoint(&self.conn)?;
        if tx.prepare_cached(
            "UPDATE processes SET status='finished',result=?1,told=CASE WHEN ?2 THEN 0 ELSE told END
             WHERE id=?3 AND kind='disk' AND status='running'",
        )?.execute(params![result.to_string(), closed || owner.is_some(), process])? != 1 {
            return fail("invalid_process_state");
        }
        tx.prepare_cached("DELETE FROM disk_waits WHERE process=?")?
            .execute([process])?;
        tx.commit()?;
        let ready = !closed && owner.is_none() && self.tell_finished(&bot)?;
        Ok(Some(Lifted::Ended { result, ready }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_skip_identical_limits_and_surface_deadlines_behind_them() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        // Synthetic queue only: one blocked device and a page of others.
        db.conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let dir =
            serde_json::to_string(&DiskDirectory::capture(&std::env::temp_dir()).unwrap()).unwrap();
        for process in 1..=PROCESSES_PAGE * 2 {
            let device = 1000 + (process - PROCESSES_PAGE).max(0) as u64;
            let limits = serde_json::to_string(&agent_client::disk::Limits {
                device,
                min_free_bytes: 1,
                bytes_per_active: 1,
                max_parallel: 1,
            })
            .unwrap();
            db.conn
                .execute(
                    "INSERT INTO processes(id,turn,status,call_id) VALUES(?,1,'running','test')",
                    [process],
                )
                .unwrap();
            db.conn
                .execute(
                    INSERT,
                    params![
                        process,
                        "test",
                        dir,
                        dir,
                        limits,
                        900,
                        "",
                        100,
                        false,
                        false,
                        device as i64
                    ],
                )
                .unwrap();
        }
        db.conn
            .execute("UPDATE disk_waits SET expires=5 WHERE process=2", [])
            .unwrap();
        assert_eq!(db.disk_deadline().unwrap(), Some(5));
        let (devices, high) = db.disk_devices(None).unwrap();
        assert_eq!(devices.len(), PROCESSES_PAGE as usize);
        assert_eq!(devices[0], 1000);
        let (tail, _) = db
            .disk_devices(Some((*devices.last().unwrap(), high)))
            .unwrap();
        assert_eq!(tail, [1000 + PROCESSES_PAGE]);
        assert_eq!(
            db.disk_candidates(tail[0], None).unwrap().heads[0].process,
            2 * PROCESSES_PAGE
        );
        let page = db.disk_candidates(1000, None).unwrap();
        assert_eq!(page.heads.len(), 1);
        assert_eq!(page.heads[0].process, 1);
        assert_eq!(page.after, None);
        assert!(db.disk_due(4).unwrap().is_empty());
        assert_eq!(db.disk_due(5).unwrap(), vec![(2, "disk_hold_expired")]);

        db.conn
            .execute_batch(
                "PRAGMA foreign_keys=ON;
            INSERT INTO disk_usage VALUES(1,256,25600);
            SAVEPOINT sim; DELETE FROM processes WHERE id=1;",
            )
            .unwrap();
        let head = || db.disk_candidates(1000, None).unwrap().heads[0].process;
        let usage = || {
            db.conn
                .query_row("SELECT pending,bytes FROM disk_usage", [], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .unwrap()
        };
        assert_eq!(head(), 2);
        assert_eq!(usage(), (255, 25500));
        db.conn
            .execute_batch("ROLLBACK TO sim; RELEASE sim;")
            .unwrap();
        assert_eq!(head(), 1);
        assert_eq!(usage(), (256, 25600));

        // Distinct limits on the same device share one lane, not one
        // attempt. A blocked stricter threshold cannot hide a later page.
        db.conn
            .execute("UPDATE disk_waits SET device=1000", [])
            .unwrap();
        let page = db.disk_candidates(1000, None).unwrap();
        assert_eq!(page.heads.len(), PROCESSES_PAGE as usize);
        let tail = db.disk_candidates(1000, page.after).unwrap();
        assert_eq!(tail.heads[0].process, 2 * PROCESSES_PAGE);
        assert_eq!(tail.after, None);
    }
}
