//! A controller can reserve an idle bot's workspace before it makes
//! that workspace unavailable. The writer chooses the order between
//! reservation and admission. Only a matching release lets the bot run.
use super::*;
use std::{
    collections::BTreeSet,
    ops::Bound::{Excluded, Included, Unbounded},
    path::{Path, PathBuf},
};

/// Both names of the binding are checked. The bot may work below the
/// root a controller is responsible for. Neither path is resolved on
/// the storage thread: they must match the stored real path exactly.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceClaim {
    pub bot: String,
    pub bot_id: i64,
    pub workspace: String,
    pub root: String,
    pub request_id: String,
}

/// Writer only. No entry per bot, just per outstanding reservation.
/// Reloaded with the waiting counts at open and on a transaction rollback.
#[derive(Default)]
pub(super) struct Holds {
    owners: HashMap<i64, i64>,
    roots: BTreeSet<PathBuf>,
}

impl Holds {
    pub(super) fn load(conn: &Connection) -> Result<Self> {
        let mut holds = Self::default();
        let mut statement =
            conn.prepare("SELECT bot_id,generation,root FROM workspace_holds WHERE generation>0")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            holds.owners.insert(row.get(0)?, row.get(1)?);
            holds.roots.insert(PathBuf::from(row.get::<_, String>(2)?));
        }
        Ok(holds)
    }

    #[inline]
    pub(super) fn generation(&self, id: i64) -> Option<i64> {
        if self.owners.is_empty() {
            return None;
        }
        self.owners.get(&id).copied()
    }

    /// Roots are disjoint, ordered by component. An ancestor can only
    /// be the preceding root, a descendant the following one. Checked
    /// only when a binding is made or changed.
    pub(super) fn allow(&self, workspace: Option<&str>) -> Result<()> {
        let Some(path) = workspace.map(Path::new) else {
            return Ok(());
        };
        if !self.roots.is_empty()
            && (self
                .roots
                .range::<Path, _>((Unbounded, Included(path)))
                .next_back()
                .is_some_and(|root| path.starts_with(root))
                || self
                    .roots
                    .range::<Path, _>((Excluded(path), Unbounded))
                    .next()
                    .is_some_and(|root| root.starts_with(path)))
        {
            return fail("workspace_held");
        }
        Ok(())
    }
}

// Each ancestor and the entire subtree are index seeks. Pending messages
// and unfinished turns that use their bot's current binding need no index
// entry: a move freezes a running turn's old binding. A lifted approval
// or unanswered client call is owned either by that turn or by a live
// process. The processes index also covers handles outliving their turn.
fn exclusive(conn: &Connection, id: i64, root: &str) -> Result<()> {
    if conn.prepare_cached(
        "SELECT 1 FROM workspace_processes INDEXED BY workspace_paths WHERE workspace IS NULL LIMIT 1"
    )?.exists([])? {
        return fail_with("workspace_unknown", "a running command's original folder is unknown");
    }
    let mut parents = conn.prepare_cached(
        "SELECT 1 FROM bots INDEXED BY workspace_owners
             WHERE workspace=?1 AND id<>?2
         UNION ALL SELECT 1 FROM messages INDEXED BY workspace_messages
             WHERE workspace=?1 AND status IN ('ready','queued','attached')
         UNION ALL SELECT 1 FROM turns INDEXED BY workspace_turns
             WHERE workspace=?1 AND finished_ms IS NULL
         UNION ALL SELECT 1 FROM workspace_processes INDEXED BY workspace_paths
             WHERE workspace=?1 LIMIT 1",
    )?;
    for ancestor in Path::new(root).ancestors() {
        if parents.exists(params![ancestor.to_str(), id])? {
            return fail("workspace_in_use");
        }
    }
    // '/' immediately precedes '0' in SQLite's BINARY collation.
    if conn
        .prepare_cached(
            "SELECT 1 FROM bots INDEXED BY workspace_owners
             WHERE workspace>=?1 AND workspace<?2 AND id<>?3
         UNION ALL SELECT 1 FROM messages INDEXED BY workspace_messages
             WHERE workspace>=?1 AND workspace<?2 AND status IN ('ready','queued','attached')
         UNION ALL SELECT 1 FROM turns INDEXED BY workspace_turns
             WHERE workspace>=?1 AND workspace<?2 AND finished_ms IS NULL
         UNION ALL SELECT 1 FROM workspace_processes INDEXED BY workspace_paths
             WHERE workspace>=?1 AND workspace<?2 LIMIT 1",
        )?
        .exists(params![format!("{root}/"), format!("{root}0"), id])?
    {
        return fail("workspace_in_use");
    }
    Ok(())
}

