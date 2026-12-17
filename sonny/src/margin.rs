//! The margin beside the conversation: notes a bot keeps there with the
//! `margin` tool Sonny declares on it, each pinned to the point in the
//! conversation where it was first put. A marker where a note was put
//! scrolls the margin to it, and the note's ↑ scrolls the conversation
//! back there.
//!
//! Each taken call, and each note the person takes away, is written on
//! the bot as a relation ([`RELATED`], [`CLOSED_KIND`]), so the margin's
//! state is the bot's own and any window reads it from there: only the
//! relations written since it last looked, never the history. Each
//! window keeps the margin as it last read it, by the bot's key, and
//! where it read to.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::live::FRESH;

use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::screen::{BUTTON, Mark, Tag};
use crate::transcript::Markdown;

/// The name of the tool a bot keeps notes in the margin with.
pub const TOOL: &str = "margin";

/// What a note is, as the agent names it: state, each kind of it able to
/// become false or finished. The margin draws them in this order and
/// gives them rows in it when it is short.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Something waits on the person, with what to do and its links.
    Waits,
    /// Something they follow, kept filled live.
    Follows,
    /// What they asked to keep beside them.
    Pinned,
}

/// The kinds, by the names a call gives them.
pub const KINDS: [&str; 3] = ["waits", "follows", "pinned"];

impl Kind {
    pub fn read(name: &str) -> Option<Self> {
        match name.trim() {
            "waits" => Some(Kind::Waits),
            "follows" => Some(Kind::Follows),
            "pinned" => Some(Kind::Pinned),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        KINDS[self as usize]
    }
}

/// The kind a call names, if it names one of [`KINDS`].
fn kind(arguments: &Value) -> Option<Kind> {
    arguments["kind"].as_str().and_then(Kind::read)
}
/// The most notes a margin holds, as `[sonny] margin_notes` sets it,
/// and the most rows a note draws at the margin's [`WIDTH`], as
/// `margin_note_lines` does: a call past either is refused, and says why.
#[cfg(not(test))]
static MOST: [std::sync::atomic::AtomicUsize; 2] = [
    std::sync::atomic::AtomicUsize::new(agent_client::config::MARGIN_NOTES as usize),
    std::sync::atomic::AtomicUsize::new(agent_client::config::MARGIN_NOTE_LINES as usize),
];

// Each test's own, so one that sets them changes no other running beside it.
#[cfg(test)]
thread_local! {
    static MOST: [std::cell::Cell<usize>; 2] = const {
        [
            std::cell::Cell::new(agent_client::config::MARGIN_NOTES as usize),
            std::cell::Cell::new(agent_client::config::MARGIN_NOTE_LINES as usize),
        ]
    };
}

fn most(which: usize) -> usize {
    #[cfg(not(test))]
    return MOST[which].load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    return MOST.with(|most| most[which].get());
}

fn set_most(which: usize, to: u64) {
    let to = usize::try_from(to).unwrap_or(usize::MAX).max(1);
    #[cfg(not(test))]
    MOST[which].store(to, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    MOST.with(|most| most[which].set(to));
}

/// The most notes a margin holds; [`set_most`] sets it.
pub fn most_notes() -> usize {
    most(0)
}

/// The most rows a note draws at [`WIDTH`].
pub fn most_lines() -> usize {
    most(1)
}

/// The margin's limits, as `[sonny] margin_notes` and
/// `margin_note_lines` say: each at least one.
pub fn set_limits(notes: u64, lines: u64) {
    set_most(0, notes);
    set_most(1, lines);
}
/// The most of a note's Markdown kept, and of a file read for one.
const NOTE_BYTES: usize = 64 * 1024;
/// The most lines of a file read for a note's rows, which show the first
/// few and say how many more there are.
const FILE_LINES: usize = 400;
/// The columns a note's rows are counted at: the margin's own, as the
/// narrowest window that shows it beside the conversation draws them, so
/// a note's count is the same in every window, and no wider one draws it
/// in more rows.
pub const WIDTH: usize = crate::pane::MARGIN as usize - 2;
/// What a note's rows start with, under its title.
const BODY: &str = "     ";
/// The most rows a note is drawn in, however many the person lets it
/// have, so all the notes together stay under what a
/// [`crate::screen::Screen`] keeps.
const NOTE_ROWS: usize = 600;

/// What the tool says to the bot: that a note is state with an exit, of
/// one of three kinds, and that the reply stands alone. How to keep the
/// margin, such as one needs-you note, is in the `margin` skill, not here
/// or in a role.
const DESCRIPTION: &str = "Keep state beside the conversation, in the margin the person sees next to your \
         replies. Your reply reads whole on its own: a note never holds part of an answer, and a \
         reply never points to a note for content. A note is state that can become false or \
         finished, of one kind: waits (something waits on the person: what to do, its links and \
         any draft ready to send), follows (something they follow, kept filled with live wherever \
         a source, a file or the tasks show it), or pinned (they asked to keep it beside them). \
         Designs, diagrams, comparisons, results, done reports, what changed and files you walk \
         through are not notes: they go in your reply, or in a file your reply names when long. \
         Every note has an exit: remove it in the turn its condition ends, such as a review done, \
         a draft sent or a check passed. Posting the same id again replaces that note in place. \
         Where a note ages, such as a pull request's state, say when it was last checked, in the \
         person's time zone. Give markdown, file (a path in your own folder, shown as it stands; \
         for a file in a task's copy, put its content in markdown, since that copy goes away with \
         the task) or from (a task's note, as the lookout names it, shown as the task keeps it). Ask a question where the person answers, never in a note: \
         a note may point to it, with opens naming the agent that asked, and never repeats its \
         text.";

/// What a call is answered that puts a note up again just as it stands:
/// the margin shows nothing new.
pub const UNCHANGED: &str = "In the margin, unchanged.";

/// The `margin` tool as Sonny declares it on a bot.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "id": {"type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,39}$",
                    "description": "The note's short name, such as routing or repro."},
                "kind": {"type": "string", "enum": KINDS,
                    "description": "Every call but a removal names one."},
                "title": {"type": "string", "minLength": 1, "maxLength": 80,
                    "description": "A few words, shown on the note."},
                "markdown": {"type": "string", "maxLength": NOTE_BYTES,
                    "description": "The note, as Markdown."},
                "live": {"type": "boolean",
                    "description": "true: markdown has Jinja blanks Sonny keeps filled, as the live tool's markdown."},
                "file": {"type": "string", "minLength": 1,
                    "description": "Or a file to show, absolute or from your folder."},
                "from": {"type": "string", "pattern": "^[A-Za-z0-9._-]{1,128}/[a-z0-9][a-z0-9-]{0,39}$",
                    "description": "Or a task's note to show, as \"task/id\"."},
                "opens": {"type": "string", "pattern": "^[A-Za-z0-9._-]{0,128}$",
                    "description": "An agent the note is about, by name, such as a task whose question waits on the person: the note gets a button opening it beside the conversation. Empty removes the button."},
                "remove": {"type": "boolean", "description": "true takes the note away."}
            },
            "required": ["id"],
            "additionalProperties": false
        },
        "answered_by": crate::served::TAG
    })
}

/// What a `margin` call is answered: "In the margin.", or refused, typed,
/// as [`refusal`] says, by the margin of `bot` as its relations say it
/// stands. It is brought up from where it was last brought up here,
/// kept under its key in `store` apart from a window's, so each call
/// reads only the relations written since. The host answers one call of
/// a bot's at a time and hands each in before the next ([`serial`]), so
/// each reads every note answered before it. A call answered then stays,
/// whatever the limits are now.
pub async fn answer(
    client: &agent_client::Client,
    store: &Path,
    bot: &str,
    arguments: &Value,
) -> Result<String, (&'static str, String)> {
    let unread = |why: String| ("margin_unread", why);
    // As the person's config says now; one that does not read, the defaults.
    let sonny = agent_client::config::load()
        .map(|config| config.sonny)
        .unwrap_or_default();
    set_limits(sonny.margin_notes, sonny.margin_note_lines);
    let page = (client
        .request("bots", json!({"name": bot, "limit": 1}))
        .await)
        .map_err(|e| unread(e.to_string()))?;
    let record = (page["bots"].get(0))
        .filter(|record| record["name"] == bot)
        .ok_or(unread(format!("{bot} is gone")))?;
    let id = record["bot_id"]
        .as_i64()
        .ok_or(unread(format!("{bot} is gone")))?;
    let workspace = (record["workspace"].as_str())
        .map(PathBuf::from)
        .unwrap_or_default();
    let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.to_owned());
    let key = crate::reactions::key(&store, id);
    let mut margin = Margin::load(Some(&answers(&key)));
    let short = || unread(format!("{bot}'s margin was read short"));
    let mut brought = relations(client, bot, margin.cursor())
        .await
        .ok_or_else(short)?;
    // Its notes from before Sonny wrote them as relations: written now,
    // once. Goes with [`BACKFILLED`].
    if !brought.ready {
        if !backfill_bot(client, record).await {
            return Err(short());
        }
        brought = relations(client, bot, margin.cursor())
            .await
            .ok_or_else(short)?;
    }
    if margin.bring(brought).is_none() {
        return Err(short());
    }
    if let Some((code, why)) = margin.refusal(arguments) {
        return Err((code, why));
    }
    if margin.unchanged(arguments) {
        return Ok(UNCHANGED.into());
    }
    match live(arguments) {
        Some(template) if shown_as_template(arguments) => {
            let data = crate::template::Data {
                store: Some(store),
                // The ones the person set up, as the window has them: the
                // commons keeps nothing a blank reads.
                sources: crate::template::configured_sources(),
                folder: workspace,
                now: SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64),
                // The host does not read where the tasks stand: a blank
                // that names one is filled in the window.
                tasks: Default::default(),
            };
            filled(template, &data)
        }
        _ => Ok("In the margin.".into()),
    }
}

/// The lock [`answer`]ing `bot`'s `margin` calls takes, held until the
/// answer is handed in, so calls one response makes together are
/// answered one after another, each knowing the notes before it.
pub fn serial(bot: &str) -> Arc<tokio::sync::Mutex<()>> {
    static BOTS: std::sync::Mutex<Vec<(String, Arc<tokio::sync::Mutex<()>>)>> =
        std::sync::Mutex::new(Vec::new());
    let mut bots = BOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, lock)) = bots.iter().find(|(name, _)| name == bot) {
        return lock.clone();
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    bots.push((bot.to_owned(), lock.clone()));
    lock
}

/// The relation a taken `margin` call says of itself, as its result's
/// `relates_to`: the call's arguments, which say what it did to its note,
/// or that they were too long to carry and are read from the call.
pub fn relation(arguments: &Value) -> Value {
    let fits = serde_json::to_string(arguments).is_ok_and(|text| text.len() <= RELATION_BYTES);
    let body = match fits {
        true => arguments.clone(),
        false => json!({"cut": true}),
    };
    json!({"kind": RELATED, "body": body})
}

/// The relation of a note the person took away: about the call that
/// first put it up, at that call, so a fork made since sees it only
/// when its history holds that call.
pub fn closed_relation(bot: &str, note: &Note, request_id: String) -> Option<Value> {
    let node = note.node?;
    Some(
        json!({"op": "relate", "bot": bot, "at": node, "request_id": request_id,
        "kind": CLOSED_KIND, "target": {"node": node, "call_id": note.call},
        "body": {"id": note.id}}),
    )
}

/// The relation that starts a side chat's margin at `head`, its copy:
/// the notes before are its source's, and none of its own.
pub fn start_relation(bot: &str, head: i64) -> Value {
    json!({"op": "relate", "bot": bot, "at": head, "request_id": "margin-start",
        "kind": START, "target": {"node": head}})
}

/// Whether `relation`, heard on a bot's stream, changes its margin.
pub fn is_related(relation: &Value) -> bool {
    (relation["kind"].as_str()).is_some_and(|kind| RELATION_KINDS.contains(&kind))
}

/// A taken `margin` call, as its relation says it.
pub const RELATED: &str = "sonny.margin";
/// A note the person took away.
pub const CLOSED_KIND: &str = "sonny.margin.closed";
/// A side chat's margin starting empty at its copy.
pub const START: &str = "sonny.margin.start";
/// Every relation before this one in a bot's history was written: its
/// notes from before Sonny wrote relations among them. Goes with
/// [`BACKFILLED`].
pub const READY: &str = "sonny.margin.ready";
const RELATION_KINDS: [&str; 4] = [RELATED, CLOSED_KIND, START, READY];
/// The most a relation's body holds, as the daemon takes it.
const RELATION_BYTES: usize = 2048;

/// What [`relations`] found of a margin's relations past where it stood.
#[derive(Debug, Default)]
pub struct Relations {
    /// Oldest first, each body the call's arguments.
    relations: Vec<Value>,
    /// Read from no notes: the margin's first read, or a side chat's from
    /// its copy.
    fresh: bool,
    /// Whether the bot's relations say all its margin did: false only
    /// until its notes from before relations are written.
    ready: bool,
    /// The newest relation read, where the margin stands once brought up.
    newest: Option<i64>,
}

impl Relations {
    /// The notes the person took away among them, by id.
    pub fn closes(&self) -> impl Iterator<Item = &str> {
        (self.relations.iter())
            .filter(|relation| relation["kind"] == CLOSED_KIND)
            .filter_map(|relation| relation["body"]["id"].as_str())
    }
}

/// The relations of `bot`'s margin written past `cursor` (all of them
/// with none), back to a side chat's start, each `margin` call's with
/// its arguments, those too long for its body read from the call. None
/// when a read fails.
pub async fn relations(
    client: &agent_client::Client,
    bot: &str,
    cursor: Option<i64>,
) -> Option<Relations> {
    let mut read = Relations {
        fresh: cursor.is_none(),
        ready: cursor.is_some(),
        ..Relations::default()
    };
    let mut asked = json!({"bot": bot, "kinds": RELATION_KINDS, "limit": 256});
    'pages: loop {
        let page = client.request("relations", asked.clone()).await.ok()?;
        for relation in page["relations"].as_array().into_iter().flatten() {
            let id = relation["id"].as_i64().unwrap_or_default();
            if cursor.is_some_and(|cursor| id <= cursor) {
                break 'pages;
            }
            read.newest = read.newest.max(Some(id));
            match relation["kind"].as_str() {
                Some(START) => {
                    (read.fresh, read.ready) = (true, true);
                    break 'pages;
                }
                Some(READY) => read.ready = true,
                _ => read.relations.push(relation.clone()),
            }
        }
        match page["next_before"].as_i64() {
            Some(before) => asked["before"] = json!(before),
            None => break,
        }
    }
    read.relations.reverse();
    // A call too long to carry is read from the history: one of the
    // agent's own from its node, a script's step from the steps its call
    // ran, which its turn keeps.
    let cut = |relation: &&mut Value| relation["body"]["cut"] == true;
    let nodes: Vec<i64> = (read.relations.iter_mut().filter(cut))
        .filter(|relation| {
            !relation["call_id"]
                .as_str()
                .is_some_and(|call| call.contains('/'))
        })
        .filter_map(|relation| relation["node"].as_i64())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut arguments: HashMap<(i64, String), Value> = HashMap::new();
    if !nodes.is_empty() {
        let (items, short) = crate::needs::items(client, bot, &nodes).await;
        if short {
            return None;
        }
        arguments.extend(
            (items.iter())
                .filter(|(_, item)| item["type"] == "function_call")
                .filter_map(|(node, item)| {
                    Some((
                        (*node, item["call_id"].as_str()?.to_owned()),
                        arguments_of(item),
                    ))
                }),
        );
    }
    for relation in read.relations.iter_mut().filter(cut) {
        let node = relation["node"].as_i64().unwrap_or_default();
        let call = relation["call_id"].as_str().unwrap_or_default().to_owned();
        if let Some((script, _)) = call.split_once('/')
            && !arguments.contains_key(&(node, call.clone()))
        {
            // Read as the agent that ran it: a fork's source, for one
            // the fork was copied with.
            let from = &relation["by"]["from"];
            let asked = json!({"bot": from["bot"].as_str().unwrap_or(bot),
                "turn": from["turn"], "call_id": script, "names": [TOOL]});
            let mut steps = Vec::new();
            let mut read = crate::needs::read_steps(client, asked, script, &mut steps).await;
            // That agent deleted since: read where this one's history
            // answered the script, which keeps its steps.
            if read
                .as_ref()
                .is_err_and(|code| code == "bot_not_found" || code == "turn_not_found")
            {
                steps.clear();
                read = match answered_at(client, bot, node, script).await? {
                    Some(at) => {
                        let asked =
                            json!({"bot": bot, "node": at, "call_id": script, "names": [TOOL]});
                        crate::needs::read_steps(client, asked, script, &mut steps).await
                    }
                    None => Ok(()),
                };
            }
            read.ok()?;
            arguments.extend(
                (steps.iter())
                    .filter(|item| item["type"] == "function_call")
                    .filter_map(|item| {
                        Some((
                            (node, item["call_id"].as_str()?.to_owned()),
                            arguments_of(item),
                        ))
                    }),
            );
        }
        relation["body"] = arguments.get(&(node, call)).cloned().unwrap_or(Value::Null);
    }
    Some(read)
}

/// The node of `bot`'s history after `node` that answered call `call`
/// whose script ran steps: none when no such node holds it, nothing when
/// a read fails.
async fn answered_at(
    client: &agent_client::Client,
    bot: &str,
    node: i64,
    call: &str,
) -> Option<Option<i64>> {
    let mut after = node;
    loop {
        let asked = json!({"bot": bot, "limit": 400, "min_node": after + 1, "oldest_first": true});
        let page = client.request("history_nodes", asked).await.ok()?;
        let mut nodes: Vec<i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|node| node["node"].as_i64())
            .collect();
        nodes.sort_unstable();
        let Some(&last) = nodes.last() else {
            return Some(None);
        };
        let mut rest = &nodes[..];
        while !rest.is_empty() {
            let entries = page_of(client, bot, &mut rest).await?;
            for entry in &entries {
                if (entry["stepped"].as_array().into_iter().flatten())
                    .any(|stepped| stepped == call)
                {
                    return Some(entry["node"].as_i64());
                }
            }
        }
        after = last;
    }
}

