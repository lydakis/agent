//! Relations: what one entry of a bot's history says about another, such
//! as "this message answers that call" or "this reaction is on that
//! reply". A relation rides on what writes it (a message a turn takes in,
//! a declared call's result, or a `relate` naming an entry already in the
//! history), happens `at` that entry's node, and is about a `node` and,
//! within it, maybe one `call_id`. The daemon reads no meaning into its
//! `kind` or `body`: those are the client's.
//!
//! A bot sees a relation when its history holds the relation's `at`, so a
//! fork sees what was related before it forked and nothing after, and a
//! switch's copies see what their sources did. Relations are kept by the
//! bot that wrote them; a fork reads its sources' too (`forks`).
//!
//! A relation may also raise or lower a named flag on the entry it is
//! about, as an IMAP client sets and clears a message's keywords: the
//! daemon keeps the flags raised now, by bot (`flags`), so a client reads
//! what is flagged without reading every relation that ever raised or
//! lowered one. A flag means nothing to the daemon either.

use super::{Database, epoch_ms, history_holds, message_event, planned_calls};
use crate::{Error, Result, fail, fail_with};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::Entry};

/// The most relations one entry carries; past them it says
/// `relations_more`, and `relations` lists the rest.
pub(super) const PER_ENTRY: usize = 64;

/// Each node's relations, and the nodes that carry more than were read.
type Bundled = (HashMap<i64, Vec<Value>>, Vec<i64>);

/// A relation as a client gives it: its `kind` and `body` (JSON text),
/// and the entry it is about, `node` and maybe a call within it. A
/// result's relation with no `node` is about the call it answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelatesTo {
    pub kind: String,
    pub node: Option<i64>,
    pub call_id: Option<String>,
    pub body: Option<String>,
    pub flag: Option<Flag>,
}

/// A flag a relation raises on the entry it is about, or lowers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flag {
    pub name: String,
    pub raised: bool,
}

impl Flag {
    /// The flag as kept: its name and whether it is raised.
    pub(super) fn kept(name: Option<String>, raised: Option<bool>) -> Option<Self> {
        Some(Flag {
            name: name?,
            raised: raised?,
        })
    }

    /// The key a relation gives it by: `raise` or `lower`.
    fn key(&self) -> &'static str {
        match self.raised {
            true => "raise",
            false => "lower",
        }
    }
}

impl RelatesTo {
    /// The relation as `submit` was given it, which a message's events
    /// and its `messages` row give back as its `relates_to`.
    pub(super) fn echoed(&self) -> Value {
        let mut relation = json!({"kind": self.kind});
        if let Some(node) = self.node {
            relation["target"] = json!({"node": node});
            if let Some(call_id) = &self.call_id {
                relation["target"]["call_id"] = json!(call_id);
            }
        }
        if let Some(body) = (self.body.as_deref()).and_then(|body| serde_json::from_str(body).ok())
        {
            relation["body"] = body;
        }
        if let Some(flag) = &self.flag {
            relation[flag.key()] = json!(flag.name);
        }
        relation
    }
}

/// Gives `data`, an event of message `message`, the `relates_to` it was
/// sent with, if any.
pub(super) fn echo(conn: &Connection, message: i64, data: &mut Value) -> Result<()> {
    if let Some(to) = kept(conn, message)? {
        data["relates_to"] = to.echoed();
    }
    Ok(())
}

/// The most relations a page of a pattern's ([`Database::relations`])
/// looks at: more than one bot's page, as each page reads the forks the
/// pattern names again.
const PATTERN_PAGE: usize = 1024;

/// The most relations of bots a pattern leaves out that its page goes
/// past, so one page reads a bounded stretch of the store.
const PATTERN_PASS: usize = 16 * PATTERN_PAGE;

/// The columns a relation is read by, in this order, for [`view`].
const RELATION: &str = "id,kind,node,call_id,at,body,author,written_ms,flag,raised";

/// The entries a relation about each node `p` of `page` may be about:
/// the node itself, the entry a switch copied it from, and every other
/// copy of that entry.
const KEYS: &str = "keys(p,k) AS (SELECT p,p FROM page
    UNION ALL SELECT p,t.source FROM page JOIN translated t ON t.node=p
    UNION ALL SELECT p,c.node FROM page JOIN translated t ON t.node=p
        JOIN translated c ON c.source=t.source AND c.node<>p
    UNION ALL SELECT p,c.node FROM page JOIN translated c ON c.source=p)";

/// A relation as reads, lists and the `related` event give it.
fn view(r: &rusqlite::Row<'_>, from: usize) -> rusqlite::Result<Value> {
    let mut relation = json!({
        "id": r.get::<_, i64>(from)?,
        "kind": r.get::<_, String>(from + 1)?,
        "node": r.get::<_, i64>(from + 2)?,
        "at": r.get::<_, i64>(from + 4)?,
        "written_ms": r.get::<_, i64>(from + 7)?,
    });
    if let Some(call_id) = r.get::<_, Option<String>>(from + 3)? {
        relation["call_id"] = json!(call_id);
    }
    if let Some(flag) = Flag::kept(r.get(from + 8)?, r.get(from + 9)?) {
        relation[flag.key()] = json!(flag.name);
    }
    for (key, column) in [("body", from + 5), ("by", from + 6)] {
        if let Some(text) = r.get::<_, Option<String>>(column)? {
            relation[key] = serde_json::from_str(&text).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    column,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
        }
    }
    Ok(relation)
}

