//! The audit trail: one append-only row per tool call of every bot, and one
//! per step a client runs inside a call, kept apart from the turns they
//! came from, so neither a bot's removal nor a prune takes them. A row is
//! written inside the commit its call already makes and holds only what
//! the daemon saw or a tool declared: its tool, what kind of tool that is,
//! where it ran, who let it run, whether it reads or writes, how it ended,
//! and the start of its arguments. Read newest first by id, which is time
//! order; trimmed only by a request on the daemon's own socket.
use crate::{Error, Result, fail_with};
use rusqlite::{Connection, OptionalExtension, params, types::Value as Sql};
use serde::Deserialize;
use serde_json::{Value, json};

/// What kind of tool a call is: the daemon's own by name, a declared one as
/// its client says, a step as its client says.
pub const KINDS: [&str; 7] = [
    "shell", "file", "mcp", "browser", "desktop", "agents", "web",
];
/// Where a call ran: inside its bot's sandbox, on this machine outside it,
/// or at a service elsewhere.
pub const PLACES: [&str; 3] = ["sandbox", "outside", "external"];
/// Who decided whether a call ran: nobody (nothing asked), a person (an
/// answer given outside the gate's serving session), a reviewer (the
/// gate's serving session, under its lease), or a command rule.
pub const APPROVERS: [&str; 4] = ["nobody", "person", "reviewer", "rule"];
/// What a call does to what it touches, where its tool says: `unknown`
/// for a command, or a tool that says nothing.
pub const ACCESS: [&str; 3] = ["read", "write", "unknown"];
/// How a call ended: `interrupted` when an interrupt, a pause, a park, a
/// daemon stop or a crash closed it before its end, so it may have had
/// effects; `unknown` until it is told, and for good when its client never
/// tells (a step its client ran).
pub const OUTCOMES: [&str; 5] = ["completed", "failed", "denied", "interrupted", "unknown"];
/// How much of a call's arguments a row keeps, in characters; the whole
/// call is in its bot's history, under its turn and call id.
pub const PREVIEW_CHARS: usize = 256;
/// The most rows one read returns.
pub const PAGE: usize = 500;
/// Rows a trim deletes per job, so other bots' work interleaves.
pub const TRIM_PIECE: usize = 10_000;
/// Ids one statement of a read looks through, or rows of the one bot it
/// names ([`read`]).
pub const STRETCH: i64 = 4_096;

/// What a call's row says it is, besides who allowed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub kind: Option<&'static str>,
    pub place: Option<&'static str>,
    pub access: &'static str,
}
impl Default for Facts {
    fn default() -> Facts {
        Facts {
            kind: None,
            place: None,
            access: "unknown",
        }
    }
}

impl Facts {
    /// A step's facts as its client gives them, each checked against its
    /// vocabulary; a step that says nothing of what it touches is
    /// `unknown`.
    pub fn given(kind: Option<&str>, place: Option<&str>, access: Option<&str>) -> Result<Facts> {
        Ok(Facts {
            kind: kind.map(|k| word("kind", &KINDS, k)).transpose()?,
            place: place.map(|p| word("place", &PLACES, p)).transpose()?,
            access: access
                .map(|a| word("access", &ACCESS, a))
                .transpose()?
                .unwrap_or("unknown"),
        })
    }
    /// As kept with a step waiting on its gates.
    pub fn to_json(self) -> Value {
        json!({"kind": self.kind, "place": self.place, "access": self.access})
    }
    /// As kept: what was checked when it was given.
    pub fn from_json(kept: &Value) -> Facts {
        let of = |field: &str, values: &[&'static str]| {
            kept[field]
                .as_str()
                .and_then(|given| values.iter().copied().find(|v| *v == given))
        };
        Facts {
            kind: of("kind", &KINDS),
            place: of("place", &PLACES),
            access: of("access", &ACCESS).unwrap_or("unknown"),
        }
    }
}

/// One of `values`, as the daemon's own static name for it.
pub fn word(field: &str, values: &[&'static str], given: &str) -> Result<&'static str> {
    values.iter().copied().find(|v| *v == given).ok_or_else(|| {
        Error::with(
            "invalid_audit",
            format!("{field} is one of {}", values.join(", ")),
        )
    })
}

/// The kind and access of the daemon's own tool `name`.
pub fn daemon_tool(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "shell" | "write_stdin" => ("shell", "unknown"),
        "read" => ("file", "read"),
        "write" | "edit" | "apply_patch" => ("file", "write"),
        "web_search" | "web_fetch" => ("web", "read"),
        "wait" | "history" | "echo" => ("agents", "read"),
        _ => return None,
    })
}