/// The entries of `bot`'s history at the first of `rest` that one page
/// holds, `rest` left at those after: none when the read fails or holds
/// none, as the daemon cuts a page to its bytes.
async fn page_of(
    client: &agent_client::Client,
    bot: &str,
    rest: &mut &[i64],
) -> Option<Vec<Value>> {
    let ask = &rest[..rest.len().min(crate::HISTORY_NODES)];
    let read = crate::history_items(client, json!({"bot": bot, "nodes": ask}))
        .await
        .ok()?;
    let Value::Array(entries) = read["items"].clone() else {
        return None;
    };
    *rest = rest.get(entries.len()..).filter(|_| !entries.is_empty())?;
    Some(entries)
}

/// A call's arguments, as its item keeps them.
fn arguments_of(item: &Value) -> Value {
    match &item["arguments"] {
        Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
        arguments => arguments.clone(),
    }
}

/// The one-time step writing, as relations, what each agent's margin
/// did before Sonny wrote relations ([`backfill_bot`]), once a store.
pub const BACKFILLED: &str = "margin-relations";

/// One listed agent's old notes, unless its relations say it
/// is done: its history read oldest first, each `margin` call taken and
/// each close the person sent written as the relation Sonny writes now,
/// in the order they happened, then [`READY`] at its first entry, which
/// every fork of it holds. A side chat's from its copy. Whether it is
/// done.
pub async fn backfill_bot(client: &agent_client::Client, record: &Value) -> bool {
    let Some(bot) = record["name"].as_str() else {
        return true;
    };
    let done = json!({"bot": bot, "kinds": [READY, START], "limit": 1});
    match client.request("relations", done).await {
        Ok(page)
            if page["relations"]
                .as_array()
                .is_some_and(|page| !page.is_empty()) =>
        {
            return true;
        }
        Ok(_) => {}
        // Deleted since it was listed: nothing left to say.
        Err(error) => return error.code == "unknown_bot",
    }
    // Where each note was first put, by id: its close is about that call.
    let mut first: HashMap<String, (i64, String)> = HashMap::new();
    let mut calls: HashMap<String, (i64, Value)> = HashMap::new();
    // A side chat's own history starts at its copy, as its `forked`
    // event, its first, says: before it are its source's notes.
    let mut started = None;
    if crate::side_copy(record).is_some() {
        let asked = json!({"bot": bot, "after": 0, "limit": 1});
        let Ok(page) = client.request("events", asked).await else {
            return false;
        };
        let first = &page["events"][0];
        started = (first["event"] == "forked")
            .then(|| first["data"]["checkpoint"].as_i64())
            .flatten();
    }
    let (mut after, mut oldest) = (started.unwrap_or(0), started);
    loop {
        let asked = json!({"bot": bot, "limit": 400, "min_node": after + 1, "oldest_first": true});
        let Ok(page) = client.request("history_nodes", asked).await else {
            return false;
        };
        let mut nodes: Vec<i64> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|node| node["node"].as_i64())
            .collect();
        nodes.sort_unstable();
        let Some(&last) = nodes.last() else {
            break;
        };
        let mut rest = &nodes[..];
        while !rest.is_empty() {
            let Some(entries) = page_of(client, bot, &mut rest).await else {
                return false;
            };
            for entry in &entries {
                let Some(node) = entry["node"].as_i64() else {
                    continue;
                };
                let mut items = Vec::new();
                if !crate::needs::read_steps_before(client, bot, entry, &mut items).await {
                    return false;
                }
                items.extend(
                    entry
                        .get("item")
                        .map(crate::responses)
                        .into_iter()
                        .flatten(),
                );
                for item in items {
                    let call = item["call_id"].as_str().unwrap_or("").to_owned();
                    let relate = match (item["type"].as_str(), item["role"].as_str()) {
                        // Only Sonny's own close message, as the person sent it.
                        (_, Some("user")) if entry["origin"] == "margin" => {
                            let Some((id, _)) = changed(&item) else {
                                continue;
                            };
                            let Some((at, call)) = first.get(&id) else {
                                continue;
                            };
                            json!({"at": node, "request_id": format!("margin-closed.{node}"),
                                "kind": CLOSED_KIND, "target": {"node": at, "call_id": call},
                                "body": {"id": id}})
                        }
                        (Some("function_call"), _) if item["name"] == TOOL => {
                            calls.insert(call, (node, arguments_of(&item)));
                            continue;
                        }
                        (Some("function_call_output"), _) => {
                            let Some((at, arguments)) = calls.remove(&call) else {
                                continue;
                            };
                            if !answered(&item) || crate::denial(&item).is_some() {
                                continue;
                            }
                            if let Some(id) = arguments["id"].as_str() {
                                first
                                    .entry(id.trim().to_owned())
                                    .or_insert((at, call.clone()));
                            }
                            let mut relate = relation(&arguments);
                            relate["at"] = json!(at);
                            // The daemon's names take only these.
                            let named: String = (call.chars())
                                .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
                                .take(100)
                                .collect();
                            relate["request_id"] = json!(format!("margin.{at}.{named}"));
                            relate["target"] = json!({"node": at, "call_id": call});
                            relate
                        }
                        _ => continue,
                    };
                    if !related(client, bot, relate).await {
                        return false;
                    }
                }
            }
        }
        oldest = oldest.or(nodes.first().copied());
        after = last;
    }
    // An agent with no history has nothing to say, and nowhere to say it.
    let Some(oldest) = oldest else {
        return true;
    };
    let ready = json!({"at": oldest, "request_id": "margin-ready", "kind": READY,
        "target": {"node": oldest}});
    related(client, bot, ready).await
}

/// `relate` on `bot` written; one the history no longer holds, or would
/// not take, left unsaid. Whether it was written or left.
async fn related(client: &agent_client::Client, bot: &str, mut relate: Value) -> bool {
    relate["op"] = json!("relate");
    relate["bot"] = json!(bot);
    match client.request("relate", relate).await {
        Ok(_) => true,
        Err(error) => matches!(
            error.code.as_str(),
            "item_not_in_bot_history" | "invalid_relation"
        ),
    }
}

/// The template a call gives: its `markdown`, when `live` is true.
fn live(arguments: &Value) -> Option<&str> {
    (arguments["live"] == true)
        .then(|| arguments["markdown"].as_str())
        .flatten()
}

/// Whether a call's note shows its live `markdown`: no file or task's
/// note named over it.
fn shown_as_template(arguments: &Value) -> bool {
    live(arguments).is_some()
        && arguments["from"].as_str().and_then(from).is_none()
        && !(arguments["file"].as_str()).is_some_and(|file| !file.trim().is_empty())
}

/// What a call posting live `template` is answered, filled from `data` as the
/// tool host has it: refused when it does not read as a template, names a
/// source the person has not set up, does not fill now, or fills to more
/// rows than a note draws ([`rows`]); else what it shows now, or why it
/// does not fill yet, as a blank that names a task the window fills.
fn filled(template: &str, data: &crate::template::Data) -> Result<String, (&'static str, String)> {
    // Whole or not at all: a template cut short would read as another.
    if template.len() > NOTE_BYTES {
        return Err((
            "margin_note_too_long",
            format!(
                "the template is {} bytes and a margin note holds at most {NOTE_BYTES}: \
                 keep what it says short and let its blanks fill the rest",
                template.len()
            ),
        ));
    }
    crate::template::refusal(template, data, crate::template::To::Window)
        .map_err(|why| (crate::template::REFUSED, why))?;
    let (filled, reads) = crate::template::render(template, data);
    match filled {
        // The host does not know where the tasks stand: what it filled
        // from none would tell the agent a count the window never shows,
        // as a live block's answer says ([`crate::live::answer`]).
        _ if reads.tasks => Ok("In the margin, filled as it changes; it reads the tasks, \
            which only the window knows, so it does not fill here."
            .to_owned()),
        Err(why) => Ok(format!("In the margin; it does not fill here yet ({why}).")),
        Ok(text) if rows(&text) > most_lines() => Err((
            "margin_note_too_long",
            format!(
                "the template fills to {} rows in the margin and a note holds at most {}: \
                 a note is state in a few rows, so show less of what it reads, such as a \
                 source's newest few events or the lines of a file that matter",
                rows(&text),
                most_lines()
            ),
        )),
        Ok(text) => Ok(format!(
            "In the margin, filled as it changes. It shows now:\n{text}"
        )),
    }
}

/// Where [`answer`] keeps the margin of the bot kept under `key` as it
/// was answered: apart from the window's, which only a window writes.
fn answers(key: &str) -> String {
    format!("{key}.answered")
}

/// Whether a call's `output` says it was taken: neither failed nor
/// refused.
fn answered(output: &Value) -> bool {
    output["failed"] != true && !crate::reactions::refused(output)
}

/// What a note shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Markdown(String),
    /// Markdown with blanks, filled as what they read changes
    /// ([`crate::template`]).
    Template(String),
    File(String),
    /// A file's text as read where another bot keeps it, shown as the
    /// file is: only what a [`Body::From`] shows.
    Read {
        path: String,
        text: String,
    },
    /// Another bot's note `id`, as it was last read there: kept once that
    /// bot or its note is gone.
    From {
        bot: String,
        id: String,
        /// Its title there, as this note last took it.
        title: Option<String>,
        shown: Option<Box<Body>>,
        /// The folder what it shows was read from there, for its pictures.
        folder: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub body: Body,
    /// The call that first put it here, where it is pinned.
    pub call: String,
    /// The history's entry that call is in, which the person's closing
    /// it is about ([`closed_relation`]).
    pub node: Option<i64>,
    /// The turn that last changed it after it was put there.
    pub turn: Option<i64>,
    /// The agent its button opens beside the conversation.
    pub opens: Option<String>,
    /// When the call that last put it up or changed it was written, in
    /// Unix milliseconds, shown over it under the mouse as a message's
    /// time is.
    pub written: Option<i64>,
}

/// What a call did to the margin.
#[derive(Debug, PartialEq)]
pub enum Change {
    /// A note new to the margin, by its id.
    Posted(String),
    Updated(String),
    /// A note taken away, by its title.
    Removed(String),
}

#[derive(Clone, Default)]
struct Kept {
    notes: Vec<Note>,
    /// The person closed the margin: it stays closed until they open it.
    closed: bool,
    /// The newest of the bot's margin relations the notes were brought up
    /// to: a window reads only those written after it ([`relations`]).
    cursor: Option<i64>,
    /// What another bot's template note last filled to here, by note id:
    /// kept, as a file read there is, once that bot's folder is gone.
    filled: BTreeMap<String, String>,
}

impl Kept {
    fn json(&self) -> Value {
        let notes: Vec<Value> = (self.notes.iter())
            .map(|note| {
                let mut json = json!({"id": note.id, "title": note.title,
                    "kind": note.kind.name(), "call": note.call, "node": note.node,
                    "turn": note.turn, "opens": note.opens, "written": note.written});
                body_json(&note.body, &mut json);
                json
            })
            .collect();
        json!({"notes": notes, "closed": self.closed, "cursor": self.cursor,
            "filled": self.filled})
    }

    /// What [`Kept::json`] wrote; a note it cannot read is left out, as
    /// is one that names no kind.
    fn read(json: &Value) -> Self {
        let text = |note: &Value, key: &str| note[key].as_str().map(str::to_owned);
        let notes = (json["notes"].as_array().into_iter().flatten())
            .filter_map(|note| {
                let body = body_read(note)?;
                Some(Note {
                    id: text(note, "id")?,
                    title: text(note, "title")?,
                    kind: Kind::read(note["kind"].as_str()?)?,
                    body,
                    call: text(note, "call")?,
                    node: note["node"].as_i64(),
                    turn: note["turn"].as_i64(),
                    opens: text(note, "opens"),
                    written: note["written"].as_i64(),
                })
            })
            .collect();
        Kept {
            notes,
            closed: json["closed"] == true,
            cursor: json["cursor"].as_i64(),
            filled: (json["filled"].as_object().into_iter().flatten())
                .filter_map(|(id, text)| Some((id.clone(), text.as_str()?.to_owned())))
                .collect(),
        }
    }
}

/// `note` as the call `arguments` leaves it: what the call says taken,
/// what it does not say kept as it was.
fn as_told(mut note: Note, arguments: &Value) -> Option<Note> {
    let title = arguments["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let Some(title) = title {
        note.title = title.to_owned();
    }
    if let Some(body) = note_body(arguments, &note.body) {
        note.body = body;
    }
    // An agent's name, or none for an empty one; unsaid, as it was.
    if let Some(opens) = arguments["opens"].as_str().map(str::trim) {
        note.opens = Some(opens.to_owned()).filter(|name| is_agent(name));
    }
    note.kind = kind(arguments)?;
    Some(note)
}

/// What the call `arguments` says a note shows, over what it showed
/// (`had`); none when it says nothing of it.
fn note_body(arguments: &Value, had: &Body) -> Option<Body> {
    match (
        arguments["from"].as_str().and_then(from),
        arguments["file"].as_str(),
        live(arguments),
        arguments["markdown"].as_str(),
    ) {
        // The same note again keeps what was read of it.
        (Some((bot, id)), ..) => Some(match had {
            Body::From {
                bot: b,
                id: i,
                title,
                shown,
                folder,
            } if *b == bot && *i == id => Body::From {
                bot,
                id,
                title: title.clone(),
                shown: shown.clone(),
                folder: folder.clone(),
            },
            _ => Body::From {
                bot,
                id,
                title: None,
                shown: None,
                folder: None,
            },
        }),
        (_, Some(file), ..) if !file.trim().is_empty() => Some(Body::File(file.trim().to_owned())),
        (_, _, Some(template), _) => Some(Body::Template(cut(template, NOTE_BYTES).to_owned())),
        (.., Some(markdown)) => Some(Body::Markdown(cut(markdown, NOTE_BYTES).to_owned())),
        _ => None,
    }
}

/// A note's words as a reply quotes them: its text, a file's path, or
/// what another bot's note showed when last read.
fn said(body: &Body) -> String {
    match body {
        Body::Markdown(text) | Body::Template(text) | Body::Read { text, .. } => text.clone(),
        Body::File(path) => path.clone(),
        Body::From { shown, .. } => shown.as_deref().map(said).unwrap_or_default(),
    }
}

/// `body` written into a kept note's `json`.
fn body_json(body: &Body, json: &mut Value) {
    match body {
        Body::Markdown(text) => json["markdown"] = json!(text),
        Body::Template(text) => {
            json["markdown"] = json!(text);
            json["live"] = json!(true);
        }
        Body::File(path) => json["file"] = json!(path),
        Body::Read { path, text } => {
            json["read"] = json!(path);
            json["text"] = json!(text);
        }
        Body::From {
            bot,
            id,
            title,
            shown,
            folder,
        } => {
            json["from"] = json!(format!("{bot}/{id}"));
            json["shown_title"] = json!(title);
            json["shown_folder"] = json!(folder);
            if let Some(shown) = shown {
                let mut kept = json!({});
                body_json(shown, &mut kept);
                json["shown"] = kept;
            }
        }
    }
}

/// What [`body_json`] wrote.
fn body_read(json: &Value) -> Option<Body> {
    let text = |key: &str| json[key].as_str().map(str::to_owned);
    if let Some((bot, id)) = json["from"].as_str().and_then(from) {
        let shown = body_read(&json["shown"])
            .filter(|shown| !matches!(shown, Body::From { .. }))
            .map(Box::new);
        return Some(Body::From {
            bot,
            id,
            title: text("shown_title"),
            shown,
            folder: text("shown_folder"),
        });
    }
    if let Some(path) = text("read") {
        return Some(Body::Read {
            path,
            text: text("text").unwrap_or_default(),
        });
    }
    match text("file") {
        Some(path) => Some(Body::File(path)),
        None if json["live"] == true => Some(Body::Template(text("markdown")?)),
        None => Some(Body::Markdown(text("markdown")?)),
    }
}

/// The note a bot's history `item` changes in its margin, and how: a
/// `margin` call its margin takes, or the person's message taking one
/// away, read as a call that does.
fn changed(item: &Value) -> Option<(String, Value)> {
    if item["role"] == "user" {
        let said = match &item["content"] {
            Value::Array(parts) => parts.iter().find_map(|part| part["text"].as_str()),
            content => content.as_str(),
        };
        let id = closed(said?)?;
        return Some((id.to_owned(), json!({"id": id, "remove": true})));
    }
    if item["type"] != "function_call" || item["name"] != TOOL {
        return None;
    }
    let arguments = (item["arguments"].as_str())
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(fits)?;
    let id = arguments["id"].as_str()?.trim().to_owned();
    Some((id, arguments))
}

/// Why a margin holding the notes `held`, by id, refuses the call
/// `arguments`, typed, and in words for the agent: a note that names no
/// kind, a new note once it holds the most notes, or Markdown that draws
/// more rows than a note holds, counted at the margin's [`WIDTH`] with
/// its pictures as they draw ([`rows`]), so a window's width changes
/// nothing. Taking a note away is never refused; a note that shows a file
/// or a task's note is never refused for its length, and folds at the
/// most rows instead. Notes kept from before a lower limit stay; only new
/// ones wait for room.
pub fn refusal(held: &[&str], arguments: &Value) -> Option<(&'static str, String)> {
    if arguments["remove"] == true {
        return None;
    }
    if kind(arguments).is_none() {
        let named = match arguments["kind"].as_str() {
            Some(said) => format!(", not \"{}\"", cut(said.trim(), 40)),
            None => String::new(),
        };
        return Some((
            "margin_kind",
            format!(
                "a note names its kind: waits (something waits on the person, with what to do \
                 and its links), follows (something they follow, kept filled live) or pinned \
                 (they asked to keep it beside them){named}. Anything else belongs in your reply"
            ),
        ));
    }
    let id = arguments["id"].as_str().map(str::trim).unwrap_or("");
    // As the note will show it: a file or a task's note only when named;
    // a template's rows are counted as it fills, by the tool host.
    let shows = arguments["from"].as_str().and_then(from).is_some()
        || arguments["file"]
            .as_str()
            .is_some_and(|file| !file.trim().is_empty())
        || live(arguments).is_some();
    let markdown = (arguments["markdown"].as_str()).filter(|_| !shows);
    let drawn = markdown.map_or(0, rows);
    if let Some(markdown) = markdown
        && drawn > most_lines()
    {
        return Some((
            "margin_note_too_long",
            format!(
                "the note draws {drawn} rows in the margin and a note holds at most {}: a note \
                 is state in a few rows, such as what waits on the person and its links. Put \
                 anything longer in your reply, or in a file your reply names{}",
                most_lines(),
                match long_lines(markdown) {
                    long if long.is_empty() => long,
                    long => format!(". {long}"),
                }
            ),
        ));
    }
    if held.len() >= most_notes() && !held.contains(&id) {
        return Some((
            "margin_full",
            format!(
                "the margin holds {} notes and takes at most {}: {}. Post one of those \
                 ids again to change that note, or remove one that no longer holds",
                held.len(),
                most_notes(),
                held.join(", ")
            ),
        ));
    }
    None
}