/// Who wrote the entry at a node, as a relation's `by` names them: for a
/// message, its sender as `submit` gave it (none for the daemon's own
/// person); for the bot's own items, its turn, `:bot` and `:turn`.
const AUTHOR: &str = "SELECT CASE
    WHEN n.message IS NULL THEN json_object('from',json_object('bot',:bot,'turn',:turn))
    WHEN m.from_bot IS NOT NULL THEN json_object('from',json_object('bot',m.from_bot,'turn',m.from_turn))
    WHEN m.origin IS NOT NULL THEN json_object('origin',m.origin)
    WHEN m.person IS NOT NULL THEN json_object('person',m.person) END
 FROM nodes n LEFT JOIN messages m ON m.id=n.message WHERE n.id=:at";

/// A message's relation, kept with it until a turn takes it in.
pub(super) fn keep(conn: &Connection, bot_id: i64, message: i64, to: &RelatesTo) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO relations(bot_id,kind,node,call_id,message,body,written_ms,flag,raised)
         VALUES (?,?,?,?,?,?,?,?,?)",
    )?
    .execute(params![
        bot_id,
        to.kind,
        to.node,
        to.call_id,
        message,
        to.body,
        epoch_ms(),
        to.flag.as_ref().map(|flag| &flag.name),
        to.flag.as_ref().map(|flag| flag.raised),
    ])?;
    Ok(())
}

/// The relation message `message` was sent with, if any.
pub(super) fn kept(conn: &Connection, message: i64) -> Result<Option<RelatesTo>> {
    Ok(conn
        .prepare_cached("SELECT kind,node,call_id,body,flag,raised FROM relations WHERE message=?")?
        .query_row([message], |r| {
            Ok(RelatesTo {
                kind: r.get(0)?,
                node: r.get(1)?,
                call_id: r.get(2)?,
                body: r.get(3)?,
                flag: Flag::kept(r.get(4)?, r.get(5)?),
            })
        })
        .optional()?)
}

