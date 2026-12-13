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
        Self::authorized(bot, &self.authority)
    }
    fn authorized(bot: &Bot, authority: &[u8]) -> Result<bool> {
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
            && authority == Self::authority(bot)?)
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

const DEVICE_PAGE: &str = "WITH RECURSIVE devices(id) AS (
               SELECT min(device) FROM disk_probes INDEXED BY disk_devices WHERE head AND device>=?1 AND device<=?2
               UNION ALL
               SELECT (SELECT min(device) FROM disk_probes INDEXED BY disk_devices
                       WHERE head AND device>devices.id AND device<=?2)
               FROM devices WHERE id IS NOT NULL LIMIT ?3
             ) SELECT id FROM devices WHERE id IS NOT NULL";

// Process ids increase. Only the first of each distinct set of limits
// is runnable; the delete trigger promotes the next, even on a cascade.
const INSERT: &str =
    "INSERT INTO disk_waits(process,bot,root,folder,limits,expires,request,size,approval,confined,head)
    VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,NOT EXISTS(SELECT 1 FROM disk_waits WHERE limits=?5))";

/// SQLite's signed INTEGER holds the device's exact 64 bits. Its order
/// matters only to the cursor, not to the filesystem.
fn project(conn: &Connection, process: i64, device: u64, authority: &[u8]) -> Result<()> {
    let added = conn
        .prepare_cached(
            "INSERT INTO disk_probes(process,device,head,authority)
         SELECT process,?2,head,?3 FROM disk_waits WHERE process=?1",
        )?
        .execute(params![process, device as i64, authority])?;
    if added != 1 {
        return fail("invalid_disk_wait");
    }
    Ok(())
}

/// Schema 132 alone can already hold requests. Read each of those once,
/// leaving the original bytes in place. No copy of the store or queue in
/// memory. Reject malformed or misaccounted input before trusting it.
pub(super) fn project_waits(conn: &Connection) -> Result<()> {
    let mut statement = conn.prepare(
        "SELECT process,bot,root,folder,limits,request,size,confined,
            head=(process=(SELECT min(q.process) FROM disk_waits q WHERE q.limits=d.limits)),
            length(CAST(bot AS BLOB))+length(CAST(root AS BLOB))+length(CAST(folder AS BLOB))
            +length(CAST(limits AS BLOB))+length(CAST(request AS BLOB))
         FROM disk_waits d ORDER BY process",
    )?;
    let mut rows = statement.query([])?;
    let (mut count, mut bytes) = (0i64, 0i64);
    while let Some(row) = rows.next()? {
        let size: i64 = row.get(6)?;
        if size <= 0
            || size > QUEUE_BYTES as i64 - bytes
            || row.get::<_, i64>(9)? != size
            || !row.get::<_, bool>(8)?
        {
            return fail("invalid_disk_wait");
        }
        let process = row.get(0)?;
        let _: DiskDirectory = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let folder: DiskDirectory = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let limits: agent_client::disk::Limits = serde_json::from_str(&row.get::<_, String>(4)?)?;
        let request: DiskCommand = serde_json::from_str(&row.get::<_, String>(5)?)?;
        if !limits.valid()
            || limits.device != folder.dev
            || request.authority.len() != 32
            || request.environment.len() != 32
            || request.confined != row.get::<_, bool>(7)?
        {
            return fail("invalid_disk_wait");
        }
        project(conn, process, limits.device, &request.authority)?;
        count += 1;
        bytes += size;
    }
    let usage: Option<(i64, i64)> = conn
        .query_row(
            "SELECT pending,bytes FROM disk_usage WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if (count, bytes) != usage.unwrap_or_default() {
        return fail("invalid_disk_wait");
    }
    Ok(())
}