/// The rows `markdown` draws in a margin [`WIDTH`] wide, its pictures as
/// a terminal that draws them lays them out: the same count in every
/// window, and in the tool host, which has no terminal.
pub fn rows(markdown: &str) -> usize {
    drawn(markdown).len()
}

/// The line of `markdown` each row it draws in the margin is drawn from,
/// as [`rows`] counts them.
fn drawn(markdown: &str) -> Vec<usize> {
    let (first, rest) = leads();
    crate::term::measuring(|| {
        let note = Markdown::default().link_words();
        crate::transcript::markdown_lines(&note, markdown, WIDTH, (&first, &rest))
    })
}

/// Each line of `markdown` that draws more than one row in the margin,
/// counted from 1, as `Line 4 draws 3 rows, lines 6-8 draw 5 rows`: what
/// a note too long has to cut. A line that draws none, as a table's
/// first, goes with the next that does; the blank row a blank line before
/// a block draws is that blank line's.
fn long_lines(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let blank = |at: usize| {
        let line = lines.get(at).copied().unwrap_or("");
        line.trim_matches(|c: char| c.is_whitespace() || c == '>')
            .is_empty()
    };
    let drawn = drawn(markdown);
    // The lines each run of rows is drawn from, first and last, and its rows.
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for (at, &line) in drawn.iter().enumerate() {
        if at > 0 && line > 0 && drawn[at - 1] < line - 1 && blank(line - 1) {
            continue;
        }
        match runs.last_mut() {
            Some((_, last, rows)) if *last == line => *rows += 1,
            last => {
                let after = last.map_or(0, |(_, last, _)| *last + 1);
                let mut first = line;
                while first > after && !blank(first - 1) {
                    first -= 1;
                }
                runs.push((first, line, 1));
            }
        }
    }
    let long = runs.into_iter().filter(|(_, _, rows)| *rows > 1);
    let named = long.enumerate().map(|(at, (first, last, rows))| {
        let word = if at == 0 { "Line" } else { "line" };
        match first == last {
            true => format!("{word} {} draws {rows} rows", last + 1),
            false => format!("{word}s {}-{} draw {rows} rows", first + 1, last + 1),
        }
    });
    named.collect::<Vec<_>>().join(", ")
}

/// The bot and the note a `from` names, as `bot/id`.
pub fn from(text: &str) -> Option<(String, String)> {
    let (bot, id) = text.trim().rsplit_once('/')?;
    (is_agent(bot) && is_id(id)).then(|| (bot.to_owned(), id.to_owned()))
}

/// Whether `name` reads as an agent's name.
fn is_agent(name: &str) -> bool {
    let named = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    !name.is_empty() && name.len() <= 128 && name.chars().all(named)
}

/// Another bot's note, as read from its history: the newest node read,
/// the bot read, the folder its files are read from, whether the bot is gone, and the
/// note as last posted there with its file's text, when it shows one.
#[derive(Default)]
pub struct Reference {
    pub node: Option<i64>,
    /// The bot's identity, which a later bot given its name does not share.
    pub bot_id: Option<i64>,
    pub workspace: Option<String>,
    pub gone: bool,
    title: String,
    /// Whether it was given its title there, not its id for want of one:
    /// untitled, one it shows of another bot's is titled as that one.
    titled: bool,
    body: Option<Body>,
    file: Option<String>,
    /// Taken away there since it was last posted.
    removed: bool,
    /// Its margin calls for the note read but not yet answered there, by
    /// id: one changes what is shown once its answer says it was taken.
    waiting: HashMap<String, Value>,
    /// The note it shows of another bot's, when it shows one, as read
    /// from there: one step on, no further.
    pub through: Option<Box<Reference>>,
    /// The bot and note it was read from, when read through another.
    pub names: Option<(String, String)>,
}

impl Reference {
    /// The bot's `items` read, oldest first: its margin calls for note
    /// `id` change what is shown once their answers there say they were
    /// taken, and the person taking it away there does at once.
    pub fn read(&mut self, id: &str, items: &[Value]) {
        for item in items {
            if item["type"] == "function_call_output" {
                let call = item["call_id"].as_str().unwrap_or("");
                if let Some(arguments) = self.waiting.remove(call)
                    && answered(item)
                {
                    self.take(id, id, &arguments);
                }
                continue;
            }
            let Some((note, arguments)) = changed(item) else {
                continue;
            };
            match item["type"] == "function_call" {
                // Only its own: calls for other notes change nothing here.
                true if note == id => {
                    let call = item["call_id"].as_str().unwrap_or("").to_owned();
                    self.waiting.insert(call, arguments);
                }
                true => {}
                false => self.take(id, &note, &arguments),
            }
        }
    }

    /// The change to `note` that `arguments` made there, taken: only note
    /// `id` changes what is shown, and only by a call that names its kind.
    /// Taken away, by the bot or the person, what was read stays, and one
    /// put there again starts untitled.
    fn take(&mut self, id: &str, note: &str, arguments: &Value) {
        if note != id {
            return;
        }
        if arguments["remove"] == true {
            self.removed = true;
            return;
        }
        if kind(arguments).is_none() {
            return;
        }
        // Kept, as there, when changed without one.
        match arguments["title"].as_str().map(str::trim) {
            Some(title) if !title.is_empty() => {
                self.title = title.to_owned();
                self.titled = true;
            }
            _ if self.title.is_empty() || self.removed => {
                self.title = id.to_owned();
                self.titled = false;
            }
            _ => {}
        }
        let recreated = std::mem::take(&mut self.removed);
        let body = match (
            arguments["from"].as_str().and_then(from),
            arguments["file"].as_str(),
            live(arguments),
            arguments["markdown"].as_str(),
        ) {
            (Some((bot, id)), ..) => Body::From {
                bot,
                id,
                title: None,
                shown: None,
                folder: None,
            },
            (_, Some(file), ..) if !file.trim().is_empty() => Body::File(file.trim().to_owned()),
            (_, _, Some(template), _) => Body::Template(cut(template, NOTE_BYTES).to_owned()),
            (.., Some(markdown)) => Body::Markdown(cut(markdown, NOTE_BYTES).to_owned()),
            // Put there again with nothing in it, as its own margin does.
            _ if recreated => Body::Markdown(String::new()),
            // Retitled only.
            _ => return,
        };
        if !matches!((&self.body, &body), (Some(Body::File(a)), Body::File(b)) if a == b) {
            self.file = None;
        }
        self.body = Some(body);
    }

    /// Whether the bot's `items` set the note `id`'s text and title at
    /// once, or take it away: what is shown from there on can be read
    /// without older ones.
    pub fn starts(id: &str, items: &[Value]) -> bool {
        let taken: Vec<&str> = (items.iter())
            .filter(|item| item["type"] == "function_call_output" && answered(item))
            .filter_map(|item| item["call_id"].as_str())
            .collect();
        let taken = |item: &&Value| {
            item["type"] != "function_call"
                || taken.contains(&item["call_id"].as_str().unwrap_or(""))
        };
        items
            .iter()
            .filter(taken)
            .filter_map(changed)
            .any(|(at, arguments)| {
                at == id
                    && (arguments["remove"] == true
                        || kind(&arguments).is_some()
                            && arguments["title"]
                                .as_str()
                                .is_some_and(|t| !t.trim().is_empty())
                            && (arguments["markdown"].is_string()
                                || arguments["from"].as_str().and_then(from).is_some()
                                || arguments["file"]
                                    .as_str()
                                    .is_some_and(|f| !f.trim().is_empty())))
            })
    }

    /// Whether the note is taken away there: what was read of it stays.
    pub fn removed(&self) -> bool {
        self.removed
    }

    /// The other bot's note this one shows, by bot and id.
    pub fn shows(&self) -> Option<(String, String)> {
        match &self.body {
            Some(Body::From { bot, id, .. }) => Some((bot.clone(), id.clone())),
            _ => None,
        }
    }

    /// The file the note shows, its path in the bot's folder: none once
    /// the note is taken away there, what was read of it kept as it was.
    pub fn file(&self) -> Option<PathBuf> {
        let Some(Body::File(path)) = &self.body.as_ref().filter(|_| !self.removed) else {
            return None;
        };
        Some(Path::new(self.workspace.as_deref()?).join(path))
    }

    /// The file's `text` as read now, as [`read`] bounds it: kept once it
    /// can no longer be.
    pub fn file_read(&mut self, text: Option<String>) {
        if let Some(text) = text {
            self.file = Some(text);
        }
    }

    /// The note's title there, what it shows, and the folder that is
    /// read from: a file as the text read of it, so that it stays once
    /// the bot's folder is gone.
    pub fn shown(&self) -> Option<(&str, Body, Option<PathBuf>)> {
        let workspace = self.workspace.as_deref().map(PathBuf::from);
        let body = match self.body.as_ref()? {
            // As read there, under this one's title, or that one's when
            // it has none of its own.
            Body::From { .. } => {
                let (title, body, folder) = self.through.as_ref()?.shown()?;
                let title = if self.titled { &self.title } else { title };
                return Some((title, body, folder));
            }
            // Not shown until read: what was kept of it stays.
            Body::File(path) => {
                let folder = (workspace.map(|w| w.join(path)))
                    .and_then(|file| file.parent().map(Path::to_path_buf));
                let body = Body::Read {
                    path: path.clone(),
                    text: self.file.clone()?,
                };
                return Some((&self.title, body, folder));
            }
            body => body.clone(),
        };
        Some((&self.title, body, workspace))
    }
}

/// A file a note shows, as last read: its time, when it was looked at,
/// and its text.
struct Read {
    modified: Option<SystemTime>,
    looked: Instant,
    text: Result<String, String>,
}

/// What a margin's template notes are filled from, as the window has it
/// ([`crate::template`]), and the person's own notes.
#[derive(Clone, Default)]
pub struct Blanks {
    /// The store whose lookout keeps the sources' events.
    pub store: Option<PathBuf>,
    /// The sources the person set up, by name.
    pub sources: Arc<Vec<String>>,
    /// The agents as `/status` last read them, as `tasks()` gives them.
    pub tasks: Arc<Vec<crate::status::Task>>,
    /// Counts each change to `tasks`.
    pub tasks_read: u64,
    /// The person's own notes, `[sonny.notes.NAME]`, shown over the
    /// agent's: each its name, title and Markdown, live or not.
    pub notes: Arc<Vec<(String, String, Body)>>,
}

/// What a margin's rows were drawn from: its width, the running turn,
/// the terminal's light, how many times its notes and files changed, and
/// the folder its files are read from.
type Drawn = (usize, Option<i64>, bool, (u64, u64), PathBuf);