/// The facts of a call of the daemon's tool or a declared one: `confined`
/// when it ran under its bot's sandbox. A declared tool's kind is its
/// client's word; where it ran and what it touched are its steps'.
pub fn of_call(name: &str, declared_kind: Option<&str>, confined: bool) -> Facts {
    if let Some((kind, access)) = daemon_tool(name) {
        let place = match kind {
            "shell" | "file" => Some(if confined { "sandbox" } else { "outside" }),
            "web" => Some("external"),
            _ => None,
        };
        return Facts {
            kind: Some(kind),
            place,
            access,
        };
    }
    Facts {
        kind: declared_kind.and_then(|kind| KINDS.iter().copied().find(|k| *k == kind)),
        place: None,
        access: "unknown",
    }
}

/// The start of `text`, at most [`PREVIEW_CHARS`] characters.
pub fn preview(text: &str) -> &str {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// A new row, its outcome `unknown` until told. Its time never runs back
/// past the row before it, as an event's doesn't, so id order is time
/// order and a time bound is found by id.
#[allow(clippy::too_many_arguments)]
pub fn insert(
    conn: &Connection,
    at_ms: i64,
    bot_id: i64,
    bot: &str,
    turn: i64,
    call_id: &str,
    step: Option<&str>,
    tool: &str,
    facts: Facts,
    approved: &str,
    outcome: &str,
    preview_of: &str,
) -> Result<i64> {
    conn.prepare_cached(
        "INSERT INTO audit(at_ms,bot_id,bot,turn,call_id,step,tool,kind,place,approved,access,outcome,preview)
         VALUES (MAX(?1,COALESCE((SELECT at_ms FROM audit WHERE id=(SELECT MAX(id) FROM audit)),?1)),
            ?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
    )?
    .execute(params![
        at_ms,
        bot_id,
        bot,
        turn,
        call_id,
        step,
        tool,
        facts.kind,
        facts.place,
        approved,
        facts.access,
        outcome,
        preview(preview_of),
    ])?;
    Ok(conn.last_insert_rowid())
}

/// A finished row written in one commit, as for a pure read-only daemon step
/// that records its start and end together once it completes. Its `at_ms`
/// stays monotonic with earlier rows, and `ms` records the step's duration
/// `MAX(now_ms - started_ms, 0)`, matching `step_completed`.
#[allow(clippy::too_many_arguments)]
pub fn insert_finished(
    conn: &Connection,
    started_ms: i64,
    now_ms: i64,
    bot_id: i64,
    bot: &str,
    turn: i64,
    call_id: &str,
    step: Option<&str>,
    tool: &str,
    facts: Facts,
    approved: &str,
    outcome: &str,
    preview_of: &str,
) -> Result<i64> {
    conn.prepare_cached(
        "INSERT INTO audit(at_ms,bot_id,bot,turn,call_id,step,tool,kind,place,approved,access,outcome,ms,preview)
         VALUES (
             MAX(?1,COALESCE((SELECT at_ms FROM audit WHERE id=(SELECT MAX(id) FROM audit)),?1)),
             ?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,MAX(?13-?1,0),?14
         )",
    )?
    .execute(params![
        started_ms,
        bot_id,
        bot,
        turn,
        call_id,
        step,
        tool,
        facts.kind,
        facts.place,
        approved,
        facts.access,
        outcome,
        now_ms,
        preview(preview_of),
    ])?;
    Ok(conn.last_insert_rowid())
}

/// Record how the call of row `id` ended, once: a row already told keeps
/// what it was told first.
pub fn finish(conn: &Connection, id: i64, now_ms: i64, failed: bool) -> Result<()> {
    end(
        conn,
        id,
        now_ms,
        if failed { "failed" } else { "completed" },
    )
}

/// Record that the call of row `id` was closed before its end, once, as
/// [`finish`] records an end: its `ms` runs to the close.
pub fn interrupted(conn: &Connection, id: i64, now_ms: i64) -> Result<()> {
    end(conn, id, now_ms, "interrupted")
}

fn end(conn: &Connection, id: i64, now_ms: i64, outcome: &str) -> Result<()> {
    conn.prepare_cached(
        "UPDATE audit SET outcome=?2,ms=MAX(?3-at_ms,0) WHERE id=?1 AND outcome='unknown'",
    )?
    .execute(params![id, outcome, now_ms])?;
    Ok(())
}

/// Hosts one call's proxy let through or refused alike, folded: the
/// first heard, when the last of them was, and how many.
#[derive(Debug, Clone)]
pub struct Heard {
    pub turn: i64,
    /// The call's id, or its step's (`CALL/STEP`).
    pub call: String,
    pub reached: crate::sandbox::proxy::Reached,
    pub last_ms: i64,
    pub count: i64,
}

impl Heard {
    /// One host heard once.
    pub fn once(turn: i64, call: String, reached: crate::sandbox::proxy::Reached) -> Heard {
        let last_ms = reached.at_ms;
        Heard {
            turn,
            call,
            reached,
            last_ms,
            count: 1,
        }
    }
}

/// Keep each host a sandboxed call's proxy let through or refused with
/// the call's row, or its step's: one row for each host, port, protocol
/// and reason, counting how often and when first and last. A call with
/// no row, as none of a trimmed trail has, keeps none.
pub fn hosts(conn: &Connection, heard: &[Heard]) -> Result<()> {
    // A call's row by its call; a step's by its call and step, as the
    // step's own row of `steps` goes once its call answers.
    let mut row = conn.prepare_cached(
        "SELECT CASE WHEN ?3 IS NULL THEN (SELECT audit FROM tools WHERE turn=?1 AND call_id=?2)
            ELSE (SELECT id FROM audit WHERE turn=?1 AND call_id=?3 AND step=?4
                  ORDER BY id DESC LIMIT 1) END",
    )?;
    let mut keep = conn.prepare_cached(
        "INSERT INTO audit_hosts(audit,host,port,protocol,reason,first_ms,last_ms,count)
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8 WHERE EXISTS(SELECT 1 FROM audit WHERE id=?1)
         ON CONFLICT DO UPDATE SET first_ms=MIN(first_ms,excluded.first_ms),
            last_ms=MAX(last_ms,excluded.last_ms),count=count+excluded.count",
    )?;
    for Heard {
        turn,
        call,
        reached,
        last_ms,
        count,
    } in heard
    {
        let (launcher, step) = call.split_once('/').unzip();
        let audit: Option<i64> =
            row.query_row(params![turn, call, launcher, step], |r| r.get(0))?;
        if let Some(audit) = audit {
            keep.execute(params![
                audit,
                reached.host,
                reached.port,
                reached.protocol,
                reached.reason,
                reached.at_ms,
                last_ms,
                count,
            ])?;
        }
    }
    Ok(())
}

/// What a read of the trail asks for: newest first, older than `before`
/// (an id), within `since_ms`..`until_ms`, and only rows that match every
/// field given; `bot` may be a pattern of * ? and [...].
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub before: Option<i64>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub bot: Option<String>,
    pub bot_id: Option<i64>,
    pub turn: Option<i64>,
    pub kind: Option<String>,
    pub place: Option<String>,
    pub approved: Option<String>,
    pub access: Option<String>,
    pub outcome: Option<String>,
    pub tool: Option<String>,
    pub limit: Option<usize>,
}

impl Query {
    /// Refuse a field outside its vocabulary, so a misspelled filter is an
    /// error and never a silent empty page.
    pub fn check(&self) -> Result<()> {
        let checks: [(&str, &[&'static str], &Option<String>); 5] = [
            ("kind", &KINDS, &self.kind),
            ("place", &PLACES, &self.place),
            ("approved", &APPROVERS, &self.approved),
            ("access", &ACCESS, &self.access),
            ("outcome", &OUTCOMES, &self.outcome),
        ];
        for (field, values, given) in checks {
            if let Some(given) = given {
                word(field, values, given)?;
            }
        }
        if self.limit.is_some_and(|limit| limit == 0 || limit > PAGE) {
            return fail_with("invalid_audit", format!("limit is 1 to {PAGE}"));
        }
        Ok(())
    }
}

/// The smallest id whose row is at or after `ms`, by bisection over ids:
/// rows' times rise with their ids. One past the newest when none is.
pub fn first_at(conn: &Connection, ms: i64) -> Result<i64> {
    let bounds: Option<(i64, i64)> = conn.query_row(
        "SELECT (SELECT MIN(id) FROM audit),(SELECT MAX(id) FROM audit)",
        [],
        |r| Ok(r.get::<_, Option<i64>>(0)?.zip(r.get::<_, Option<i64>>(1)?)),
    )?;
    let Some((mut low, high)) = bounds else {
        return Ok(1);
    };
    // Every row below `low` is older than `ms`, and every row at or past
    // `high` is not. Ids can have gaps (a trim, a write rolled back): each
    // probe reads the first row at or past its middle.
    let mut high = high + 1;
    let mut at =
        conn.prepare_cached("SELECT id,at_ms FROM audit WHERE id>=? ORDER BY id LIMIT 1")?;
    while low < high {
        let middle = low + (high - low) / 2;
        let row: Option<(i64, i64)> = at
            .query_row([middle], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match row {
            Some((id, _)) if id >= high => high = middle,
            None => high = middle,
            Some((id, row_ms)) if row_ms < ms => low = id + 1,
            Some((id, _)) => high = id,
        }
    }
    Ok(low)
}

/// A page of the trail, newest first, and `next_before` to read older rows
/// when there may be more. The trail is looked through a stretch of
/// [`STRETCH`] ids at a time, newest first, each stretch its own statement
/// and so its own snapshot of the store: a read whose filter matches few
/// rows of a long trail never holds one snapshot while it looks, which
/// would keep every commit since from being copied back into the store.
/// Of a bot by its name only its own rows are looked through, by
/// `audit_bot`: a stretch is as many of those, however far apart.
pub fn read(conn: &Connection, query: &Query) -> Result<Value> {
    query.check()?;
    let limit = query.limit.unwrap_or(100);
    let ends: Option<(i64, i64)> = conn.query_row(
        "SELECT (SELECT MIN(id) FROM audit),(SELECT MAX(id) FROM audit)",
        [],
        |r| Ok(r.get::<_, Option<i64>>(0)?.zip(r.get::<_, Option<i64>>(1)?)),
    )?;
    let Some((first, last)) = ends else {
        return Ok(json!({"rows": [], "next_before": null}));
    };
    // Looked through from just below `below` down to `floor`.
    let mut below = last + 1;
    if let Some(before) = query.before {
        below = below.min(before);
    }
    if let Some(until) = query.until_ms {
        below = below.min(first_at(conn, until)?);
    }
    let mut floor = first;
    if let Some(since) = query.since_ms {
        floor = floor.max(first_at(conn, since)?);
    }
    let mut sql = String::from(
        "SELECT id,at_ms,bot_id,bot,turn,call_id,step,tool,kind,place,approved,access,ms,outcome,preview
         FROM audit WHERE id<? AND id>=?",
    );
    let mut args: Vec<Sql> = Vec::new();
    // A bot by name or by a pattern of * ? and [...], as history's
    // search takes one: no name holds those. A name reads by `audit_bot`,
    // except for the calls a person decided: they are few, so their own
    // index finds them sooner than looking through all of a bot's rows.
    let person = query.approved.as_deref() == Some("person");
    let named = (query.bot.as_deref()).filter(|bot| !person && !bot.contains(['*', '?', '[']));
    if let Some(bot) = &query.bot {
        sql.push_str(match named {
            Some(_) => " AND bot=?",
            None => " AND bot GLOB ?",
        });
        args.push(Sql::Text(bot.clone()));
    }
    // Who approved, written out as its word from the vocabulary (checked
    // above, so nothing else reaches the text), so the index of the calls
    // a person decided serves a read of them.
    if let Some(approved) = &query.approved {
        let approved = word("approved", &APPROVERS, approved)?;
        sql.push_str(&format!(" AND approved='{approved}'"));
    }
    let text = [
        ("kind", &query.kind),
        ("place", &query.place),
        ("access", &query.access),
        ("outcome", &query.outcome),
        ("tool", &query.tool),
    ];
    for (column, value) in text {
        if let Some(value) = value {
            sql.push_str(&format!(" AND {column}=?"));
            args.push(Sql::Text(value.clone()));
        }
    }
    for (column, value) in [("bot_id", query.bot_id), ("turn", query.turn)] {
        if let Some(value) = value {
            sql.push_str(&format!(" AND {column}=?"));
            args.push(Sql::Integer(value));
        }
    }
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    let mut statement = conn.prepare(&sql)?;
    // The oldest row of a stretch of a named bot's.
    let mut oldest = conn.prepare_cached(
        "SELECT id FROM audit WHERE bot=? AND id<? AND id>=?
         ORDER BY id DESC LIMIT 1 OFFSET ?",
    )?;
    let mut rows: Vec<Value> = Vec::new();
    // One more than the page, to know whether there are more.
    while below > floor && rows.len() <= limit {
        let low = match named {
            Some(bot) => oldest
                .query_row(params![bot, below, floor, STRETCH - 1], |r| r.get(0))
                .optional()?
                .unwrap_or(floor),
            None => below.saturating_sub(STRETCH).max(floor),
        };
        let stretch = [Sql::Integer(below), Sql::Integer(low)].into_iter();
        let wanted = Sql::Integer((limit + 1 - rows.len()) as i64);
        let given = stretch.chain(args.iter().cloned()).chain([wanted]);
        let found = statement.query_map(rusqlite::params_from_iter(given), |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "at_ms": r.get::<_, i64>(1)?,
                "bot_id": r.get::<_, i64>(2)?,
                "bot": r.get::<_, String>(3)?,
                "turn": r.get::<_, i64>(4)?,
                "call_id": r.get::<_, String>(5)?,
                "step": r.get::<_, Option<String>>(6)?,
                "tool": r.get::<_, String>(7)?,
                "kind": r.get::<_, Option<String>>(8)?,
                "place": r.get::<_, Option<String>>(9)?,
                "approved": r.get::<_, String>(10)?,
                "access": r.get::<_, String>(11)?,
                "ms": r.get::<_, Option<i64>>(12)?,
                "outcome": r.get::<_, String>(13)?,
                "preview": r.get::<_, String>(14)?,
            }))
        })?;
        for row in found {
            rows.push(row?);
        }
        below = low;
    }
    let more = rows.len() > limit;
    rows.truncate(limit);
    attach_hosts(conn, &mut rows)?;
    let next_before = match more {
        true => rows.last().map(|row| row["id"].clone()),
        false => None,
    };
    Ok(json!({"rows": rows, "next_before": next_before}))
}