/// Consume in the registration savepoint or clear when the guarded
/// step fails before it. An absent marker never authorizes a process.
pub(super) fn clear_preflight(conn: &Connection, turn: i64, id: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "DELETE FROM disk_preflight WHERE audit=(
        SELECT audit FROM steps WHERE turn=? AND call_id=?)",
        )?
        .execute(params![turn, id])?
        == 1)
}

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
        step: &str,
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
        let tx = Quick::savepoint(&self.conn)?;
        if !clear_preflight(&tx, turn, step)? {
            return fail("disk_not_started");
        }
        let id = self.register_process(turn, Some(parent), call, "background", &request.command)?;
        tx.commit()?;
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
        step: &str,
        limits: agent_client::disk::Limits,
        root: &DiskDirectory,
        folder: &DiskDirectory,
        request: &DiskCommand,
        launch_until: Option<u64>,
        generation: i64,
        expected_hold: u64,
        held_until: u64,
        budget: usize,
    ) -> Result<(i64, u64)> {
        let bot = self.disk_owner(turn, generation, expected_hold)?;
        let name = &bot.name;
        if !request.valid(&bot)? {
            return fail("disk_authority_changed");
        }
        let device = limits.device;
        let (root, folder, limits, body) = (
            serde_json::to_string(root)?,
            serde_json::to_string(folder)?,
            serde_json::to_string(&limits)?,
            serde_json::to_string(request)?,
        );
        let size = root.len() + folder.len() + limits.len() + body.len() + name.len();
        let now = epoch_ms() as u64;
        // The hold began before capture. Neither enqueue nor restart
        // gives the command another hold.
        if held_until > now.saturating_add(expected_hold) {
            return fail("disk_authority_changed");
        }
        let approval = launch_until.is_some_and(|at| at <= held_until);
        let expires = held_until.min(launch_until.unwrap_or(u64::MAX));
        if expires <= now {
            return fail(if approval {
                "approval_expired"
            } else {
                "disk_hold_expired"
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
        if !clear_preflight(&tx, turn, step)? {
            return fail("disk_not_started");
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
        project(&tx, id, device, &request.authority)?;
        tx.commit()?;
        Ok((id, expires))
    }

    pub fn disk_deadline(&self) -> Result<Option<u64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT min(expires) FROM disk_waits")?
            .query_row([], |r| r.get::<_, Option<i64>>(0))?
            .map(|at| at.max(0) as u64))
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
        let row: Option<(String, Vec<u8>)> = self
            .conn
            .prepare_cached(
                "SELECT d.bot,p.authority FROM disk_probes p JOIN disk_waits d ON d.process=p.process
                 WHERE p.process=? AND p.head AND d.head AND d.confined",
            )?
            .query_row([process], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((name, authority)) = row else {
            return Ok(None);
        };
        let bot = self.inspect(&name)?;
        if !DiskCommand::authorized(&bot, &authority)? {
            return fail("disk_authority_changed");
        }
        Ok(Some((bot.settings, bot.bot_id)))
    }

    /// A finite pass across devices, not a full scan of every limit on
    /// a stalled volume. Seek to the next distinct device in the partial
    /// index. The cursor includes its lower bound so a full worker set
    /// can resume at exactly the first device not yet attempted.
    pub fn disk_devices(&self, cursor: Option<(i64, i64)>) -> Result<(Vec<i64>, i64)> {
        let (first, high) = match cursor {
            Some(cursor) => cursor,
            None => (i64::MIN, self.conn.prepare_cached(
                "SELECT coalesce(max(device),0) FROM disk_probes INDEXED BY disk_devices WHERE head"
            )?.query_row([], |row| row.get(0))?),
        };
        let mut statement = self.conn.prepare_cached(DEVICE_PAGE)?;
        let ids = statement.query_map(params![first, high, PROCESSES_PAGE], |row| row.get(0))?;
        Ok((ids.collect::<rusqlite::Result<_>>()?, high))
    }

    /// Page by ascending process id over this device's indexed heads,
    /// ending at its last id when the pass began. Never read command bodies.
    pub fn disk_candidates(&self, device: i64, after: Option<(i64, i64)>) -> Result<Page> {
        let mut page = Page {
            heads: Vec::new(),
            after: None,
        };
        let (after, until) = match after {
            Some(range) => range,
            None => (
                0,
                self.conn.query_row(
                    "SELECT coalesce(max(process),0) FROM disk_probes INDEXED BY disk_devices WHERE head AND device=?",
                    [device],
                    |r| r.get(0),
                )?,
            ),
        };
        let mut first = self.conn.prepare_cached(
            "SELECT p.process,d.root,d.folder,d.expires,d.limits,d.approval,d.confined
             FROM disk_probes p INDEXED BY disk_devices CROSS JOIN disk_waits d ON d.process=p.process
             WHERE p.head AND p.device=? AND p.process>? AND p.process<=? ORDER BY p.process LIMIT ?",
        )?;
        let mut rows = first.query(params![device, after, until, PROCESSES_PAGE])?;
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
        device: i64,
    ) -> Result<Option<DiskRun>> {
        type Row = (
            String,
            i64,
            String,
            String,
            bool,
            i64,
            bool,
            String,
            Vec<u8>,
            i64,
        );
        let mut statement = self.conn.prepare_cached(
            "SELECT d.bot,p.turn,p.call_id,d.request,d.closed IS NOT NULL,d.expires,d.approval,
                    d.limits,g.authority,g.device
             FROM disk_waits d JOIN processes p ON p.id=d.process JOIN disk_probes g ON g.process=d.process
             WHERE d.process=? AND d.head AND g.head AND p.status='running'",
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
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                ))
            })
            .optional()?;
        drop(statement);
        let Some((
            name,
            turn,
            call_id,
            bytes,
            closed,
            expires,
            approval,
            limits,
            authority,
            indexed,
        )) = row
        else {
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
        let limits: agent_client::disk::Limits = serde_json::from_str(&limits)?;
        if indexed != device
            || limits.device != device as u64
            || request.authority != authority
            || request.confined != confined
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
    fn projection_backfill_preserves_unsigned_bits_and_rejects_duplicate_pins() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        db.conn.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let mut folder = DiskDirectory::capture(&std::env::temp_dir()).unwrap();
        let mut total = 0;
        let devices = [0, i64::MAX as u64, 1 << 63, u64::MAX];
        for (n, device) in devices.into_iter().enumerate() {
            folder.dev = device;
            let path = serde_json::to_string(&folder).unwrap();
            let limits = serde_json::to_string(&agent_client::disk::Limits {
                device,
                min_free_bytes: 1,
                bytes_per_active: 1,
                max_parallel: 1,
            })
            .unwrap();
            let body = serde_json::to_string(&DiskCommand {
                command: "x".repeat(512 * 1024),
                timeout_ms: None,
                confined: true,
                model: "test".into(),
                effort: None,
                speed: None,
                authority: vec![n as u8; 32],
                environment: vec![1; 32],
            })
            .unwrap();
            let size = (2 * path.len() + limits.len() + body.len() + "test".len()) as i64;
            total += size;
            db.conn
                .execute(
                    INSERT,
                    params![
                        n as i64 + 1,
                        "test",
                        path,
                        path,
                        limits,
                        900,
                        body,
                        size,
                        false,
                        true
                    ],
                )
                .unwrap();
        }
        db.conn
            .execute("INSERT INTO disk_usage VALUES(1,4,?)", [total])
            .unwrap();
        project_waits(&db.conn).unwrap();
        for (n, device) in devices.into_iter().enumerate() {
            let (stored, pin): (i64, Vec<u8>) = db
                .conn
                .query_row(
                    "SELECT device,authority FROM disk_probes WHERE process=?",
                    [n as i64 + 1],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(stored as u64, device);
            assert_eq!(pin, vec![n as u8; 32]);
        }
        assert_eq!(
            db.disk_devices(None).unwrap().0,
            [i64::MIN, -1, 0, i64::MAX]
        );
        assert!(project_waits(&db.conn).is_err());
    }

    #[test]
    fn pages_skip_identical_limits_and_surface_deadlines_behind_them() {
        let db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(db.disk_deadline().unwrap(), None);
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
                        process, "test", dir, dir, limits, 900, "", 100, false, false
                    ],
                )
                .unwrap();
            project(&db.conn, process, device, &[0; 32]).unwrap();
        }
        for deadline in [i64::MAX, 0, -1] {
            db.conn
                .execute("UPDATE disk_waits SET expires=?", [deadline])
                .unwrap();
            assert_eq!(db.disk_deadline().unwrap(), Some(deadline.max(0) as u64));
        }
        db.conn
            .execute("UPDATE disk_waits SET expires=900", [])
            .unwrap();
        db.conn
            .execute("UPDATE disk_waits SET expires=5 WHERE process=2", [])
            .unwrap();
        assert_eq!(db.disk_deadline().unwrap(), Some(5));
        let plan = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {DEVICE_PAGE}"))
            .unwrap()
            .query_map(params![i64::MIN, i64::MAX, PROCESSES_PAGE], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter()
                .filter(|line| line.contains("SEARCH disk_probes") && line.contains("disk_devices"))
                .count()
                >= 2,
            "{plan:?}"
        );
        let (devices, high) = db.disk_devices(None).unwrap();
        assert_eq!(devices.len(), PROCESSES_PAGE as usize);
        assert_eq!(devices[0], 1000);
        // An unexamined device is inclusive; a consumed page advances.
        let last = *devices.last().unwrap();
        assert_eq!(db.disk_devices(Some((last, high))).unwrap().0[0], last);
        let (tail, _) = db
            .disk_devices(Some((last.checked_add(1).unwrap(), high)))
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
        assert_eq!(
            db.conn
                .query_row("SELECT count(*) FROM disk_probes", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            255
        );
        assert_eq!(usage(), (255, 25500));
        db.conn
            .execute_batch("ROLLBACK TO sim; RELEASE sim;")
            .unwrap();
        assert_eq!(head(), 1);
        assert_eq!(
            db.conn
                .query_row("SELECT count(*) FROM disk_probes", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            256
        );
        assert_eq!(usage(), (256, 25600));

        // Distinct limits on the same device share one lane, not one
        // attempt. A blocked stricter threshold cannot hide a later page.
        db.conn
            .execute("UPDATE disk_probes SET device=1000", [])
            .unwrap();
        let page = db.disk_candidates(1000, None).unwrap();
        assert_eq!(page.heads.len(), PROCESSES_PAGE as usize);
        let tail = db.disk_candidates(1000, page.after).unwrap();
        assert_eq!(tail.heads[0].process, 2 * PROCESSES_PAGE);
        assert_eq!(tail.after, None);

        // Discovering one stalled volume must seek over its other heads,
        // not walk them to look for a second device.
        let discovery = || {
            let mut query = db.conn.prepare(DEVICE_PAGE).unwrap();
            let ids = query
                .query_map(params![i64::MIN, i64::MAX, PROCESSES_PAGE], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(ids, [1000]);
            query.get_status(rusqlite::StatementStatus::VmStep)
        };
        let many = discovery();
        db.conn
            .execute("DELETE FROM disk_probes WHERE process<>1", [])
            .unwrap();
        let one = discovery();
        assert!(many <= one + 8, "one head {one} vs a page plus one {many}");
    }
}