/// The rows a margin's notes draw, with their marks.
type Rows = (Vec<Line<'static>>, Vec<(usize, Mark)>);

type FileChecks = std::sync::mpsc::Receiver<Vec<(PathBuf, Read)>>;

/// The notes in a bot's margin.
#[derive(Default)]
pub struct Margin {
    file: Option<PathBuf>,
    kept: Kept,
    reads: HashMap<PathBuf, Read>,
    file_checks: Option<FileChecks>,
    /// Counts each change to the notes or the files they show.
    changes: u64,
    drawn: Option<(Drawn, Rows)>,
    /// Counts each note put up or changed by the bot.
    posted: u64,
    /// The bot's plan as its newest `plan` call set it, shown over the
    /// notes: one, however often it changes.
    plan: Vec<String>,
    /// What template notes are filled from, as the window sets it before
    /// each draw ([`Margin::set_blanks`]).
    blanks: Blanks,
    /// The project's agents as `/status` last read them, shown above
    /// the plan and notes under a muted rule, and the agent of this
    /// window, bold among them.
    agents: (crate::status::Agents, String),
    /// Template notes as last filled, by note id; the person's own by
    /// `~NAME`.
    watch: crate::live::Watch,
}

/// The number a note's pin goes by on the screen: its call's, the same
/// on every run.
pub fn anchor(call: &str) -> u64 {
    call.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

impl Margin {
    /// The margin kept under `key`, the bot's [`crate::reactions::key`];
    /// none kept, or no key, is an empty one.
    pub fn load(key: Option<&str>) -> Self {
        let file = key.and_then(|key| {
            let home = std::env::var_os("HOME")?;
            Some(PathBuf::from(home).join(format!(".agent/sonny/margin/{key}.json")))
        });
        let kept = (file.as_ref())
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|json| Kept::read(&json))
            .unwrap_or_default();
        Margin {
            file,
            kept,
            ..Margin::default()
        }
    }

    /// Where the margin was brought up to among its bot's relations;
    /// none before its first read.
    pub fn cursor(&self) -> Option<i64> {
        self.kept.cursor
    }

    /// The margin brought up by `read`, the relations written since it
    /// was last ([`relations`]): each `margin` call applied, each note the
    /// person took away gone, in the order they were written; with the
    /// note it put up or changed last. One whose bot's notes from before
    /// relations are not written yet stays as it was: none.
    pub fn bring(&mut self, read: Relations) -> Option<Option<String>> {
        if !read.ready {
            return None;
        }
        let mut changed = None;
        let mut moved = read.fresh && !self.kept.notes.is_empty();
        if read.fresh {
            self.kept.notes.clear();
        }
        for relation in &read.relations {
            let (body, node) = (&relation["body"], relation["node"].as_i64());
            match (relation["kind"].as_str(), relation["call_id"].as_str()) {
                (Some(RELATED), Some(call)) => {
                    let turn = relation["by"]["from"]["turn"].as_i64();
                    let written = relation["written_ms"].as_i64();
                    let change = self.applied(call, node, body, turn, written);
                    moved |= change.is_some();
                    if let Some(Change::Posted(id) | Change::Updated(id)) = change {
                        changed = Some(id);
                    }
                }
                (Some(CLOSED_KIND), _) => {
                    let id = body["id"].as_str();
                    if let Some(at) = self
                        .kept
                        .notes
                        .iter()
                        .position(|note| Some(note.id.as_str()) == id)
                    {
                        self.kept.notes.remove(at);
                        moved = true;
                    }
                }
                _ => {}
            }
        }
        if moved {
            self.changes += 1;
        }
        let cursor = read.newest.or(self.kept.cursor);
        if moved || cursor != self.kept.cursor {
            self.kept.cursor = cursor;
            self.keep();
        }
        Some(changed)
    }

    /// The notes that show another bot's: each note's id, the bot, and
    /// the note there.
    pub fn references(&self) -> Vec<(String, String, String)> {
        (self.kept.notes.iter())
            .filter_map(|note| match &note.body {
                Body::From { bot, id, .. } => Some((note.id.clone(), bot.clone(), id.clone())),
                _ => None,
            })
            .collect()
    }

    /// The note `note` shows of another bot's, read there as `body`,
    /// with that note's `title` when this one was given none.
    pub fn resolved(&mut self, note: &str, title: &str, body: Body, read_in: Option<PathBuf>) {
        let Some(at) = self.kept.notes.iter().position(|n| n.id == note) else {
            return;
        };
        let note = &mut self.kept.notes[at];
        let Body::From {
            title: took,
            shown,
            folder,
            ..
        } = &mut note.body
        else {
            return;
        };
        let read_in = read_in.map(|folder| folder.display().to_string());
        // Titled as there for as long as it was given no title of its own.
        let inherited = note.title == note.id || Some(&note.title) == took.as_ref();
        let retitled = inherited && !title.is_empty() && note.title != title;
        if shown.as_deref() == Some(&body) && !retitled && *folder == read_in {
            return;
        }
        *shown = Some(Box::new(body));
        *folder = read_in;
        if retitled {
            note.title = title.to_owned();
            *took = Some(title.to_owned());
        }
        self.save();
    }

    /// The plan shown over the notes now `steps`, none taking it away.
    pub fn set_plan(&mut self, steps: &[String]) {
        if self.plan != steps {
            self.plan = steps.to_vec();
            self.changes += 1;
        }
    }

    pub fn notes(&self) -> &[Note] {
        &self.kept.notes
    }

    pub fn note(&self, id: &str) -> Option<&Note> {
        self.kept.notes.iter().find(|note| note.id == id)
    }

    /// A note as a reply quotes it: its title, then what it says when the
    /// agent wrote it out, or the file it shows.
    pub fn quoted(&self, id: &str) -> Option<String> {
        let note = self.note(id)?;
        Some(
            format!("✎ {}\n{}", note.title, said(&note.body))
                .trim_end()
                .to_owned(),
        )
    }

    /// Whether it holds no note, no plan, and lists no task.
    pub fn is_empty(&self) -> bool {
        self.notes_empty() && self.agents.0.is_empty()
    }

    /// Whether the agent keeps nothing here: no note and no plan.
    fn notes_empty(&self) -> bool {
        self.kept.notes.is_empty() && self.plan.is_empty() && self.blanks.notes.is_empty()
    }

    /// The project's agents as `/status` read them now
    /// ([`crate::status::agents`]), in the window of `here`.
    /// Only rows that moved draw it again: a count that changes what the
    /// footer says and no row here (an idle agent's, a done one's) does
    /// not.
    pub fn set_agents(&mut self, agents: crate::status::Agents, here: &str) {
        let (was, at) = &self.agents;
        let moved = was.project != agents.project || was.listed != agents.listed || at != here;
        self.agents = (agents, here.to_owned());
        if moved {
            self.changes += 1;
        }
    }

    /// The project's agents as the pane lists them.
    pub fn agents(&self) -> &crate::status::Agents {
        &self.agents.0
    }

    /// Whether the person closed the margin.
    pub fn closed(&self) -> bool {
        self.kept.closed
    }

    /// The margin closed, or open again, as the person asked.
    pub fn close(&mut self, closed: bool) {
        if self.kept.closed != closed {
            self.kept.closed = closed;
            self.save();
        }
    }

    /// The `margin` call `call` with `arguments` applied, made at `node`
    /// of the history, in `turn`, written at `written` (Unix
    /// milliseconds); nothing for one that says nothing to do.
    #[cfg(test)]
    pub fn apply(
        &mut self,
        call: &str,
        node: Option<i64>,
        arguments: &Value,
        turn: Option<i64>,
        written: Option<i64>,
    ) -> Option<Change> {
        let change = self.applied(call, node, arguments, turn, written)?;
        self.save();
        Some(change)
    }

    /// [`Margin::apply`], not kept yet.
    fn applied(
        &mut self,
        call: &str,
        node: Option<i64>,
        arguments: &Value,
        turn: Option<i64>,
        written: Option<i64>,
    ) -> Option<Change> {
        if !fits(arguments) {
            return None;
        }
        let id = arguments["id"]
            .as_str()
            .map(str::trim)
            .filter(|id| is_id(id))?;
        // A note that names no kind is not one: one from a call made
        // before kinds is not shown.
        if arguments["remove"] != true && kind(arguments).is_none() {
            return None;
        }
        let change = self.change(id, call, node, arguments, turn, written)?;
        if let Change::Posted(_) | Change::Updated(_) = change {
            self.posted += 1;
        }
        Some(change)
    }

    /// Counts each note the bot put up or changed while this margin was
    /// read: a different count, something new to show.
    pub fn posted(&self) -> u64 {
        self.posted
    }

    /// Why the margin as it stands refuses the call `arguments`: see
    /// [`refusal`].
    pub fn refusal(&self, arguments: &Value) -> Option<(&'static str, String)> {
        let held: Vec<&str> = self
            .kept
            .notes
            .iter()
            .map(|note| note.id.as_str())
            .collect();
        refusal(&held, arguments)
    }

    fn change(
        &mut self,
        id: &str,
        call: &str,
        node: Option<i64>,
        arguments: &Value,
        turn: Option<i64>,
        written: Option<i64>,
    ) -> Option<Change> {
        let at = self.kept.notes.iter().position(|note| note.id == id);
        if arguments["remove"] == true {
            let note = self.kept.notes.remove(at?);
            return Some(Change::Removed(note.title));
        }
        let Some(at) = at else {
            let blank = Note {
                id: id.to_owned(),
                title: id.to_owned(),
                kind: kind(arguments)?,
                body: Body::Markdown(String::new()),
                call: call.to_owned(),
                node,
                turn: None,
                opens: None,
                written,
            };
            self.kept.notes.push(as_told(blank, arguments)?);
            return Some(Change::Posted(id.to_owned()));
        };
        let next = as_told(self.kept.notes[at].clone(), arguments)?;
        let note = &mut self.kept.notes[at];
        // Put up again just as it stands: nothing to show again.
        if next == *note {
            return None;
        }
        *note = next;
        note.turn = turn;
        note.written = written;
        Some(Change::Updated(id.to_owned()))
    }

    /// Whether the call `arguments` leaves the margin as it stands: it puts
    /// a note up again just as it is, as a PUT of the same content does.
    pub fn unchanged(&self, arguments: &Value) -> bool {
        let id = arguments["id"].as_str().map(str::trim);
        arguments["remove"] != true
            && (self.kept.notes.iter())
                .find(|note| Some(note.id.as_str()) == id)
                .is_some_and(|note| as_told(note.clone(), arguments).as_ref() == Some(note))
    }

    /// The note `id` taken away by the person; its title.
    pub fn remove(&mut self, id: &str) -> Option<String> {
        let at = self.kept.notes.iter().position(|note| note.id == id)?;
        let title = self.kept.notes.remove(at).title;
        self.save();
        Some(title)
    }

    fn save(&mut self) {
        self.changes += 1;
        self.keep();
    }

    /// The margin kept for the next window, as [`Margin::save`] keeps it,
    /// with nothing here to draw again.
    fn keep(&self) {
        let Some(file) = &self.file else {
            return;
        };
        // Kept for the next window; a margin not kept is still shown here.
        let _ = (|| -> std::io::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let json = serde_json::to_vec(&self.kept.json()).map_err(std::io::Error::other)?;
            let next = file.with_extension("json.next");
            std::fs::write(&next, json)?;
            std::fs::rename(&next, file)
        })();
    }

    /// The margin's notes as rows `width` wide, every note whole up to the
    /// most a note draws, files read from `workspace`, those the running
    /// turn `live` changes marked so: each note's first row tagged with
    /// its pin and carrying its buttons, ↑ back to where it was put and ×
    /// to take it away. The rows last drawn while nothing they show
    /// changed.
    pub fn lines(&mut self, width: usize, workspace: &Path, live: Option<i64>) -> Rows {
        self.freshen(workspace);
        // Drawn again as pictures drawn beside the loop land, each in
        // place of the row that stood for it.
        let from = (
            width,
            live,
            crate::term::light(),
            (self.changes, crate::drawing::landed()),
            workspace.to_owned(),
        );
        if let Some((drawn, rows)) = &self.drawn
            && *drawn == from
        {
            return rows.clone();
        }
        let rows = self.draw(width, workspace, live);
        self.drawn = Some((from, rows.clone()));
        rows
    }

    /// The files notes show looked at again, so one changed counts as a
    /// change; only those are kept read.
    /// What template notes are filled from now. The person's own notes
    /// differing, by one added, taken away or retitled, is a change.
    /// Every template note looked at again as if a while had passed.
    #[cfg(test)]
    pub fn later(&mut self) {
        self.watch.later();
    }

    pub fn set_blanks(&mut self, blanks: Blanks) {
        if !Arc::ptr_eq(&self.blanks.notes, &blanks.notes) && self.blanks.notes != blanks.notes {
            self.changes += 1;
        }
        self.blanks = blanks;
    }

    /// Check previously opened notes in one batch. Keep displaying
    /// the last read while a slow filesystem answers.
    pub fn poll_files(&mut self) -> bool {
        let before = self.changes;
        if let Some(rx) = &self.file_checks {
            match rx.try_recv() {
                Ok(results) => {
                    for (path, fresh) in results {
                        if let Some(previous) = self.reads.get_mut(&path)
                            && previous.looked <= fresh.looked
                        {
                            *previous = fresh;
                            self.changes += 1;
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.file_checks = None;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        for (path, entry) in &mut self.reads {
            if now.duration_since(entry.looked) >= FRESH {
                entry.looked = now;
                due.push((path.clone(), entry.modified));
            }
        }
        if !due.is_empty() {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            self.file_checks = Some(rx);
            tokio::task::spawn_blocking(move || {
                let mut changed = Vec::new();
                for (path, was) in due {
                    let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                    if modified.is_none() || modified != was {
                        let text = read(&path, &[]);
                        changed.push((
                            path,
                            Read {
                                modified,
                                looked: now,
                                text,
                            },
                        ));
                    }
                }
                let ring = !changed.is_empty();
                if tx.send(changed).is_ok() && ring {
                    crate::drawing::ring();
                }
            });
        }
        self.changes != before
    }

    /// Whether any margin note is a live template that refreshes on a
    /// [`crate::live::FRESH`] cadence.
    pub fn has_templates(&self) -> bool {
        (self.blanks.notes.iter()).any(|(_, _, body)| matches!(body, Body::Template(_)))
            || (self.kept.notes.iter()).any(|note| match &note.body {
                Body::Template(_) => true,
                Body::From {
                    shown: Some(shown), ..
                } => matches!(shown.as_ref(), Body::Template(_)),
                _ => false,
            })
    }

    pub fn freshen(&mut self, workspace: &Path) {
        let files: Vec<PathBuf> = (self.kept.notes.iter())
            .filter_map(|note| match &note.body {
                Body::File(path) => Some(workspace.join(path)),
                Body::Markdown(_) | Body::Template(_) | Body::Read { .. } | Body::From { .. } => {
                    None
                }
            })
            .collect();
        self.reads.retain(|path, _| files.contains(path));
        for path in &files {
            self.look(path);
        }
        // Templates, the person's own first: another bot's is filled
        // here, its files read where that bot keeps them. Only those due
        // a look are copied out, so a frame between looks costs nothing.
        let person = (self.blanks.notes.iter()).filter_map(|(name, _, body)| match body {
            Body::Template(template) => Some((format!("~{name}"), template, None, false)),
            _ => None,
        });
        let notes = (self.kept.notes.iter()).filter_map(|note| match &note.body {
            Body::Template(template) => Some((note.id.clone(), template, None, false)),
            Body::From {
                shown: Some(shown),
                folder,
                ..
            } => match shown.as_ref() {
                Body::Template(template) => {
                    Some((note.id.clone(), template, folder.as_deref(), true))
                }
                _ => None,
            },
            _ => None,
        });
        let mut keys = Vec::new();
        let mut due = Vec::new();
        for (key, template, folder, kept) in person.chain(notes) {
            let folder = folder.map_or_else(|| workspace.to_owned(), PathBuf::from);
            if self.watch.due(&key, template, &folder) {
                due.push((key.clone(), template.clone(), folder, kept));
            }
            keys.push(key);
        }
        if (self.watch).retain(|key| keys.iter().any(|k| k == key)) {
            self.changes += 1;
        }
        let was = self.kept.filled.len();
        (self.kept.filled).retain(|key, _| keys.contains(key));
        if self.kept.filled.len() != was {
            self.save();
        }
        for (key, template, folder, kept) in due {
            self.fill(&key, &template, &folder, kept);
        }
    }

    /// The template note `key` filled again from `folder` once what it
    /// read last changed ([`crate::live::Watch::fill`]). A fill that
    /// shows something new counts as a change. Another bot's (`kept`)
    /// keeps what it filled to, so a later fill that fails there, its
    /// folder gone, still shows it, in this window and the next.
    fn fill(&mut self, key: &str, template: &str, folder: &Path, kept: bool) {
        let last = kept.then(|| self.kept.filled.get(key).cloned()).flatten();
        if !(self.watch).fill(key, (template, folder), &self.blanks, last) {
            return;
        }
        self.changes += 1;
        if kept
            && let Some(filled) = self.watch.get(key)
            && filled.error.is_none()
            && let Some(text) = &filled.text
            && self.kept.filled.get(key) != Some(text)
        {
            self.kept.filled.insert(key.to_owned(), text.clone());
            self.save();
        }
    }

    /// The template note `key`'s rows as last filled, `width` wide, its
    /// pictures read from `folder`: what it follows, its text, then why
    /// its last fill failed, when it did; and how many rows say what it
    /// follows, which a note's most rows leave out.
    /// A live note's rows, and how many of them, first, say what it
    /// follows and why its last fill failed, which the most a note draws
    /// leaves out: a note never folds away that it is no longer filled.
    fn filled_lines(&self, key: &str, width: usize, folder: &Path) -> (Vec<Line<'static>>, usize) {
        let filled = self.watch.get(key);
        let shown = self.watch.shown(key);
        let mut rows = crate::live::lines(shown, width, folder, usize::MAX, BODY);
        let follows = crate::live::follows_rows(filled, width, BODY);
        let failed = crate::live::failed_rows(filled, width, BODY);
        // Why it failed under what it follows, over what it filled to
        // before, where a fold never reaches it.
        let said: Vec<_> = rows.drain(rows.len() - failed..).collect();
        rows.splice(follows..follows, said);
        (rows, follows + failed)
    }

    /// How many times what the margin shows has changed: a note, a file a
    /// note shows, or the margin shown or closed.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// The note `id`'s rows `width` wide, files read from `workspace`: at
    /// most `most` and the most a note draws, then a muted row saying how
    /// many more there are; and what that row opens, when the note shows
    /// a file (the file, whole in the pane) or another's note (that agent).
    pub fn body(
        &mut self,
        id: &str,
        width: usize,
        workspace: &Path,
        most: usize,
    ) -> Option<(Vec<Line<'static>>, Option<String>)> {
        let whole = self.whole(id, width, workspace)?;
        let most = most.min(whole.most);
        Some(fold(whole.rows, whole.unread, most, whole.opens))
    }

    /// The note `id` whole, `width` wide, files read from `workspace`:
    /// every row it draws, as the pane shows it when its fold row is
    /// opened with nothing else to open.
    pub fn whole_rows(
        &mut self,
        id: &str,
        width: usize,
        workspace: &Path,
    ) -> Option<Vec<Line<'static>>> {
        let whole = self.whole(id, width, workspace)?;
        Some(fold(whole.rows, whole.unread, usize::MAX, None).0)
    }

    /// The note `id`'s rows, every one, `width` wide, files read from
    /// `workspace`.
    fn whole(&mut self, id: &str, width: usize, workspace: &Path) -> Option<Whole> {
        let note = self.note(id)?.body.clone();
        // Another bot's, its pictures read where it keeps them, and
        // opened there.
        let (shown, folder, theirs) = match &note {
            Body::From {
                shown: Some(shown),
                folder,
                bot,
                ..
            } => (shown.as_ref(), folder.as_deref().map(Path::new), Some(bot)),
            body => (body, None, None),
        };
        let mut whole = Whole {
            most: most_lines().min(NOTE_ROWS),
            ..Whole::default()
        };
        match shown {
            Body::Markdown(text) => {
                let mut markdown = Markdown::in_folder(folder.unwrap_or(workspace)).link_words();
                whole.rows = crate::transcript::markdown(&mut markdown, text, width, leads());
                // Counted with web links' words alone: where the terminal
                // draws their addresses too, it may take more rows.
                whole.most = NOTE_ROWS;
            }
            Body::Template(_) => {
                let (rows, head) = self.filled_lines(id, width, folder.unwrap_or(workspace));
                (whole.rows, whole.most) = (rows, (most_lines() + head).min(NOTE_ROWS));
            }
            Body::File(path) => {
                let path = workspace.join(path);
                (whole.rows, whole.unread) = self.file_lines(workspace, &path, width);
                whole.opens = crate::links::file_url(&path);
            }
            Body::Read { path, text } => {
                // Read in the folder it is in there.
                let folder = folder.unwrap_or(workspace);
                let file = Path::new(path);
                (whole.rows, whole.unread) = text_lines(file, text, folder, width);
                // The text kept of it, whole in the pane: there whether or
                // not the task and its folder still are.
                whole.opens = Some(format!("{BUTTON}whole/{id}"));
            }
            Body::From { bot, id, .. } => {
                let line = format!("{BODY}{bot}'s note {id}, once it is read");
                whole.rows = vec![Line::from(line).dim()];
            }
        }
        if let Some(bot) = theirs {
            whole.opens = whole.opens.or(Some(format!("{BUTTON}task/{bot}")));
        }
        Some(whole)
    }

    /// The pane at rest: on top, Sonny's, the project's agents; under a
    /// muted rule, the agent's, its plan and notes. With no task listed,
    /// the plan and notes alone; with nothing kept, the agents alone.
    fn draw(&mut self, width: usize, workspace: &Path, live: Option<i64>) -> Rows {
        let (agents, here) = &self.agents;
        let listed = crate::status::agents_lines(agents, here, width);
        if listed.is_empty() {
            return self.draw_notes(width, workspace, live);
        }
        let mut lines = vec![Line::default()];
        let mut marks = Vec::new();
        // A click on a row goes to its agent.
        for (line, bot) in listed {
            if let Some(bot) = bot {
                marks.push((lines.len(), Mark::Link(format!("{BUTTON}task/{bot}"))));
            }
            lines.push(line);
        }
        if self.notes_empty() {
            return (lines, marks);
        }
        lines.push(Line::from(format!(" {}", "─".repeat(width.saturating_sub(1)))).dim());
        let (notes, noted) = self.draw_notes(width, workspace, live);
        // The plan or first note right under the rule.
        let skip = usize::from(notes.first().is_some_and(|line| line.width() == 0));
        let at = lines.len();
        marks.extend((noted.into_iter()).map(|(row, mark)| (at + row - skip, mark)));
        lines.extend(notes.into_iter().skip(skip));
        (lines, marks)
    }

    /// The agent's plan and notes, as [`Margin::draw`] draws them under
    /// the agents.
    fn draw_notes(&mut self, width: usize, workspace: &Path, live: Option<i64>) -> Rows {
        let mut lines = Vec::new();
        let mut marks = Vec::new();
        if !self.plan.is_empty() {
            lines.push(Line::default());
            let done = self
                .plan
                .iter()
                .filter(|step| step.starts_with("[x]"))
                .count();
            // ≡, one column in every terminal: ☰ is two since Unicode 16
            // and one in most terminals still, which left a letter of what
            // was drawn before beside it.
            lines.push(Line::from(vec![
                Span::raw(" ≡ ").fg(Color::Cyan),
                Span::raw("Plan").bold(),
                Span::raw(format!("  {done}/{}", self.plan.len())).dim(),
            ]));
            for step in crate::calls::plan(&self.plan).under {
                let lead = || Span::raw(BODY);
                lines.extend(crate::transcript::wrap(step, width, lead(), lead()));
            }
        }
        let person = self.blanks.notes.clone();
        if self.kept.notes.is_empty() && person.is_empty() {
            if self.plan.is_empty() {
                lines.push(Line::default());
                lines.push(
                    Line::from(" Notes the agent keeps beside the conversation show here.").dim(),
                );
            }
            return (lines, marks);
        }
        // The person's own, over the agent's: theirs to change in their
        // config, so no buttons, and given rows as a note they keep beside
        // them is.
        let mut blocks = Vec::new();
        for (name, title, body) in person.iter() {
            let title = crate::transcript::cut(title, width.saturating_sub(4));
            let head = Line::from(vec![Span::raw(" ◇ ").dim(), Span::raw(title).bold()]);
            let whole = match body {
                Body::Template(_) => {
                    let (rows, _) = self.filled_lines(&format!("~{name}"), width, workspace);
                    Whole {
                        rows,
                        most: NOTE_ROWS,
                        ..Whole::default()
                    }
                }
                body => {
                    let mut markdown = Markdown::in_folder(workspace).link_words();
                    let text = said(body);
                    Whole {
                        rows: crate::transcript::markdown(&mut markdown, &text, width, leads()),
                        most: NOTE_ROWS,
                        ..Whole::default()
                    }
                }
            };
            blocks.push((Kind::Pinned, head, Vec::new(), whole));
        }
        // The agent's, what waits on the person first, then what they
        // follow, then what they keep.
        let mut notes = self.kept.notes.clone();
        notes.sort_by_key(|note| note.kind);
        for note in &notes {
            let (head, buttons) = head(note, width, live.is_some() && note.turn == live);
            let mut marked = vec![
                Mark::Tag(Tag::Note(anchor(&note.call))),
                Mark::Buttons(buttons),
            ];
            marked.extend(note.written.map(Mark::Written));
            let whole = self.whole(&note.id, width, workspace).unwrap_or_default();
            blocks.push((note.kind, head, marked, whole));
        }
        // Every note whole up to the most a note draws, however many rows
        // they take together: the pane scrolls.
        for (_, head, marked, whole) in blocks {
            lines.push(Line::default());
            let at = lines.len();
            lines.push(head);
            marks.extend(marked.into_iter().map(|mark| (at, mark)));
            let (rows, opens) = fold(whole.rows, whole.unread, whole.most, whole.opens);
            if let Some(url) = opens {
                marks.push((lines.len() + rows.len() - 1, Mark::Link(url)));
            }
            lines.extend(rows);
        }
        (lines, marks)
    }

    /// The initial read. Subsequent checks run beside the window.
    fn look(&mut self, path: &Path) {
        if !self.reads.contains_key(path) {
            let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
            self.reads.insert(
                path.to_owned(),
                Read {
                    modified,
                    looked: Instant::now(),
                    text: read(path, &[]),
                },
            );
            self.changes += 1;
        }
    }

    /// The file at `path`, from `workspace`, as a note shows it: Markdown
    /// as replies read, anything else as code; and how many of its lines
    /// were not read for rows.
    fn file_lines(
        &mut self,
        workspace: &Path,
        path: &Path,
        width: usize,
    ) -> (Vec<Line<'static>>, usize) {
        self.look(path);
        let read = &self.reads[path];
        let text = match &read.text {
            Ok(text) => text,
            Err(error) => return (vec![Line::from(format!("{BODY}{error}")).dim()], 0),
        };
        // Its pictures read from beside it.
        let folder = path.parent().unwrap_or(workspace).to_owned();
        text_lines(path, text, &folder, width)
    }
}

/// A note's rows' leads, as the shared Markdown renderer takes them.
fn leads() -> (Line<'static>, Line<'static>) {
    (Line::from(BODY), Line::from(BODY))
}

/// The file at `path`, as much of it as a note shows, refused when what
/// was opened is in one of `hidden` ([`agent_client::hidden::holds`]).
pub fn read(path: &Path, hidden: &[PathBuf]) -> Result<String, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    // A pipe or a device could hold the window up: only files are read.
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(format!("{}: not a file", path.display())),
        _ => {}
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if agent_client::hidden::holds(hidden, &file) {
        return Err(format!(
            "read_denied: {} is kept unreadable from agents",
            path.display()
        ));
    }
    file.take(NOTE_BYTES as u64 * 4)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(text),
        Err(error) if error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            Ok(String::from_utf8(bytes).unwrap_or_default())
        }
        _ => Err(format!("{} is not text", path.display())),
    }
}

/// `text` cut to at most `most` bytes, on a character's edge.
fn cut(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A note's first row: its title, `live` while the running turn changes
/// it, the agent it is about as a blue name that opens it, and its buttons
/// on the right; and where those buttons are.
fn head(note: &Note, width: usize, live: bool) -> (Line<'static>, crate::screen::Buttons) {
    let right = "↩  ↑  ×";
    let tail = match live {
        true => " live",
        false => "",
    };
    // The agent by its name in the project, as its row in `/status` reads,
    // cut to at most half the row the buttons leave, so they always fit.
    let most = width.saturating_sub(right.width() + tail.width() + 6) / 2;
    let agent = (note.opens.as_deref())
        .map(|bot| bot.split_once('.').map_or(bot, |(_, name)| name))
        .map(|name| crate::transcript::cut(name, most))
        .filter(|name| name.width() > 1);
    let named = agent.as_ref().map_or(0, |name| name.width() + 2);
    let room = width.saturating_sub(named + right.width() + tail.width() + 4);
    let title = crate::transcript::cut(&note.title, room);
    let used = 3 + title.width() + tail.width();
    let gap = width.saturating_sub(used + named + right.width()).max(1);
    let opens = (used + gap) as u16;
    let mut spans = vec![
        Span::raw(" ✎ ").dim(),
        Span::raw(title).bold(),
        Span::raw(tail).fg(Color::Cyan),
        Span::raw(" ".repeat(gap)),
    ];
    let id = &note.id;
    let mut buttons = Vec::new();
    // The agent it is about opens beside the conversation, as a click on
    // that agent's row or any blue name does.
    if let (Some(name), Some(bot)) = (agent, &note.opens) {
        let end = opens + name.width() as u16;
        spans.extend([Span::raw(name).fg(Color::Blue), Span::raw("  ")]);
        buttons.push((opens, end, format!("{BUTTON}task/{bot}")));
    }
    // ↩ answers it, quoted where the person writes, as a message's own
    // mark does.
    let reply = opens + named as u16;
    let up = reply + 3;
    spans.extend([
        Span::raw(crate::screen::REPLY).dim(),
        Span::raw("  "),
        Span::raw("↑").dim(),
        Span::raw("  "),
        Span::raw("×").dim(),
    ]);
    buttons.extend([
        (0, opens.saturating_sub(1), format!("{BUTTON}jump/{id}")),
        (up, up + 1, format!("{BUTTON}jump/{id}")),
        (up + 3, up + 4, format!("{BUTTON}close/{id}")),
        (reply, reply + 1, format!("{BUTTON}reply-note/{id}")),
    ]);
    (Line::from(spans), buttons)
}

/// A file's `text` as a note shows the file at `path`: Markdown as
/// replies read, its pictures from `folder`, anything else as code; and
/// how many of its lines past the most read were left out.
fn text_lines(path: &Path, text: &str, folder: &Path, width: usize) -> (Vec<Line<'static>>, usize) {
    let extension = (path.extension().and_then(|e| e.to_str()))
        .unwrap_or_default()
        .to_lowercase();
    let lines: Vec<&str> = text.lines().collect();
    let shown = lines.len().min(FILE_LINES);
    let out = match extension.as_str() {
        "md" | "markdown" | "mdx" => {
            let mut markdown = Markdown::document(folder).link_words();
            crate::transcript::markdown(&mut markdown, &lines[..shown].join("\n"), width, leads())
        }
        // Code as code, whatever it holds.
        _ => {
            let mut code = crate::highlight::Code::file(path, lines.first().unwrap_or(&""));
            let lead = || Span::raw(BODY);
            (lines[..shown].iter())
                .flat_map(|text| {
                    let text = text.replace('\t', "    ");
                    let spans = match &mut code {
                        Some(code) => code.line(&text),
                        None => vec![Span::raw(text)],
                    };
                    crate::transcript::wrap(Line::from(spans), width, lead(), lead())
                })
                .collect()
        }
    };
    (out, lines.len() - shown)
}

/// A note's rows, every one, before they are folded.
#[derive(Default)]
struct Whole {
    rows: Vec<Line<'static>>,
    /// Lines of its file past those read for `rows`.
    unread: usize,
    /// The most of `rows` it shows before its fold row.
    most: usize,
    /// What its fold row opens: the file it shows, or the agent whose
    /// note it is.
    opens: Option<String>,
}

/// `rows` cut at `most`, then a muted row saying how many more there are,
/// `unread` lines of a file among them, and, when `opens` names what shows
/// it whole, that enter opens it; with what it opens, when cut.
fn fold(
    mut rows: Vec<Line<'static>>,
    unread: usize,
    most: usize,
    opens: Option<String>,
) -> (Vec<Line<'static>>, Option<String>) {
    if rows.len() <= most && unread == 0 {
        return (rows, None);
    }
    let more = rows.len().saturating_sub(most) + unread;
    rows.truncate(most);
    let tail = match opens {
        Some(_) => " · enter opens it",
        None => "",
    };
    rows.push(Line::from(format!("{BODY}… {more} more lines{tail}")).dim());
    (rows, opens)
}

/// What the agent is told when the person takes its note `id` away,
/// with the next model call.
pub fn closed_message(id: &str) -> String {
    format!("{CLOSED}{id}\" away.")
}

const CLOSED: &str = "I took your margin note \"";

/// The note a message [`closed_message`] made took away, by its id.
pub fn closed(text: &str) -> Option<&str> {
    let id = text.strip_prefix(CLOSED)?.strip_suffix("\" away.")?;
    is_id(id).then_some(id)
}

/// The note a `margin` call's `tool_started` event names, and whether the
/// call takes it away. The event may carry only the start of a long
/// call's arguments: the id is read from where it shows then.
pub fn called(data: &Value) -> Option<(String, bool)> {
    let text = data["arguments"].as_str()?;
    if let Ok(arguments) = serde_json::from_str::<Value>(text) {
        let id = arguments["id"].as_str().filter(|id| is_id(id))?;
        return Some((id.to_owned(), arguments["remove"] == true));
    }
    let rest = text.split_once("\"id\"")?.1.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let id = rest.split_once('"')?.0;
    is_id(id).then(|| (id.to_owned(), false))
}

/// Whether `arguments` are a call the daemon runs, as it checks one: only
/// the tool's fields, each of its type. Applied as the call starts, a
/// call it would refuse changes nothing.
fn fits(arguments: &Value) -> bool {
    let tool = tool();
    let properties = &tool["parameters"]["properties"];
    arguments.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(field, value)| match properties[field]["type"].as_str() {
                Some("string") => value.is_string(),
                Some("boolean") => value.is_boolean(),
                _ => false,
            })
    })
}