/// Each row of a page, newest first, with `hosts`: the hosts its
/// commands' proxy let through or refused, as Codex's audit events name
/// them, in the order first reached. A row whose commands reached none
/// has no `hosts`. A page holds at most [`PAGE`] of them in all, so a call
/// that reached thousands of hosts keeps its page small: a row past that
/// says how many it left out in `hosts_more`.
fn attach_hosts(conn: &Connection, rows: &mut [Value]) -> Result<()> {
    let mut found = conn.prepare_cached(
        "SELECT host,port,protocol,reason,first_ms,last_ms,count FROM audit_hosts
         WHERE audit=? ORDER BY first_ms LIMIT ?",
    )?;
    let mut counted = conn.prepare_cached("SELECT COUNT(*) FROM audit_hosts WHERE audit=?")?;
    let mut room = PAGE;
    for row in rows.iter_mut() {
        let Some(id) = row["id"].as_i64() else {
            continue;
        };
        let reached = found
            .query_map(params![id, room as i64], |r| {
                let reason: String = r.get(3)?;
                Ok(json!({
                    "host": r.get::<_, String>(0)?,
                    "port": r.get::<_, i64>(1)?,
                    "protocol": r.get::<_, String>(2)?,
                    "decision": if reason == "allow" { "allow" } else { "deny" },
                    "reason": reason,
                    "first_ms": r.get::<_, i64>(4)?,
                    "last_ms": r.get::<_, i64>(5)?,
                    "count": r.get::<_, i64>(6)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if reached.len() == room {
            let all: i64 = counted.query_row([id], |r| r.get(0))?;
            if all > room as i64 {
                row["hosts_more"] = (all - room as i64).into();
            }
        }
        room -= reached.len();
        if !reached.is_empty() {
            row["hosts"] = Value::Array(reached);
        }
    }
    Ok(())
}

/// Delete up to [`TRIM_PIECE`] of the oldest rows below id `before`, the
/// hosts kept with them first, a piece of those at a time: how many rows
/// went, and whether any row or host below `before` is left. A trim is a
/// series of these until none is.
pub fn trim(conn: &Connection, before: i64) -> Result<(usize, bool)> {
    let hosts = conn
        .prepare_cached(
            "DELETE FROM audit_hosts WHERE (audit,host,port,protocol,reason) IN
                (SELECT audit,host,port,protocol,reason FROM audit_hosts WHERE audit<? LIMIT ?)",
        )?
        .execute(params![before, TRIM_PIECE as i64])?;
    if hosts == TRIM_PIECE {
        return Ok((0, true));
    }
    let trimmed = conn
        .prepare_cached(
            "DELETE FROM audit WHERE id IN (SELECT id FROM audit WHERE id<? ORDER BY id LIMIT ?)",
        )?
        .execute(params![before, TRIM_PIECE as i64])?;
    Ok((trimmed, trimmed == TRIM_PIECE))
}

/// The id below which a trim to `before_ms` deletes: the first row at or
/// after that time.
pub fn trim_bound(conn: &Connection, before: Option<i64>, before_ms: Option<i64>) -> Result<i64> {
    match (before, before_ms) {
        (Some(id), None) => Ok(id),
        (None, Some(ms)) => first_at(conn, ms),
        _ => fail_with(
            "invalid_audit",
            "a trim names exactly one of before (an id) or before_ms",
        ),
    }
}