/// A turn took message `message` in as `node`: the relation it was sent
/// with happens there, raising or lowering its flag, and its bot's stream
/// says so.
pub(super) fn taken(
    conn: &Connection,
    bot: &str,
    turn: i64,
    message: i64,
    node: i64,
) -> Result<()> {
    let taken: Vec<(i64, Value)> = conn
        .prepare_cached(&format!(
            "UPDATE relations SET at=:at,author=({AUTHOR}) WHERE message=:message AND at IS NULL
             RETURNING bot_id,{RELATION}"
        ))?
        .query_map(
            rusqlite::named_params! {":at": node, ":message": message, ":bot": bot, ":turn": turn},
            |r| Ok((r.get(0)?, view(r, 1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    for (bot_id, relation) in taken {
        flag(conn, bot_id, &relation)?;
        applied(conn, &relation)?;
        message_event(conn, bot, Some(turn), Some(message), "related", relation)?;
    }
    Ok(())
}

/// Raises or lowers, for bot `bot_id`, the flag `relation` names on the
/// entry it is about, keyed by the entry a switch's copies copy, so a
/// relation about any copy finds it.
fn flag(conn: &Connection, bot_id: i64, relation: &Value) -> Result<()> {
    let (name, raised) = match (relation["raise"].as_str(), relation["lower"].as_str()) {
        (Some(name), _) => (name, true),
        (_, Some(name)) => (name, false),
        _ => return Ok(()),
    };
    let (id, node) = (relation["id"].as_i64(), relation["node"].as_i64());
    let call_id = relation["call_id"].as_str().unwrap_or_default();
    match raised {
        true => conn
            .prepare_cached(
                "INSERT OR REPLACE INTO flags(bot_id,flag,node,call_id,relation)
                 VALUES (?1,?2,COALESCE((SELECT source FROM translated WHERE node=?3),?3),?4,?5)",
            )?
            .execute(params![bot_id, name, node, call_id, id])?,
        false => conn
            .prepare_cached(
                "DELETE FROM flags WHERE bot_id=?1 AND flag=?2
                    AND node=COALESCE((SELECT source FROM translated WHERE node=?3),?3)
                    AND call_id=?4",
            )?
            .execute(params![bot_id, name, node, call_id])?,
    };
    Ok(())
}

/// Numbers `relation`, if it raised or lowered a flag, after every one
/// before it that did, so [`refold`] raises and lowers again in the order
/// they were: a message's relation takes effect when a turn takes it in,
/// after relations written since it was sent.
fn applied(conn: &Connection, relation: &Value) -> Result<()> {
    if relation.get("raise").is_none() && relation.get("lower").is_none() {
        return Ok(());
    }
    conn.prepare_cached(
        "UPDATE relations SET applied=(SELECT IFNULL(MAX(applied),0)+1 FROM relations
            WHERE applied IS NOT NULL) WHERE id=?",
    )?
    .execute([relation["id"].as_i64()])?;
    Ok(())
}

/// Whether a stored item blob could possibly plan a tool call: avoids
/// `serde_json` parsing of tool outputs, reasoning, and plain messages.
fn may_plan_calls(item: &[u8]) -> bool {
    memchr::memmem::find(item, b"_call\"").is_some()
        || memchr::memmem::find(item, b"tool_use").is_some()
        || memchr::memmem::find(item, b"\\u").is_some()
}

/// The node in a bot's history holding the call `call_id`, which a turn
/// `turn` made: found walking back from `from`, the newest node the
/// call's answer may follow, no further than the turn's first prompt. A
/// later turn's call of the same ID (providers repeat them) is passed by.
fn call_node(
    conn: &Connection,
    from: Option<i64>,
    turn: i64,
    call_id: &str,
) -> Result<Option<i64>> {
    // Jump turn-by-turn along the narrow `lineage` table until the turn's
    // start is reached, avoiding reading or unpacking `nodes.item` for any
    // later turns.
    let mut span_end = from;
    let mut jump = conn.prepare_cached(
        "SELECT l.start, n.turn, s.parent
         FROM lineage l
         JOIN nodes n ON n.id = l.start
         JOIN lineage s ON s.node = l.start
         WHERE l.node = ?",
    )?;
    let turn_start = loop {
        let Some(at) = span_end else {
            return Ok(None);
        };
        let Some((start, started, before)): Option<(i64, Option<i64>, Option<i64>)> = jump
            .query_row([at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?
        else {
            return Ok(None);
        };
        if started == Some(turn) {
            break start;
        }
        span_end = before;
    };
    // Every node from `span_end` back to `turn_start` belongs to `turn`, so
    // the first match is the newest call of `call_id` in `turn`.
    let mut read = conn.prepare_cached(concat!(
        "SELECT parent,",
        unpacked!(),
        " FROM nodes WHERE id=?"
    ))?;
    let mut at = span_end;
    while let Some(node) = at {
        let (parent, item): (Option<i64>, Vec<u8>) =
            read.query_row([node], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if may_plan_calls(&item)
            && planned_calls(&item)
                .iter()
                .any(|planned| planned == call_id)
        {
            return Ok(Some(node));
        }
        if node == turn_start {
            break;
        }
        at = parent;
    }
    Ok(None)
}

/// The turn that wrote the entry at `node`: the one whose first prompt
/// it is or follows.
fn written_by(conn: &Connection, node: i64) -> Result<Option<i64>> {
    let mut read = conn.prepare_cached("SELECT parent,turn FROM nodes WHERE id=?")?;
    let mut at = Some(node);
    while let Some(node) = at {
        let (parent, turn): (Option<i64>, Option<i64>) =
            read.query_row([node], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if turn.is_some() {
            return Ok(turn);
        }
        at = parent;
    }
    Ok(None)
}

/// The bots whose relations a bot reads, as a JSON array of `[bot, upto]`
/// pairs: its own, all of them, and those of every bot it was forked
/// from, up to the newest relation there was when it forked.
fn rooms(conn: &Connection, bot_id: i64) -> Result<String> {
    Ok(conn
        .prepare_cached(
            "SELECT json_insert(json_group_array(json_array(source,upto)),'$[#]',
                json_array(?1,9223372036854775807)) FROM forks WHERE bot_id=?1",
        )?
        .query_row([bot_id], |r| r.get(0))?)
}

/// A fork `bot_id` of `source`, made at `node`: it reads the relations of
/// its source, and of every bot its source reads, related before now,
/// and holds the flags they raised there. At the source's `head` those
/// are the source's own; further back, those the relations its history
/// holds raised and left, in the order they were raised and lowered.
pub(super) fn forked(
    conn: &Connection,
    bot_id: i64,
    source: i64,
    node: i64,
    head: Option<i64>,
) -> Result<()> {
    let now: i64 = conn
        .prepare_cached("SELECT IFNULL(MAX(id),0) FROM relations")?
        .query_row([], |row| row.get(0))?;
    conn.prepare_cached(
        "INSERT OR IGNORE INTO forks(bot_id,source,node,upto) VALUES(?1,?2,?3,?4)
         UNION ALL SELECT ?1,source,MIN(node,?3),MIN(upto,?4) FROM forks WHERE bot_id=?2",
    )?
    .execute(params![bot_id, source, node, now])?;
    if head == Some(node) {
        conn.prepare_cached(
            "INSERT INTO flags(bot_id,flag,node,call_id,relation)
             SELECT ?1,flag,node,call_id,relation FROM flags WHERE bot_id=?2",
        )?
        .execute(params![bot_id, source])?;
        return Ok(());
    }
    refold(conn, bot_id, Some(node))
}

/// Bot `bot_id`'s flags, at `head`, raised and lowered again by every
/// relation its history holds, in the order they were ([`applied`]).
pub(super) fn refold(conn: &Connection, bot_id: i64, head: Option<i64>) -> Result<()> {
    conn.prepare_cached("DELETE FROM flags WHERE bot_id=?")?
        .execute([bot_id])?;
    let rooms: Vec<(i64, i64)> = serde_json::from_str(&rooms(conn, bot_id)?)?;
    let mut read = conn.prepare_cached(&format!(
        "SELECT {RELATION},applied FROM relations WHERE bot_id=?1 AND flag IS NOT NULL
            AND id<=?2 AND at IS NOT NULL"
    ))?;
    let mut flagged = Vec::new();
    let mut held: HashMap<i64, bool> = HashMap::new();
    for (room, upto) in rooms {
        let rows = read.query_map(params![room, upto], |r| {
            Ok((r.get::<_, Option<i64>>(10)?, view(r, 0)?))
        })?;
        for row in rows {
            let (order, relation) = row?;
            let at = relation["at"].as_i64().unwrap_or_default();
            let seen = match held.get(&at) {
                Some(seen) => *seen,
                None => {
                    let seen = holds_entry(conn, head, at)?;
                    held.insert(at, seen);
                    seen
                }
            };
            if seen {
                flagged.push((order, relation));
            }
        }
    }
    flagged.sort_by_key(|(order, relation)| (*order, relation["id"].as_i64()));
    for (_, relation) in flagged {
        flag(conn, bot_id, &relation)?;
    }
    Ok(())
}

/// Whether `head`'s history holds the entry at `node` ([`Database::holds_entry`]).
fn holds_entry(conn: &Connection, head: Option<i64>, node: i64) -> Result<bool> {
    if history_holds(conn, head, node)? {
        return Ok(true);
    }
    let copied: Option<i64> = conn
        .prepare_cached("SELECT source FROM translated WHERE node=?")?
        .query_row([node], |r| r.get(0))
        .optional()?;
    match copied {
        Some(original) => history_holds(conn, head, original),
        None => Ok(false),
    }
}

/// A relation ready to be written: where it happens and who wrote it.
pub struct Placed {
    bot: String,
    bot_id: i64,
    turn: Option<i64>,
    at: i64,
    to: RelatesTo,
    author: Option<String>,
}

impl Database {
    /// A turn's call `call_id`, or its step `step`, is answered with
    /// `to`: the relation, placed at the call's node, about the node `to`
    /// names or, with none, about the call (or step) itself. Checked
    /// before the answer is, so a refused relation answers nothing.
    pub fn place_on_call(
        &self,
        name: &str,
        turn: i64,
        call_id: &str,
        step: Option<&str>,
        to: RelatesTo,
    ) -> Result<Placed> {
        let (bot_id, head): (i64, Option<i64>) = self
            .conn
            .prepare_cached("SELECT id,head FROM bots WHERE name=?")?
            .query_row([name], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .ok_or(Error::new("bot_not_found"))?;
        // A command's call of a declared tool has no node of its own: it
        // happens at the node of the call that launched the command.
        let model_call = match self.command_parent(turn, call_id)? {
            Some(parent) => parent.split('/').next().unwrap_or_default().to_owned(),
            None => call_id.to_owned(),
        };
        let Some(at) = call_node(&self.conn, head, turn, &model_call)? else {
            return fail("no_pending_call");
        };
        let to = match to.node {
            Some(node) => {
                self.must_hold(head, node)?;
                to
            }
            None => RelatesTo {
                node: Some(at),
                call_id: Some(match step {
                    Some(step) => format!("{call_id}/{step}"),
                    None => call_id.to_owned(),
                }),
                ..to
            },
        };
        Ok(Placed {
            author: Some(json!({"from":{"bot":name,"turn":turn}}).to_string()),
            bot: name.to_owned(),
            bot_id,
            turn: Some(turn),
            at,
            to,
        })
    }

    /// Write a placed relation, and say so on its bot's stream.
    pub fn relate_placed(&mut self, placed: Placed) -> Result<Value> {
        let tx = self.conn.savepoint()?;
        let relation = insert(&tx, &placed, None)?;
        message_event(
            &tx,
            &placed.bot,
            placed.turn,
            None,
            "related",
            relation.clone(),
        )?;
        tx.commit()?;
        Ok(relation)
    }

    /// A relation at node `at`, already in bot `name`'s history, about
    /// another entry of it: for a client that annotates after the fact.
    /// `request_id` makes it once: the same again gives the first,
    /// anything else under it is refused.
    pub fn relate(
        &mut self,
        name: &str,
        at: i64,
        to: RelatesTo,
        request_id: &str,
    ) -> Result<Value> {
        let bot = self.inspect(name)?;
        let prior: Option<(Value, RelatesTo, i64)> = self
            .conn
            .prepare_cached(&format!(
                "SELECT {RELATION} FROM relations WHERE bot_id=? AND request_id=?"
            ))?
            .query_row(params![bot.bot_id, request_id], |r| {
                Ok((
                    view(r, 0)?,
                    RelatesTo {
                        kind: r.get(1)?,
                        node: r.get(2)?,
                        call_id: r.get(3)?,
                        body: r.get(5)?,
                        flag: Flag::kept(r.get(8)?, r.get(9)?),
                    },
                    r.get(4)?,
                ))
            })
            .optional()?;
        if let Some((relation, kept, kept_at)) = prior {
            if kept != to || kept_at != at {
                return Err(Error::with(
                    "idempotency_conflict",
                    format!("request {request_id} related something else"),
                )
                .facts(json!({"relation":relation["id"]})));
            }
            return Ok(relation);
        }
        self.must_hold(bot.head, at)?;
        if let Some(node) = to.node {
            self.must_hold(bot.head, node)?;
        }
        let tx = self.conn.savepoint()?;
        // The turn that wrote the entry: the one whose first prompt it
        // follows, and the bot that ran it, a fork's source for one it
        // inherited.
        let turn = written_by(&tx, at)?;
        let by: String = match turn {
            Some(turn) => tx
                .prepare_cached("SELECT bot FROM turns WHERE id=?")?
                .query_row([turn], |r| r.get(0))
                .optional()?
                .unwrap_or_else(|| name.to_owned()),
            None => name.to_owned(),
        };
        let author: Option<String> = tx.prepare_cached(AUTHOR)?.query_row(
            rusqlite::named_params! {":at": at, ":bot": by, ":turn": turn},
            |r| r.get(0),
        )?;
        let placed = Placed {
            bot: bot.name,
            bot_id: bot.bot_id,
            turn,
            at,
            to,
            author,
        };
        let relation = insert(&tx, &placed, Some(request_id))?;
        message_event(&tx, name, None, None, "related", relation.clone())?;
        tx.commit()?;
        Ok(relation)
    }

    /// Whether step `step` of call `call_id` in `turn` is kept with
    /// nothing yet told of how it ended: a step's relation is written
    /// with its first telling only, as a retry keeps the first.
    pub fn step_untold(&self, turn: i64, call_id: &str, step: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM step_calls WHERE turn=? AND call_id=? AND output IS NULL)",
            )?
            .query_row(params![turn, format!("{call_id}/{step}")], |r| r.get(0))?)
    }

    /// Refused unless `head`'s history holds `node`.
    pub(super) fn must_hold(&self, head: Option<i64>, node: i64) -> Result<()> {
        match self.holds_entry(head, node)? {
            true => Ok(()),
            false => fail("item_not_in_bot_history"),
        }
    }

    /// The node `head`'s history holds the entry at `node` as: it, or a
    /// switch's copy of it, or the entry it copies; itself when none.
    fn held_as(&self, head: Option<i64>, node: i64) -> Result<i64> {
        if self.in_lineage(head, node)? {
            return Ok(node);
        }
        let root: i64 = (self.conn)
            .prepare_cached("SELECT COALESCE((SELECT source FROM translated WHERE node=?1),?1)")?
            .query_row([node], |r| r.get(0))?;
        let copies: Vec<i64> = (self.conn)
            .prepare_cached("SELECT node FROM translated WHERE source=?")?
            .query_map([root], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for entry in std::iter::once(root).chain(copies) {
            if entry != node && self.in_lineage(head, entry)? {
                return Ok(entry);
            }
        }
        Ok(node)
    }

    /// Whether `head`'s history holds the entry at `node`: it, or, for a
    /// switch's copy of an entry, the entry it copies or another copy of
    /// that, so a relation at either reads on both sides of a switch.
    fn holds_entry(&self, head: Option<i64>, node: i64) -> Result<bool> {
        holds_entry(&self.conn, head, node)
    }

    /// The relations bot `bot_id`, at `head`, sees on each of `nodes`,
    /// oldest first: those about the node, or about a switch's copy of
    /// it or its source, whose `at` the history holds. Past `most` a
    /// node's are cut, and it is named in the second.
    pub(super) fn relations_on(
        &self,
        bot_id: i64,
        head: Option<i64>,
        nodes: &[i64],
        most: usize,
    ) -> Result<Bundled> {
        let mut statement = self.conn.prepare_cached(&format!(
            "WITH page(p) AS (SELECT value FROM json_each(?1)), {KEYS}
             SELECT keys.p,r.id,r.kind,r.node,r.call_id,r.at,r.body,r.author,r.written_ms,
                r.flag,r.raised
             FROM keys JOIN relations r ON r.node=keys.k
             JOIN json_each(?2) room ON r.bot_id=json_extract(room.value,'$[0]')
                AND r.id<=json_extract(room.value,'$[1]')
             WHERE r.at IS NOT NULL ORDER BY keys.p,r.id"
        ))?;
        let rooms = rooms(&self.conn, bot_id)?;
        let mut rows = statement.query(params![json!(nodes).to_string(), rooms])?;
        let mut held = HashMap::new();
        let mut on: HashMap<i64, Vec<Value>> = HashMap::new();
        let mut more = Vec::new();
        while let Some(row) = rows.next()? {
            let (node, at): (i64, i64) = (row.get(0)?, row.get(5)?);
            // A node with more than it carries is read no further.
            if more.last() == Some(&node) {
                continue;
            }
            let seen = match held.get(&at) {
                Some(seen) => *seen,
                None => *held
                    .entry(at)
                    .or_insert(nodes.contains(&at) || self.holds_entry(head, at)?),
            };
            if !seen {
                continue;
            }
            let kept = on.entry(node).or_default();
            if kept.len() == most {
                more.push(node);
                continue;
            }
            // About the entry as this history holds it, whichever copy of
            // it a switch made the relation was written about.
            let mut relation = view(row, 1)?;
            relation["node"] = json!(node);
            kept.push(relation);
        }
        Ok((on, more))
    }

    /// The relations steps `steps` of call `call_id` carry, by step:
    /// those about the call's node and the step, up to [`PER_ENTRY`] a
    /// step, read no further. `from` is the newest node the call's answer
    /// may follow, `turn` the turn that made it.
    pub(super) fn relations_on_steps(
        &self,
        bot_id: i64,
        head: Option<i64>,
        from: Option<i64>,
        turn: i64,
        call_id: &str,
        steps: &[&str],
    ) -> Result<HashMap<String, Vec<Value>>> {
        let Some(node) = call_node(&self.conn, from, turn, call_id)? else {
            return Ok(HashMap::new());
        };
        let mut statement = self.conn.prepare_cached(
            "WITH keys(k) AS MATERIALIZED (
                SELECT ?1
                UNION SELECT source FROM translated WHERE node=?1
                UNION SELECT node FROM translated WHERE source=?1
                UNION SELECT t2.node FROM translated t1 JOIN translated t2
                    ON t2.source=t1.source WHERE t1.node=?1
             )
             SELECT r.call_id,r.id,r.kind,r.node,r.call_id,r.at,r.body,r.author,r.written_ms,
                r.flag,r.raised
             FROM keys
             CROSS JOIN relations r ON r.node=keys.k
             WHERE r.at IS NOT NULL AND r.call_id IS NOT NULL
               AND (r.bot_id=?2 OR EXISTS(
                   SELECT 1 FROM forks f WHERE f.bot_id=?2 AND f.source=r.bot_id AND r.id<=f.upto
               ))
             ORDER BY r.call_id,r.id",
        )?;
        let mut rows = statement.query(params![node, bot_id])?;
        let mut wanted: Option<std::collections::HashSet<&str>> = None;
        let mut held = HashMap::new();
        let mut by_step: HashMap<String, Vec<Value>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let step: String = row.get(0)?;
            let matched = if steps.len() <= 8 {
                steps.contains(&step.as_str())
            } else {
                wanted
                    .get_or_insert_with(|| steps.iter().copied().collect())
                    .contains(step.as_str())
            };
            if !matched {
                continue;
            }
            // A step with all it carries is read no further.
            if by_step
                .get(&step)
                .is_some_and(|kept| kept.len() == PER_ENTRY)
            {
                continue;
            }
            let at: i64 = row.get(5)?;
            let seen = match held.get(&at) {
                Some(seen) => *seen,
                None => *held
                    .entry(at)
                    .or_insert(at == node || self.holds_entry(head, at)?),
            };
            if !seen {
                continue;
            }
            let mut relation = view(row, 1)?;
            relation["node"] = json!(node);
            by_step.entry(step).or_default().push(relation);
        }
        Ok(by_step)
    }

    /// A page of the relations of `kinds` bot `name`'s history holds,
    /// newest first, below `before`: all of them, or those about the
    /// entries at `nodes`, past what their entries carry. Up to `limit`
    /// are looked at; a page that leaves some out is shorter, and
    /// `next_before` goes on.
    pub fn relations(
        &self,
        name: &str,
        kinds: &[String],
        nodes: Option<&[i64]>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        // No name holds `*`, `?` or `[`: with one, it is a pattern.
        let pattern = name.contains(['*', '?', '[']);
        let most = if pattern { PATTERN_PAGE } else { 256 };
        if kinds.is_empty() || kinds.len() > 16 || !(1..=most).contains(&limit) {
            return fail_with(
                "invalid_relation_page",
                "kinds names 1 to 16 kinds and limit is 1 to 256, or to 1024 with a pattern",
            );
        }
        if nodes.is_some_and(|nodes| nodes.is_empty() || nodes.len() > 400) {
            return fail_with("invalid_relation_page", "nodes names 1 to 400 entries");
        }
        if pattern {
            if name.len() > 256 {
                return fail_with(
                    "invalid_bot_filter",
                    "bot is a GLOB pattern of 1 to 256 bytes",
                );
            }
            if nodes.is_some() {
                return fail_with(
                    "invalid_relation_page",
                    "nodes names entries of one bot's history, not of a pattern's",
                );
            }
            return self.relations_matching(name, kinds, before, limit);
        }
        let snapshot = self.conn.unchecked_transaction()?;
        let bot = self.inspect(name)?;
        let rooms: Vec<(i64, i64)> = serde_json::from_str(&rooms(&self.conn, bot.bot_id)?)?;
        let before = before.unwrap_or(i64::MAX);
        // Each bot's newest of each kind, by its index, or by the entries'
        // when some entries' are asked for, merged.
        let mut statement = self.conn.prepare_cached(&match nodes {
            None => format!(
                "SELECT {RELATION} FROM relations WHERE bot_id=?1 AND kind=?2 AND id<?3
                    AND at IS NOT NULL ORDER BY id DESC LIMIT ?4"
            ),
            Some(_) => format!(
                "WITH page(p) AS (SELECT value FROM json_each(?5)), {KEYS}
                 SELECT {RELATION} FROM relations WHERE node IN (SELECT k FROM keys)
                    AND +bot_id=?1 AND +kind=?2 AND id<?3 AND at IS NOT NULL
                 ORDER BY id DESC LIMIT ?4"
            ),
        })?;
        // Each entry once, however often it was asked for.
        let nodes = nodes.map(|nodes| {
            let mut nodes = nodes.to_vec();
            nodes.sort_unstable();
            nodes.dedup();
            nodes
        });
        let page = nodes.map(|nodes| json!(nodes).to_string());
        let mut found = Vec::new();
        for &(room, upto) in &rooms {
            let before = before.min(upto.saturating_add(1));
            for kind in kinds {
                // One past the page, so a page that leaves some out says so.
                let fetched = limit as i64 + 1;
                let mut bound: Vec<&dyn rusqlite::ToSql> = vec![&room, kind, &before, &fetched];
                bound.extend(page.as_ref().map(|page| page as &dyn rusqlite::ToSql));
                let rows = statement.query_map(&*bound, |r| view(r, 0))?;
                for row in rows {
                    found.push(row?);
                }
            }
        }
        found.sort_by_key(|relation| std::cmp::Reverse(relation["id"].as_i64()));
        let more = found.len() > limit;
        found.truncate(limit);
        let mut next = more.then(|| found.last().and_then(|relation| relation["id"].as_i64()));
        // Each relation about the entries asked for is about each of them
        // it was found by, as their `history_items` entries carry it.
        let asked = match &page {
            Some(page) => {
                let mut keys = self.conn.prepare_cached(&format!(
                    "WITH page(p) AS (SELECT value FROM json_each(?1)), {KEYS} SELECT p,k FROM keys"
                ))?;
                let mut by_key: HashMap<i64, Vec<i64>> = HashMap::new();
                for row in keys.query_map([page], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)))? {
                    let (entry, key) = row?;
                    by_key.entry(key).or_default().push(entry);
                }
                for entries in by_key.values_mut() {
                    entries.sort_unstable();
                    entries.dedup();
                }
                Some(by_key)
            }
            None => None,
        };
        let mut held = HashMap::new();
        let mut entries = HashMap::new();
        let mut relations = Vec::new();
        // As many as fit in half a response, at least one: a page ends
        // before the relation that would take it past, all its copies.
        let (room, mut bytes, mut last) = (crate::output::MAX_EVENT / 2, 0, None);
        for mut relation in found {
            let id = relation["id"].as_i64();
            let at = relation["at"].as_i64().unwrap_or_default();
            let seen = match held.get(&at) {
                Some(seen) => *seen,
                None => *held.entry(at).or_insert(self.holds_entry(bot.head, at)?),
            };
            if !seen {
                last = id;
                continue;
            }
            let node = relation["node"].as_i64().unwrap_or_default();
            let mut copies = Vec::new();
            if let Some(asked) = &asked {
                for entry in asked.get(&node).into_iter().flatten() {
                    relation["node"] = json!(entry);
                    copies.push(relation.clone());
                }
            } else {
                let entry = match entries.get(&node) {
                    Some(entry) => *entry,
                    None => *entries.entry(node).or_insert(self.held_as(bot.head, node)?),
                };
                relation["node"] = json!(entry);
                copies.push(relation);
            }
            let mut size = 0;
            for copy in &copies {
                size += crate::output::encoded_len(copy)? + 1;
            }
            if !relations.is_empty() && bytes + size > room {
                next = Some(last);
                break;
            }
            bytes += size;
            relations.append(&mut copies);
            last = id;
        }
        snapshot.commit()?;
        Ok(json!({"relations":relations,"next_before":next.flatten()}))
    }

    /// [`Database::relations`] of every bot `pattern` names, each relation
    /// named with the bot whose history holds it: one a fork reads from
    /// its source comes once for each bot that holds it. Read newest
    /// first across the store, so a page goes past the relations of bots
    /// the pattern leaves out, up to [`PATTERN_PASS`] of them; up to
    /// `limit` are looked at, and as many as fit in half a response, at
    /// least one.
    fn relations_matching(
        &self,
        pattern: &str,
        kinds: &[String],
        before: Option<i64>,
        limit: usize,
    ) -> Result<Value> {
        /// A bot that reads a bot's relations, up to `upto`.
        struct Reader {
            name: String,
            head: Option<i64>,
            upto: i64,
        }
        let snapshot = self.conn.unchecked_transaction()?;
        // The forks the pattern names, by the bot each reads the relations
        // of, up to the newest when it forked. When the pattern has a literal
        // prefix, seek directly into `bots(name)` and probe `forks(bot_id)` so
        // prefix patterns do not scan every fork in the store; without a
        // prefix, scan `forks` directly rather than every bot.
        let prefix = super::glob_prefix(pattern);
        let mut forks: HashMap<i64, Vec<Reader>> = HashMap::new();
        let read_fork = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, Reader)> {
            Ok((
                r.get(0)?,
                Reader {
                    upto: r.get(1)?,
                    name: r.get(2)?,
                    head: r.get(3)?,
                },
            ))
        };
        if prefix.is_empty() {
            let mut forked = self.conn.prepare_cached(
                "SELECT forks.source,forks.upto,b.name,b.head FROM forks JOIN bots b ON b.id=forks.bot_id
                 WHERE b.name GLOB ?1 AND b.status!='deleting'",
            )?;
            for row in forked.query_map([pattern], read_fork)? {
                let (source, reader) = row?;
                forks.entry(source).or_default().push(reader);
            }
        } else {
            let mut forked = self.conn.prepare_cached(
                "SELECT forks.source,forks.upto,b.name,b.head FROM forks JOIN bots b ON b.id=forks.bot_id
                 WHERE b.name >= ?2 AND b.name < ?2 || CAST(x'ff' AS TEXT)
                   AND b.name GLOB ?1 AND b.status!='deleting'",
            )?;
            for row in forked.query_map([pattern, prefix], read_fork)? {
                let (source, reader) = row?;
                forks.entry(source).or_default().push(reader);
            }
        }
        // Who reads each bot's relations, looked up as a relation of it
        // comes: the bot, if the pattern names it, and its forks.
        let mut own = self.conn.prepare_cached(
            "SELECT name,head FROM bots WHERE id=?1 AND name GLOB ?2 AND status!='deleting'",
        )?;
        let mut readers: HashMap<i64, Vec<Reader>> = HashMap::new();
        // By id alone, newest first: the bots' own indexes would be read
        // one bot at a time.
        let mut statement = self.conn.prepare_cached(&format!(
            "SELECT bot_id,{RELATION} FROM relations WHERE id<?1
                AND +kind IN (SELECT value FROM json_each(?2)) AND at IS NOT NULL ORDER BY id DESC"
        ))?;
        let mut rows = statement.query(params![
            before.unwrap_or(i64::MAX),
            serde_json::to_string(kinds)?
        ])?;
        let room = crate::output::MAX_EVENT / 2;
        let (mut relations, mut bytes, mut looked, mut last) = (Vec::new(), 0, 0, None);
        let mut passed = 0;
        let mut next = None;
        let mut held = HashMap::new();
        let mut entries = HashMap::new();
        while let Some(row) = rows.next()? {
            let of: i64 = row.get(0)?;
            let readers = match readers.entry(of) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let named = own
                        .query_row(params![of, pattern], |r| {
                            Ok(Reader {
                                name: r.get(0)?,
                                head: r.get(1)?,
                                upto: i64::MAX,
                            })
                        })
                        .optional()?;
                    let forks = forks.remove(&of).unwrap_or_default();
                    new.insert(named.into_iter().chain(forks).collect())
                }
            };
            if readers.is_empty() {
                passed += 1;
                if passed == PATTERN_PASS {
                    next = Some(row.get::<_, i64>(1)?);
                    break;
                }
                continue;
            }
            if looked == limit {
                next = last;
                break;
            }
            looked += 1;
            let relation = view(row, 1)?;
            let id = relation["id"].as_i64().unwrap_or_default();
            let at = relation["at"].as_i64().unwrap_or_default();
            let node = relation["node"].as_i64().unwrap_or_default();
            // Each reader's copy, the page ending before them where they
            // would take it past its room.
            let (mut copies, mut size) = (Vec::new(), 0);
            for reader in readers.iter().filter(|reader| id <= reader.upto) {
                let seen = match held.get(&(reader.head, at)) {
                    Some(&seen) => seen,
                    None => {
                        let seen = self.holds_entry(reader.head, at)?;
                        held.insert((reader.head, at), seen);
                        seen
                    }
                };
                if !seen {
                    continue;
                }
                let entry = match entries.get(&(reader.head, node)) {
                    Some(&entry) => entry,
                    None => {
                        let entry = self.held_as(reader.head, node)?;
                        entries.insert((reader.head, node), entry);
                        entry
                    }
                };
                let mut relation = relation.clone();
                relation["node"] = json!(entry);
                relation["bot"] = json!(reader.name);
                size += crate::output::encoded_len(&relation)? + 1;
                copies.push(relation);
            }
            if !relations.is_empty() && bytes + size > room {
                next = last;
                break;
            }
            bytes += size;
            relations.append(&mut copies);
            last = Some(id);
        }
        drop(rows);
        snapshot.commit()?;
        Ok(json!({"relations":relations,"next_before":next}))
    }

    /// A page of the entries flag `flag` is raised on in the histories of
    /// the bots `bot` names, a name or a GLOB pattern: each with the bot,
    /// the entry as its history holds it, and the relation that raised
    /// it. Read in the order they were raised, after `after` (the last
    /// page's `next_after`), up to `limit` and as many as fit in half a
    /// response, at least one.
    pub fn flagged(
        &self,
        bot: &str,
        flag: &str,
        after: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<Value> {
        if !(1..=FLAGGED_PAGE).contains(&limit) {
            return fail_with("invalid_flag_page", "limit is 1 to 1024");
        }
        if bot.is_empty() || bot.len() > 256 {
            return fail_with(
                "invalid_bot_filter",
                "bot is a name or a GLOB pattern of 1 to 256 bytes",
            );
        }
        let snapshot = self.conn.unchecked_transaction()?;
        let (relation, bot_id) = after.unwrap_or((0, 0));
        let mut statement = self.conn.prepare_cached(
            "SELECT b.name,b.head,f.node,f.call_id,f.bot_id,
                r.id,r.kind,r.node,r.call_id,r.at,r.body,r.author,r.written_ms,r.flag,r.raised
             FROM flags f JOIN bots b ON b.id=f.bot_id JOIN relations r ON r.id=f.relation
             WHERE f.flag=?1 AND (f.relation,f.bot_id)>(?2,?3) AND b.name GLOB ?4
                AND b.status!='deleting'
             ORDER BY f.relation,f.bot_id",
        )?;
        // A name holds no `*`, `?` or `[`, so it names one bot as a
        // pattern too.
        let mut rows = statement.query(params![flag, relation, bot_id, bot])?;
        let room = crate::output::MAX_EVENT / 2;
        let (mut flagged, mut bytes, mut next) = (Vec::new(), 0, None);
        let mut last = None;
        while let Some(row) = rows.next()? {
            let (name, head, node): (String, Option<i64>, i64) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let call_id: String = row.get(3)?;
            let mut relation = view(row, 5)?;
            let entry = self.held_as(head, node)?;
            relation["node"] = json!(entry);
            let mut item = json!({"bot": name, "node": entry, "relation": relation});
            if !call_id.is_empty() {
                item["call_id"] = json!(call_id);
            }
            let size = crate::output::encoded_len(&item)? + 1;
            if flagged.len() == limit || (!flagged.is_empty() && bytes + size > room) {
                next = last;
                break;
            }
            bytes += size;
            last = Some(json!([item["relation"]["id"], row.get::<_, i64>(4)?]));
            flagged.push(item);
        }
        drop(rows);
        snapshot.commit()?;
        Ok(json!({"flagged": flagged, "next_after": next}))
    }
}

/// The most a page of [`Database::flagged`] lists.
const FLAGGED_PAGE: usize = 1024;

/// Write `placed`, under `request_id` when a client named one, raising
/// or lowering its flag; the relation as reads give it.
fn insert(conn: &Connection, placed: &Placed, request_id: Option<&str>) -> Result<Value> {
    let flag_of = placed.to.flag.as_ref();
    let relation = conn
        .prepare_cached(&format!(
            "INSERT INTO relations(bot_id,kind,node,call_id,at,body,author,request_id,written_ms,
                flag,raised)
             VALUES (?,?,?,?,?,?,?,?,?,?,?) RETURNING {RELATION}"
        ))?
        .query_row(
            params![
                placed.bot_id,
                placed.to.kind,
                placed.to.node,
                placed.to.call_id,
                placed.at,
                placed.to.body,
                placed.author,
                request_id,
                epoch_ms(),
                flag_of.map(|flag| &flag.name),
                flag_of.map(|flag| flag.raised),
            ],
            |r| view(r, 0),
        )?;
    flag(conn, placed.bot_id, &relation)?;
    applied(conn, &relation)?;
    Ok(relation)
}