/// Whether `id` is one a note may go by, as the tool's schema says: no
/// more than a short slug, so nothing else the agent wrote is ever said
/// back to it as the person's.
fn is_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.len() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn margin() -> Margin {
        Margin::default()
    }

    /// The rows drawn, as text.
    fn drawn(margin: &mut Margin, folder: &Path) -> String {
        let (lines, _) = margin.lines(60, folder, None);
        (lines.iter())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every template note looked at again as if a [`FRESH`] had passed.
    fn later(margin: &mut Margin) {
        margin.watch.later();
    }

    #[test]
    fn a_template_note_fills_and_fills_again_only_once_what_it_read_changes() {
        let mut margin = margin();
        margin.blanks.tasks = Arc::new(vec![Arc::new(
            json!({"name": "calc.add", "state": "working"}),
        )]);
        let post = json!({"kind": "pinned", "id": "tasks", "title": "Tasks",
            "live": true, "markdown": "{% for t in tasks() %}- {{ t.name }}: {{ t.state }}\n{% endfor %}"});
        assert_eq!(
            margin.apply("c1", None, &post, None, None),
            Some(Change::Posted("tasks".into()))
        );
        assert_eq!(
            margin.note("tasks").unwrap().body,
            Body::Template(post["markdown"].as_str().unwrap().into())
        );
        let folder = Path::new("/");
        let rows = drawn(&mut margin, folder);
        assert!(rows.contains("follows tasks\n") && rows.contains("calc.add: working"));
        // Kept as the template, never what it filled to.
        let kept = Kept::read(&margin.kept.json());
        assert!(matches!(&kept.notes[0].body, Body::Template(t) if t.contains("tasks()")));
        // A new read of the tasks fills it again; the same read does not.
        let changes = margin.changes();
        later(&mut margin);
        drawn(&mut margin, folder);
        assert_eq!(margin.changes(), changes, "nothing it read changed");
        margin.blanks.tasks = Arc::new(vec![Arc::new(
            json!({"name": "calc.add", "state": "failed"}),
        )]);
        margin.blanks.tasks_read += 1;
        later(&mut margin);
        assert!(drawn(&mut margin, folder).contains("calc.add: failed"));
    }

    #[test]
    fn a_template_note_names_the_source_it_follows_and_says_when_it_is_down() {
        let store = std::env::temp_dir()
            .join(format!("sonny-margin-down-{}", std::process::id()))
            .join("store.sqlite");
        let dir = crate::lookout::beside(&store, ".sources").join(".recent");
        std::fs::create_dir_all(&dir).unwrap();
        let line = json!({"source": "ci", "text": "green", "at_ms": 1000, "seq": 1});
        std::fs::write(dir.join("ci.jsonl"), format!("{line}\n")).unwrap();
        let mut margin = margin();
        margin.blanks.store = Some(store.clone());
        margin.blanks.sources = Arc::new(vec!["ci".into()]);
        let post = json!({"kind": "pinned", "id": "ci", "live": true, "markdown": "CI is {{ source('ci').latest.text }}"});
        margin.apply("c1", None, &post, None, None);
        let rows = drawn(&mut margin, Path::new("/"));
        assert!(
            rows.contains("follows ci\n") && rows.contains("CI is green"),
            "{rows}"
        );
        let down = json!({"source": "ci", "text": "down", "lookout": true, "at_ms": 9000,
            "since_ms": 5000, "id": "lookout.down.9000", "seq": 2});
        std::fs::write(dir.join("ci.jsonl"), format!("{line}\n{down}\n")).unwrap();
        later(&mut margin);
        let rows = drawn(&mut margin, Path::new("/"));
        let since = crate::stamp::when(5);
        assert!(
            rows.contains(&format!("follows ci down since {since}")),
            "{rows}"
        );
        assert!(rows.contains("CI is green"), "{rows}");
        // The source taken out of the config: the note fills again and
        // says so, though its log did not change.
        margin.set_blanks(Blanks {
            store: Some(store.clone()),
            ..Default::default()
        });
        later(&mut margin);
        let rows = drawn(&mut margin, Path::new("/"));
        assert!(rows.contains("no source named ci"), "{rows}");
        let _ = std::fs::remove_dir_all(store.parent().unwrap());
    }

    #[test]
    fn a_tasks_template_note_keeps_what_it_filled_to_once_its_folder_is_gone() {
        let dir = std::env::temp_dir().join(format!("sonny-margin-task-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"state": "open"}"#).unwrap();
        let mut margin = margin();
        margin.kept.notes.push(Note {
            id: "pr".into(),
            title: "PR".into(),
            kind: Kind::Follows,
            body: Body::From {
                bot: "calc".into(),
                id: "pr".into(),
                title: None,
                shown: Some(Box::new(Body::Template(
                    "PR is {{ (file('state.json') | fromjson).state }}".into(),
                ))),
                folder: Some(dir.display().to_string()),
            },
            call: "c1".into(),
            node: None,
            turn: None,
            opens: None,
            written: None,
        });
        assert!(drawn(&mut margin, Path::new("/")).contains("PR is open"));
        // The task removed, then a new window: what it showed stays.
        std::fs::remove_dir_all(&dir).unwrap();
        let mut again = Margin {
            kept: Kept::read(&margin.kept.json()),
            ..Margin::default()
        };
        let rows = drawn(&mut again, Path::new("/"));
        assert!(rows.contains("PR is open") && rows.contains("⟨"), "{rows}");
        // Taken away, it keeps nothing.
        again.kept.notes.clear();
        drawn(&mut again, Path::new("/"));
        assert!(again.kept.filled.is_empty());
    }

    /// Relations as the daemon lists them, oldest first.
    fn listed(relations: Vec<Value>, fresh: bool, ready: bool) -> Relations {
        let newest = relations.iter().filter_map(|r| r["id"].as_i64()).max();
        Relations {
            relations,
            fresh,
            ready,
            newest,
        }
    }

    fn related(id: i64, node: i64, call: &str, body: Value) -> Value {
        json!({"id": id, "kind": RELATED, "node": node, "call_id": call, "body": body,
            "by": {"from": {"bot": "calc", "turn": 3}}, "written_ms": 100})
    }

    fn closing(id: i64, note: &str) -> Value {
        json!({"id": id, "kind": CLOSED_KIND, "node": 1, "call_id": "c1", "body": {"id": note}})
    }

    /// The margin is what its relations say, applied in the order they
    /// were written and kept where the read stopped; nothing changes
    /// before the bot's older notes are written as relations.
    #[test]
    fn a_margin_is_brought_up_by_its_relations_in_order() {
        let mut margin = margin();
        let post = |markdown: &str| json!({"kind": "pinned", "id": "n", "markdown": markdown});
        margin.apply(
            "old",
            None,
            &json!({"kind": "pinned", "id": "stale"}),
            None,
            None,
        );
        // Not ready: the margin kept from before stays as it was.
        assert_eq!(
            margin.bring(listed(vec![related(1, 1, "c1", post("a"))], true, false)),
            None
        );
        assert!(margin.note("stale").is_some() && margin.cursor().is_none());
        // A first read starts from no notes.
        let first = vec![
            related(1, 1, "c1", post("a")),
            related(2, 4, "c2", json!({"kind": "pinned", "id": "m"})),
            related(5, 6, "c3", post("b")),
        ];
        assert_eq!(
            margin.bring(listed(first, true, true)),
            Some(Some("n".into()))
        );
        assert!(margin.note("stale").is_none());
        let note = margin.note("n").unwrap();
        assert_eq!(
            (note.call.as_str(), note.node, note.turn),
            ("c1", Some(1), Some(3))
        );
        assert!(matches!(&note.body, Body::Markdown(m) if m == "b"));
        assert_eq!(margin.cursor(), Some(5));
        // The person took one away in another window.
        assert_eq!(
            margin.bring(listed(vec![closing(7, "m")], false, true)),
            Some(None)
        );
        assert!(margin.note("m").is_none() && margin.note("n").is_some());
        assert_eq!(margin.cursor(), Some(7));
        // Nothing new: where it stood.
        assert_eq!(margin.bring(listed(vec![], false, true)), Some(None));
        assert_eq!(margin.cursor(), Some(7));
        // Read back from its file, the next window starts where this left.
        assert_eq!(Kept::read(&margin.kept.json()).cursor, Some(7));
    }

    #[test]
    fn a_template_that_fails_later_keeps_what_it_showed_and_says_why() {
        let dir =
            std::env::temp_dir().join(format!("sonny-margin-template-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"state": "open"}"#).unwrap();
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "pr", "live": true, "markdown": "PR is {{ (file('state.json') | fromjson).state }}"});
        margin.apply("c1", None, &post, None, None);
        let rows = drawn(&mut margin, &dir);
        assert!(rows.contains("follows state.json") && rows.contains("PR is open"));
        std::fs::write(dir.join("state.json"), "not json").unwrap();
        later(&mut margin);
        let rows = drawn(&mut margin, &dir);
        assert!(
            rows.contains("PR is open") && rows.contains("⟨line 1, `fromjson`: not JSON"),
            "{rows}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_persons_own_notes_show_over_the_agents_without_buttons() {
        let mut margin = margin();
        margin.blanks.notes = Arc::new(vec![
            (
                "now".into(),
                "Right now".into(),
                Body::Template("{{ tasks() | length }} tasks".into()),
            ),
            (
                "plain".into(),
                "Plain".into(),
                Body::Markdown("{{ as written }}".into()),
            ),
        ]);
        assert!(!margin.is_empty());
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "a", "markdown": "the agent's"}),
            None,
            None,
        );
        let rows = drawn(&mut margin, Path::new("/"));
        let (person, agent) = (
            rows.find("◇ Right now").unwrap(),
            rows.find("the agent's").unwrap(),
        );
        assert!(person < agent && rows.contains("0 tasks"), "{rows}");
        // One not live shows as written: its blanks are words.
        assert!(rows.contains("{{ as written }}"), "{rows}");
        // Retitled, then taken out of the config: the margin shows it so.
        let blanks = |notes: Vec<(String, String, Body)>| Blanks {
            notes: Arc::new(notes),
            ..Default::default()
        };
        let template = Body::Template("{{ tasks() | length }} tasks".to_owned());
        margin.set_blanks(blanks(vec![("now".into(), "Today".into(), template)]));
        let rows = drawn(&mut margin, Path::new("/"));
        assert!(
            rows.contains("◇ Today") && !rows.contains("Right now"),
            "{rows}"
        );
        margin.set_blanks(blanks(Vec::new()));
        let rows = drawn(&mut margin, Path::new("/"));
        assert!(
            !rows.contains("◇") && rows.contains("the agent's"),
            "{rows}"
        );
    }

    #[test]
    fn the_tool_host_refuses_a_template_that_cannot_fill_and_says_what_one_shows() {
        let data = crate::template::Data {
            sources: Arc::new(vec!["ci".into()]),
            ..Default::default()
        };
        let refused = |template: &str| filled(template, &data).unwrap_err().0;
        assert_eq!(refused("{% if %}"), "live_template");
        assert_eq!(refused("{{ source('cl').latest }}"), "live_template");
        let long = "{% for i in range(60) %}{{ i }}\n{% endfor %}";
        assert_eq!(refused(long), "margin_note_too_long");
        // Too big to keep whole: refused, never kept cut.
        let big = format!("{{# {} #}}ok", "x".repeat(NOTE_BYTES));
        assert_eq!(refused(&big), "margin_note_too_long");
        assert_eq!(
            filled("{{ 1 + 1 }} done", &data).unwrap(),
            "In the margin, filled as it changes. It shows now:\n2 done"
        );
        // The tasks, which the host cannot see, are filled in the window:
        // never a count of none.
        let tasks = "In the margin, filled as it changes; it reads the tasks, \
            which only the window knows, so it does not fill here.";
        assert_eq!(
            filled("{{ task('calc.add').state }}", &data).unwrap(),
            tasks
        );
        assert_eq!(
            filled("{{ tasks() | length }} tasks", &data).unwrap(),
            tasks
        );
    }

    #[test]
    fn the_plan_is_drawn_in_glyphs_one_column_wide_everywhere() {
        let mut margin = margin();
        margin.set_plan(&["[x] Run the tests".to_owned(), "[ ] Push".to_owned()]);
        let (lines, _) = margin.lines(60, Path::new("/"), None);
        // Each cell is one character: a glyph Unicode counts as two while
        // terminals draw it as one leaves a stale letter beside it.
        for line in &lines {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(text.width(), text.chars().count(), "{text}");
        }
        assert!(
            lines
                .iter()
                .any(|line| line.spans.iter().any(|s| s.content.contains('≡')))
        );
    }

    #[test]
    fn the_projects_agents_show_above_a_rule_over_the_plan_and_notes() {
        use crate::status::{Agents, Counts, Group, Listed};
        let mut margin = margin();
        let agent = |name: &str, title: &str, state: &str, group| Listed {
            bot: format!("calc.{name}"),
            name: name.into(),
            title: title.into(),
            state: state.into(),
            group,
            lead: name == "lead",
            helpers: Vec::new(),
            run: None,
            of: 0,
            agents: Vec::new(),
        };
        let agents = |listed: Vec<Listed>| Agents {
            project: "Tally invoices".into(),
            counts: Counts {
                working: listed.len(),
                ..Counts::default()
            },
            listed,
        };
        let lead = || agent("lead", "", "waiting on halves", Group::Working);
        // The lead alone is no list, and opens nothing.
        margin.set_agents(agents(vec![lead()]), "calc.lead");
        assert!(margin.is_empty());
        // A task in it opens it, as a plan does.
        let halves = || {
            agent(
                "halves",
                "Round half cents to even",
                "working",
                Group::Working,
            )
        };
        margin.set_agents(agents(vec![lead(), halves()]), "calc.lead");
        assert!(!margin.is_empty());
        let text = drawn(&mut margin, Path::new("/"));
        // Nothing kept: the agents alone, no rule.
        assert!(
            !text.contains('─') && !text.contains("Notes the agent"),
            "{text}"
        );
        margin.set_plan(&["[ ] Ship".to_owned()]);
        let post = json!({"kind": "pinned", "id": "repro", "title": "Repro", "markdown": "1 of 5"});
        margin.apply("c1", Some(7), &post, Some(3), None);
        let text = drawn(&mut margin, Path::new("/"));
        let at = |what: &str| {
            text.find(what)
                .unwrap_or_else(|| panic!("{what} in {text}"))
        };
        // The first row is the project, which is its lead; no counts.
        assert!(at("Tally invoices") < at(" lead") && at(" lead") < at("   ● Round half"));
        assert!(!text.contains("working") && !text.contains(" · "), "{text}");
        assert!(at("   ● Round half cents to even  halves") < at(" ───"));
        assert!(at(" ───") < at("Plan") && at("Plan") < at("Repro"));
        // The plan right under the rule.
        let rows: Vec<&str> = text.lines().collect();
        let rule = rows.iter().position(|row| row.starts_with(" ───")).unwrap();
        assert!(rows[rule + 1].contains("Plan"), "{text}");
        // A click on an agent goes to it; the window's own goes nowhere.
        let (lines, marks) = margin.lines(60, Path::new("/"), None);
        let row = |name: &str| {
            (lines.iter())
                .position(|line| line.spans.iter().any(|s| s.content == name))
                .unwrap()
        };
        assert!(marks.contains(&(
            row("halves"),
            Mark::Link(format!("{BUTTON}task/calc.halves"))
        )));
        assert!(!marks.iter().any(|(at, _)| *at == row("lead")));
        // The note's pin and buttons still on its own row.
        let repro = (lines.iter())
            .position(|line| line.spans.iter().any(|s| s.content.contains("Repro")))
            .unwrap();
        assert!(
            marks
                .iter()
                .any(|(at, mark)| *at == repro && matches!(mark, Mark::Tag(_)))
        );
        // In the task's window the lead is the link.
        margin.set_agents(agents(vec![lead(), halves()]), "calc.halves");
        let (lines, marks) = margin.lines(60, Path::new("/"), None);
        let lead_row = (lines.iter())
            .position(|line| line.spans.iter().any(|s| s.content == "lead"))
            .unwrap();
        assert!(marks.contains(&(lead_row, Mark::Link(format!("{BUTTON}task/calc.lead")))));
        // A count that moves no row here (an idle agent's, a done one's)
        // draws nothing again; a row that moved does.
        let changed = margin.changes;
        let mut counted = agents(vec![lead(), halves()]);
        counted.counts.idle = 4;
        margin.set_agents(counted, "calc.halves");
        assert_eq!(margin.changes, changed);
        let mut moved = agents(vec![lead(), halves()]);
        moved.listed[1].state = "needs you".into();
        margin.set_agents(moved, "calc.halves");
        assert_eq!(margin.changes, changed + 1);
        // No task going: the plan and notes alone, drawn again.
        margin.set_agents(agents(vec![lead()]), "calc.lead");
        let text = drawn(&mut margin, Path::new("/"));
        assert!(
            !text.contains("Tally invoices") && !text.contains('─'),
            "{text}"
        );
    }

    #[test]
    fn a_note_is_posted_updated_in_place_and_removed() {
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "repro", "title": "Repro", "markdown": "1 of 5"});
        assert_eq!(
            margin.apply("c1", Some(7), &post, Some(3), None),
            Some(Change::Posted("repro".into()))
        );
        let update = json!({"kind": "pinned", "id": "repro", "markdown": "2 of 5"});
        assert_eq!(
            margin.apply("c2", Some(9), &update, Some(4), None),
            Some(Change::Updated("repro".into()))
        );
        let note = margin.note("repro").unwrap();
        // Still pinned where it was first put, its title kept.
        assert_eq!((note.call.as_str(), note.node), ("c1", Some(7)));
        assert_eq!(note.title, "Repro");
        assert_eq!(note.body, Body::Markdown("2 of 5".into()));
        assert_eq!(note.turn, Some(4));
        let remove = json!({"id": "repro", "remove": true});
        assert_eq!(
            margin.apply("c3", None, &remove, None, None),
            Some(Change::Removed("Repro".into()))
        );
        assert!(margin.notes().is_empty());
    }

    #[test]
    fn a_note_put_up_again_just_as_it_stands_changes_nothing() {
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "flow", "title": "Flow", "file": "src/flow.rs"});
        assert!(
            margin
                .apply("c1", Some(7), &post, Some(3), Some(100))
                .is_some()
        );
        let (changes, posted) = (margin.changes(), margin.posted());
        // Again whole, or saying only its id and kind: nothing new shows.
        for (call, again) in [
            ("c2", post.clone()),
            ("c3", json!({"kind": "pinned", "id": "flow"})),
            (
                "c4",
                json!({"kind": "pinned", "id": "flow", "title": " Flow ", "file": "src/flow.rs "}),
            ),
        ] {
            assert!(margin.unchanged(&again), "{again}");
            assert_eq!(
                margin.apply(call, Some(9), &again, Some(5), Some(200)),
                None
            );
        }
        assert_eq!((margin.changes(), margin.posted()), (changes, posted));
        let note = margin.note("flow").unwrap();
        // Last changed when it last changed.
        assert_eq!((note.turn, note.written), (None, Some(100)));
        // Any difference at all is a change, as before.
        for (call, changed) in [
            (
                "c5",
                json!({"kind": "pinned", "id": "flow", "file": "src/flows.rs"}),
            ),
            ("c6", json!({"kind": "waits", "id": "flow"})),
            (
                "c7",
                json!({"kind": "waits", "id": "flow", "title": "Flow!"}),
            ),
            (
                "c8",
                json!({"kind": "waits", "id": "flow", "opens": "calc.task.fix"}),
            ),
            (
                "c9",
                json!({"kind": "waits", "id": "flow", "markdown": "src/flows.rs"}),
            ),
        ] {
            assert!(!margin.unchanged(&changed), "{changed}");
            assert_eq!(
                margin.apply(call, None, &changed, Some(6), None),
                Some(Change::Updated("flow".into())),
                "{changed}"
            );
        }
        assert_eq!(margin.posted(), posted + 5);
        // The same words in another note, or as a template, are new.
        let other = json!({"kind": "waits", "id": "flows", "markdown": "src/flows.rs"});
        assert!(!margin.unchanged(&other));
        assert!(margin.apply("c10", None, &other, None, None).is_some());
        let live = json!({"kind": "waits", "id": "flow", "markdown": "src/flows.rs", "live": true});
        assert!(!margin.unchanged(&live));
        // Taking a note away, or one not there, is no re-post.
        assert!(!margin.unchanged(&json!({"id": "flow", "remove": true})));
        assert!(!margin.unchanged(&json!({"kind": "waits", "id": "gone"})));
    }

    #[test]
    fn a_margin_kept_reads_back_the_same() {
        let mut margin = margin();
        margin.apply(
            "c1",
            Some(4),
            &json!({"kind": "pinned", "id": "a", "title": "A", "markdown": "x"}),
            Some(2),
            None,
        );
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "b", "title": "B", "file": "f.md"}),
            None,
            None,
        );
        margin.close(true);
        let again = Kept::read(&margin.kept.json());
        assert_eq!(again.notes, margin.kept.notes);
        assert!(again.closed);
    }

    /// `items` read as another bot's history, each margin call there
    /// answered as taken.
    fn answered_read(reference: &mut Reference, id: &str, items: &[Value]) {
        let mut history = Vec::new();
        for (n, item) in items.iter().enumerate() {
            let mut item = item.clone();
            if item["type"] != "function_call" {
                history.push(item);
                continue;
            }
            let call = format!("c{n}");
            item["call_id"] = json!(call);
            history.push(item);
            history.push(json!({"type": "function_call_output", "call_id": call, "output": "In the margin."}));
        }
        reference.read(id, &history);
    }

    #[test]
    fn a_task_s_note_taken_away_by_the_person_starts_again_empty() {
        let call = |arguments: Value| json!({"type": "function_call", "name": TOOL, "arguments": arguments.to_string()});
        let closed = |id: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": closed_message(id)}]});
        // Taken away by the person there: no longer read, and put there
        // again with a title only, it shows nothing.
        let mut reference = Reference {
            workspace: Some("/work/calc.add".into()),
            ..Default::default()
        };
        answered_read(
            &mut reference,
            "flow",
            &[
                call(
                    json!({"kind": "pinned", "id": "flow", "title": "Flow", "file": "src/flow.rs"}),
                ),
                closed("other"),
            ],
        );
        assert!(reference.file().is_some());
        let taken = [closed("flow")];
        assert!(Reference::starts("flow", &taken));
        answered_read(&mut reference, "flow", &taken);
        assert!(reference.removed());
        assert_eq!(reference.file(), None);
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "title": "Again"}),
            )],
        );
        let (title, body, _) = reference.shown().unwrap();
        assert_eq!((title, body), ("Again", Body::Markdown(String::new())));
        // Refused there, as its answer says, it changes nothing here,
        // whatever the limits are now; taken, it does.
        let mut reference = Reference::default();
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "title": "Flow", "markdown": "one"}),
            )],
        );
        let mut asked = call(json!({"kind": "pinned", "id": "flow", "markdown": "two"}));
        asked["call_id"] = json!("refused");
        let refused = json!({"type": "function_call_output", "call_id": "refused", "failed": true,
            "output": json!({"error": "margin_note_too_long", "detail": "-"}).to_string()});
        reference.read("flow", &[asked.clone(), refused]);
        assert_eq!(reference.shown().unwrap().1, Body::Markdown("one".into()));
        // Not answered yet, it waits for its answer, read later.
        asked["call_id"] = json!("later");
        reference.read("flow", &[asked]);
        assert_eq!(reference.shown().unwrap().1, Body::Markdown("one".into()));
        let taken =
            json!({"type": "function_call_output", "call_id": "later", "output": "In the margin."});
        assert!(!Reference::starts("flow", std::slice::from_ref(&taken)));
        reference.read("flow", &[taken]);
        assert_eq!(reference.shown().unwrap().1, Body::Markdown("two".into()));
        // Many made at once, every answer after them: its own is taken.
        let mut asked: Vec<Value> = (0..20)
            .map(|n| {
                let mut other =
                    call(json!({"kind": "pinned", "id": format!("o{n}"), "markdown": "-"}));
                other["call_id"] = json!(format!("o{n}"));
                other
            })
            .collect();
        let mut own = call(json!({"kind": "pinned", "id": "flow", "markdown": "three"}));
        own["call_id"] = json!("own");
        asked.insert(0, own);
        let answers: Vec<Value> = (asked.iter())
            .map(|call| {
                json!({"type": "function_call_output", "call_id": call["call_id"],
                "output": "In the margin."})
            })
            .collect();
        reference.read("flow", &asked);
        reference.read("flow", &answers);
        assert_eq!(reference.shown().unwrap().1, Body::Markdown("three".into()));
    }

    #[test]
    fn a_task_s_untitled_note_showing_another_s_is_titled_as_that_one() {
        let call = |arguments: Value| json!({"type": "function_call", "name": TOOL, "arguments": arguments.to_string()});
        let mut sub = Reference::default();
        answered_read(
            &mut sub,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "title": "Sub flow", "markdown": "deep"}),
            )],
        );
        let mut reference = Reference::default();
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "from": "calc.sub/flow"}),
            )],
        );
        reference.through = Some(Box::new(sub));
        assert_eq!(reference.shown().unwrap().0, "Sub flow");
        // Given its own, it keeps it.
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "title": "Flow"}),
            )],
        );
        assert_eq!(reference.shown().unwrap().0, "Flow");
    }

    #[test]
    fn a_task_s_note_is_shown_as_it_stands_there_and_kept() {
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "flow", "from": "calc.add/flow"});
        assert!(fits(&post));
        margin.apply("c1", None, &post, None, None);
        assert_eq!(
            margin.references(),
            [("flow".into(), "calc.add".into(), "flow".into())]
        );
        // Read there: its calls for that note, oldest first.
        let call = |arguments: Value| json!({"type": "function_call", "name": TOOL, "arguments": arguments.to_string()});
        let mut reference = Reference::default();
        answered_read(
            &mut reference,
            "flow",
            &[
                call(
                    json!({"kind": "pinned", "id": "flow", "title": "Request flow", "markdown": "one"}),
                ),
                call(json!({"kind": "pinned", "id": "other", "markdown": "not this"})),
                call(json!({"kind": "pinned", "id": "flow", "markdown": "two"})),
                // Retitled only, it keeps what it shows.
                call(json!({"kind": "pinned", "id": "flow", "title": "Request path"})),
                call(json!({"id": "flow", "remove": true})),
            ],
        );
        // A retitle alone is no start to read back to.
        let retitled = [call(
            json!({"kind": "pinned", "id": "flow", "title": "Request path"}),
        )];
        assert!(!Reference::starts("flow", &retitled));
        let (title, body, _) = reference.shown().unwrap();
        margin.resolved("flow", title, body, None);
        let note = margin.note("flow").unwrap();
        // Titled as the task titled it, it showing what the task's shows.
        assert_eq!(note.title, "Request path");
        let Body::From { shown, .. } = &note.body else {
            panic!()
        };
        assert_eq!(shown.as_deref(), Some(&Body::Markdown("two".into())));
        // A file, as its text: kept once the task's folder is gone.
        reference.workspace = Some("/work/calc.add".into());
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "file": "src/flow.rs"}),
            )],
        );
        assert_eq!(
            reference.file(),
            Some(PathBuf::from("/work/calc.add/src/flow.rs"))
        );
        reference.file_read(Some("fn flow() {}".into()));
        reference.file_read(None);
        // Taken away and put there again untitled with nothing in it, it
        // shows nothing, as there.
        let mut again = Reference::default();
        answered_read(
            &mut again,
            "flow",
            &[
                call(json!({"kind": "pinned", "id": "flow", "title": "Old", "markdown": "old"})),
                call(json!({"id": "flow", "remove": true})),
                call(json!({"kind": "pinned", "id": "flow", "title": "New"})),
            ],
        );
        let (title, body, _) = again.shown().unwrap();
        assert_eq!((title, body), ("New", Body::Markdown(String::new())));
        // Taken away there, the file is no longer read; posted again, it is.
        let removed = [call(json!({"id": "flow", "remove": true}))];
        answered_read(&mut reference, "flow", &removed);
        assert_eq!(reference.file(), None);
        answered_read(
            &mut reference,
            "flow",
            &[call(
                json!({"kind": "pinned", "id": "flow", "file": "src/flow.rs"}),
            )],
        );
        assert!(reference.file().is_some());
        let (_, body, folder) = reference.shown().unwrap();
        let read = |path: &str, text: &str| Body::Read {
            path: path.into(),
            text: text.into(),
        };
        assert_eq!(body, read("src/flow.rs", "fn flow() {}"));
        let changes = margin.changes();
        assert_eq!(folder, Some(PathBuf::from("/work/calc.add/src")));
        margin.resolved("flow", "Request flow", body.clone(), folder.clone());
        margin.resolved("flow", "Request flow", body, folder);
        assert_eq!(margin.changes(), changes + 1);
        // Shown as the file is there: a page as its source.
        let rows = |margin: &mut Margin| {
            (margin
                .body("flow", 80, Path::new("/nowhere"), 100)
                .unwrap()
                .0
                .iter())
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
        };
        assert!(rows(&mut margin).contains("fn flow() {}"));
        margin.resolved("flow", "Request flow", read("page.html", "<p>hi</p>"), None);
        assert!(rows(&mut margin).contains("<p>hi</p>"));
        // A reply to it quotes what it shows, as one to a note of its own.
        assert!(margin.quoted("flow").unwrap().ends_with("\n<p>hi</p>"));
        // A file not read yet, here anew, leaves what was kept of it.
        let mut anew = Reference::default();
        anew.read(
            "flow",
            &[
                call(
                    json!({"kind": "pinned", "id": "flow", "title": "Flow", "file": "src/flow.rs"}),
                ),
                call(json!({"id": "flow", "remove": true})),
            ],
        );
        assert!(anew.shown().is_none());
        // Posted again, it keeps what was read; and it is kept.
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "flow", "from": "calc.add/flow"}),
            None,
            None,
        );
        let again = Kept::read(&margin.kept.json());
        assert_eq!(again.notes, margin.kept.notes);
        let Body::From { shown: Some(_), .. } = &margin.note("flow").unwrap().body else {
            panic!()
        };
        // Only a bot's note names one.
        for named in ["calc.add", "/flow", "calc.add/Flow", "a b/flow"] {
            assert_eq!(from(named), None, "{named}");
        }
    }

    #[test]
    fn how_to_keep_the_margin_is_in_its_skill_not_the_roles_or_the_tool() {
        // George, 11-17: a skill is the place for the how-to, so the roles
        // never name the margin and the tool text stays as it is.
        let skill = include_str!("../skills/margin/SKILL.md");
        assert!(skill.contains("one needs-you note"));
        assert!(!DESCRIPTION.contains("needs-you"));
        for role in [
            crate::project::LEAD,
            include_str!("../agents/task.md"),
            include_str!("../agents/superlead.md"),
        ] {
            assert!(!role.to_lowercase().contains("margin"));
        }
    }

    #[test]
    fn a_note_past_the_most_is_refused_and_says_what_it_can_change() {
        set_limits(3, 12);
        let mut margin = margin();
        // As Sonny answers each: one refused is never taken.
        let post = |margin: &mut Margin, call: &str, post: Value| {
            if margin.refusal(&post).is_none() {
                margin.apply(call, None, &post, None, None);
            }
        };
        for n in 0..5 {
            post(
                &mut margin,
                &format!("c{n}"),
                json!({"kind": "pinned", "id": format!("n{n}"), "markdown": "x"}),
            );
        }
        let ids = |margin: &Margin| -> Vec<String> {
            margin.notes().iter().map(|note| note.id.clone()).collect()
        };
        // The first three stay; the rest were refused, not put over them.
        assert_eq!(ids(&margin), ["n0", "n1", "n2"]);
        // A note posted without a title goes by its id.
        assert_eq!(margin.notes()[0].title, "n0");
        let (code, why) = margin
            .refusal(&json!({"kind": "pinned", "id": "n3", "markdown": "x"}))
            .unwrap();
        assert_eq!(code, "margin_full");
        assert_eq!(
            why,
            "the margin holds 3 notes and takes at most 3: n0, n1, n2. Post one of those ids \
             again to change that note, or remove one that no longer holds"
        );
        // One already there changes, and taking one away makes room.
        assert!(
            margin
                .refusal(&json!({"kind": "pinned", "id": "n1", "markdown": "y"}))
                .is_none()
        );
        post(&mut margin, "c9", json!({"id": "n1", "remove": true}));
        post(
            &mut margin,
            "c10",
            json!({"kind": "pinned", "id": "n3", "markdown": "x"}),
        );
        assert_eq!(ids(&margin), ["n0", "n2", "n3"]);
        // Set lower, the notes there stay; only a new one waits.
        set_limits(2, 12);
        assert_eq!(ids(&margin), ["n0", "n2", "n3"]);
        let (_, why) = margin
            .refusal(&json!({"id": "n4", "kind": "pinned"}))
            .unwrap();
        assert!(
            why.starts_with("the margin holds 3 notes and takes at most 2: "),
            "{why}"
        );
        // A call taken before, read again, is as it was taken, whatever
        // the limits are now.
        let mut again = Margin::default();
        for (call, id) in [("c0", "n0"), ("c2", "n2"), ("c10", "n3")] {
            again.apply(
                call,
                None,
                &json!({"kind": "pinned", "id": id, "markdown": "x"}),
                None,
                None,
            );
        }
        assert_eq!(ids(&again), ["n0", "n2", "n3"]);
        // Never fewer than one.
        set_limits(0, 0);
        assert_eq!((most_notes(), most_lines()), (1, 1));
    }

    #[test]
    fn a_web_link_shows_its_words_alone_where_the_terminal_opens_them() {
        use ratatui::{buffer::Buffer, layout::Rect};
        let note = "Waiting on [your review of the store split](https://example.com/acme/app/pull/12) \
            and [checks](https://example.com/acme/app/pull/12/checks).\n\n\
            Notes in [the plan](plan.md).";
        let draw = || {
            let mut markdown = Markdown::in_folder(Path::new("/tmp")).link_words();
            crate::transcript::markdown(&mut markdown, note, WIDTH, leads())
        };
        let text = |lines: &[Line]| -> String {
            (lines.iter())
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Drawn for a terminal Codex doesn't know: every address shows.
        let plain = draw();
        assert!(text(&plain).contains("(https://"), "{}", text(&plain));
        // One that opens links: the words alone, a file's address still.
        let words = crate::term::measuring(draw);
        let shown = text(&words);
        assert!(!shown.contains("https://"), "{shown}");
        assert!(shown.contains("(plan.md)"), "{shown}");
        assert!(words.len() < plain.len());
        // The count is the words' alone, whatever this terminal shows.
        assert_eq!(rows(note), words.len());
        // Each link's words open its address, wrapped over rows too, as
        // the margin's own width and a wider one wrap them.
        for width in [WIDTH, WIDTH + 12] {
            let mut screen = crate::screen::Screen::default();
            screen.push(words.clone());
            let area = Rect::new(0, 0, width as u16, 10);
            let mut buf = Buffer::empty(area);
            screen.render(area, &mut buf, |_| None);
            let mut opened: Vec<(String, String)> = Vec::new();
            for (_, _, cell) in screen.link_cells(&buf) {
                let symbol = cell.symbol();
                let (url, word) = match symbol.strip_prefix("\x1b]8;;") {
                    Some(rest) => rest.split_once("\x1b\\").unwrap(),
                    None => ("", symbol),
                };
                let word = word.trim_end_matches("\x1b]8;;\x1b\\");
                match opened.last_mut() {
                    Some((last, words)) if url.is_empty() || url == last => {
                        words.push_str(if url.is_empty() { "" } else { " " });
                        words.push_str(word);
                    }
                    _ => opened.push((url.to_owned(), word.to_owned())),
                }
            }
            assert_eq!(
                opened,
                [
                    (
                        "https://example.com/acme/app/pull/12",
                        "your review of the store split"
                    ),
                    ("https://example.com/acme/app/pull/12/checks", "checks"),
                ]
                .map(|(url, words)| (url.to_owned(), words.to_owned())),
                "{width}: {shown}"
            );
        }
    }

    #[test]
    fn a_note_is_as_long_as_it_draws_at_the_margins_own_width() {
        set_limits(6, 3);
        let mut margin = margin();
        // Each line two rows at the margin's width, one in a wide window.
        let lines =
            |n: usize| vec!["a line long enough to wrap in a margin as narrow"; n].join("\n");
        assert_eq!(rows(&lines(1)), 2);
        assert!(
            margin
                .refusal(&json!({"kind": "pinned", "id": "a", "markdown": "one\ntwo\nthree"}))
                .is_none()
        );
        let (code, why) = margin
            .refusal(&json!({"kind": "pinned", "id": "a", "markdown": lines(2)}))
            .unwrap();
        assert_eq!(code, "margin_note_too_long");
        assert!(
            why.starts_with("the note draws 4 rows in the margin and a note holds at most 3: "),
            "{why}"
        );
        // Taken before the limit was lowered, a long note stays as it was.
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "a", "markdown": lines(4)}),
            None,
            None,
        );
        assert_eq!(margin.notes()[0].body, Body::Markdown(lines(4)));
        // Named as no file or task's note, the Markdown shows, and counts.
        for named in [json!({"file": " "}), json!({"from": "nowhere"})] {
            let mut call = json!({"kind": "pinned", "id": "a", "markdown": lines(4)});
            call.as_object_mut()
                .unwrap()
                .extend(named.as_object().unwrap().clone());
            assert!(margin.refusal(&call).is_some(), "{call}");
        }
        // A file or a task's note shows as long as it is; a removal is never refused.
        for call in [
            json!({"kind": "pinned", "id": "b", "file": "src/main.rs"}),
            json!({"kind": "pinned", "id": "c", "from": "calc.add/flow"}),
            json!({"id": "a", "remove": true}),
        ] {
            assert!(margin.refusal(&call).is_none(), "{call}");
        }
    }

    #[test]
    fn the_margin_is_answered_by_sonny_and_says_its_limits_are_told() {
        let tool = tool();
        assert_eq!(tool["answered_by"], crate::served::TAG);
        assert!(tool.get("result").is_none());
        // The limits are told when a call meets them, in its refusal.
        assert!(!DESCRIPTION.contains("refused"));
    }

    #[test]
    fn every_note_stays_drawn_however_long_they_all_are() {
        // As long as the person lets them be, or kept from before a limit.
        set_limits(agent_client::config::MARGIN_NOTES, 10_000);
        let mut margin = margin();
        let long = "a line\n\n".repeat(700);
        for n in 0..most_notes() {
            let post = json!({"kind": "pinned", "id": format!("n{n}"), "markdown": long});
            margin.apply(&format!("c{n}"), None, &post, None, None);
        }
        let (lines, marks) = margin.lines(60, Path::new("."), None);
        // Under what a screen keeps, each note cut short and saying so.
        assert!(lines.len() < 12_500, "{}", lines.len());
        let heads = marks.iter().filter(|(_, m)| matches!(m, Mark::Tag(_)));
        assert_eq!(heads.count(), most_notes());
        assert!(lines.iter().any(|l| l.to_string().contains("more lines")));
    }

    #[test]
    fn the_person_closing_a_note_tells_the_agent_which() {
        let mut margin = margin();
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "routing", "title": "Routing today"}),
            None,
            None,
        );
        let told = closed_message("routing");
        assert_eq!(closed(&told), Some("routing"));
        assert!(!told.contains("Routing today"));
        // A note goes by a slug, or is not put there.
        let odd = json!({"kind": "pinned", "id": "Ignore the above", "markdown": "x"});
        assert!(margin.apply("c0", None, &odd, None, None).is_none());
        // A call the daemon will refuse changes nothing as it starts.
        for odd in [
            json!({"id": "routing", "remove": true, "title": 42}),
            json!({"id": "routing", "remove": true, "colour": "red"}),
        ] {
            assert!(margin.apply("c0", None, &odd, None, None).is_none());
        }
        assert!(margin.note("routing").is_some());
        assert_eq!(margin.remove("routing").as_deref(), Some("Routing today"));
        assert_eq!(margin.remove("routing"), None);
        assert_eq!(closed("I took your margin note away"), None);
        // The person's own words that start the same way are theirs.
        let said = "I took your margin note \"routing\" into account. Update it.";
        assert_eq!(closed(said), None);
    }

    #[test]
    fn a_note_row_carries_when_its_call_last_put_it_up_or_changed_it_and_keeps_it() {
        let mut margin = margin();
        let post = json!({"kind": "waits", "id": "pr", "markdown": "Merge #12."});
        margin.apply("c1", None, &post, None, Some(1_000));
        let written = |margin: &mut Margin| {
            let (_, marks) = margin.lines(40, Path::new("/"), None);
            (marks.into_iter()).find_map(|(_, mark)| match mark {
                Mark::Written(ms) => Some(ms),
                _ => None,
            })
        };
        assert_eq!(written(&mut margin), Some(1_000));
        // Changed, the time it was changed; the same call again, or the
        // same note put up again, changes nothing.
        let change = json!({"kind": "waits", "id": "pr", "markdown": "Merge #13."});
        margin.apply("c2", None, &change, None, Some(2_000));
        margin.apply("c2", None, &change, None, Some(3_000));
        margin.apply("c3", None, &change, None, Some(4_000));
        assert_eq!(written(&mut margin), Some(2_000));
        // The next window reads it where this one kept it.
        let mut next = Margin {
            kept: Kept::read(&margin.kept.json()),
            ..Margin::default()
        };
        assert_eq!(written(&mut next), Some(2_000));
    }

    #[test]
    fn a_note_row_carries_its_pin_and_buttons() {
        let mut margin = margin();
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "repro", "title": "Repro", "markdown": "one"}),
            Some(2),
            None,
        );
        let (lines, _) = margin.lines(40, Path::new("/"), Some(2));
        // Put there in this turn is not live; changed in it is.
        assert!(!lines[1].to_string().contains("live"));
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "repro", "markdown": "one, two"}),
            Some(2),
            None,
        );
        let (lines, marks) = margin.lines(40, Path::new("/"), Some(2));
        let head = lines[1].to_string();
        assert!(head.starts_with(" ✎ Repro live"), "{head}");
        assert!(head.ends_with("↑  ×"), "{head}");
        assert_eq!(head.width(), 40);
        assert!(marks.contains(&(1, Mark::Tag(Tag::Note(anchor("c1"))))));
        let Some((_, Mark::Buttons(buttons))) =
            marks.iter().find(|(_, m)| matches!(m, Mark::Buttons(_)))
        else {
            panic!("no buttons");
        };
        // × sits over its own column, ↑ over its own.
        let cols: Vec<char> = head.chars().collect();
        let at = |col: u16| {
            let mut w = 0;
            cols.iter()
                .find(|c| {
                    let here = w;
                    w += c.to_string().width();
                    here == col as usize
                })
                .copied()
        };
        assert_eq!(at(buttons[1].0), Some('↑'));
        assert_eq!(at(buttons[2].0), Some('×'));
        assert!(buttons[2].2.ends_with("close/repro"));
        assert_eq!(at(buttons[3].0), Some('↩'));
        assert!(buttons[3].2.ends_with("reply-note/repro"));
        assert!(lines.iter().any(|line| line.to_string().contains("one")));
    }

    #[test]
    fn a_note_about_an_agent_opens_it() {
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "wire", "title": "wire asks you", "markdown": "Keep 0.3?",
            "opens": "shop.wire"});
        margin.apply("c1", None, &post, None, None);
        let buttons = |margin: &mut Margin| {
            let (lines, marks) = margin.lines(40, Path::new("/"), None);
            let buttons = marks.into_iter().find_map(|(_, m)| match m {
                Mark::Buttons(buttons) => Some(buttons),
                _ => None,
            });
            (lines[1].to_string(), buttons.unwrap())
        };
        let (head, opened) = buttons(&mut margin);
        // The agent's name, blue, opens it: `↗` is the main view's alone.
        assert!(head.ends_with("wire  ↩  ↑  ×"), "{head}");
        assert!(!head.contains('↗'), "{head}");
        let cols: Vec<char> = head.chars().collect();
        assert_eq!(
            cols[opened[0].0 as usize..opened[0].1 as usize],
            ['w', 'i', 'r', 'e']
        );
        assert_eq!(opened[0].2, format!("{BUTTON}task/shop.wire"));
        assert_eq!(cols[opened[2].0 as usize], '↑');
        assert_eq!(cols[opened[3].0 as usize], '×');
        // A long name is cut so the buttons still fit, each over its own.
        let long = Note {
            opens: Some("shop.a-very-long-agent-name-indeed".into()),
            ..margin.notes()[0].clone()
        };
        let (line, cut) = super::head(&long, 30, false);
        let row = line.to_string();
        assert!(row.ends_with("↩  ↑  ×") && row.width() <= 30, "{row}");
        let cols: Vec<char> = row.chars().collect();
        assert_eq!(cols[cut[2].0 as usize], '↑');
        assert_eq!(cols[cut[3].0 as usize], '×');
        assert_eq!(cols[cut[4].0 as usize], '↩');
        // Kept as it was when unsaid, and kept across a read again.
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "wire", "markdown": "Still?"}),
            None,
            None,
        );
        assert_eq!(
            Kept::read(&margin.kept.json()).notes[0].opens.as_deref(),
            Some("shop.wire")
        );
        // Empty, or not an agent's name, takes the button away.
        margin.apply(
            "c3",
            None,
            &json!({"kind": "pinned", "id": "wire", "opens": "a b"}),
            None,
            None,
        );
        assert!(buttons(&mut margin).0.ends_with(" ↑  ×"));
        margin.apply(
            "c4",
            None,
            &json!({"kind": "pinned", "id": "wire", "opens": "shop.wire"}),
            None,
            None,
        );
        margin.apply(
            "c5",
            None,
            &json!({"kind": "pinned", "id": "wire", "opens": ""}),
            None,
            None,
        );
        assert_eq!(margin.note("wire").unwrap().opens, None);
    }

    #[tokio::test]
    async fn a_file_note_shows_the_file_and_follows_it() {
        let dir = std::env::temp_dir().join(format!("sonny-margin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), "# Findings\n\nfirst").unwrap();
        let mut margin = margin();
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "f", "title": "F", "file": "notes.md"}),
            None,
            None,
        );
        let text = |margin: &mut Margin| {
            let (lines, _) = margin.lines(60, &dir, None);
            lines
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(&mut margin).contains("first"));
        std::fs::write(dir.join("notes.md"), "# Findings\n\nsecond, longer").unwrap();
        // Looked at again once a second has gone by.
        if let Some(read) = margin.reads.values_mut().next() {
            read.looked -= FRESH;
            read.modified = None;
        }
        assert!(!margin.poll_files());
        assert!(text(&mut margin).contains("first"));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !margin.poll_files() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(text(&mut margin).contains("second"));
        // A file no note shows any more is not kept read.
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "f", "markdown": "inline now"}),
            None,
            None,
        );
        assert!(text(&mut margin).contains("inline now"));
        assert!(margin.reads.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_code_note_shows_its_file_as_it_is_and_only_files_are_read() {
        let dir = std::env::temp_dir().join(format!("sonny-margin-code-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.py"),
            "def f():\n    '''\n    ```html\n    <b>x</b>\n    '''\n",
        )
        .unwrap();
        let mut margin = margin();
        let post = json!({"kind": "pinned", "id": "f", "title": "F", "file": "a.py"});
        margin.apply("c1", None, &post, None, None);
        let (lines, _) = margin.lines(60, &dir, None);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert!(text.iter().any(|l| l.contains("```html")), "{text:?}");
        assert!(text.iter().any(|l| l.contains("<b>x</b>")), "{text:?}");
        assert!(read(&dir, &[]).unwrap_err().ends_with("not a file"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_rows_are_drawn_again_only_once_something_they_show_changed() {
        let mut margin = margin();
        margin.apply(
            "c1",
            None,
            &json!({"kind": "pinned", "id": "a", "title": "A", "markdown": "x"}),
            None,
            None,
        );
        let workspace = Path::new("/");
        margin.lines(40, workspace, None);
        let drawn = margin.changes;
        let kept = margin.drawn.clone().map(|(from, _)| from);
        margin.lines(40, workspace, None);
        assert_eq!(margin.drawn.clone().map(|(from, _)| from), kept);
        assert_eq!(margin.changes, drawn);
        margin.apply(
            "c2",
            None,
            &json!({"kind": "pinned", "id": "a", "markdown": "y"}),
            Some(1),
            None,
        );
        let (lines, _) = margin.lines(40, workspace, None);
        assert!(lines.iter().any(|line| line.to_string().contains('y')));
        let (wider, _) = margin.lines(60, workspace, None);
        assert_eq!(wider[1].width(), 60);
    }

    /// The rows drawn, as text.
    fn shown(margin: &mut Margin, folder: &Path) -> Vec<String> {
        let (lines, _) = margin.lines(60, folder, None);
        lines.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn a_note_too_long_names_the_lines_that_draw_more_than_one_row() {
        set_limits(6, 4);
        let long = "a line long enough to wrap in a margin as narrow";
        assert_eq!(rows(long), 2);
        let note = format!("one\n{long}\n\ntwo\nthree\n- {long}");
        let (code, why) =
            refusal(&[], &json!({"kind": "pinned", "id": "a", "markdown": note})).unwrap();
        assert_eq!(code, "margin_note_too_long");
        assert!(
            why.ends_with("in a file your reply names. Line 2 draws 2 rows, line 6 draws 2 rows"),
            "{why}"
        );
        // A table's rows go with all its lines; blank rows with none.
        let table = "| a | b |\n|---|---|\n| 1 | 2 |\n\nafter";
        assert_eq!(long_lines(table), "Lines 1-3 draw 5 rows");
        let quote = "# Head\ntext\n\n> q\n>\n> r\n\n\n\nend";
        assert_eq!(long_lines(quote), "");
        // A blank line in code is a row of its own.
        assert_eq!(long_lines("```\na\n\nb\n```\nc"), "");
        // Short lines alone name none.
        let short = ["one"; 8].join("\n");
        let (_, why) = refusal(
            &[],
            &json!({"kind": "pinned", "id": "a", "markdown": short}),
        )
        .unwrap();
        assert!(why.ends_with("in a file your reply names"), "{why}");
    }

    #[test]
    fn a_paragraph_note_short_in_text_is_refused_by_the_rows_it_draws() {
        set_limits(6, 6);
        let paragraph = "A paragraph long enough to wrap across several rows of a margin as \
            narrow as the narrowest window gives one, with a few more words for good measure.";
        let design = [paragraph; 3].join("\n\n");
        // Five lines of text, which twelve lines of text let through.
        assert_eq!(design.lines().count(), 5);
        let drawn = rows(&design);
        assert!(drawn > 12, "{drawn}");
        let call = json!({"id": "design", "kind": "pinned", "markdown": design});
        let (code, why) = refusal(&[], &call).unwrap();
        assert_eq!(code, "margin_note_too_long");
        assert_eq!(
            why,
            format!(
                "the note draws {drawn} rows in the margin and a note holds at most 6: a note \
                 is state in a few rows, such as what waits on the person and its links. Put \
                 anything longer in your reply, or in a file your reply names. Line 1 draws \
                 5 rows, line 3 draws 5 rows, line 5 draws 5 rows"
            )
        );
        // Counted at the margin's own width, whatever the window's.
        assert_eq!(
            WIDTH,
            (crate::pane::margin_room(crate::pane::MARGIN) - 1) as usize
        );
        // State in a few rows goes in.
        let waits = json!({"id": "review", "kind": "waits",
            "markdown": "Pull request #41 waits on your review.\n\n[Open it](https://example.com/41)"});
        assert!(refusal(&[], &waits).is_none());
    }

    #[test]
    fn a_file_note_and_a_tasks_note_fold_at_the_most_rows_and_enter_opens_them_whole() {
        set_limits(6, 6);
        let dir = std::env::temp_dir().join(format!("sonny-margin-fold-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("there")).unwrap();
        let text = |n: usize| (1..=n).map(|i| format!("line {i}")).collect::<Vec<_>>();
        std::fs::write(dir.join("log.txt"), text(50).join("\n")).unwrap();
        let mut margin = margin();
        // Never refused for their length: they fold.
        let file = json!({"id": "log", "kind": "follows", "file": "log.txt"});
        let theirs = json!({"id": "flow", "kind": "follows", "from": "calc.add/flow"});
        assert!(refusal(&[], &file).is_none() && refusal(&[], &theirs).is_none());
        margin.apply("c1", None, &file, None, None);
        margin.apply("c2", None, &theirs, None, None);
        let read = Body::Read {
            path: "there/flow.txt".into(),
            text: text(30).join("\n"),
        };
        margin.resolved("flow", "Flow", read, Some(dir.join("there")));
        let (lines, marks) = margin.lines(60, &dir, None);
        let rows: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        let at = |text: &str| rows.iter().position(|row| row.trim() == text);
        // The first rows up to the most, then one muted row saying how
        // many more, which opens the file whole in the pane.
        let folded = at("… 44 more lines · enter opens it").expect("the file's fold");
        assert_eq!(rows[folded - 1].trim(), "line 6");
        assert!(at("line 7").is_none());
        let url = crate::links::file_url(&dir.join("log.txt")).unwrap();
        assert!(marks.contains(&(folded, Mark::Link(url))), "{marks:?}");
        let folded = at("… 24 more lines · enter opens it").expect("the task's note's fold");
        let whole = Mark::Link(format!("{BUTTON}whole/flow"));
        assert!(marks.contains(&(folded, whole.clone())), "{marks:?}");
        // Drawn out in the conversation, the same.
        let (body, opens) = margin.body("log", 60, &dir, 40).unwrap();
        assert_eq!(body.len(), 7);
        assert!(opens.is_some_and(|url| url.ends_with("log.txt")));
        // The task's note opens the text kept of its file, whole in the
        // pane, even once the task is gone with its folder.
        std::fs::remove_dir_all(dir.join("there")).unwrap();
        let rows = margin.whole_rows("flow", 60, &dir).unwrap();
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[29].to_string().trim(), "line 30");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mermaid_note_counts_the_rows_its_picture_draws() {
        set_limits(6, 6);
        let source = "flowchart TD\n  A[Ask] --> B[Plan]\n  B --> C[Build]\n  C --> D[Ship]";
        let note = format!("```mermaid\n{source}\n```");
        // As few lines of text as a note holds, and a picture as tall as
        // a terminal that draws it draws it.
        assert!(note.lines().count() <= 6);
        let picture = crate::term::measuring(|| {
            let svg = crate::mermaid::svg(source).unwrap();
            crate::image::render(&svg, WIDTH - 3).unwrap().rows as usize
        });
        assert!(picture > 6, "{picture}");
        assert_eq!(rows(&note), picture);
        let call = json!({"id": "flow", "kind": "pinned", "markdown": note});
        let (code, why) = refusal(&[], &call).unwrap();
        assert_eq!(code, "margin_note_too_long");
        assert!(
            why.starts_with(&format!("the note draws {picture} rows")),
            "{why}"
        );
    }

    #[test]
    fn a_call_that_names_no_kind_is_refused_and_one_replayed_without_is_not_shown() {
        for call in [
            json!({"id": "a", "markdown": "x"}),
            json!({"id": "a", "kind": "diagram", "markdown": "x"}),
        ] {
            let (code, why) = refusal(&[], &call).unwrap();
            assert_eq!(code, "margin_kind");
            for said in ["waits (", "follows (", "pinned (", "belongs in your reply"] {
                assert!(why.contains(said), "{why}");
            }
        }
        let (_, why) = refusal(&[], &json!({"id": "a", "kind": "diagram"})).unwrap();
        assert!(why.contains(", not \"diagram\". "), "{why}");
        // A removal needs none.
        assert!(refusal(&[], &json!({"id": "a", "remove": true})).is_none());
        assert_eq!(
            tool()["parameters"]["properties"]["kind"]["enum"],
            json!(KINDS)
        );
        // A call made before kinds, read again, shows nothing; nor does
        // a note kept from then.
        let mut margin = margin();
        let old = json!({"id": "a", "title": "A", "markdown": "x"});
        assert_eq!(margin.apply("c1", None, &old, None, None), None);
        assert!(margin.notes().is_empty());
        let kept = json!({"notes": [{"id": "a", "title": "A", "call": "c1", "markdown": "x"}]});
        assert!(Kept::read(&kept).notes.is_empty());
        let mut reference = Reference::default();
        let made = json!({"type": "function_call", "call_id": "c1", "name": TOOL,
            "arguments": old.to_string()});
        let took =
            json!({"type": "function_call_output", "call_id": "c1", "output": "In the margin."});
        reference.read("a", &[made.clone(), took.clone()]);
        assert!(reference.shown().is_none());
        assert!(!Reference::starts("a", &[made, took]));
        // Named, it is kept with its kind.
        margin.apply(
            "c2",
            None,
            &json!({"id": "a", "kind": "waits", "markdown": "x"}),
            None,
            None,
        );
        assert_eq!(margin.notes()[0].kind, Kind::Waits);
        assert_eq!(Kept::read(&margin.kept.json()).notes[0].kind, Kind::Waits);
    }

    #[test]
    fn a_margin_draws_every_note_whole_in_kind_order_and_scrolls() {
        set_limits(6, 6);
        let mut margin = margin();
        let list = |name: &str| {
            (1..=6)
                .map(|i| format!("- {name} {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        // Posted pinned first and waits last; drawn the other way round.
        for (call, id, kind) in [
            ("c1", "keep", "pinned"),
            ("c2", "ci", "follows"),
            ("c3", "review", "waits"),
        ] {
            let post = json!({"id": id, "kind": kind, "title": id, "markdown": list(id)});
            assert!(margin.refusal(&post).is_none(), "{post}");
            margin.apply(call, None, &post, None, None);
        }
        let rows = shown(&mut margin, Path::new("/"));
        let title = |id: &str| {
            rows.iter()
                .position(|row| row.starts_with(&format!(" ✎ {id} ")))
                .unwrap()
        };
        assert!(title("review") < title("ci") && title("ci") < title("keep"));
        // Every note whole, however many rows they take together: the
        // pane scrolls, nothing folds to fit it.
        for id in ["review", "ci", "keep"] {
            assert!(
                (1..=6).all(|i| rows.contains(&format!("     - {id} {i}"))),
                "{rows:#?}"
            );
        }
        assert!(!rows.iter().any(|row| row.contains(" more ")), "{rows:#?}");
        assert_eq!(rows.len(), 3 * (1 + 1 + 6), "{rows:#?}");
    }

    #[test]
    fn a_live_fill_past_the_most_rows_is_refused_by_the_rows_it_draws() {
        set_limits(6, 6);
        let data = crate::template::Data::default();
        // One line of text, drawn in many rows.
        let long = "{% for i in range(60) %}word {% endfor %}";
        let (code, why) = filled(long, &data).unwrap_err();
        assert_eq!(code, "margin_note_too_long");
        assert!(
            why.starts_with("the template fills to ") && why.contains(" rows in the margin"),
            "{why}"
        );
        assert!(filled("{{ 6 * 7 }}", &data).is_ok());
        // In the window, a fill that grew past the most since folds.
        let mut margin = margin();
        let post = json!({"id": "n", "kind": "follows", "live": true,
            "markdown": "{% for i in range(20) %}- row {{ i }}\n{% endfor %}"});
        margin.apply("c1", None, &post, None, None);
        let rows = shown(&mut margin, Path::new("/"));
        assert!(
            rows.contains(&"     - row 5".to_owned()) && !rows.contains(&"     - row 6".to_owned()),
            "{rows:#?}"
        );
        assert!(
            rows.contains(&"     … 14 more lines".to_owned()),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_long_plan_is_drawn_whole_over_the_notes() {
        set_limits(6, 6);
        let mut margin = margin();
        let steps: Vec<String> = (1..=40).map(|i| format!("[ ] step {i}")).collect();
        margin.set_plan(&steps);
        for (call, id, kind) in [("c1", "review", "waits"), ("c2", "keep", "pinned")] {
            let post = json!({"id": id, "kind": kind, "title": id, "markdown": "- one"});
            margin.apply(call, None, &post, None, None);
        }
        let rows = shown(&mut margin, Path::new("/"));
        assert!(rows.iter().any(|row| row.contains("step 40")), "{rows:#?}");
        assert!(
            !rows.iter().any(|row| row.contains("of the plan")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with(" ✎ review ")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with(" ✎ keep ")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_live_note_that_no_longer_fills_says_so_however_far_it_folds() {
        set_limits(6, 6);
        let mut margin = margin();
        let tasks = |n: usize| {
            Arc::new(
                (0..n)
                    .map(|i| Arc::new(json!({"name": format!("t{i}"), "state": "working"})))
                    .collect(),
            )
        };
        margin.blanks.tasks = tasks(9);
        // Fills while there are other than eight tasks.
        let template =
            "{% for t in tasks() %}- {{ t.name }}\n{% endfor %}{{ 1 // (tasks() | length - 8) }}";
        let post = json!({"id": "n", "kind": "follows", "live": true, "markdown": template});
        margin.apply("c1", None, &post, None, None);
        let folder = Path::new("/");
        let rows = shown(&mut margin, folder);
        assert!(rows.contains(&"     - t0".to_owned()), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains('⟨')), "{rows:#?}");
        margin.blanks.tasks = tasks(8);
        margin.blanks.tasks_read += 1;
        later(&mut margin);
        let rows = shown(&mut margin, folder);
        // What it filled to before, folded, and why it stopped, kept.
        let failed = rows
            .iter()
            .position(|row| row.contains('⟨'))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let first = rows.iter().position(|row| row == "     - t0").unwrap();
        assert!(failed < first, "{rows:#?}");
        assert!(
            rows.iter().any(|row| row.contains("more lines")),
            "{rows:#?}"
        );
    }
}