impl Database {
    /// Take or recover a reservation. Idempotent for this binding and
    /// request while held; a later reservation always has a new generation.
    pub fn workspace_hold(&mut self, claim: &WorkspaceClaim) -> Result<i64> {
        if let Some(generation) = self.workspace_check(claim)? {
            return Ok(generation);
        }
        let WorkspaceClaim {
            bot_id,
            root,
            request_id,
            ..
        } = claim;
        let generation = self.conn.prepare_cached(
            "INSERT INTO workspace_holds(bot_id,root,request_id) VALUES(?,?,?) RETURNING generation")?
            .query_row(params![bot_id, root, request_id], |r| r.get(0))?;
        self.workspaces.owners.insert(*bot_id, generation);
        self.workspaces.roots.insert(PathBuf::from(root));
        Ok(generation)
    }

    /// The same ownership checks without reserving anything. Only the
    /// writer has the full view of outstanding workspace reservations.
    pub fn workspace_check(&self, claim: &WorkspaceClaim) -> Result<Option<i64>> {
        let WorkspaceClaim {
            bot,
            bot_id,
            workspace,
            root,
            request_id,
        } = claim;
        let record = self.inspect(bot)?;
        if record.bot_id != *bot_id {
            return fail("bot_not_found");
        }
        let path = Path::new(root);
        if record.workspace.as_ref() != Some(workspace)
            || !path.is_absolute()
            || path.parent().is_none()
            || root.len() > 4096
            || workspace.len() > 4096
            || !Path::new(workspace).starts_with(path)
            || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return fail("workspace_mismatch");
        }
        if let Some(generation) = self.workspaces.generation(*bot_id) {
            if self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM workspace_holds WHERE generation=? AND request_id=? AND root=?",
                )?
                .exists(params![generation, request_id, root])?
            {
                return Ok(Some(generation));
            }
            return fail("workspace_held");
        }
        self.workspaces.allow(Some(root))?;
        if record.running_turn.is_some()
            || record.waiting_on.is_some()
            || record.expire_ms.is_some()
            || record.status == "deleting"
            || translating(&self.conn, *bot_id)?
            || self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM messages WHERE bot=?1 AND status='ready'
                 UNION ALL SELECT 1 FROM messages WHERE bot=?1 AND status='queued'
                 UNION ALL SELECT 1 FROM messages WHERE bot=?1 AND status='attached'
                 UNION ALL SELECT 1 FROM processes WHERE bot=?1 AND status='running' LIMIT 1",
                )?
                .exists([bot])?
        {
            return fail("workspace_busy");
        }
        exclusive(&self.conn, *bot_id, root)?;
        Ok(None)
    }

    /// Release only after the controller attests that this binding is
    /// ready. Making the line runnable is part of the same transaction.
    pub fn workspace_ready(&mut self, claim: &WorkspaceClaim, generation: i64) -> Result<()> {
        let WorkspaceClaim {
            bot,
            bot_id,
            workspace,
            root,
            request_id,
        } = claim;
        let tx = self.conn.savepoint()?;
        if tx.execute(
            "DELETE FROM workspace_holds WHERE generation=?1 AND bot_id=?2 AND root=?3 AND request_id=?4
                 AND EXISTS(SELECT 1 FROM bots WHERE id=?2 AND name=?5 AND workspace=?6)",
            params![generation, bot_id, root, request_id, bot, workspace])? != 1 {
            return fail("stale_workspace");
        }
        if !has_ready(&tx, bot)? {
            promote(&tx, bot)?;
        }
        tx.commit()?;
        self.workspaces.owners.remove(bot_id);
        self.workspaces.roots.remove(Path::new(root));
        Ok(())
    }

    /// A reconnecting controller can miss every live event. Page the
    /// reservations and the need for a workspace in one snapshot.
    pub fn workspace_holds(&self, after: i64, bot_id: Option<i64>) -> Result<Value> {
        // Two maximally escaped 4096-byte paths per record.
        const PAGE: usize = 16;
        let mut out = Vec::new();
        // A targeted lookup must use the owner index, not walk every
        // generation of a full page sequence looking for one owner.
        let filter = if bot_id.is_some() {
            "AND h.bot_id=?2"
        } else {
            ""
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT h.generation,b.name,b.id,b.workspace,h.root,h.request_id,
                EXISTS(SELECT 1 FROM messages WHERE bot=b.name AND status='ready')
                OR EXISTS(SELECT 1 FROM messages WHERE bot=b.name AND status='queued')
             FROM workspace_holds h CROSS JOIN bots b ON b.id=h.bot_id
             WHERE h.generation>?1 {filter} ORDER BY h.generation LIMIT ?3"
        ))?;
        let mut rows = stmt.query(params![after, bot_id, PAGE as i64 + 1])?;
        let mut next = 0;
        while let Some(row) = rows.next()? {
            if out.len() == PAGE {
                return Ok(json!({"holds":out,"next_after":next}));
            }
            next = row.get::<_, i64>(0)?;
            out.push(json!({"generation":next,"bot":row.get::<_,String>(1)?,
                "bot_id":row.get::<_,i64>(2)?,"workspace":row.get::<_,String>(3)?,
                "root":row.get::<_,String>(4)?,"request_id":row.get::<_,String>(5)?,
                "needed":row.get::<_,bool>(6)?}));
        }
        Ok(json!({"holds":out}))
    }
}
