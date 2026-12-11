//! `sonny lookout`: one plain pipe from sources to subscribers. Every
//! source says what happened in the one envelope, `sources::Event`:
//! script sources the person set up, the commons, and the agent source,
//! what happens in the tasks a subscriber watches (`activity`). The
//! lookout judges none of it: it matches each subscription's filter,
//! drops what it holds already, and delivers each event to its
//! subscriber at once, as a steer, or at the subscription's digest. Each
//! note says each event under its header, `[source · topic · from · time]`; the
//! person's words in a task go as the daemon quotes them, never as the
//! lookout says them.
//!
//! It knows no leads: Sonny subscribes each lead to its tasks
//! (`subs::Sub::lead`), and any bot can subscribe to more. One lookout
//! watches a daemon, for every subscriber on it, started by the first
//! Sonny to open; the daemon is unchanged: this follows every bot and
//! submits to the subscribers like any client. The tools Sonny answers
//! are another companion's (`tool_host`); the lookout reads the follow
//! files a call wrote as the kernel tells it they changed (`watch`).
pub(crate) mod activity;
pub(crate) mod memory;
pub(crate) mod pattern;
pub(crate) mod sources;
pub(crate) mod subs;

use agent_client::Client;
use agent_client::watch;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long after a note is refused the next may go, even a steer.
const WAKE_GAP: Duration = Duration::from_secs(120);
/// How often the lookout looks at what waits: a note goes as soon as the
/// last one landed, and what came meanwhile goes in the next.
pub(crate) const TICK: Duration = Duration::from_secs(1);
/// Each subscriber's notes are one group, as Prometheus Alertmanager
/// groups alerts, with `group_wait` 0 and this `group_interval`: an
/// event goes at once when no note went for this long, and what comes
/// within it after a note goes together once it passes, so many agents
/// at once are a note every so often, not one each. A steer waits for
/// none of it.
pub(crate) const GROUP_INTERVAL: Duration = Duration::from_secs(2);
/// How often a lookout with events waiting looks whether its group
/// interval ended.
const NUDGE: Duration = Duration::from_millis(200);
/// How often the settings are read again; and the subscription files, only
/// where their folder cannot be watched (a platform with no inotify or
/// kqueue, a watch the kernel refused, or a folder removed while watched,
/// until it is watched again).
pub(crate) const REREAD: Duration = Duration::from_secs(15);
/// How long the daemon may be unreachable before the lookout exits: a
/// client starts another with the next daemon.
const GONE_AFTER: Duration = Duration::from_secs(30);
/// How many events wait for each of a subscriber's follows unless
/// `sonny.lookout_waiting` says: kept on disk with what it is told, past
/// them that follow's newer ones are not kept, and its next note says so.
const WAITING: usize = 1024;

/// The origin every note of the lookout's goes with: the daemon says
/// "sent by lookout", never the person, and Sonny folds them by it.
pub const ORIGIN: &str = "lookout";

/// What `sonny.lookout_waiting` says now, 0 for no limit; and, read with
/// it, the most notes a margin holds. Settings that do not read keep the
/// defaults.
fn waiting() -> usize {
    let Ok(sonny) = crate::kept::config().map(|config| config.sonny) else {
        crate::margin::set_limits(
            agent_client::config::MARGIN_NOTES,
            agent_client::config::MARGIN_NOTE_LINES,
        );
        return WAITING;
    };
    crate::margin::set_limits(sonny.margin_notes, sonny.margin_note_lines);
    usize::try_from(sonny.lookout_waiting).unwrap_or(usize::MAX)
}

/// What `sonny.lookout_trailer` says now, read as each note goes: what
/// ends every note, the same for every subscriber and every source.
fn trailer() -> String {
    match crate::kept::config() {
        Ok(config) => config.sonny.lookout_trailer,
        Err(_) => agent_client::config::LOOKOUT_TRAILER.to_owned(),
    }
}

/// `note` with `trailer` under it, as a `[lookout]` line: none when empty.
fn trailed(note: String, trailer: &str) -> String {
    match trailer.trim() {
        "" => note,
        trailer => format!("{note}\n[lookout]\n{trailer}"),
    }
}

/// Events from sources a subscriber's full lookout did not keep: how many,
/// from where and when, for its next note to say.
#[derive(Clone, Debug, Default, PartialEq)]
struct Unkept {
    count: u64,
    sources: std::collections::BTreeSet<String>,
    first_ms: u64,
    last_ms: u64,
}

impl Unkept {
    fn add(&mut self, source: &str, at_ms: u64) {
        if self.count == 0 {
            self.first_ms = at_ms;
        }
        self.count += 1;
        self.sources.insert(source.to_owned());
        self.first_ms = self.first_ms.min(at_ms);
        self.last_ms = self.last_ms.max(at_ms);
    }

    fn merge(&mut self, other: Unkept) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = other;
            return;
        }
        self.count += other.count;
        self.sources.extend(other.sources);
        self.first_ms = self.first_ms.min(other.first_ms);
        self.last_ms = self.last_ms.max(other.last_ms);
    }

    fn to_json(&self) -> Value {
        json!({"count": self.count, "sources": self.sources, "first_ms": self.first_ms,
            "last_ms": self.last_ms})
    }

    fn from_json(kept: &Value) -> Unkept {
        Unkept {
            count: kept["count"].as_u64().unwrap_or(0),
            sources: (kept["sources"].as_array().into_iter().flatten())
                .filter_map(|name| Some(name.as_str()?.to_owned()))
                .collect(),
            first_ms: kept["first_ms"].as_u64().unwrap_or(0),
            last_ms: kept["last_ms"].as_u64().unwrap_or(0),
        }
    }

    /// The note's line for them, `now_ms` being when it goes; none when
    /// every event was kept.
    fn line(&self, waiting: usize, now_ms: u64) -> Option<String> {
        if self.count == 0 {
            return None;
        }
        let names: Vec<&str> = self.sources.iter().map(String::as_str).collect();
        let from = match names.as_slice() {
            [one] => one.to_string(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
            [] => "your sources".to_owned(),
        };
        let ago = |at_ms: u64| match now_ms.saturating_sub(at_ms) / 60_000 {
            0 => "less than a minute ago".to_owned(),
            1 => "1 minute ago".to_owned(),
            minutes => format!("{minutes} minutes ago"),
        };
        let (first, last) = (ago(self.first_ms), ago(self.last_ms));
        let when = match first == last {
            true => first,
            false => format!("between {first} and {last}"),
        };
        let (count, them) = match self.count {
            1 => ("1 more event".to_owned(), "it was"),
            n => (format!("{n} more events"), "they were"),
        };
        Some(format!(
            "{count} from {from} came {when}, and {them} not kept: {waiting} were waiting for you already"
        ))
    }
}

/// Long text kept at both ends, where a message's ask usually is.
fn cut(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let half = max / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!(
        "{head}\n[... {} characters left out ...]\n{tail}",
        count - 2 * half
    )
}

/// An agent whose message a turn carries, by name and id when known.
type Sender = (String, Option<i64>);
/// A sender a failed turn's message goes back to, and the turn.
struct Sent {
    from: String,
    id: Option<i64>,
    bot: String,
    turn: i64,
    status: String,
    error: String,
    /// Who asked for the turn, as its start named them: the sender's
    /// filters hear its end with the asker the end's event carries.
    asker: Option<Asked>,
    /// Whether a turn took the message in: one that ended in line is no
    /// event of the tasks source, so only its bounce tells its sender.
    taken: bool,
}

/// Who a message that started a turn came from: a bot, the origin it
/// went with, and whether it was a note ([`activity::note`]: a lookout
/// note or a commons invite), whose turn's end is no event.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Asked {
    from: Option<String>,
    origin: Option<String>,
    note: bool,
}

/// A bounce: the agent and turn that did not carry a message out, and who
/// sent it.
type Bounce = (String, i64, String);

/// The origin of a note telling an agent that a turn its message started
/// or joined ended without being carried out.
pub const BOUNCE_ORIGIN: &str = "lookout.bounce";

/// FNV-1a, 64-bit: the same note twice is one submit.
fn digest(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Tell `to` that `bot`'s turn its message started or joined ended
/// without being carried out (`error`): a steer, read in its next model
/// call or waking it when idle, as a trigger's failure is told. Its
/// request id names the turn and who is told, so it is told once. A
/// sender the daemon lists closed right before is told nothing: a message
/// to it would open it again.
async fn tell_bounced(
    client: &Client,
    (to, to_id): (&str, Option<i64>),
    (bot, turn): (&str, i64),
    error: &str,
) -> agent_client::Result<()> {
    // Unread for any other reason, it is told as before.
    match closed(client, to, to_id).await {
        Ok(true) => return Ok(()),
        Err(error) if error.code == "daemon_disconnected" => return Err(error),
        Ok(false) | Err(_) => {}
    }
    let prompt = bounce_note(bot, turn, error);
    // Bounded whatever the names' lengths, as request ids are.
    let request_id = format!("bounce.{turn}.{}", digest(&format!("{bot}\n{turn}\n{to}")));
    let mut submit = json!({"bot": to, "request_id": request_id,
        "prompt": prompt, "delivery": "steer", "origin": BOUNCE_ORIGIN});
    if let Some(id) = to_id {
        submit["bot_id"] = json!(id);
    }
    client.request("submit", submit).await.map(drop)
}

/// Whether the daemon lists `to` closed: its row alone, read by name. One
/// listed under the name with another ID is not the sender, whom the
/// submit then finds gone.
async fn closed(client: &Client, to: &str, to_id: Option<i64>) -> agent_client::Result<bool> {
    let page = (client)
        .request("bots", json!({"names": [to], "limit": 1}))
        .await?;
    Ok((page["bots"].as_array().into_iter().flatten()).any(|bot| {
        bot["name"] == to
            && to_id.is_none_or(|id| bot["bot_id"].as_i64() == Some(id))
            && !bot["closed_ms"].is_null()
    }))
}

/// The words of a bounce: whose turn, and how it ended.
fn bounce_note(bot: &str, turn: i64, error: &str) -> String {
    format!("[your message to {bot} was not carried out: turn {turn} ended {error}]")
}

/// How far back in a task's history a turn's reply, or a call, is looked
/// for.
const REPLY_NODES: usize = 30;

/// What the task said to end its turn `turn`, read back from where the
/// turn left its history, its checkpoint `node`, not from wherever it has
/// moved on to. A turn that completed ended on its final message, its
/// checkpoint: that message is its reply, and an empty one is no words,
/// whatever the turn wrote before it. One that failed or was stopped may
/// end anywhere: its last words before the stop are looked for among its
/// nodes.
async fn reply_text(
    client: &Client,
    task: &str,
    turn: i64,
    node: Option<i64>,
    completed: bool,
) -> Option<String> {
    // Anthropic tasks keep calls as blocks inside a message.
    let said = |read: &Value| {
        (read["items"].as_array().into_iter())
            .flatten()
            .flat_map(|entry| crate::responses(&entry["item"]))
            .find(|item| {
                item["role"] == "assistant" && !crate::transcript::blank(&crate::text(item))
            })
            .map(|item| crate::text(&item))
    };
    // One read, where a busy fleet's every read waits its turn.
    if completed && let Some(node) = node {
        let read = client
            .request("history_items", json!({"bot": task, "nodes": [node]}))
            .await
            .ok()?;
        return Some(said(&read).unwrap_or_default());
    }
    let page = client
        .request(
            "history_nodes",
            json!({"bot": task, "limit": REPLY_NODES, "oldest_first": false, "from": node}),
        )
        .await
        .ok()?;
    let nodes: Vec<i64> = (page["nodes"].as_array().into_iter())
        .flatten()
        .filter(|n| n["turn"].as_i64() == Some(turn))
        .filter_map(|n| n["node"].as_i64())
        .collect();
    let read = client
        .request("history_items", json!({"bot": task, "nodes": nodes}))
        .await
        .ok()?;
    Some(said(&read).unwrap_or_default())
}

/// Who asked for a task's turn, as its prompt records it: the bot whose
/// turn sent it, and the client or person a client named.
async fn asker(client: &Client, task: &str, turn: i64) -> Option<(Option<String>, Option<String>)> {
    let read = client
        .request("prompts", json!({"bot": task, "turn": turn, "bytes": 1}))
        .await
        .ok()?;
    let prompt = &read["prompts"][0];
    let from = prompt["from"]["bot"].as_str().map(str::to_owned);
    let origin = (prompt["origin"].as_str())
        .or(prompt["person"].as_str())
        .map(str::to_owned);
    Some((from, origin))
}

/// A call's tool and arguments, as `bot`'s history keeps them: at `node`,
/// or among its latest nodes.
async fn find_call(
    client: &Client,
    bot: &str,
    call: &str,
    node: Option<i64>,
) -> Option<(Option<String>, String)> {
    let nodes: Vec<i64> = match node {
        Some(node) => vec![node],
        None => {
            let page = client
                .request("history_nodes", json!({"bot": bot, "limit": REPLY_NODES}))
                .await
                .ok()?;
            (page["nodes"].as_array().into_iter().flatten())
                .filter_map(|n| n["node"].as_i64())
                .collect()
        }
    };
    let read = client
        .request("history_items", json!({"bot": bot, "nodes": nodes}))
        .await
        .ok()?;
    // Anthropic tasks keep calls as blocks inside a message.
    let item = (read["items"].as_array().into_iter().flatten())
        .flat_map(|entry| crate::responses(&entry["item"]))
        .find(|item| item["type"] == "function_call" && item["call_id"] == call)?;
    let arguments = item["arguments"].as_str()?.to_owned();
    Some((item["name"].as_str().map(str::to_owned), arguments))
}

/// A call waiting for approval, as the approvals listing has it: its tool
/// and its arguments, every page read until it is found. A preview the
/// listing cut is read whole from the call's planning item, where it has
/// one; a script's step has none, and is shown as listed.
async fn waiting_call(
    client: &Client,
    bot: &str,
    turn: i64,
    call: &str,
) -> Option<(Option<String>, String)> {
    let mut after = Value::Null;
    let listed = loop {
        let mut asked = json!({"bot": bot, "limit": 256});
        if !after.is_null() {
            asked["after"] = after;
        }
        let page = client.request("approvals", asked).await.ok()?;
        let found = (page["approvals"].as_array().into_iter().flatten())
            .find(|listed| listed["call_id"] == call && listed["turn"] == turn);
        if let Some(found) = found {
            break found.clone();
        }
        after = page["next_after"].clone();
        if after.is_null() {
            return None;
        }
    };
    let name = listed["name"].as_str().map(str::to_owned);
    let cut = listed["arguments_cut"]
        .as_array()
        .is_some_and(|cut| !cut.is_empty())
        || listed["arguments_omitted"].as_u64().unwrap_or(0) > 0;
    let whole = match listed["node"].as_i64().filter(|node| cut && *node > 0) {
        Some(node) => client
            .request("history_items", json!({"bot": bot, "nodes": [node]}))
            .await
            .ok()
            .and_then(|read| {
                agent_client::approver::call_arguments(&read["items"][0]["item"], call)
            }),
        None => None,
    };
    let arguments = match whole.as_ref().unwrap_or(&listed["arguments"]) {
        Value::Null => String::new(),
        arguments => arguments.to_string(),
    };
    Some((name, arguments))
}

/// A task that ends with what holds it.
struct Aborting<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for Aborting<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The words one history node holds.
async fn node_text(client: &Client, bot: &str, node: i64) -> String {
    client
        .request("history_items", json!({"bot": bot, "nodes": [node]}))
        .await
        .ok()
        .map(|read| crate::text(&read["items"][0]["item"]))
        .unwrap_or_default()
}

/// The words of `bot`'s message at its history node, or of its turn's
/// record while it still waits in line.
async fn words(client: &Client, bot: &str, turn: i64, node: Option<i64>) -> String {
    match node {
        Some(node) => node_text(client, bot, node).await,
        None => client
            .request(
                "prompts",
                json!({"bot": bot, "turn": turn, "bytes": sources::TEXT_BYTES}),
            )
            .await
            .ok()
            .and_then(|read| Some(read["prompts"][0]["text"].as_str()?.to_owned()))
            .unwrap_or_default(),
    }
}

/// What a pending event of the agent source needs read: the words written,
/// the reply a turn ended with and who asked for it, or the call waiting.
async fn read(client: &Client, pending: &activity::Pending) -> activity::Read {
    use activity::{Kind, Read};
    let (task, turn) = (pending.task.as_str(), pending.turn);
    match &pending.kind {
        Kind::Words { from, node, brief } => {
            let text = words(client, task, turn, *node).await;
            // Words with no sender that repeat the subscriber's own brief
            // are a client's sending of it, not the person's.
            let someone = match (from == activity::PERSON, brief) {
                (true, Some(brief)) if !text.trim().is_empty() => {
                    text.trim() == node_text(client, task, *brief).await.trim()
                }
                _ => false,
            };
            Read::Words { text, someone }
        }
        // The answer is read where it went, in the agent that asked.
        Kind::Answered { asker, node, .. } => Read::Words {
            text: words(client, asker, turn, *node).await,
            someone: false,
        },
        Kind::Reply {
            node,
            completed,
            asked_by,
            by_call,
            ..
        } => {
            let text = match by_call {
                true => String::new(),
                false => {
                    (reply_text(client, task, turn, *node, *completed).await).unwrap_or_default()
                }
            };
            let asker = match asked_by {
                Some(_) => None,
                None => asker(client, task, turn).await,
            };
            Read::Reply { text, asker }
        }
        Kind::Call {
            call, name, node, ..
        } => {
            // One the reviewer handed over names no node: it is read from
            // the calls waiting, which hold a script's steps too.
            let found = match node {
                Some(_) => find_call(client, task, call, *node).await,
                None => match waiting_call(client, task, turn, call).await {
                    Some(found) => Some(found),
                    None => find_call(client, task, call, None).await,
                },
            };
            let name = (found.as_ref().and_then(|(name, _)| name.clone())).or_else(|| name.clone());
            let arguments = found.as_ref().map(|(_, arguments)| arguments.as_str());
            let text = activity::call_text(name.as_deref(), arguments);
            Read::Call { name, text }
        }
        Kind::Steps { call } => Read::Steps(steps_told(client, task, turn, call).await),
        Kind::Cut { call, .. } => {
            Read::Cut((find_call(client, task, call, None).await).map(|(_, arguments)| arguments))
        }
    }
}

/// The margin notes and questions call `call`'s script ran as steps, as
/// the daemon kept them, page by page.
async fn steps_told(client: &Client, task: &str, turn: i64, call: &str) -> Vec<Value> {
    let mut steps = Vec::new();
    let mut after = Value::Null;
    loop {
        let Ok(page) = client
            .request(
                "step_calls",
                json!({"bot": task, "turn": turn, "call_id": call, "after": after,
                    "names": [crate::margin::TOOL, crate::asks::TOOL]}),
            )
            .await
        else {
            return steps;
        };
        steps.extend(page["steps"].as_array().into_iter().flatten().cloned());
        after = page["next_after"].clone();
        if after.is_null() {
            return steps;
        }
    }
}

/// What a pending event is built from when its read never came: no words,
/// no reply, who asked unknown.
fn unread(pending: &activity::Pending) -> activity::Read {
    use activity::{Kind, Read};
    match &pending.kind {
        Kind::Words { .. } | Kind::Answered { .. } => Read::Words {
            text: String::new(),
            someone: false,
        },
        Kind::Reply { .. } => Read::Reply {
            text: String::new(),
            asker: None,
        },
        Kind::Call { name, .. } => Read::Call {
            name: name.clone(),
            text: activity::call_text(name.as_deref(), None),
        },
        Kind::Steps { .. } => Read::Steps(Vec::new()),
        Kind::Cut { .. } => Read::Cut(None),
    }
}

/// How long reading words may take before the event goes without them, as
/// Codex bounds a tool call (60 s unless configured): a read the daemon
/// never answers holds no task's end (#388).
const READ_DEADLINE: Duration = Duration::from_secs(60);

/// `pending` read as `read` reads it on a connection of `readers` it has
/// room on, or by `READ_DEADLINE` without it. A read whose deadline comes
/// while it waits for room is never sent; one already sent keeps its room
/// till its end, so no connection carries more reads nobody waits for
/// than its `DEPTH` allows.
async fn read_in_time(readers: &Arc<Readers>, pending: &activity::Pending) -> activity::Read {
    read_within(readers, pending, READ_DEADLINE).await
}

/// [`read_in_time`], by `within`.
async fn read_within(
    readers: &Arc<Readers>,
    pending: &activity::Pending,
    within: Duration,
) -> activity::Read {
    let deadline = tokio::time::Instant::now() + within;
    let Ok(Some(lent)) = tokio::time::timeout_at(deadline, readers.checkout()).await else {
        return unread(pending);
    };
    // Sent, the read keeps its room till the daemon answers, past its
    // deadline, but not past its watch.
    let (owed, mut retired) = (pending.clone(), readers.retired.subscribe());
    let reading = tokio::spawn(async move {
        tokio::select! {
            answer = read(&lent.client, &owed) => Some(answer),
            _ = retired.wait_for(|retired| *retired) => None,
        }
    });
    match tokio::time::timeout_at(deadline, reading).await {
        Ok(Ok(Some(read))) => read,
        _ => unread(pending),
    }
}

const USAGE: &str = "usage: sonny lookout [--store PATH] [--socket PATH]";

/// `sonny lookout`: one lookout for the store's daemon.
pub fn run(args: &[String]) -> Result<(), String> {
    let (mut store, mut socket) = (None, None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(USAGE);
        match arg.as_str() {
            "--store" => store = Some(PathBuf::from(value()?)),
            "--socket" => socket = Some(PathBuf::from(value()?)),
            _ => return Err(USAGE.into()),
        }
    }
    let (store, socket) = crate::daemon_paths(store, socket)?;
    main(Settings { store, socket })
}

pub struct Settings {
    pub store: PathBuf,
    pub socket: PathBuf,
}

/// Watch the store's daemon for every subscriber on it, until the daemon
/// is gone for good. One lookout a store: another that starts while this
/// one runs says so and exits. What it does is logged beside the store, in
/// `STORE.lookout.jsonl`.
pub fn main(settings: Settings) -> Result<(), String> {
    let held = match lock(&settings.store)? {
        Some(held) => Some(held),
        None => replace(&settings.store, "lookout")?,
    };
    let Some(_held) = held else {
        say(json!({"event": "already_watching"}));
        return Ok(());
    };
    // Which Sonny this is, for the next one to start to tell.
    let _ = write_moved(
        &beside(&settings.store, ".lookout.sonny.partial"),
        &beside(&settings.store, ".lookout.sonny"),
        &identity(),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(serve(settings))
}

/// `store`'s path with `suffix` after it, for the files beside it.
pub(crate) fn beside(store: &Path, suffix: &str) -> PathBuf {
    let mut path = store.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// A folder the lookout makes beside the store, its owner's alone as the
/// store is; one that exists keeps the mode its maker gave it.
pub(crate) fn make_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// `text` written whole at `partial`, owner-only from its making, then
/// moved to `path`: a reader never sees half a file, and the name never
/// a looser mode. A stale partial of the name goes first; a failed write
/// leaves none.
pub(crate) fn write_moved(partial: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::remove_file(partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(partial)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(partial, path));
    if written.is_err() {
        let _ = std::fs::remove_file(partial);
    }
    written
}

/// This Sonny, told apart from another build of it: its version and when
/// its binary was written.
pub(crate) fn identity() -> String {
    let written = crate::named::me()
        .and_then(std::fs::metadata)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_nanos());
    format!("{} {written}", env!("CARGO_PKG_VERSION"))
}

/// The lock of the companion `name` (`STORE.NAME.lock`), taken from one
/// another Sonny started, as one an upgrade left running, so this Sonny's
/// own does the work: that one is stopped, and the lock awaited for a few
/// seconds. `None` when the one holding it is this Sonny's own.
pub(crate) fn replace(store: &Path, name: &str) -> Result<Option<std::fs::File>, String> {
    let lock = beside(store, &format!(".{name}.lock"));
    let theirs =
        std::fs::read_to_string(beside(store, &format!(".{name}.sonny"))).unwrap_or_default();
    // The daemon's own companion takes the place of one a window started
    // before Sonny kept it as one, of this build too.
    if theirs == identity() && std::env::var_os("AGENT_COMPANION").is_none() {
        return Ok(None);
    }
    let pid: Option<i32> = std::fs::read_to_string(&lock)
        .ok()
        .and_then(|pid| pid.trim().parse().ok());
    let Some(pid) = pid.filter(|pid| *pid > 0 && *pid != std::process::id() as i32) else {
        return Ok(None);
    };
    // SAFETY: a signal to the process the lock file names, which asks it
    // to exit.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if let Some(held) = hold(&lock)? {
            return Ok(Some(held));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(None)
}

/// The store's lookout lock, held while this process lives: `None` when
/// another lookout holds it.
fn lock(store: &std::path::Path) -> Result<Option<std::fs::File>, String> {
    hold(&beside(store, ".lookout.lock"))
}

/// The lock file at `path`, held while this process lives, with its pid
/// written in: `None` when another process holds it.
pub(crate) fn hold(path: &Path) -> Result<Option<std::fs::File>, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on a descriptor `file` owns and keeps open; the lock is
    // released when the process exits. Tried twice, since `running` holds
    // it for an instant.
    let take = || unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    let taken = take() || {
        std::thread::sleep(Duration::from_millis(50));
        take()
    };
    if taken {
        // Its process, which `/status` asks after.
        use std::io::Write;
        let _ = file.set_len(0);
        let _ = write!(&file, "{}", std::process::id());
        return Ok(Some(file));
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        true => Ok(None),
        false => Err(format!("{}: {error}", path.display())),
    }
}

async fn serve(settings: Settings) -> Result<(), String> {
    let mut log = settings.store.as_os_str().to_owned();
    log.push(".lookout.jsonl");
    let (sent, mut from_sources) = tokio::sync::mpsc::channel(256);
    let (resume, replay) = marks(&settings.store);
    let mut service = Service {
        runner: sources::Runner::new(beside(&settings.store, ".sources"), sent),
        store: settings.store.clone(),
        waiting: waiting(),
        records: HashMap::new(),
        made: Made::default(),
        subscribers: HashMap::new(),
        files: subs::Read::default(),
        read_at: HashMap::new(),
        follows: None,
        next_until: None,
        unwatched_why: None,
        socket: settings.socket.clone(),
        lookouts: HashMap::new(),
        log: PathBuf::from(log),
        seated: 0,
        live: false,
        replay_over: false,
        cursor: None,
        saved: None,
        saved_steady: None,
        changed: false,
        restored: HashMap::new(),
        restored_bounces: None,
        senders: BoundedMap::new(),
        askers: BoundedMap::new(),
        resume,
        read: None,
        replay,
        kept: told_marks(&settings.store),
        in_flight: HashMap::new(),
        bouncing: HashMap::new(),
        watchers: HashMap::new(),
        source_watchers: HashMap::new(),
        rewriting: HashSet::new(),
        early: Vec::new(),
        agents_kept: Some(activity::Kept::read(&beside(&settings.store, ".sources"))),
    };
    let from = service.take_up();
    say(json!({"event": "watching", "pid": std::process::id(), "checkpoint": from}));
    // Asked to give way, as by another build's lookout: what it still
    // runs stops first, since that one runs it again.
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::spawn(async move {
            term.recv().await;
            sources::stop();
            held::flush(Some(Duration::from_secs(2)));
            std::process::exit(0);
        });
    }
    service.runner.reload();
    // Watched before the files are first read: a write after the watch is
    // told, one before it is read.
    service.watch_follows();
    let mut gone: Option<Instant> = None;
    loop {
        if let Ok((client, events)) = Client::connect_paced(&service.socket).await {
            gone = None;
            service.watch(client, events, &mut from_sources).await;
        }
        // A daemon restarting is back within moments; one shut down is not,
        // and the client that starts the next daemon starts its lookout.
        if gone.get_or_insert_with(Instant::now).elapsed() >= GONE_AFTER {
            if let Some(kept) = &mut service.agents_kept {
                kept.flush(true);
            }
            held::flush(Some(Duration::from_secs(5)));
            say(json!({"event": "daemon_gone"}));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The connections words are read on, beside the stream's and the
/// notes'. The daemon takes one read at a time from a session, in order,
/// as a database serves one connection's queries, so a lookout reading
/// every reply of a busy fleet on one connection would read them one by
/// one; it keeps a pool, as a database client does, and each read checks
/// a connection out for itself: a read waits here, never at the daemon
/// behind reads nobody waits for. A connection carries at most `DEPTH`
/// reads at once, as Kafka bounds a connection's requests in flight and
/// gRPC a connection's streams: the one the daemon serves and the next,
/// sent so the daemon's reader never waits for the lookout between them.
/// They last as long as the stream's connection: when it drops, the next
/// takes new ones.
struct Readers {
    clients: Vec<Arc<Client>>,
    /// How many reads each connection carries now.
    carrying: std::sync::Mutex<Vec<usize>>,
    /// `DEPTH` for each connection, held by the reads they carry.
    lendable: Arc<tokio::sync::Semaphore>,
    /// Each connection's events, kept while it lasts.
    _events: Vec<agent_client::Events>,
    /// Set once the watch that took the pool ends: reads it still
    /// carries are let go, so nothing holds the pool past its watch.
    retired: tokio::sync::watch::Sender<bool>,
}

/// Retires its watch's pool when the watch ends, however it ends.
struct Retire(Arc<Readers>);

impl Drop for Retire {
    fn drop(&mut self) {
        self.0.retire();
    }
}

/// The reads a connection carries at most. With one, the daemon's reader
/// waited from each answer till the lookout sent again, so a busy fleet's
/// notes fell behind (10,000 agents: a note's delay p95 4.9 s, against
/// 3.8 s with every read sent at once); with two, a read waits at the
/// daemon behind at most one other.
const DEPTH: usize = 2;

/// How many connections the pool keeps: one for each reader the daemon
/// keeps by default, as before; more would take the daemon's readers from
/// the windows' reads.
fn pool_size() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// A read's hold on a connection of the pool, given back when dropped.
struct Lent {
    client: Arc<Client>,
    at: usize,
    readers: Arc<Readers>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for Lent {
    fn drop(&mut self) {
        // Given back before its permit, which goes after this.
        let mut carrying = self
            .readers
            .carrying
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        carrying[self.at] -= 1;
    }
}

impl Readers {
    /// A pool on `socket`, or of `main`, the stream's connection, when no
    /// other could be had.
    async fn connect(socket: &Path, main: Arc<Client>) -> Self {
        let count = pool_size();
        let (mut pool, mut events) = (Vec::with_capacity(count), Vec::with_capacity(count));
        for _ in 0..count {
            match Client::connect(socket).await {
                Ok((client, its)) => {
                    pool.push(client);
                    events.push(its);
                }
                Err(_) => break,
            }
        }
        if pool.is_empty() {
            pool.push(main);
        }
        Self::of(pool, events)
    }

    fn of(pool: Vec<Arc<Client>>, events: Vec<agent_client::Events>) -> Self {
        Self {
            lendable: Arc::new(tokio::sync::Semaphore::new(pool.len() * DEPTH)),
            carrying: std::sync::Mutex::new(vec![0; pool.len()]),
            clients: pool,
            _events: events,
            retired: tokio::sync::watch::channel(false).0,
        }
    }

    /// Let go of every read the pool carries and lend no more.
    fn retire(&self) {
        self.lendable.close();
        self.retired.send_replace(true);
    }

    /// Whether every connection carries `DEPTH` reads.
    fn full(&self) -> bool {
        self.lendable.available_permits() == 0
    }

    /// The connection carrying fewest reads, once one carries fewer than
    /// `DEPTH`: first come, first lent. None once the pool is retired.
    async fn checkout(self: &Arc<Self>) -> Option<Lent> {
        let permit = self.lendable.clone().acquire_owned().await.ok()?;
        let at = {
            let mut carrying = self.carrying.lock().unwrap_or_else(|e| e.into_inner());
            let at = (0..carrying.len())
                .min_by_key(|&at| carrying[at])
                .expect("a pool holds a connection");
            carrying[at] += 1;
            at
        };
        Some(Lent {
            client: self.clients[at].clone(),
            at,
            readers: self.clone(),
            _permit: permit,
        })
    }
}

/// A read a lookout waits on: its subscriber, its lookout's number, when
/// it began and what it reads.
type Owed = (String, u64, Instant, activity::Pending);

/// The code a request fails with when its connection dropped.
const DROPPED: &str = "daemon_disconnected";

/// A bounce's note under way.
struct Telling {
    note: tokio::task::AbortHandle,
    /// The cursors of the turn's start and end: the replay that tells it
    /// again starts before the one and reads the other as news.
    began: Option<i64>,
    ended: Option<i64>,
}

/// Every subscriber's lookout on one daemon.
struct Service {
    store: PathBuf,
    /// How many events from sources wait for one subscriber
    /// (`sonny.lookout_waiting`), as the settings said at the last read.
    waiting: usize,
    /// The sources the person set up, running.
    runner: sources::Runner,
    /// Every bot as the daemon lists it, kept up from the stream: who made
    /// whom, for subscriptions to tasks of a bot other than the lead.
    records: HashMap<String, Value>,
    /// Who made whom among `records`.
    made: Made,
    /// Subscriptions by subscriber, as their files held them at the last
    /// read.
    subscribers: HashMap<String, Vec<subs::Sub>>,
    /// The subscribers' files as last read, so a look reads only those
    /// that changed.
    files: subs::Read,
    /// Which revision of each subscriber's file the lookout took and when,
    /// kept beside the store ([`subs::taken`]) for its `follows`
    /// listing to show.
    read_at: HashMap<String, subs::Took>,
    /// The follows folder, watched with the kernel; none where it cannot be,
    /// and the files are read on the timer instead.
    follows: Option<watch::Folder>,
    /// The soonest `until` among the subscriptions read, in seconds since
    /// the epoch: the files are read again once it comes.
    next_until: Option<i64>,
    /// Why the folder could not be watched at the last try, said once.
    unwatched_why: Option<String>,
    socket: PathBuf,
    /// By subscriber name.
    lookouts: HashMap<String, Lookout>,
    log: PathBuf,
    /// Lookouts made so far: each one's own number, so words read after
    /// its subscriber was deleted reach no later subscriber of the name.
    seated: u64,
    /// The stream's replay is over: what happens now is news.
    live: bool,
    /// The stream reached the present (`follow_live`): every event it held
    /// for a lookout has come.
    replay_over: bool,
    /// The newest event seen live, and the newest saved beside the store:
    /// a lookout started again tells what came after it.
    cursor: Option<i64>,
    /// What was saved there last, its subscribers' own marks too.
    saved: Option<String>,
    /// Steady-state `(cursor, replay)` saved when no subscriber had a mark past
    /// `cursor`, so idle ticks skip formatting `text`.
    saved_steady: Option<(i64, i64)>,
    /// What the checkpoint holds changed since it was last saved: an event
    /// was handled, a read ended, or the stream started again.
    changed: bool,
    /// What the last lookout's checkpoint held for each subscriber, until
    /// its lookout is seated at the first listing.
    restored: HashMap<String, Seat>,
    /// Just before the oldest turn whose bounce the last lookout had under
    /// way, read again from there until the stream reaches the present.
    restored_bounces: Option<i64>,
    /// Each subscriber's own mark, as the last lookout kept it, until its
    /// lookout is seated (`mark_told`).
    kept: HashMap<String, i64>,
    /// The agents whose messages started or joined each turn, by bot and
    /// turn, for whom a turn that fails is a note (`bounced`).
    senders: BoundedMap<(String, i64), Vec<Sender>, TRACKED>,
    /// Who asked for each turn whose senders wait on its end.
    askers: BoundedMap<(String, i64), Asked, TRACKED>,
    /// Bounces under way, by agent, turn and who is told: held so a restart
    /// or a reconnect before the daemon takes the note replays the turn and
    /// tells it again, not never.
    bouncing: HashMap<Bounce, Telling>,
    /// Where the last lookout left off: events after it are news.
    resume: Option<i64>,
    /// The newest event this lookout handled, replayed or live: what came
    /// up to it is in memory, so a reconnect goes on after it, as a
    /// consumer goes on from its last offset, rather than reading again
    /// what a lag cut short and being cut short there again.
    read: Option<i64>,
    /// Where the last lookout's stream starts again: before the oldest turn
    /// still under way then, so what each said before it ends is known.
    replay: Option<i64>,
    /// Turns of bots a lookout hears that began and have not ended, by bot
    /// and turn: the event each began at. The stream starts again before
    /// the oldest, as a consumer commits its offset only up to its oldest
    /// record still in work: who asked, what the subscriber waits on and a
    /// task's resolving are replayed rather than lost.
    in_flight: HashMap<(String, i64), i64>,
    /// Which lookouts hear each bot's events, by bot: its own, and those
    /// that watch it.
    watchers: HashMap<String, Vec<String>>,
    /// Which lookouts subscribe to each source, by source name (all-topic
    /// subscriptions and per-topic subscriptions).
    source_watchers: HashMap<String, SourceWatchers>,
    /// The `follows` and `commons` calls under way, by bot, turn and
    /// ID, whose end means the files the lookout reads changed.
    rewriting: HashSet<(String, i64, String)>,
    /// What sources said while the stream replayed, in order: read off the
    /// channel so no source waits, and handed to the lookouts once the
    /// stream is live, when they are the subscribers there are now, not
    /// ones the replay shows deleted and made again. At most `waiting`.
    early: Vec<sources::Said>,
    /// What the lookouts heard of agents lately, kept by the agent source
    /// to test a follow on; none keeps nothing.
    agents_kept: Option<activity::Kept>,
}

/// Which lookouts subscribe to one source: those subscribed to every topic of
/// the source, and those subscribed to a specific topic.
#[derive(Default)]
struct SourceWatchers {
    all: Vec<String>,
    by_topic: HashMap<String, Vec<String>>,
}

fn index_sources(
    source_watchers: &mut HashMap<String, SourceWatchers>,
    name: &str,
    subs: &[subs::Sub],
) {
    for sub in subs {
        for named in &sub.sources {
            let (source, topic) = sources::named(named);
            let entry = source_watchers.entry(source.to_owned()).or_default();
            let list = match topic {
                Some(topic) => entry.by_topic.entry(topic.to_owned()).or_default(),
                None => &mut entry.all,
            };
            if !list.iter().any(|watcher| watcher == name) {
                list.push(name.to_owned());
            }
        }
    }
}

fn unindex_sources(
    source_watchers: &mut HashMap<String, SourceWatchers>,
    name: &str,
    subs: &[subs::Sub],
) {
    for sub in subs {
        for named in &sub.sources {
            let (source, topic) = sources::named(named);
            let Some(entry) = source_watchers.get_mut(source) else {
                continue;
            };
            match topic {
                Some(topic) => {
                    if let Some(list) = entry.by_topic.get_mut(topic) {
                        list.retain(|watcher| watcher != name);
                        if list.is_empty() {
                            entry.by_topic.remove(topic);
                        }
                    }
                }
                None => entry.all.retain(|watcher| watcher != name),
            }
            if entry.all.is_empty() && entry.by_topic.is_empty() {
                source_watchers.remove(source);
            }
        }
    }
}

/// Who made whom among the bots the daemon lists, kept as the listing
/// changes: a lineage grows through what each bot made, as a tree's
/// child lists are walked, rather than through every bot listed again
/// for each lookout and each generation.
#[derive(Debug, Default)]
struct Made {
    /// By maker's name, listed or not: what it made, and whether each is
    /// a side chat, which is no one's task.
    by: HashMap<String, Vec<(String, bool)>>,
    /// The leads listed.
    leads: HashSet<String>,
    /// Who made a task deleted while what it made is still listed: a
    /// lineage keeps what that task made ([`Lookout::lineage_change`]),
    /// so what is kept of those to test on names its maker too.
    gone: HashMap<String, String>,
}

impl Made {
    fn of(records: &HashMap<String, Value>) -> Self {
        let mut made = Made::default();
        for (name, record) in records {
            made.add(name, record);
        }
        made
    }

    /// As listed again, with the tasks deleted before that are still
    /// above something listed, however far up.
    fn again(records: &HashMap<String, Value>, gone: HashMap<String, String>) -> Self {
        let mut made = Made::of(records);
        let mut next: Vec<&String> = (gone.keys())
            .filter(|name| !records.contains_key(*name) && made.by.contains_key(*name))
            .collect();
        while let Some(name) = next.pop() {
            if made.gone.contains_key(name) || records.contains_key(name) {
                continue;
            }
            if let Some(by) = gone.get(name) {
                made.gone.insert(name.clone(), by.clone());
                next.push(by);
            }
        }
        made
    }

    fn add(&mut self, name: &str, record: &Value) {
        self.gone.remove(name);
        if let Some(by) = record["created_by"].as_str() {
            let side = !record["expire_ms"].is_null();
            self.by
                .entry(by.to_owned())
                .or_default()
                .push((name.to_owned(), side));
        }
        if crate::project::lead_project(name).is_some() {
            self.leads.insert(name.to_owned());
        }
    }

    fn remove(&mut self, name: &str, record: &Value) {
        let by = record["created_by"].as_str();
        if let Some(by) = by
            && let Some(made) = self.by.get_mut(by)
        {
            made.retain(|(made, _)| made != name);
            if made.is_empty() {
                self.by.remove(by);
            }
        }
        if let Some(by) = by
            && record["expire_ms"].is_null()
            && self.below(name)
        {
            self.gone.insert(name.to_owned(), by.to_owned());
        }
        // A deleted task nothing is below any more is let go, and so on up.
        let mut at = by.map(str::to_owned);
        while let Some(task) = at.take()
            && !self.below(&task)
        {
            at = self.gone.remove(&task);
        }
        self.leads.remove(name);
    }

    /// Whether anything is below `name`: a bot it made that is listed, or
    /// a deleted one kept as above something listed.
    fn below(&self, name: &str) -> bool {
        self.by.contains_key(name) || self.gone.values().any(|by| by == name)
    }

    /// Every bot that one of `made` made, and what those made; side chats
    /// are no one's tasks.
    fn grow(&self, made: &mut HashSet<String>) {
        let mut next: Vec<String> = made.iter().cloned().collect();
        while let Some(by) = next.pop() {
            for (name, _) in (self.by.get(&by).into_iter().flatten()).filter(|(_, side)| !side) {
                if made.insert(name.clone()) {
                    next.push(name.clone());
                }
            }
        }
    }
}

/// The agents whose tasks `bot` is among, nearest first: who made it, who
/// made that, and on up, as a lineage grows ([`Made::grow`]): a side chat
/// is no one's task, but what it made is its own. A task deleted while
/// what it made runs on is among them still, as a lineage keeps it
/// ([`Made::gone`]).
fn tasks_above<'a>(
    records: &'a HashMap<String, Value>,
    made: &'a Made,
    bot: &'a str,
) -> Vec<String> {
    let mut above: Vec<String> = Vec::new();
    let mut at = bot;
    loop {
        let by = match records.get(at) {
            Some(record) if record["expire_ms"].is_null() => record["created_by"].as_str(),
            Some(_) => None,
            None => made.gone.get(at).map(String::as_str),
        };
        let Some(by) = by else {
            break;
        };
        if by == bot || above.iter().any(|seen| seen == by) {
            break;
        }
        above.push(by.to_owned());
        at = by;
    }
    above
}

/// The agents above `bot`, nearest first: who made it, who made that, and
/// on up, as the daemon lists them, side chats too: as an answer rises
/// ([`activity::rises`]).
fn listed_makers(records: &HashMap<String, Value>, bot: &str) -> Vec<String> {
    let mut above: Vec<String> = Vec::new();
    let mut at = bot.to_owned();
    while let Some(by) = (records.get(&at)).and_then(|record| record["created_by"].as_str()) {
        if by == bot || above.iter().any(|seen| seen == by) {
            break;
        }
        above.push(by.to_owned());
        at = by.to_owned();
    }
    above
}

/// Where a lookout's answers from the daemon go: its subscriber, its own
/// number, and whether the daemon took its note, or the code it refused
/// it with.
type Woken = tokio::sync::mpsc::Sender<(String, u64, Result<(), String>)>;

/// Whether the bot listed under a name is another than the one seated.
fn replaced(seated: &Value, listed: &Value) -> bool {
    let id = |record: &Value| record["bot_id"].as_i64();
    id(seated).is_some() && id(listed).is_some() && id(seated) != id(listed)
}

/// Where the stream starts again: after `from`, where the news told ends
/// at a restart and what this lookout read at a reconnect, or before
/// `floor`, what must be read again (at a restart the oldest turn still
/// under way, at a reconnect a bounce under way); with none, the start.
fn follow_after(from: Option<i64>, floor: Option<i64>) -> i64 {
    ([from, floor].into_iter().flatten().min()).unwrap_or(0)
}

impl Service {
    async fn watch(
        &mut self,
        client: Arc<Client>,
        mut events: agent_client::Events,
        from_sources: &mut tokio::sync::mpsc::Receiver<sources::Said>,
    ) {
        let readers = Arc::new(Readers::connect(&self.socket, client.clone()).await);
        let _retire = Retire(readers.clone());
        // Notes go on a connection of their own, as a producer's beside a
        // consumer's: the stream's is paced and its answers come behind
        // the events it holds, so a note's answer never waits on them.
        // The stream's, only when no other could be had.
        let (notes, _notes_events) = match Client::connect(&self.socket).await {
            Ok((notes, its)) => (notes, Some(its)),
            Err(_) => (client.clone(), None),
        };
        // Subscriptions written after this are left as they are: a bot
        // made since, which the listing may miss, may have written them.
        let listed_at = std::time::SystemTime::now();
        let (bots, complete) = listed(&client).await;
        // A listing cut short leaves out bots the checkpoint and the
        // subscriptions still hold, with reads they are owed: nothing
        // changes on it, and the next connection lists them again.
        if !complete {
            say(json!({"event": "listing_cut_short", "listed": bots.len()}));
            return;
        }
        self.records = (bots.iter())
            .filter_map(|b| Some((b["name"].as_str()?.to_owned(), b.clone())))
            .collect();
        let gone = std::mem::take(&mut self.made.gone);
        self.made = Made::again(&self.records, gone);
        let revisions = subs::revisions(&self.store);
        self.subscribers = subs::all(&self.store).into_iter().collect();
        // Bots deleted while it was away: their subscriptions end now, as
        // ones it hears deleted do.
        if self.unheld(listed_at) {
            self.subscribers = subs::all(&self.store).into_iter().collect();
        }
        // And bots closed while it was away, or before it first watched.
        if self.closed_unheard() {
            self.subscribers = subs::all(&self.store).into_iter().collect();
        }
        self.read_at.clear();
        subs::take(&mut self.read_at, &revisions, epoch_ms());
        subs::took(&self.store, &self.read_at);
        self.next_until = (self.subscribers.values().flatten())
            .filter_map(subs::Sub::ends_at)
            .min();
        for bot in &bots {
            self.seat(bot);
        }
        // What the checkpoint held for a subscriber not listed now is no
        // one's: a bot seated later starts afresh.
        self.restored.clear();
        self.changed = true;
        self.resubscribe(true);
        for lookout in self.lookouts.values_mut() {
            // The replay's turns were news then; the live ones are now.
            lookout.live = false;
            lookout.replay_over = false;
            lookout.lineage.insert(lookout.lead.clone());
        }
        let mut live = false;
        self.live = false;
        self.replay_over = false;
        // News from before the oldest not told yet, as a restart would:
        // what was told, or seen live by this lookout, came before it.
        self.resume = self.floor().or(self.resume);
        self.mark_told();
        // A restart starts before the oldest turn still under way, whose
        // events are history it no longer holds. A reconnect holds them,
        // and what each lookout heard up to what it read, news or not: the
        // stream goes on after it, as a consumer goes on from its last
        // offset, and only reads it cut short start again. A bounce under
        // way is told again from its start.
        if let Some(read) = self.read {
            let resume = self.resume;
            for lookout in self.lookouts.values_mut() {
                lookout.read_to =
                    Some(read).filter(|read| resume.is_none_or(|resume| *read > resume));
            }
        }
        self.ended_unseen(&bots);
        // The listing is in `records` now: let it go rather than hold a
        // second copy of every bot for as long as the lookout watches.
        drop(bots);
        let after = match self.read {
            None => follow_after(self.resume, self.replay),
            Some(read) => follow_after(Some(read), self.all_bounces_floor()),
        };
        for lookout in self.lookouts.values_mut() {
            // Reads a dropped connection left under way answer the old
            // channel, never this one: they start again once it is live.
            let mut cut_short: Vec<activity::Pending> = (lookout.reading.drain(..))
                .map(|(_, pending)| pending)
                .collect();
            cut_short.sort_by_key(|pending| pending.order);
            cut_short.append(&mut lookout.cut_short);
            lookout.cut_short = cut_short;
        }
        // Notes under way answer the old connection: the replay tells them
        // again.
        for (_, telling) in self.bouncing.drain() {
            telling.note.abort();
        }
        let (bounce_told, mut bounce_taken) = tokio::sync::mpsc::channel::<Bounce>(64);
        let (done, mut results) = tokio::sync::mpsc::channel::<(
            String,
            u64,
            Instant,
            activity::Pending,
            activity::Read,
        )>(64);
        // What the daemon answered a note or a status check: beside the
        // stream, so no call to it ever holds the events up.
        let (woken, mut woke) = tokio::sync::mpsc::channel(64);
        for lookout in self.lookouts.values_mut() {
            // Notes a dropped connection left under way answer the old
            // channel: what they carried is news again.
            lookout.reconnected();
        }
        // A read the source says pendings share, under way for one
        // lookout: told to the others that wait on it too.
        let mut shared: HashMap<activity::Shared, Vec<Owed>> = HashMap::new();
        // The notes' connection dropped under a bounce: the watch ends, and
        // the replay of the next tells it again.
        let (notes_lost, mut lost_notes) = tokio::sync::mpsc::channel::<()>(1);
        // Its answer is awaited beside the events too: the replay may come
        // ahead of it.
        let follow = json!({"bot": "*", "after": after, "kinds": KINDS});
        let mut following = Aborting(tokio::spawn({
            let client = client.clone();
            async move { client.request("follow", follow).await }
        }));
        let mut followed = false;
        // What waits is looked at often; subscription files less often.
        let mut tick = tokio::time::interval(TICK);
        // What waits out a group interval goes soon after it ends, not a tick
        // later.
        let mut nudge = tokio::time::interval(NUDGE);
        nudge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reread: Option<Instant> = None;
        loop {
            // Every connection full: the loop gives way, so reads answered
            // meanwhile make room for the next before more events come, as
            // a replay of thousands would otherwise keep them waiting.
            if readers.full() {
                tokio::task::yield_now().await;
            }
            // Readable once the kernel queued a change in the follows folder.
            let follows = self.follows.as_ref().map(watch::Folder::ready);
            // The lookouts whose news may have changed: those an event
            // reached, or all of them.
            let mut touched: Option<Vec<String>> = None;
            let mut overdue: Vec<(String, Vec<subs::Sub>)> = Vec::new();
            tokio::select! {
                answer = &mut following.0, if !followed => {
                    followed = true;
                    if let Ok(Err(error)) = answer {
                        say(json!({"event": "follow_refused", "error": error.code, "after": after}));
                        return;
                    }
                    touched = Some(Vec::new());
                }
                // The connection waits for the loop when the events come
                // faster than it takes them; the loop never waits on a read.
                event = events.recv() => {
                    let Some(event) = event else {
                        say(json!({"event": "disconnected", "cursor": self.cursor}));
                        return;
                    };
                    self.changed = true;
                    // Let go of by the daemon, or by this client, for falling
                    // behind: it connects again from its cursor.
                    if event["event"] == "follow_lagged" {
                        say(json!({"event": "lagged", "reason": event["reason"]}));
                    }
                    // A follow written before the daemon sent this event
                    // was queued by the kernel in the write itself: taken
                    // now, it is live before the event is handled.
                    self.noticed();
                    // A `follows` or `commons` call the tool
                    // host answered counts from the next event on: its end
                    // is in the stream before any event that follows it.
                    if self.rewrote(&event) {
                        self.runner.reload();
                        self.runner.wanted_by(&self.subscribers);
                        // Read above when the folder is watched.
                        if self.follows.is_none() {
                            self.reread();
                        }
                        self.runner.poke();
                    }
                    let cursor = event["cursor"].as_i64();
                    let news =
                        live || cursor.is_some_and(|at| self.resume.is_some_and(|seen| at > seen));
                    // What happened since the lookout last watched live, as
                    // a task that ended while it was down, is news now.
                    if !live && cursor.is_some_and(|at| self.resume.is_some_and(|seen| at > seen)) {
                        live = true;
                        self.go_live();
                    }
                    if live && cursor > self.cursor {
                        self.cursor = cursor;
                    }
                    if cursor > self.read {
                        self.read = cursor;
                    }
                    if let (Some("created" | "forked"), Some(name)) =
                        (event["event"].as_str(), event["bot"].as_str())
                    {
                        let mut record = event["data"].clone();
                        record["name"] = json!(name);
                        if let Some(had) = self.records.insert(name.to_owned(), record.clone()) {
                            self.made.remove(name, &had);
                        }
                        self.made.add(name, &record);
                        self.seat(&record);
                    }
                    if event["event"] == "deleted"
                        && let Some(name) = event["bot"].as_str()
                    {
                        self.in_flight.retain(|(bot, _), _| bot != name);
                        let had = self.records.remove(name);
                        if let Some(had) = &had {
                            self.made.remove(name, had);
                        }
                        if let Some(lookout) = self.lookouts.remove(name) {
                            self.unindex(name, &lookout.watched);
                            unindex_sources(&mut self.source_watchers, name, &lookout.subs);
                            lookout.unheld();
                        }
                        // Only as news: what the replay shows from before the
                        // lookout last watched it saw then.
                        if news {
                            let id = had.as_ref().and_then(|had| had["bot_id"].as_i64());
                            // In force at once: a bot made again under the
                            // name is never heard by what ended.
                            if self.ended_with(name, id) {
                                self.reread();
                            }
                        }
                    }
                    // Closed, it still is: what it held ends but what
                    // outlives a close, only as news, as for a delete. A
                    // close the replay tells ends it only if the listing
                    // shows it closed still: one a turn opened again since
                    // keeps what it holds now.
                    if news
                        && event["event"] == "closed"
                        && let Some(name) = event["bot"].as_str()
                        && (live || self.listed_closed(name))
                        && self.closed(name)
                    {
                        self.reread();
                    }
                    // The senders of a turn that failed, or of a message
                    // that ended in line, kept to bounce it back once the
                    // lookouts hear its end.
                    let began = self.began(&event);
                    let bounces = self.sent(&event, live);
                    // Each event goes to the lookouts that hear its bot,
                    // as an informer hands a change to the handlers that
                    // asked for its object; a bot made or deleted, to all.
                    let hearing = self.hearing(&event);
                    self.track(&event, !hearing.is_empty(), cursor);
                    // The replay is over: no subscriber's mark is ahead.
                    if event["event"] == "follow_live" {
                        self.replay_over = true;
                        self.restored_bounces = None;
                        for lookout in self.lookouts.values_mut() {
                            lookout.caught_up();
                        }
                    }
                    self.hand(&event, &hearing, cursor, live);
                    if let (Some("created" | "forked" | "deleted"), Some(bot)) =
                        (event["event"].as_str(), event["bot"].as_str())
                    {
                        self.index_bot(bot);
                    }
                    // A message another agent sent that a failed turn
                    // never carried out goes back to it, as a bounce: to
                    // each sender whose lookout did not just hear it end.
                    for (to, to_id, bot, turn, error) in self.unheard(bounces) {
                        let (client, told, lost) = (notes.clone(), bounce_told.clone(), notes_lost.clone());
                        let key = (bot.clone(), turn, to.clone());
                        let note = tokio::spawn(async move {
                            let sent = tell_bounced(&client, (&to, to_id), (&bot, turn), &error).await;
                            // Taken, or refused for good: a dropped
                            // connection's replay tells it again.
                            if sent.is_err_and(|error| error.code == DROPPED) {
                                let _ = lost.try_send(());
                                return;
                            }
                            let _ = told.send((bot, turn, to)).await;
                        });
                        self.bouncing.insert(key, Telling { note: note.abort_handle(), began, ended: cursor });
                    }
                    // The replay tells who belongs to each subscriber and
                    // each task's current brief; what it holds was news then.
                    if !live {
                        for name in &hearing {
                            let Some(lookout) = self.lookouts.get_mut(name) else { continue };
                            // Nothing in it is read again. A first lookout
                            // reads a turn still queued once it starts;
                            // after another, what was queued up to where it
                            // left off was told then, and is not again.
                            lookout.due.clear();
                            if self.resume.is_none() {
                                Arc::make_mut(&mut lookout.activity).queued.clear();
                            }
                        }
                        if event["event"] == "follow_live" {
                            live = true;
                            self.go_live();
                        }
                        continue;
                    }
                    touched = Some(hearing);
                }
                Some(key) = bounce_taken.recv() => {
                    self.bouncing.remove(&key);
                    touched = Some(Vec::new());
                }
                // What sources say is read whether or not the stream is
                // live yet, so no source waits on a replay to say more or
                // to be reaped: kept in order till it is, as many as a
                // lookout keeps waiting (`sonny.lookout_waiting`, 0 for no
                // limit), past which sources wait on the channel again.
                Some(said) = from_sources.recv(), if self.reads_sources() => {
                    touched = Some(match self.live {
                        true => self.said(said),
                        false => {
                            self.early.push(said);
                            Vec::new()
                        }
                    });
                }
                Some((lead, id, started, pending, read)) = results.recv() => {
                    self.changed = true;
                    // Those that share the read, first.
                    let also = pending.shared().and_then(|key| shared.remove(&key));
                    let mut told = vec![lead.clone()];
                    for (lead, id, started, pending) in also.into_iter().flatten() {
                        if let Some(lookout) = self.lookouts.get_mut(&lead)
                            && lookout.id == id
                        {
                            lookout.read(started, &pending, read.clone());
                        }
                        told.push(lead);
                    }
                    // From a lookout since deleted.
                    if let Some(lookout) = self.lookouts.get_mut(&lead)
                        && lookout.id == id
                    {
                        lookout.read(started, &pending, read);
                    }
                    touched = Some(told);
                }
                Some(()) = lost_notes.recv() => {
                    say(json!({"event": "disconnected", "cursor": self.cursor, "notes": true}));
                    return;
                }
                Some((lead, id, answer)) = woke.recv() => {
                    // The notes' connection dropped: not a refusal. The
                    // note waits again, and the lookout connects again at
                    // once, as a client retries what failed for a reason
                    // that passes.
                    let dropped = matches!(&answer, Err(code) if code == DROPPED);
                    let mut ended = Vec::new();
                    if let Some(lookout) = self.lookouts.get_mut(&lead)
                        && lookout.id == id
                    {
                        lookout.answered(answer);
                        ended = std::mem::take(&mut lookout.ended);
                    }
                    if !ended.is_empty() {
                        for sub in &ended {
                            self.end_sub(String::as_str(&lead), sub, "its runs were told");
                        }
                        self.reread();
                    }
                    if dropped {
                        say(json!({"event": "disconnected", "cursor": self.cursor, "notes": true}));
                        return;
                    }
                    touched = Some(vec![lead]);
                }
                Some(()) = async {
                    match &follows {
                        Some(ready) => ready.readable().await.ok().map(|mut guard| {
                            // Cleared before the queue is read: a change
                            // after the read makes it readable again.
                            guard.clear_ready();
                        }),
                        None => std::future::pending().await,
                    }
                } => {
                    touched = self.noticed();
                }
                _ = nudge.tick() => {
                    touched = Some((self.lookouts.iter())
                        .filter(|(_, lookout)| !lookout.heard.is_empty())
                        .map(|(name, _)| name.clone())
                        .collect());
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    self.save_cursor();
                    // The settings the person or a script wrote since, now
                    // and then; the follows too, where their folder is not
                    // watched.
                    if reread.is_none_or(|at| now >= at + REREAD) {
                        reread = Some(now);
                        self.runner.reload();
                        self.runner.wanted_by(&self.subscribers);
                        self.waiting = waiting();
                        for lookout in self.lookouts.values_mut() {
                            lookout.waiting = self.waiting;
                        }
                        if self.follows.is_none() {
                            self.watch_follows();
                            self.reread();
                        }
                    }
                    // A subscription whose `until` came ends, as on a read.
                    if self.next_until.is_some_and(|at| (epoch_ms() / 1000) as i64 >= at) {
                        self.reread();
                    }
                    for lookout in self.lookouts.values_mut() {
                        lookout.quiet_check(now);
                        lookout.flush();
                    }
                    if let Some(kept) = &mut self.agents_kept {
                        kept.flush(false);
                    }
                }
            }
            let names = touched.unwrap_or_else(|| self.lookouts.keys().cloned().collect());
            let mut sampled = Vec::new();
            for name in names {
                let Some(lookout) = self.lookouts.get_mut(&name) else {
                    continue;
                };
                for event in lookout.sampled.drain(..) {
                    sampled.push((lookout.lead.clone(), event));
                }
                // Reads a dropped connection cut short start again, before
                // any since, once it is live.
                if lookout.live && !lookout.cut_short.is_empty() {
                    let mut due = std::mem::take(&mut lookout.cut_short);
                    due.append(&mut lookout.due);
                    lookout.due = due;
                }
                // Words are read beside the stream, so a slow read never
                // stalls it.
                for pending in std::mem::take(&mut lookout.due) {
                    let (readers, done) = (readers.clone(), done.clone());
                    let (lead, id) = (lookout.lead.clone(), lookout.id);
                    let started = Instant::now();
                    lookout.reading.push((started, pending.clone()));
                    // A read another lookout's read already reads.
                    if let Some(key) = pending.shared() {
                        if let Some(owed) = shared.get_mut(&key) {
                            owed.push((lead, id, started, pending));
                            continue;
                        }
                        shared.insert(key, Vec::new());
                    }
                    tokio::spawn(async move {
                        let read = read_in_time(&readers, &pending).await;
                        let _ = done.send((lead, id, started, pending, read)).await;
                    });
                }
                lookout.wake(&notes, &woken);
                let over = std::mem::take(&mut lookout.over);
                if !over.is_empty() {
                    overdue.push((name, over));
                }
            }
            self.keep_agents(sampled);
            // Subscriptions whose `until` came between rereads end before
            // any note tells what they heard.
            if !overdue.is_empty() {
                for (lead, over) in std::mem::take(&mut overdue) {
                    for sub in &over {
                        self.end_sub(&lead, sub, "its until came");
                    }
                }
                self.reread();
            }
        }
    }

    /// Lets go of the turns under way that the listing shows ended, or
    /// never running, unseen: but for one carrying another agent's
    /// message, which may still wait in line, ready or held, and whose end
    /// is to bounce. Its finish, if it came while the lookout was away, is
    /// in the replay from its start.
    fn ended_unseen(&mut self, bots: &[Value]) {
        let running: HashMap<&str, i64> = (bots.iter())
            .filter_map(|bot| Some((bot["name"].as_str()?, bot["running_turn"].as_i64()?)))
            .collect();
        let listed: HashSet<&str> = bots.iter().filter_map(|bot| bot["name"].as_str()).collect();
        let senders = &self.senders;
        self.in_flight
            .retain(|key @ (bot, turn), _| match running.get(bot.as_str()) {
                Some(at) => turn >= at,
                None => listed.contains(bot.as_str()) && senders.contains_key(key),
            });
    }

    /// Where the turn or message an event ends began, while it is still
    /// tracked: a message ending in line has no turn, only its number.
    fn began(&self, event: &Value) -> Option<i64> {
        (event["bot"].as_str())
            .zip(number(event))
            .and_then(|(bot, n)| self.in_flight.get(&(bot.to_owned(), n)).copied())
    }

    /// Note where each turn or message whose end is still owed began, so
    /// a restart reads again from there: one a lookout hears, and one
    /// carrying another agent's message, so a restart still sees
    /// it end and can bounce it. A message taken into a running turn ends
    /// in line there: its own number has no end of its own to wait for.
    fn track(&mut self, event: &Value, heard: bool, cursor: Option<i64>) {
        let (Some(bot), Some(turn)) = (event["bot"].as_str(), number(event)) else {
            return;
        };
        let key = (bot.to_owned(), turn);
        match event["event"].as_str() {
            Some("steered") => {
                if let Some(message) = event["message"].as_i64() {
                    self.in_flight.remove(&(bot.to_owned(), message));
                }
                if self.senders.contains_key(&key)
                    && let Some(at) = cursor
                {
                    self.in_flight.entry(key).or_insert(at);
                }
            }
            Some("accepted" | "queued") if heard || self.senders.contains_key(&key) => {
                if let Some(at) = cursor {
                    self.in_flight.entry(key).or_insert(at);
                }
            }
            Some("turn_finished" | "message_ended") => {
                self.in_flight.remove(&key);
            }
            _ => {}
        }
    }

    /// Who to tell that a turn their message started or joined ended
    /// failed or interrupted: each agent whose message it carried, other
    /// than the bot itself and any whose lookout hears the bot already
    /// (a lead hears its task's turn end). Told only of what happens
    /// live; a turn whose start was never seen tells no one.
    fn sent(&mut self, event: &Value, live: bool) -> Vec<Sent> {
        let (Some(bot), Some(turn)) = (event["bot"].as_str(), number(event)) else {
            return Vec::new();
        };
        // A workflow's worker tells no one how its turn went: its run tells
        // its caller once, at its end, a failed worker among its counts.
        if crate::workflow::is_worker(bot) {
            return Vec::new();
        }
        let data = &event["data"];
        match event["event"].as_str() {
            // A steer's event comes on the turn it joins: its message
            // reached that turn, so what waited on the message's own end
            // goes with it, and the turn's end now tells its sender.
            Some(kind @ ("accepted" | "queued" | "steered")) => {
                if kind == "steered"
                    && let Some(message) = event["message"].as_i64()
                {
                    self.senders.remove(&(bot.to_owned(), message));
                    self.askers.remove(&(bot.to_owned(), message));
                }
                // The message that starts a turn names who asked for it.
                if kind != "steered" {
                    let text = |value: &Value| value.as_str().map(str::to_owned);
                    let note = activity::note(data);
                    let origin = text(&data["origin"]).or(text(&data["person"]));
                    let from = text(&data["from"]["bot"]);
                    let asked = Asked { from, origin, note };
                    self.askers.insert((bot.to_owned(), turn), asked);
                }
                let Some(from) = data["from"]["bot"].as_str().filter(|from| *from != bot) else {
                    return Vec::new();
                };
                let senders = self.senders.get_or_insert_default((bot.to_owned(), turn));
                if !senders.iter().any(|(known, _)| known == from) {
                    senders.push((from.to_owned(), data["from"]["bot_id"].as_i64()));
                }
                Vec::new()
            }
            Some("turn_finished" | "message_ended") => {
                let asker = self.askers.remove(&(bot.to_owned(), turn));
                let Some(senders) = self.senders.remove(&(bot.to_owned(), turn)) else {
                    return Vec::new();
                };
                let status = data["status"].as_str().unwrap_or("");
                let error = data["error"].as_str().unwrap_or(status);
                if !live
                    || !matches!(status, "failed" | "interrupted" | "withdrawn")
                    || error == "empty_completion"
                {
                    return Vec::new();
                }
                (senders.into_iter())
                    .map(|(from, id)| Sent {
                        from,
                        id,
                        bot: bot.to_owned(),
                        turn,
                        status: status.to_owned(),
                        error: error.to_owned(),
                        asker: asker.clone(),
                        taken: event["event"] == "turn_finished",
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// The senders to tell, of those `sent` named, once the lookouts have
    /// the turn's end: each but those whose lookout hears it as news, as
    /// a subscription whose filters let this end through tells it. One
    /// that hears only what went well bounces.
    fn unheard(&self, sent: Vec<Sent>) -> Vec<(String, Option<i64>, String, i64, String)> {
        let hears = |sent: &Sent| {
            (self.watchers.get(&sent.bot)).is_some_and(|names| names.contains(&sent.from))
                && (self.lookouts.get(&sent.from)).is_none_or(|lookout| lookout.hears_end(sent))
        };
        (sent.into_iter())
            .filter(|sent| !hears(sent))
            .map(|sent| (sent.from, sent.id, sent.bot, sent.turn, sent.error))
            .collect()
    }

    /// `sent` and `unheard` together, as the event loop runs them around
    /// the lookouts hearing the event.
    #[cfg(test)]
    fn bounced(
        &mut self,
        event: &Value,
        live: bool,
    ) -> Vec<(String, Option<i64>, String, i64, String)> {
        let sent = self.sent(event, live);
        self.unheard(sent)
    }

    /// The lookouts an event reaches: those that hear its bot, or every
    /// one for a bot made or deleted, which may change what each watches,
    /// and for what concerns no bot.
    fn hearing(&self, event: &Value) -> Vec<String> {
        match (event["event"].as_str(), event["bot"].as_str()) {
            (Some("created" | "forked" | "deleted"), _) | (_, None) => {
                self.lookouts.keys().cloned().collect()
            }
            (_, Some(bot)) => {
                let mut hear = self.watchers.get(bot).cloned().unwrap_or_default();
                // And those that watch an agent above it, for an event
                // the agent source carries up.
                if activity::rises(event) {
                    for above in self.makers(bot) {
                        for name in self.watchers.get(&above).into_iter().flatten() {
                            if !hear.contains(name) {
                                hear.push(name.clone());
                            }
                        }
                    }
                }
                hear
            }
        }
    }

    /// Which lookouts hear each bot and each source.
    fn index(&mut self) {
        let mut watchers: HashMap<String, Vec<String>> = HashMap::new();
        let mut source_watchers: HashMap<String, SourceWatchers> = HashMap::new();
        for (name, lookout) in &self.lookouts {
            for bot in &lookout.watched {
                watchers.entry(bot.clone()).or_default().push(name.clone());
            }
            index_sources(&mut source_watchers, name, &lookout.subs);
        }
        self.watchers = watchers;
        self.source_watchers = source_watchers;
    }

    /// One lookout added to the index, the bots and sources it watches, without
    /// going through every other lookout again.
    fn index_lookout(&mut self, name: &str) {
        let Some(lookout) = self.lookouts.get(name) else {
            return;
        };
        for bot in &lookout.watched {
            let watchers = self.watchers.entry(bot.to_owned()).or_default();
            if !watchers.iter().any(|watcher| watcher == name) {
                watchers.push(name.to_owned());
            }
        }
        index_sources(&mut self.source_watchers, name, &lookout.subs);
    }

    /// Which lookouts subscribe to `event`'s source (and topic, unless
    /// `event.lookout` carries a source-wide status change).
    fn source_hearing(&self, event: &sources::Event) -> Vec<String> {
        let Some(watchers) = self.source_watchers.get(&event.source) else {
            return Vec::new();
        };
        if !event.lookout {
            let by_topic = event
                .topic
                .as_deref()
                .and_then(|topic| watchers.by_topic.get(topic));
            return match (watchers.all.is_empty(), by_topic) {
                (true, None) => Vec::new(),
                (true, Some(names)) => names.clone(),
                (false, None) => watchers.all.clone(),
                (false, Some(names)) => {
                    let mut seen: HashSet<&str> = watchers.all.iter().map(String::as_str).collect();
                    let mut hear = watchers.all.clone();
                    for name in names {
                        if seen.insert(name.as_str()) {
                            hear.push(name.clone());
                        }
                    }
                    hear
                }
            };
        }
        let mut seen: HashSet<&str> = watchers.all.iter().map(String::as_str).collect();
        let mut hear = watchers.all.clone();
        for names in watchers.by_topic.values() {
            for name in names {
                if seen.insert(name.as_str()) {
                    hear.push(name.clone());
                }
            }
        }
        hear
    }

    /// Which lookouts hear one bot, after it was made or deleted.
    fn index_bot(&mut self, bot: &str) {
        let hear: Vec<String> = (self.lookouts.iter())
            .filter(|(_, lookout)| lookout.hears(bot))
            .map(|(name, _)| name.clone())
            .collect();
        match hear.is_empty() {
            true => self.watchers.remove(bot),
            false => self.watchers.insert(bot.to_owned(), hear),
        };
    }

    /// The subscription files as they are now: a bot that subscribed is
    /// watched, and each lookout watches what its file says.
    fn reread(&mut self) {
        // What the watch holds is read now: the lookout's own writes before
        // this read cost no second one, and a write after the take is told
        // again.
        if let Some(follows) = &self.follows
            && follows.take() == watch::Changed::Ended
        {
            self.unwatched();
        }
        // Each file's revision is looked at before it is read: a write after
        // the look leaves it newer than what is kept, so it is taken again.
        // Only the files that changed are read, as a notice that names them.
        // Each one read is kept as taken there, after it is live.
        let (mut changed, revisions) = self.files.changed(&self.store);
        // A subscriber whose file went unseen, and one with a subscription
        // whose `until` came: it ends, as an automation does.
        let now_s = (epoch_ms() / 1000) as i64;
        for (name, subs) in &self.subscribers {
            if !revisions.contains_key(name) || subs.iter().any(|sub| sub.over(now_s)) {
                changed.insert(name.clone());
            }
        }
        self.reread_files(changed);
        self.next_until = (self.subscribers.values().flatten())
            .filter_map(subs::Sub::ends_at)
            .min();
    }

    /// Watch the follows folder, made if it is not there yet; said in the
    /// log either way. Where it cannot be watched the files are read on
    /// the timer (`REREAD`).
    fn watch_follows(&mut self) {
        let folder = subs::dir(&self.store);
        let watched = make_dir(&folder).and_then(|()| watch::Folder::new(&folder));
        match watched {
            Ok(watch) => {
                say(json!({"event": "follows_watched"}));
                self.unwatched_why = None;
                self.follows = Some(watch);
            }
            Err(error) => {
                // Said once, not at each try on the timer.
                let why = error.to_string();
                if self.unwatched_why.as_ref() != Some(&why) {
                    say(json!({"event": "follows_unwatched", "why": why,
                            "rereads_every_s": REREAD.as_secs()}));
                    self.unwatched_why = Some(why);
                }
                self.follows = None;
            }
        }
    }

    /// The folder's watch ended, as when the folder was removed: watched
    /// again if it can be, else read on the timer.
    fn unwatched(&mut self) {
        say(json!({"event": "follows_watch_ended"}));
        self.follows = None;
        self.watch_follows();
    }

    /// What the watch told since the last look, read: only the files it
    /// names, or every file where it did not say which. The lookouts whose
    /// subscriptions changed, or none for all of them.
    fn noticed(&mut self) -> Option<Vec<String>> {
        let Some(follows) = &self.follows else {
            return Some(Vec::new());
        };
        match follows.take() {
            watch::Changed::None => Some(Vec::new()),
            watch::Changed::Names(names) => {
                // Subscribers' files alone: never a partial write or the lock.
                let names = (names.iter()).filter_map(|name| subs::subscriber(name));
                Some(self.reread_files(names.collect()))
            }
            watch::Changed::Any => {
                self.reread();
                None
            }
            watch::Changed::Ended => {
                self.unwatched();
                self.reread();
                None
            }
        }
    }

    /// The subscription files named read again, as [`Service::reread`]
    /// reads them all: those whose subscriptions changed.
    fn reread_files(&mut self, names: HashSet<String>) -> Vec<String> {
        let now = epoch_ms();
        let now_s = (now / 1000) as i64;
        let mut changed = Vec::new();
        let mut took = false;
        for name in names {
            let (revision, mut read) = self.files.one(&self.store, &name);
            took |= subs::take_one(&mut self.read_at, &name, revision, now);
            for sub in read.iter().filter(|sub| sub.over(now_s)) {
                self.end_sub(&name, sub, "its until came");
            }
            read.retain(|sub| !sub.over(now_s));
            let was = self.subscribers.get(&name);
            if was.map_or(read.is_empty(), |was| *was == read) {
                continue;
            }
            if was.is_some() && !read.is_empty() {
                self.write(&json!({"at_ms": now, "lead": name, "reloaded": true}));
            }
            let soonest = read.iter().filter_map(subs::Sub::ends_at).min();
            self.next_until = self.next_until.into_iter().chain(soonest).min();
            match read.is_empty() {
                true => self.subscribers.remove(&name),
                false => self.subscribers.insert(name.clone(), read),
            };
            changed.push(name);
        }
        if !changed.is_empty() {
            self.runner.wanted_by(&self.subscribers);
            for name in &changed {
                if let Some(record) = self.records.get(name).cloned() {
                    self.seat(&record);
                }
            }
            self.resubscribe_some(&changed);
        }
        // Once for every file the notice named, after they are live: the
        // write waits on the disk.
        if took {
            subs::took(&self.store, &self.read_at);
        }
        changed
    }

    /// [`Service::resubscribe`] for these lookouts alone, the index of who
    /// hears whom kept up for them only.
    fn resubscribe_some(&mut self, names: &[String]) {
        for name in names {
            let Some(lookout) = self.lookouts.get_mut(name) else {
                continue;
            };
            let Some(file) = self.subscribers.get(name) else {
                // One no longer subscribed to anything drops what waited
                // for it, so subscribing again does not bring it back.
                if let Some(lookout) = self.lookouts.remove(name) {
                    self.unindex(name, &lookout.watched);
                    unindex_sources(&mut self.source_watchers, name, &lookout.subs);
                    lookout.unheld();
                }
                continue;
            };
            let subs: Vec<subs::Sub> = (file.iter())
                .filter(|sub| sub.held_by(&lookout.record))
                .cloned()
                .collect();
            if subs == lookout.subs {
                continue;
            }
            let before = lookout.watched.clone();
            unindex_sources(&mut self.source_watchers, name, &lookout.subs);
            lookout.resubscribed(subs);
            lookout.roots(&self.records, &self.made);
            lookout.rehear();
            self.unindex(name, &before);
            self.index_lookout(name);
        }
    }

    /// One lookout taken out of the index, for the bots it watched.
    fn unindex(&mut self, name: &str, watched: &HashSet<String>) {
        for bot in watched {
            if let Some(watchers) = self.watchers.get_mut(bot) {
                watchers.retain(|watcher| watcher != name);
                if watchers.is_empty() {
                    self.watchers.remove(bot);
                }
            }
        }
    }

    /// End `subscriber`'s subscription `name`, as it says `why`, in its
    /// file and the log; the next read of the files stops it.
    fn end_sub(&self, subscriber: &str, sub: &subs::Sub, why: &str) {
        let removed = subs::end(&self.store, subscriber, sub);
        self.write(
            &json!({"at_ms": epoch_ms(), "lead": subscriber, "ended": sub.name, "why": why,
            "removed": removed.as_ref().is_ok_and(|r| *r), "error": removed.err()}),
        );
    }

    /// Subscribers no bot now listed holds, as after deletes the lookout
    /// was away for: what they held ends. Whether any did.
    fn unheld(&self, listed: std::time::SystemTime) -> bool {
        let mut any = false;
        for name in self.subscribers.keys() {
            let live = (self.records.get(name)).and_then(|bot| bot["bot_id"].as_i64());
            let ended = subs::unheld(&self.store, name, live, listed);
            if ended.as_ref().is_ok_and(|n| *n > 0) || ended.is_err() {
                any = true;
                self.write(&json!({"at_ms": epoch_ms(), "lead": name, "ended": "all",
                    "why": "its subscriber was deleted", "error": ended.err()}));
            }
        }
        any
    }

    /// A bot was deleted: the subscriptions it held end with it, and so
    /// does any that watched only bots by their names, every one of them
    /// gone now, and no source or maker's tasks.
    /// Whether any ended.
    fn ended_with(&self, gone: &str, id: Option<i64>) -> bool {
        let mut any = false;
        if self.subscribers.contains_key(gone) {
            let forgot = subs::forget(&self.store, gone, id);
            if forgot.as_ref().is_ok_and(|n| *n > 0) || forgot.is_err() {
                any = true;
                self.write(&json!({"at_ms": epoch_ms(), "lead": gone, "ended": "all",
                    "why": "its subscriber was deleted", "error": forgot.err()}));
            }
        }
        for (subscriber, subs) in &self.subscribers {
            for sub in subs {
                // A maker's tasks outlive it: one that watches them stays.
                let names: Vec<&String> = sub.agents.iter().collect();
                let watched_gone = names.iter().any(|name| *name == gone)
                    && sub.sources.is_empty()
                    && sub.tasks_of.is_empty()
                    && names
                        .iter()
                        .all(|name| !name.contains('*') && !self.records.contains_key(*name));
                if watched_gone && subscriber != gone {
                    self.end_sub(subscriber, sub, "every bot it watched was deleted");
                    any = true;
                }
            }
        }
        any
    }

    /// A bot was closed: the subscriptions it held end, but those that
    /// outlive a close. Another's that watch it stay: it can be sent work
    /// again. Whether any ended.
    fn closed(&self, name: &str) -> bool {
        if !self.subscribers.contains_key(name) {
            return false;
        }
        let id = (self.records.get(name)).and_then(|record| record["bot_id"].as_i64());
        let ended = subs::closed(&self.store, name, id);
        let any = ended.as_ref().is_ok_and(|n| *n > 0) || ended.is_err();
        if any {
            self.write(
                &json!({"at_ms": epoch_ms(), "lead": name, "ended": "all but what outlives a close",
                "why": "its subscriber was closed", "error": ended.err()}),
            );
        }
        any
    }

    /// Subscribers the listing shows closed, as after closes the lookout
    /// was away for: what they held ends, as for one it hears closed.
    /// Whether any did.
    fn closed_unheard(&self) -> bool {
        let mut any = false;
        for name in self.subscribers.keys() {
            if self.listed_closed(name) {
                any |= self.closed(name);
            }
        }
        any
    }

    /// Whether the listing shows `name` closed: none of its turns has
    /// started since it was.
    fn listed_closed(&self, name: &str) -> bool {
        (self.records.get(name)).is_some_and(|bot| !bot["closed_ms"].is_null())
    }

    /// Whether `event` ends a call of Sonny's that wrote files the lookout
    /// reads, a `follows` or `commons` call (posting
    /// subscribes), which the tool host answers. A turn that ends forgets the calls it left under way.
    fn rewrote(&mut self, event: &Value) -> bool {
        let (Some(bot), Some(turn)) = (event["bot"].as_str(), event["turn"].as_i64()) else {
            return false;
        };
        let data = &event["data"];
        let call = || {
            (
                bot.to_owned(),
                turn,
                data["call_id"].as_str().unwrap_or("").to_owned(),
            )
        };
        match event["event"].as_str() {
            Some("tool_started")
                if data["answered_by"] == crate::served::TAG
                    && (data["name"] == crate::served::FOLLOWS
                        || data["name"] == crate::served::COMMONS) =>
            {
                self.rewriting.insert(call());
                false
            }
            Some("tool_completed") => self.rewriting.remove(&call()),
            Some("turn_finished") => {
                self.rewriting.retain(|(b, t, _)| b != bot || *t != turn);
                false
            }
            _ => false,
        }
    }

    /// What a source said: an event each lookout subscribed to its source holds
    /// if it hears it, or a question answered once what every lookout holds is
    /// on disk. What lookouts hold is written now for it, not on the next tick,
    /// so a source that waits on the answer waits no longer than the writes.
    /// Returns the lookouts whose waiting events changed.
    fn said(&mut self, said: sources::Said) -> Vec<String> {
        match said {
            sources::Said::Event(event) => {
                let mut heard = Vec::new();
                for name in self.source_hearing(&event) {
                    if let Some(lookout) = self.lookouts.get_mut(&name)
                        && lookout.heard_from(&event)
                    {
                        heard.push(name);
                    }
                }
                heard
            }
            sources::Said::Kept(kept) => {
                for lookout in self.lookouts.values_mut() {
                    lookout.flush();
                }
                held::then(self.store.clone(), move |written| {
                    let _ = kept.send(written);
                });
                Vec::new()
            }
        }
    }

    /// The subscriber's lookout, made once while its file lasts: whether it
    /// has one.
    fn place(&mut self, record: &Value) -> bool {
        let Some(lead) = record["name"].as_str() else {
            return false;
        };
        // A bot is watched for what it subscribed to, while its file lasts.
        let Some(file) = self.subscribers.get(lead).cloned() else {
            return false;
        };
        // Another bot took the name while no one watched: what was held
        // for the last one is no one's.
        if (self.lookouts.get(lead)).is_some_and(|had| replaced(&had.record, record))
            && let Some(had) = self.lookouts.remove(lead)
        {
            self.unindex(lead, &had.watched);
            unindex_sources(&mut self.source_watchers, lead, &had.subs);
            had.unheld();
        }
        if self.lookouts.contains_key(lead) {
            return true;
        }
        let mut lookout = Lookout::new(lead);
        lookout.waiting = self.waiting;
        self.seated += 1;
        lookout.id = self.seated;
        lookout.log = Some(self.log.clone());
        lookout.record = record.clone();
        lookout.lead_id = record["bot_id"].as_i64();
        lookout.live = self.live;
        lookout.replay_over = self.replay_over;
        // What it subscribed to before it was made, or made again.
        // Less what was made for another bot of its name.
        lookout.subs = file.into_iter().filter(|sub| sub.held_by(record)).collect();
        lookout.watch_quiet();
        lookout.roots(&self.records, &self.made);
        lookout.restore(held_file(&self.store, lead));
        // What the last lookout held in memory for it, unless it held it
        // for another bot of the name: reads it owed start again once live.
        if let Some(seat) =
            (self.restored.remove(lead)).filter(|seat| seat.bot_id == lookout.lead_id)
        {
            lookout.activity = Arc::new(Arc::unwrap_or_clone(seat.activity).seated(lead));
            lookout.cut_short = seat.reads;
        }
        lookout.counts = subs::counts(&self.store, lead);
        lookout.counts_file = Some(subs::counts_file(&self.store, lead));
        lookout.counting();
        self.lookouts.insert(lead.to_owned(), lookout);
        // Said once a subscriber is watched, so `/status` shows it from
        // the start.
        self.write(&json!({"at_ms": epoch_ms(), "lead": lead, "seated": true}));
        true
    }

    /// A subscriber as `bots` lists it or `created` says it: its lookout,
    /// made once.
    fn seat(&mut self, record: &Value) {
        let Some(lead) = record["name"].as_str() else {
            return;
        };
        let fresh = !self.lookouts.contains_key(lead)
            || (self.lookouts.get(lead)).is_some_and(|had| replaced(&had.record, record));
        if !self.place(record) {
            return;
        }
        if fresh {
            self.index_lookout(lead);
        }
    }

    /// Each lookout's subscriptions from the files last read: a bot is
    /// watched only while its file lasts. What each watches is worked out
    /// again only where its subscriptions changed, or for `all` once the
    /// bots are listed afresh.
    fn resubscribe(&mut self, all: bool) {
        let subscribers = &self.subscribers;
        // One no longer subscribed to anything drops what waited for it,
        // so subscribing again does not bring it back.
        self.lookouts.retain(|name, lookout| {
            let kept = subscribers.contains_key(name);
            if !kept {
                lookout.unheld();
            }
            kept
        });
        for (name, lookout) in self.lookouts.iter_mut() {
            let subs: Vec<subs::Sub> = (subscribers.get(name).into_iter().flatten())
                .filter(|sub| sub.held_by(&lookout.record))
                .cloned()
                .collect();
            if all || subs != lookout.subs {
                lookout.resubscribed(subs);
                lookout.roots(&self.records, &self.made);
                lookout.rehear();
            }
        }
        self.index();
    }

    fn write(&self, line: &Value) {
        append(&self.log, line);
    }

    /// Whether what sources say is read now: always once live; while the
    /// stream replays, till as many wait as a lookout keeps.
    fn reads_sources(&self) -> bool {
        self.live || self.waiting == 0 || self.early.len() < self.waiting
    }

    /// The replay is over, or has reached what no lookout watched live:
    /// news from here on.
    fn go_live(&mut self) {
        self.live = true;
        for lookout in self.lookouts.values_mut() {
            // One whose own mark is ahead goes live once the stream passes it.
            lookout.live = lookout.told_to.is_none() && lookout.read_to.is_none();
        }
        // What sources said meanwhile, as they said it.
        for said in std::mem::take(&mut self.early) {
            self.said(said);
        }
    }

    /// An event to each lookout that hears it. What comes at or before a
    /// subscriber's own mark was told to it already: history to it, as the
    /// replay is to all, though news to another whose mark is further back.
    fn hand(&mut self, event: &Value, hearing: &[String], cursor: Option<i64>, live: bool) {
        // Who made the bot, which its events name.
        let maker = (event["bot"].as_str())
            .and_then(|bot| self.records.get(bot))
            .and_then(|record| record["created_by"].as_str());
        // And all above it, for an event the agent source carries up.
        let above = match (event["bot"].as_str(), activity::rises(event)) {
            (Some(bot), true) => self.makers(bot),
            _ => Vec::new(),
        };
        for name in hearing {
            let Some(lookout) = self.lookouts.get_mut(name) else {
                continue;
            };
            if lookout.told_before(cursor, live) {
                lookout.rising(event, maker, &above);
                // Nothing in it is read again.
                lookout.due.clear();
                continue;
            }
            lookout.rising(event, maker, &above);
            // The oldest event whose news is not told yet: a restart takes
            // it up again from there.
            if live
                && let Some(at) = cursor
                && lookout.untold()
            {
                lookout.from.get_or_insert(at);
            }
        }
    }

    /// Hands what the lookouts heard of agents to the agent source to
    /// keep, with who made whom as listed ([`tasks_above`]).
    fn keep_agents(&mut self, heard: Vec<(String, sources::Event)>) {
        let (records, made) = (&self.records, &self.made);
        let sides = |bot: &str, above: &[String]| -> Vec<String> {
            (std::iter::once(bot).chain(above.iter().map(String::as_str)))
                .filter(|name| {
                    (records.get(*name)).is_some_and(|record| !record["expire_ms"].is_null())
                })
                .map(str::to_owned)
                .collect()
        };
        if let Some(kept) = &mut self.agents_kept {
            kept.keep(heard, |bot, answer| {
                let above = match answer {
                    true => listed_makers(records, bot),
                    false => tasks_above(records, made, bot),
                };
                let sides = match answer {
                    true => sides(bot, &above),
                    false => Vec::new(),
                };
                (above, sides)
            });
        }
    }

    /// The agents above `bot`, nearest first: who made it, who made that,
    /// and on up, as the daemon lists them. Asked only for an event the
    /// agent source says rises ([`activity::rises`]).
    fn makers(&self, bot: &str) -> Vec<String> {
        listed_makers(&self.records, bot)
    }

    /// Each subscriber's own mark, from what its lookout holds now or what
    /// the last lookout kept: up to it, its news was told. The stream
    /// starts again before the oldest news any of them has not told, and
    /// one whose news waits holds no other back: each hears as news only
    /// what came after its own mark. A mark no further than where the
    /// stream's news starts (`resume`) says nothing more. After `floor`,
    /// which lets go of what was told since.
    fn mark_told(&mut self) {
        let kept = std::mem::take(&mut self.kept);
        let resume = self.resume;
        for (name, lookout) in &mut self.lookouts {
            lookout.told_to = (lookout.mark(self.cursor).max(kept.get(name).copied()))
                .filter(|mark| resume.is_none_or(|resume| *mark > resume));
        }
    }

    /// Up to just before the oldest news a lookout has not told, or the
    /// oldest bounce whose note is under way, which a restart or a
    /// reconnect takes up again: news only in memory, or a read or check a dropped
    /// connection cut short, is told or run again, not lost.
    fn floor(&mut self) -> Option<i64> {
        for lookout in self.lookouts.values_mut() {
            lookout.from = lookout.oldest_untold();
        }
        let floor = (self.lookouts.values().filter_map(|l| l.from))
            .chain((self.bouncing.values()).filter_map(|telling| telling.ended))
            .min();
        match (self.cursor, floor) {
            (Some(at), Some(floor)) => Some(at.min(floor - 1)),
            (at, _) => at,
        }
    }

    /// The newest event seen live, kept beside the store for the next
    /// lookout, written whole and moved in.
    fn save_cursor(&mut self) {
        if self.cursor.is_none() {
            return;
        }
        let Some(cursor) = self.floor() else {
            return;
        };
        let replay = self.replay_floor().map_or(cursor, |at| at.min(cursor));
        // Each subscriber's own mark, where it is past where the stream
        // starts again: in steady state, none.
        let mut told: Vec<(&String, i64)> = (self.lookouts.iter())
            .filter_map(|(name, lookout)| Some((name, lookout.mark(self.cursor)?)))
            .filter(|(_, mark)| *mark > cursor)
            .collect();
        if !self.changed && told.is_empty() && self.saved_steady == Some((cursor, replay)) {
            return;
        }
        told.sort_unstable();
        let steady = told.is_empty().then_some((cursor, replay));
        let mut text = format!("{cursor} {replay}\n");
        for (name, mark) in told {
            text.push_str(&format!("{mark} {name}\n"));
        }
        if !self.changed && self.saved.as_ref() == Some(&text) {
            return;
        }
        self.changed = false;
        // And what the lookout holds now, with the event it holds it up
        // to: taken on the loop as clones, encoded by the writer.
        let checkpoint = self.read.map(|offset| self.checkpoint(offset));
        // What the lookouts hold goes to disk first, the runs a note spent
        // with it: the stream never starts again past news whose spending
        // a crash lost.
        for lookout in self.lookouts.values_mut() {
            lookout.flush();
        }
        let path = cursor_path(&self.store);
        let partial = path.with_extension(format!("cursor.{}.partial", std::process::id()));
        self.saved = Some(text.clone());
        self.saved_steady = steady;
        // Only the newest waits for a slow disk: each holds what the
        // lookout held then, written over by the next.
        held::then_newest(self.store.clone(), path.clone(), move |written| {
            if written {
                let mut text = text;
                if let Some(line) = checkpoint.and_then(|c| serde_json::to_string(&c).ok()) {
                    text.push_str(&line);
                    text.push('\n');
                }
                let _ = write_moved(&partial, &path, &text);
            }
        });
    }

    /// What the lookout holds in memory, as it reflects the stream up to
    /// `offset`.
    fn checkpoint(&self, offset: i64) -> Checkpoint {
        let lookouts = (self.lookouts.iter())
            .filter(|(_, lookout)| !lookout.activity.is_empty() || lookout.untold())
            .map(|(name, lookout)| {
                let mut reads: Vec<activity::Pending> = (lookout.reading.iter())
                    .map(|(_, pending)| pending)
                    .chain(&lookout.cut_short)
                    .chain(&lookout.due)
                    .cloned()
                    .collect();
                reads.sort_by_key(|pending| pending.order);
                let seat = Seat {
                    bot_id: lookout.lead_id,
                    activity: Arc::clone(&lookout.activity),
                    reads,
                };
                (name.clone(), seat)
            })
            .collect();
        Checkpoint {
            offset,
            bounces: self.all_bounces_floor(),
            in_flight: self.in_flight.clone(),
            senders: self.senders.clone(),
            askers: self.askers.clone(),
            lookouts,
        }
    }

    /// What the last lookout's checkpoint held, as this one's own, where
    /// its news mark allows: what it handled up to its offset is in
    /// memory, as after a reconnect, so the stream goes on after it.
    /// That offset, if any.
    fn take_up(&mut self) -> Option<i64> {
        let resume = self.resume;
        let checkpoint = (checkpoint(&self.store))
            .filter(|checkpoint| resume.is_some_and(|news| checkpoint.offset >= news))?;
        self.read = Some(checkpoint.offset);
        self.restored_bounces = checkpoint.bounces;
        self.in_flight = checkpoint.in_flight;
        self.senders = checkpoint.senders;
        self.askers = checkpoint.askers;
        self.restored = checkpoint.lookouts;
        self.read
    }

    /// Just before the oldest turn under way that a lookout hears, or
    /// whose bounce is under way: its start says whose message it carried.
    fn replay_floor(&self) -> Option<i64> {
        (self.in_flight.values().copied())
            .chain((self.bouncing.values()).filter_map(|telling| telling.began))
            .min()
            .map(|at| at - 1)
    }

    /// Just before the oldest turn whose bounce is under way: a reconnect
    /// drops its note, and its start says whose message it carried.
    fn bounces_floor(&self) -> Option<i64> {
        (self.bouncing.values().filter_map(|telling| telling.began))
            .min()
            .map(|at| at - 1)
    }

    /// The same, and the last lookout's, until the stream reaches the
    /// present.
    fn all_bounces_floor(&self) -> Option<i64> {
        self.bounces_floor()
            .into_iter()
            .chain(self.restored_bounces)
            .min()
    }
}

/// What the lookout holds in memory and the event it holds it up to, kept
/// as the cursor file's last line: a lookout started again takes it up and
/// goes on after that event, as a Kafka Streams task restores its state
/// from its checkpoint and consumes on from the offset that names, rather
/// than replaying from the oldest turn still under way. A file with none,
/// or one that does not read, is replayed from there as before.
#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    /// The newest event handled: what follows reflects the stream up to it.
    offset: i64,
    /// Just before the oldest turn whose bounce was under way: read again
    /// from there, its end news, so its sender is still told.
    bounces: Option<i64>,
    #[serde(with = "pairs")]
    in_flight: HashMap<(String, i64), i64>,
    senders: BoundedMap<(String, i64), Vec<Sender>, TRACKED>,
    askers: BoundedMap<(String, i64), Asked, TRACKED>,
    /// By subscriber name.
    lookouts: HashMap<String, Seat>,
}

/// What one subscriber's lookout held in memory.
#[derive(serde::Serialize, serde::Deserialize)]
struct Seat {
    /// Its bot's ID: what was held for another bot of the name is no one's.
    bot_id: Option<i64>,
    #[serde(with = "shared")]
    activity: Arc<activity::Activity>,
    /// The reads it owed, under way, cut short or not begun, oldest first.
    reads: Vec<activity::Pending>,
}

mod shared {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer, T: Serialize>(
        value: &Arc<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        (**value).serialize(serializer)
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Arc<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        T::deserialize(deserializer).map(Arc::new)
    }
}

/// A map capped at `CAP` entries: inserting past `CAP` evicts only the oldest
/// live entry instead of wiping the whole map. Serializes identically to
/// `pairs` (a JSON list of `[key, value]` pairs).
#[derive(Clone, Debug)]
pub(super) struct BoundedMap<K, V, const CAP: usize> {
    map: HashMap<K, (u64, V)>,
    order: VecDeque<(u64, K)>,
    next: u64,
}

impl<K, V, const CAP: usize> Default for BoundedMap<K, V, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, const CAP: usize> BoundedMap<K, V, CAP> {
    pub(super) fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            next: 0,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }
}

impl<K: Eq + std::hash::Hash + Clone, V, const CAP: usize> BoundedMap<K, V, CAP> {
    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    fn evict_for_one(&mut self) {
        while self.map.len() >= CAP {
            let Some((seq, old)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&old).is_some_and(|(cur, _)| *cur == seq) {
                self.map.remove(&old);
            }
        }
    }

    pub(super) fn insert(&mut self, key: K, value: V) {
        if let Some((_, had)) = self.map.get_mut(&key) {
            *had = value;
            return;
        }
        self.evict_for_one();
        let seq = self.next;
        self.next = self.next.wrapping_add(1);
        self.order.push_back((seq, key.clone()));
        self.map.insert(key, (seq, value));
        if self.order.len() >= CAP * 2 {
            self.order
                .retain(|(s, k)| self.map.get(k).is_some_and(|(cur, _)| cur == s));
        }
    }

    pub(super) fn get_or_insert_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        if !self.map.contains_key(&key) {
            self.insert(key.clone(), V::default());
        }
        &mut self.map.get_mut(&key).expect("just inserted").1
    }

    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        let out = self.map.remove(key).map(|(_, value)| value);
        if self.map.is_empty() {
            self.order.clear();
        }
        out
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        let before = self.map.len();
        self.map.retain(|key, (_, value)| keep(key, value));
        if self.map.is_empty() {
            self.order.clear();
        } else if self.map.len() < before {
            self.order
                .retain(|(s, k)| self.map.get(k).is_some_and(|(cur, _)| cur == s));
        }
    }
}

impl<K: Eq + std::hash::Hash, V, const CAP: usize> std::ops::Index<&K> for BoundedMap<K, V, CAP> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        &self.map[key].1
    }
}

impl<K: serde::Serialize, V: serde::Serialize, const CAP: usize> serde::Serialize
    for BoundedMap<K, V, CAP>
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.map.iter().map(|(key, (_, value))| (key, value)))
    }
}

impl<'de, K, V, const CAP: usize> serde::Deserialize<'de> for BoundedMap<K, V, CAP>
where
    K: serde::Deserialize<'de> + Eq + std::hash::Hash + Clone,
    V: serde::Deserialize<'de>,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut out = Self::new();
        for (key, value) in Vec::<(K, V)>::deserialize(deserializer)? {
            out.insert(key, value);
        }
        Ok(out)
    }
}

/// A set capped at `CAP` entries with FIFO eviction of the oldest live entry.
/// Serializes identically to `HashSet<K>`.
#[derive(Clone, Debug)]
pub(super) struct BoundedSet<K, const CAP: usize>(BoundedMap<K, (), CAP>);

impl<K, const CAP: usize> Default for BoundedSet<K, CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, const CAP: usize> BoundedSet<K, CAP> {
    pub(super) fn new() -> Self {
        Self(BoundedMap::new())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

impl<K: Eq + std::hash::Hash + Clone, const CAP: usize> BoundedSet<K, CAP> {
    pub(super) fn insert(&mut self, key: K) -> bool {
        if self.0.contains_key(&key) {
            return false;
        }
        self.0.insert(key, ());
        true
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.0.retain(|key, _| keep(key));
    }
}

impl<K: serde::Serialize, const CAP: usize> serde::Serialize for BoundedSet<K, CAP> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.map.keys())
    }
}

impl<'de, K, const CAP: usize> serde::Deserialize<'de> for BoundedSet<K, CAP>
where
    K: serde::Deserialize<'de> + Eq + std::hash::Hash + Clone,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut out = Self::new();
        for key in Vec::<K>::deserialize(deserializer)? {
            out.insert(key);
        }
        Ok(out)
    }
}

/// A map whose keys are not strings, as JSON holds one: a list of pairs.
pub(crate) mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashMap;
    use std::hash::Hash;

    pub fn serialize<S: Serializer, K: Serialize, V: Serialize>(
        map: &HashMap<K, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(map)
    }

    pub fn deserialize<'de, D, K, V>(deserializer: D) -> Result<HashMap<K, V>, D::Error>
    where
        D: Deserializer<'de>,
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
    {
        Vec::<(K, V)>::deserialize(deserializer).map(|pairs| pairs.into_iter().collect())
    }
}

/// The checkpoint the last lookout kept, the cursor file's last line, if
/// it has one that reads.
fn checkpoint(store: &Path) -> Option<Checkpoint> {
    let text = std::fs::read_to_string(cursor_path(store)).ok()?;
    let line = text.lines().last().filter(|line| line.starts_with('{'))?;
    serde_json::from_str(line).ok()
}

/// What the last lookout kept: where its news ended, and where its stream
/// starts again, the same when it kept one.
fn marks(store: &Path) -> (Option<i64>, Option<i64>) {
    let text = std::fs::read_to_string(cursor_path(store)).unwrap_or_default();
    let mut marks = text.split_whitespace().map(|mark| mark.parse().ok());
    let news = marks.next().flatten();
    (news, marks.next().flatten().or(news))
}

/// Each subscriber's own mark the last lookout kept, after its first
/// line: up to it, that subscriber's news was told.
fn told_marks(store: &Path) -> HashMap<String, i64> {
    let text = std::fs::read_to_string(cursor_path(store)).unwrap_or_default();
    (text.lines().skip(1))
        .filter(|line| !line.starts_with('{'))
        .filter_map(|line| {
            let (mark, name) = line.split_once(' ')?;
            Some((name.to_owned(), mark.parse().ok()?))
        })
        .collect()
}

/// Where the newest event a lookout saw live is kept: beside the store.
fn cursor_path(store: &Path) -> PathBuf {
    let mut path = store.as_os_str().to_owned();
    path.push(".lookout.cursor");
    PathBuf::from(path)
}

/// The most turns whose senders or askers are noted at once.
const TRACKED: usize = 4096;

/// The number an event names: its turn's, or for a message in line that
/// no turn has taken, the message's, which the turn it opens shares.
pub(crate) fn number(event: &Value) -> Option<i64> {
    event["turn"].as_i64().or_else(|| event["message"].as_i64())
}

/// The events a lookout reads, of every bot: what bots there are and
/// which are closed, how their messages go in line and are taken in or end
/// there, how their turns end, the tools they call (a lifted one's end
/// too), and the calls that wait on the person.
/// The text a model streams, most of all events, is no one's news here.
const KINDS: [&str; 14] = [
    "created",
    "forked",
    "deleted",
    "closed",
    "accepted",
    "queued",
    "steered",
    "message_ended",
    "turn_finished",
    "tool_started",
    "tool_completed",
    "lifted_ended",
    "approval_requested",
    "approval_asked",
];

/// The most of the log `status` reads, from its end.
const STATUS_BYTES: u64 = 1 << 20;

/// Whether a lookout watches `store`'s daemon: one holds its lock. The pid
/// the file names is no answer, since after a restart another process may
/// have it. The lock is tried shared and let go at once; a lookout
/// starting meanwhile tries again (`lock`).
pub fn running(store: &std::path::Path) -> bool {
    held(&beside(store, ".lookout.lock"))
}

/// Where the lookout keeps what waits to be told to `subscriber`, and
/// what each of its subscriptions that lasts so many notes has told.
pub fn held_file(store: &Path, subscriber: &str) -> PathBuf {
    (beside(store, ".sources").join(".held")).join(format!("{subscriber}.json"))
}

/// How many notes each subscription of `subscriber` that lasts so many
/// has told, by its [`subs::Sub::counter`], as its lookout last kept them.
pub fn runs_told(store: &Path, subscriber: &str) -> HashMap<String, usize> {
    let kept: Value = (std::fs::read_to_string(held_file(store, subscriber)).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    (kept["runs_told"].as_object().into_iter().flatten())
        .map(|(sub, told)| (sub.clone(), told.as_array().map_or(0, Vec::len)))
        .collect()
}

/// Whether a process holds the lock file at `path`.
pub(crate) fn held(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    // SAFETY: flock on a descriptor `file` owns; closing it lets go.
    let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    !taken && std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
}

/// One line on the lookout for a subscriber, as `/background` shows it:
/// whether one runs and watches it, and today's updates.
pub fn status(store: &std::path::Path, lead: &str) -> String {
    if !running(store) {
        return "Lookout · not running".to_owned();
    }
    let (mut seated, mut updates, mut unkept, mut waiting) = (false, 0, 0, 0);
    for line in logged(store, lead) {
        seated |= line["seated"] == true;
        // What an update left waiting, as of the latest.
        if line.get("woke").is_some() {
            waiting = line["waiting"].as_u64().unwrap_or(0);
        }
        if today(&line) {
            updates += usize::from(line.get("woke").is_some());
            unkept += usize::from(line.get("skipped").is_some() && line.get("source").is_some());
        }
    }
    if !seated {
        return "Lookout · not watching this lead yet".to_owned();
    }
    let mut said = format!(
        "Lookout · watching · {updates} update{} in the last day",
        if updates == 1 { "" } else { "s" }
    );
    if waiting > 0 {
        said.push_str(&format!(" · {waiting} waiting"));
    }
    if unkept > 0 {
        said.push_str(&format!(" · {unkept} not kept"));
    }
    said
}

/// The end of the log, the lines about one subscriber.
fn logged(store: &std::path::Path, lead: &str) -> Vec<Value> {
    use std::io::{Read, Seek};
    let mut text = String::new();
    if let Ok(mut file) = std::fs::File::open(beside(store, ".lookout.jsonl")) {
        let length = file.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = file.seek(std::io::SeekFrom::Start(
            length.saturating_sub(STATUS_BYTES),
        ));
        let _ = file.read_to_string(&mut text);
    }
    (text.lines())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|line| line["lead"] == lead)
        .collect()
}

fn today(line: &Value) -> bool {
    let day = epoch_ms().saturating_sub(24 * 60 * 60 * 1000);
    (line["at_ms"].as_u64()).is_some_and(|at| u128::from(at) >= day)
}

/// What Sonny subscribes a lead to, its tasks (`subs::Sub::lead`), added
/// once: one by that name the file holds, the person's edit, say, is kept.
/// Whether it was added.
pub fn subscribe_lead(store: &Path, lead: &str, project: &str) -> Result<bool, String> {
    subs::ensure(store, lead, subs::Sub::lead(lead, project))
}

/// Every bot the daemon lists, page by page.
pub(crate) async fn all_bots(client: &Client) -> Vec<Value> {
    listed(client).await.0
}

/// Every bot the daemon lists, and whether every page came: a request
/// that fails leaves the ones before it.
pub(crate) async fn listed(client: &Client) -> (Vec<Value>, bool) {
    let mut bots = Vec::new();
    let mut after = Value::Null;
    loop {
        let Ok(mut page) = client
            .request("bots", json!({"limit": 256, "after": after}))
            .await
        else {
            return (bots, false);
        };
        // Taken, not copied: every agent's whole row.
        if let Value::Array(page) = page["bots"].take() {
            bots.extend(page);
        }
        match &page["next_after"] {
            Value::Null => return (bots, true),
            next => after = next.clone(),
        }
    }
}

fn append(path: &std::path::Path, line: &Value) {
    held::append(path.to_path_buf(), line.clone());
}

struct Lookout {
    /// This lookout's own number in the service.
    id: u64,
    record: Value,
    lead: String,
    /// The subscriber's ID, as the daemon lists it.
    lead_id: Option<i64>,
    /// What happens now is news to it: the replay is over, and the
    /// stream past its own mark.
    live: bool,
    /// The stream reached the present: the reads of what its task events
    /// kept on disk follow have begun, so those may go.
    replay_over: bool,
    /// The agent source, for the tasks it watches.
    activity: Arc<activity::Activity>,
    /// The subscriber's own tasks: every bot it or one of them made.
    lineage: HashSet<String>,
    /// What the lookout watches for it.
    subs: Vec<subs::Sub>,
    /// For each other bot a subscription names the makers of: it, and every
    /// bot it or one of those made.
    others: HashMap<String, HashSet<String>>,
    /// Bots a subscription's `agents` glob names, as listed and made since.
    globbed: HashSet<String>,
    /// The other leads of the lead's folder and every bot they or theirs
    /// made: theirs, which the lead's tasks subscription never names.
    theirs: HashSet<String>,
    /// The bots it watches.
    watched: HashSet<String>,
    /// Events of the agent source to read before they are built.
    due: Vec<activity::Pending>,
    /// Reads under way: when each started, and what it reads, whose place
    /// in the stream holds back its task's later events till it is done.
    reading: Vec<(Instant, activity::Pending)>,
    /// Reads a dropped connection cut short, to start again once it is
    /// live: what came before them is in memory still, so the stream goes
    /// on after what it read, as a consumer retries the records in work
    /// rather than rewinding to them.
    cut_short: Vec<activity::Pending>,
    /// The longest a read took since the last note, which the log says
    /// with the note.
    slowest_read: Duration,
    /// When the last note was refused: even a steer waits the gap after.
    refused: Option<Instant>,
    /// The cursor of the oldest event whose news is not told yet.
    from: Option<i64>,
    /// Up to where its news was told, by the last lookout or before the
    /// connection dropped, while the stream is still behind it: what
    /// comes at or before it is history to this subscriber.
    told_to: Option<i64>,
    /// Up to where it heard before the connection dropped, while the
    /// stream is still behind it: history to it, held in memory. Never
    /// kept as told: reads cut short there are owed still, and a restart
    /// reads their events again.
    read_to: Option<i64>,
    /// What it heard of the agent source since the service last took it,
    /// before any filter, for the service to keep to test follows on.
    sampled: Vec<sources::Event>,
    /// What the subscriber is to hear, oldest first.
    heard: Vec<sources::Heard>,
    /// How many of those wait at most for each follow
    /// (`sonny.lookout_waiting`), 0 for no limit.
    waiting: usize,
    /// How many of `heard` each follow hears, counted once `heard` holds
    /// `waiting` and kept as events come; none again once `heard` changes
    /// otherwise, till it is needed.
    per_follow: Option<HashMap<String, usize>>,
    /// What came past them, not kept, for the next note to say.
    unkept: Unkept,
    /// What the note on its way says was not kept, until the daemon takes it.
    unkept_sent: Unkept,
    /// When a note last told the subscriber each source, which a source's
    /// digest counts from.
    told_sources: HashMap<String, Instant>,
    /// When a note last told what each subscription with a digest of its
    /// own heard, which its digest counts from.
    told_subs: HashMap<String, Instant>,
    /// The notes, by request, that told what each subscription that lasts
    /// so many (`runs`) heard, under `Sub::counter`, kept with what waits:
    /// a note sent again after a restart is one note.
    runs_told: HashMap<String, Vec<String>>,
    /// The subscriptions that last so many whose news the note on its way
    /// tells, by `Sub::counter` as they were when it went: one replaced
    /// meanwhile is not charged for it.
    charged: Vec<String>,
    /// Subscriptions whose notes ran out, for the service to end, as they
    /// were read: one put in its place since stays.
    ended: Vec<subs::Sub>,
    /// Subscriptions whose `until` came before the files were read again,
    /// for the service to end.
    over: Vec<subs::Sub>,
    /// What each subscription told lately, for the listing, written to
    /// `counts_file` once a tick when it changed.
    counts: subs::Counts,
    counts_file: Option<PathBuf>,
    counts_dirty: bool,
    /// Where what waits is kept, untold, so a restart loses none of what
    /// a digest or a note on its way held.
    held: Option<PathBuf>,
    /// What is held changed since it was last handed to the writer.
    dirty: bool,
    /// A note under way when the lookout last stopped, sent again as it
    /// was, under its request, so the daemon takes it at most once.
    resend: Vec<sources::Heard>,
    /// The note on its way, and its key, until the daemon answers.
    sending: Option<(Vec<sources::Heard>, Vec<String>)>,
    /// When the last note went, in epoch ms: the next waits
    /// `GROUP_INTERVAL` after.
    sent_ms: u128,
    /// The subscriptions with a digest of their own that came due for
    /// that note: their windows count from it once it lands.
    sourced_subs: Vec<String>,
    /// The sources whose digest came due for that note, as
    /// `sourced_subs`.
    sourced_sources: Vec<String>,
    /// For each subscription with a `quiet`, by its identity: when it last
    /// heard anything, its subscriber's own words too, whether a note
    /// has said it went quiet since, and its parsed quiet span.
    quiet: HashMap<String, (Instant, bool, Duration)>,
    log: Option<PathBuf>,
}

impl Lookout {
    fn new(lead: &str) -> Self {
        Lookout {
            id: 0,
            record: Value::Null,
            lead: lead.to_owned(),
            lead_id: None,
            live: false,
            replay_over: false,
            activity: Arc::new(activity::Activity::new(lead)),
            lineage: [lead.to_owned()].into(),
            subs: Vec::new(),
            others: HashMap::new(),
            globbed: HashSet::new(),
            theirs: HashSet::new(),
            watched: HashSet::new(),
            due: Vec::new(),
            reading: Vec::new(),
            cut_short: Vec::new(),
            slowest_read: Duration::ZERO,
            refused: None,
            from: None,
            told_to: None,
            read_to: None,
            sampled: Vec::new(),
            heard: Vec::new(),
            waiting: WAITING,
            per_follow: None,
            unkept: Unkept::default(),
            unkept_sent: Unkept::default(),
            told_sources: HashMap::new(),
            told_subs: HashMap::new(),
            runs_told: HashMap::new(),
            charged: Vec::new(),
            ended: Vec::new(),
            over: Vec::new(),
            counts: subs::Counts::default(),
            counts_file: None,
            counts_dirty: false,
            held: None,
            dirty: false,
            resend: Vec::new(),
            sending: None,
            sent_ms: 0,
            sourced_subs: Vec::new(),
            sourced_sources: Vec::new(),
            quiet: HashMap::new(),
            log: None,
        }
    }

    /// The bots it watches: those its subscriptions watch, among `names`,
    /// every bot listed. Run when the subscriptions change; a bot made or
    /// deleted since is checked alone (`check`).
    fn sync<'a>(&mut self, names: impl IntoIterator<Item = &'a String>) {
        self.watched = (names.into_iter())
            .filter(|bot| self.watches(bot))
            .cloned()
            .collect();
    }

    /// Whether one bot is watched now. A bot made or deleted changes no
    /// other bot's standing, so this is all it takes.
    fn check(&mut self, bot: &str) {
        match self.watches(bot) {
            true => self.watched.insert(bot.to_owned()),
            false => self.watched.remove(bot),
        };
    }

    /// Lineage is kept up during the replay too, so tasks made earlier count.
    fn lineage_of(&mut self, event: &Value) {
        let (Some(kind), Some(bot)) = (event["event"].as_str(), event["bot"].as_str()) else {
            return;
        };
        if matches!(kind, "created" | "forked" | "deleted") {
            self.lineage_change(kind, bot, event);
            self.check(bot);
        }
    }

    /// Whether the subscriber hears a bot's events: it watches it.
    fn hears(&self, bot: &str) -> bool {
        self.watched.contains(bot)
    }

    fn lineage_change(&mut self, kind: &str, bot: &str, event: &Value) {
        match kind {
            // A side chat is no one's task.
            "created" | "forked" if event["data"]["expire_ms"].is_null() => {
                let by = event["data"]["created_by"].as_str().unwrap_or("");
                if self.lineage.contains(by) {
                    self.lineage.insert(bot.to_owned());
                }
                for made in self.others.values_mut() {
                    if made.contains(by) {
                        made.insert(bot.to_owned());
                    }
                }
                if self.sibling(bot) || self.sibling(by) || self.theirs.contains(by) {
                    self.theirs.insert(bot.to_owned());
                }
                if self.globs(bot) {
                    self.globbed.insert(bot.to_owned());
                }
            }
            "deleted" if bot != self.lead => {
                self.lineage.remove(bot);
                self.globbed.remove(bot);
                self.theirs.remove(bot);
                // A root keeps its place under its name, so what it makes
                // once made again is still watched.
                for (root, made) in self.others.iter_mut() {
                    if root != bot {
                        made.remove(bot);
                    }
                }
                Arc::make_mut(&mut self.activity).gone(bot);
            }
            _ => {}
        }
    }

    /// Whether a subscription watches this bot: one of the tasks it names
    /// the makers of, or one its names match. The subscriber's own doings
    /// are never news.
    fn sub_watches(&self, sub: &subs::Sub, bot: &str) -> bool {
        // A workflow's workers wake no one: their run tells its caller
        // once, at its end.
        if bot == self.lead || crate::workflow::is_worker(bot) {
            return false;
        }
        let made = |root: &String| {
            bot != root
                && match *root == self.lead {
                    true => self.lineage.contains(bot),
                    false => self.others.get(root).is_some_and(|set| set.contains(bot)),
                }
        };
        // A glob names only what `globbed` holds: no side chat.
        sub.tasks_of.iter().any(made)
            || (self.globbed.contains(bot)
                && sub.agents.iter().any(|glob| subs::matches(glob, bot)))
    }

    fn watches(&self, bot: &str) -> bool {
        self.subs.iter().any(|sub| self.sub_watches(sub, bot))
    }

    /// Every bot a subscription names the makers of, other than the lead,
    /// from what the daemon lists: what each made, and what those made.
    fn roots(&mut self, records: &HashMap<String, Value>, made: &Made) {
        // The subscriber's own: what it made before it was seated is listed,
        // not replayed.
        made.grow(&mut self.lineage);
        let roots: HashSet<String> = (self.subs.iter())
            .flat_map(|sub| sub.tasks_of.iter().cloned())
            .filter(|root| *root != self.lead)
            .collect();
        self.others.retain(|root, _| roots.contains(root));
        for root in roots {
            if self.others.contains_key(&root) {
                continue;
            }
            let mut lineage: HashSet<String> = [root.clone()].into();
            made.grow(&mut lineage);
            self.others.insert(root, lineage);
        }
        // Another lead's tasks stay theirs once that lead is gone: their
        // maker is still named as one.
        let siblings = (made.leads.iter())
            .chain(made.by.keys())
            .filter(|name| self.sibling(name));
        let mut theirs = HashSet::new();
        for sibling in siblings {
            if records.contains_key(sibling) {
                theirs.insert(sibling.clone());
            }
            theirs
                .extend((made.by.get(sibling).into_iter().flatten()).map(|(name, _)| name.clone()));
        }
        made.grow(&mut theirs);
        self.theirs = theirs;
        // Only an `agents` glob names bots beyond the lineages.
        self.globbed = match self.subs.iter().any(|sub| !sub.agents.is_empty()) {
            true => (records.iter())
                .filter(|(name, record)| self.globs(name) && record["expire_ms"].is_null())
                .map(|(name, _)| name.clone())
                .collect(),
            false => HashSet::new(),
        };
        // What it watches is among those, as listed.
        let named: Vec<String> = (self.lineage.iter())
            .chain(self.others.values().flatten())
            .chain(&self.globbed)
            .filter(|name| records.contains_key(*name))
            .cloned()
            .collect();
        self.sync(&named);
    }

    /// Whether `bot` is another lead of this lead's folder.
    fn sibling(&self, bot: &str) -> bool {
        bot != self.lead
            && crate::project::lead_project(bot).is_some()
            && crate::project::lead_project(bot) == crate::project::lead_project(&self.lead)
    }

    /// Whether a subscription's `agents` glob names this bot. The tasks
    /// subscription Sonny gives a lead never names another lead's: one the
    /// lead asked for may.
    fn globs(&self, bot: &str) -> bool {
        let theirs = self.theirs.contains(bot);
        bot != self.lead
            && (self.subs.iter()).any(|sub| {
                !(theirs && sub.name == "tasks")
                    && sub.agents.iter().any(|glob| subs::matches(glob, bot))
            })
    }

    /// Up to where its news was told, with the stream at `cursor`: just
    /// before its oldest news not told yet, or where its mark still is.
    /// Run after `Service::floor`, which lets go of a `from` told since.
    fn mark(&self, cursor: Option<i64>) -> Option<i64> {
        let own = match (cursor, self.from) {
            (Some(at), Some(from)) => Some(at.min(from - 1)),
            (at, _) => at,
        };
        own.max(self.told_to)
    }

    /// Whether an event at `at` comes at or before its mark: told already.
    /// The first past it makes what it hears news again, once the stream
    /// is `live`. One with no cursor is never replayed.
    fn told_before(&mut self, at: Option<i64>, live: bool) -> bool {
        let (Some(mark), Some(at)) = (self.told_to.max(self.read_to), at) else {
            return false;
        };
        if at <= mark {
            return true;
        }
        (self.told_to, self.read_to) = (None, None);
        self.live = live;
        false
    }

    /// The replay is over: nothing it hears now was told before.
    fn caught_up(&mut self) {
        self.replay_over = true;
        if self.told_to.take().is_some() | self.read_to.take().is_some() {
            self.live = true;
        }
    }

    /// Notes counted only for subscriptions it has that last so many,
    /// each under when it was added, so one removed and added again, even
    /// in one call, starts its count afresh; and counts only for those it
    /// has, as they are, for this bot.
    fn counting(&mut self) {
        let subs = &self.subs;
        self.runs_told.retain(|counter, _| {
            subs.iter()
                .any(|sub| sub.runs.is_some() && &sub.counter() == counter)
        });
        let id = self.lead_id;
        let kept: Vec<(&str, String)> = (subs.iter())
            .map(|sub| (sub.name.as_str(), sub.identity(id)))
            .collect();
        if (self.counts).keep(|name, of| kept.iter().any(|(n, o)| *n == name && o == of)) {
            self.counts_dirty = true;
        }
    }

    /// The identity its counts keep for its subscription named `name`.
    fn of(&self, name: &str) -> Option<String> {
        (self.subs.iter().find(|sub| sub.name == name)).map(|sub| sub.identity(self.lead_id))
    }

    /// Whether a subscription's `until` came since the files were last
    /// read: it goes to `over`, to end before any note is sent.
    fn overdue(&mut self) -> bool {
        let now = (epoch_ms() / 1000) as i64;
        for sub in self.subs.iter().filter(|sub| sub.over(now)) {
            if !self.over.contains(sub) {
                self.over.push(sub.clone());
            }
        }
        !self.over.is_empty()
    }

    /// A note that told what these subscriptions heard landed: each it
    /// still has counts what it told, for the listing, once a note, by its
    /// request: sent again, it counts no more.
    fn count(&mut self, key: &[String], heard: &[(String, u64)], steered: &[&str]) {
        let now = epoch_ms() as u64;
        let request = format!("lookout-{}", digest(&key.join(",")));
        for (name, n) in heard {
            let Some(of) = self.of(name) else {
                continue;
            };
            let steered = steered.contains(&name.as_str());
            self.counts.told(name, &of, &request, *n, steered, now);
            self.counts_dirty = true;
        }
    }

    /// What a note telling these subscriptions' news charges: each that
    /// lasts so many, by its `Sub::counter`.
    fn charges<'a>(&self, names: impl Iterator<Item = &'a String>) -> Vec<String> {
        let mut charges: Vec<String> = Vec::new();
        for name in names {
            let Some(sub) = self
                .subs
                .iter()
                .find(|sub| &sub.name == name && sub.runs.is_some())
            else {
                continue;
            };
            let counter = sub.counter();
            if !charges.contains(&counter) {
                charges.push(counter);
            }
        }
        charges
    }

    /// One of the daemon's events in a bot it watches, made by `maker`.
    #[cfg(test)]
    fn event(&mut self, event: &Value, maker: Option<&str>) {
        self.rising(event, maker, &[]);
    }

    /// One of the daemon's events, made by `maker` when it names a bot,
    /// with all `above` it when the agent source carries it up: the agent
    /// source's events it makes, once the stream is news to this
    /// subscriber.
    fn rising(&mut self, event: &Value, maker: Option<&str>, above: &[String]) {
        if event["event"] == "follow_live" {
            self.live = true;
            return;
        }
        self.lineage_of(event);
        let Some(bot) = event["bot"].as_str() else {
            return;
        };
        // Only what it watches is kept: a task made is watched from its
        // `created`, one deleted until its `deleted`.
        if event["event"] == "deleted" {
            Arc::make_mut(&mut self.activity).gone(bot);
            return;
        }
        let order = event["cursor"].as_i64().unwrap_or(0);
        let made = match self.watched.contains(bot) {
            true => Arc::make_mut(&mut self.activity).event(event, maker, order),
            false if above.is_empty() => return,
            false => {
                let watched = &self.watched;
                Arc::make_mut(&mut self.activity).below(
                    event,
                    above,
                    |bot| watched.contains(bot),
                    order,
                )
            }
        };
        if !self.live {
            return;
        }
        for out in made {
            match out {
                activity::Out::Now(event) => self.hear(*event, order),
                activity::Out::Read(pending) => self.due.push(pending),
            }
        }
    }

    /// The subscriptions that hear an event now: for the agent source,
    /// those that watch its task, the event's topic; for any other, those
    /// naming its source, or its source and topic. Of those, the ones
    /// whose filter, if any, matches it. What the subscriber itself said
    /// is no news to it.
    fn hearing(&self, event: &sources::Event) -> Vec<String> {
        if event.from.as_deref() == Some(self.lead.as_str()) {
            return Vec::new();
        }
        (self.hearers(event).into_iter())
            .map(|sub| sub.name.clone())
            .collect()
    }

    /// The subscriptions whose rules hear `event`, whoever wrote it.
    fn hearers(&self, event: &sources::Event) -> Vec<&subs::Sub> {
        // A follow's own word that it went quiet is its alone, whatever
        // its filter, however often what is held is heard again.
        if event.lookout
            && let Some(follow) = event.fields["follow"].as_str()
            && event.fields["quiet"].is_string()
        {
            return (self.subs.iter())
                .filter(|sub| sub.name == follow && sub.quiet.is_some())
                .collect();
        }
        let task = match event.source == activity::SOURCE && !event.lookout {
            true => Some(event.topic.as_deref().unwrap_or_default()),
            false => None,
        };
        let filtered = |sub: &subs::Sub| {
            (sub.filter.as_ref()).is_none_or(|filter| pattern::matches(filter, &event.fields))
        };
        (self.subs.iter())
            .filter(|sub| match task {
                Some(task) => self.sub_watches(sub, task) && filtered(sub),
                None => sub.hears(event),
            })
            .collect()
    }

    /// What `event` says to the subscriptions with a `quiet` that hear it,
    /// its subscriber's own words too: something came, so each watches
    /// afresh.
    fn not_quiet(&mut self, event: &sources::Event) {
        if self.quiet.is_empty() || event.lookout {
            return;
        }
        let id = self.lead_id;
        let heard: Vec<(String, Duration)> = (self.hearers(event).into_iter())
            .filter_map(|sub| Some((sub.identity(id), sub.quiet_span()?)))
            .collect();
        let now = Instant::now();
        for (identity, span) in heard {
            self.quiet.insert(identity, (now, false, span));
        }
    }

    /// Each subscription with a `quiet` that has heard nothing for that
    /// span, and has not said so since, says so now: a note tells its
    /// subscriber, once, as its steer would any event, with what it is
    /// `about`.
    fn quiet_check(&mut self, now: Instant) {
        if !self
            .quiet
            .values()
            .any(|&(at, told, span)| !told && now >= at + span)
        {
            return;
        }
        let id = self.lead_id;
        let mut gone_quiet: Vec<(String, sources::Event)> = Vec::new();
        for sub in &self.subs {
            let Some(span) = sub.quiet_span() else {
                continue;
            };
            let identity = sub.identity(id);
            let Some(&(at, told, _)) = self.quiet.get(&identity) else {
                continue;
            };
            if told || now < at + span {
                continue;
            }
            let quiet = sub.quiet.clone().unwrap_or_default();
            let (source, topic) =
                (sub.sources.first()).map_or((ORIGIN, None), |named| sources::named(named));
            let (source, topic) = (source.to_owned(), topic.map(str::to_owned));
            let text = format!(
                "Nothing came here for {quiet}, as your follow {} watches.",
                sub.name
            );
            let fields = json!({"quiet": quiet, "follow": sub.name, "text": text});
            let (at_ms, seq) = (epoch_ms(), sources::next_seq());
            let event = sources::Event {
                source,
                id: Some(format!("quiet.{}.{at_ms}.{seq}", sub.name)),
                topic,
                text,
                from: None,
                details: None,
                quote: None,
                steer: false,
                steer_by: None,
                digest: None,
                fields: Arc::new(fields),
                // The lookout's own word, which only this follow hears.
                lookout: true,
                at_ms,
                seq,
            };
            gone_quiet.push((identity, event));
        }
        // Heard as any event is: through its follow's steer, and kept only
        // while fewer than `lookout_waiting` wait.
        for (identity, event) in gone_quiet {
            if let Some(entry) = self.quiet.get_mut(&identity) {
                entry.1 = true;
            }
            self.hear(event, 0);
        }
    }

    /// `event`, heard through `subs`, says what each of those is about,
    /// after its text.
    fn annotate(&self, event: &mut sources::Event, subs: &[String]) {
        let mut abouts: Vec<&str> = Vec::new();
        for sub in (self.subs.iter()).filter(|sub| subs.contains(&sub.name)) {
            if let Some(about) = sub.about.as_deref()
                && !abouts.contains(&about)
            {
                abouts.push(about);
            }
        }
        if abouts.is_empty() {
            return;
        }
        let said = abouts
            .iter()
            .map(|about| format!("({about})"))
            .collect::<Vec<_>>()
            .join("\n");
        event.details = Some(match event.details.take() {
            Some(details) => format!("{details}\n{said}"),
            None => said,
        });
    }

    /// Whether the end of a turn the subscriber sent a message into
    /// reaches it, as its subscriptions' filters hear that end, asked for
    /// by whom its start named. A turn a lookout note started ends with
    /// no event, and one whose start was not seen names no asker.
    fn hears_end(&self, sent: &Sent) -> bool {
        let bot = sent.bot.as_str();
        if !sent.taken
            || !self.watched.contains(bot)
            || sent.asker.as_ref().is_some_and(|asked| asked.note)
        {
            return false;
        }
        let mut fields = json!({"type": "turn.ended", "bot": bot, "from": bot, "turn": sent.turn,
            "status": sent.status, "done": false});
        if let Some(asked) = &sent.asker {
            let by = activity::by(&self.lead, asked.from.as_deref(), asked.origin.as_deref());
            fields["asked_by"] = json!(by);
        }
        (self.subs.iter()).any(|sub| {
            self.sub_watches(sub, bot)
                && (sub.filter.as_ref()).is_none_or(|filter| pattern::matches(filter, &fields))
        })
    }

    /// A read that started at `started` is done: the event it builds, if
    /// any, waits to be told.
    fn read(&mut self, started: Instant, pending: &activity::Pending, read: activity::Read) {
        self.slowest_read = self.slowest_read.max(started.elapsed());
        if let Some(at) = (self.reading.iter()).position(|(at, reading)| {
            *at == started && reading.task == pending.task && reading.order == pending.order
        }) {
            self.reading.remove(at);
        }
        for event in activity::built_all(&self.lead, pending, read) {
            self.hear(event, pending.order);
        }
    }

    /// A source's event, held for the next note when a subscription
    /// hears that source: whether it was kept.
    fn heard_from(&mut self, event: &sources::Event) -> bool {
        self.not_quiet(event);
        let subs = self.hearing(event);
        if subs.is_empty() || self.holds(event) {
            return false;
        }
        self.hear_checked(event.clone(), subs, 0);
        true
    }

    /// An event held for the next note when a subscription hears it, at
    /// `order` in the stream for the agent source's: after what its task
    /// said before.
    fn hear(&mut self, event: sources::Event, order: i64) {
        if event.source == activity::SOURCE && !event.lookout {
            self.sampled.push(event.clone());
        }
        self.not_quiet(&event);
        let subs = self.hearing(&event);
        if subs.is_empty() || self.holds(&event) {
            return;
        }
        self.hear_checked(event, subs, order);
    }

    fn hear_checked(&mut self, mut event: sources::Event, subs: Vec<String>, order: i64) {
        self.annotate(&mut event, &subs);
        // What a subscription that hears it marks as a steer is one, as if
        // its source had.
        if !event.steer
            && let Some(sub) = (self.subs.iter()).find(|sub| {
                subs.contains(&sub.name)
                    && (sub.steer.as_ref()).is_some_and(|u| pattern::matches(u, &event.fields))
            })
        {
            event.steer = true;
            event.steer_by = Some(sub.name.clone());
        }
        // Every follow that hears it full: a newer event is not kept, and
        // the next note says so. One that steers takes the place of the
        // newest of those follows' that does not and that no follow with
        // room hears. Fewer waiting in all than one follow may hold leaves
        // every follow room.
        if self.waiting > 0 && self.heard.len() >= self.waiting {
            let per_follow = (self.per_follow).get_or_insert_with(|| {
                let mut counts = HashMap::new();
                for name in self.heard.iter().flat_map(|heard| &heard.subs) {
                    *counts.entry(name.clone()).or_default() += 1;
                }
                counts
            });
            let full = |name: &String| per_follow.get(name).is_some_and(|n| *n >= self.waiting);
            if subs.iter().all(full) {
                let newest = (self.heard.iter()).rposition(|heard| {
                    !heard.event.steer
                        && heard.subs.iter().any(|name| subs.contains(name))
                        && heard.subs.iter().all(full)
                });
                let dropped = match (event.steer, newest) {
                    (true, Some(at)) => {
                        self.per_follow = None;
                        self.heard.remove(at).event
                    }
                    _ => event.clone(),
                };
                let at_ms = epoch_ms();
                self.unkept.add(&dropped.source, at_ms as u64);
                self.write(
                    &json!({"at_ms": at_ms, "lead": self.lead, "source": dropped.source,
                    "id": dropped.id, "skipped": "more waiting than sonny.lookout_waiting"}),
                );
                self.keep();
                if !(event.steer && newest.is_some()) {
                    return;
                }
            }
        }
        if let Some(per_follow) = &mut self.per_follow {
            for name in &subs {
                *per_follow.entry(name.clone()).or_default() += 1;
            }
        }
        // A task's events in the order they happened, though their reads
        // ended in another.
        let at = match event.source == activity::SOURCE && order > 0 {
            true => (self.heard.iter()).position(|heard| {
                heard.order > order
                    && heard.event.source == event.source
                    && heard.event.topic == event.topic
            }),
            false => None,
        };
        let heard = sources::Heard {
            event,
            subs,
            order,
            due: false,
        };
        match at {
            Some(at) => self.heard.insert(at, heard),
            None => self.heard.push(heard),
        }
        self.keep();
    }

    /// Whether anything it heard is neither told nor kept on disk yet:
    /// events to read, being read, or whose read was cut short.
    fn untold(&self) -> bool {
        !self.due.is_empty() || !self.reading.is_empty() || !self.cut_short.is_empty()
    }

    /// The oldest event whose news is not told yet: where the oldest read
    /// still owed began, which moves on as reads end. Where none says
    /// where it began, the mark it had.
    fn oldest_untold(&self) -> Option<i64> {
        if !self.untold() {
            return None;
        }
        (self.due.iter())
            .chain(self.reading.iter().map(|(_, pending)| pending))
            .chain(&self.cut_short)
            .map(|pending| pending.order)
            .filter(|order| *order > 0)
            .min()
            .or(self.from)
    }

    /// Whether an event waits for a read of its task that came before it.
    fn blocked(&self, heard: &sources::Heard) -> bool {
        // Until the stream reaches the present, an earlier event's read
        // may not have begun: one kept on disk waits for it.
        heard.order > 0
            && heard.event.source == activity::SOURCE
            && (!self.replay_over
                || (self.reading.iter().map(|(_, pending)| pending))
                    .chain(&self.cut_short)
                    .any(|pending| {
                        pending.order < heard.order
                            && heard.event.topic.as_deref() == Some(pending.task.as_str())
                    }))
    }

    /// Whether an event may be told now: it steers, its digest has
    /// passed since a note last told it, or it came due with others the
    /// note then had no room for.
    fn ready(&self, heard: &sources::Heard, now: Instant) -> bool {
        let event = &heard.event;
        let source = || {
            event.digest.is_none_or(|digest| {
                (self.told_sources.get(&event.source)).is_none_or(|at| now >= *at + digest)
            })
        };
        // A subscription's own digest takes its source's place for what
        // it hears, `0` too; one that says none goes by the source's.
        heard.due
            || event.steer
            || heard.subs.iter().any(|name| {
                let own = (self.subs.iter()).find(|sub| sub.name == *name && sub.digest.is_some());
                match own {
                    // `0` says it waits for none, its source's either.
                    Some(sub) => (sub.digest_span()).is_none_or(|digest| {
                        (self.told_subs.get(name)).is_none_or(|at| now >= *at + digest)
                    }),
                    None => source(),
                }
            })
            || (heard.subs.is_empty() && source())
    }

    /// Whether a digest holds the event till it is due: it steers not,
    /// and each subscription it came through waits for one, its own or
    /// its source's.
    fn digested(&self, heard: &sources::Heard) -> bool {
        let event = &heard.event;
        let waits = |name: &String| match (self.subs.iter())
            .find(|sub| sub.name == *name && sub.digest.is_some())
        {
            Some(sub) => sub.digest_span().is_some(),
            None => event.digest.is_some(),
        };
        !event.steer
            && match heard.subs.is_empty() {
                true => event.digest.is_some(),
                false => heard.subs.iter().all(waits),
            }
    }

    /// Tell the subscriber what waits, as a steer: it joins the running
    /// turn at its next round, or starts one. A note goes as soon as the
    /// last one landed, with all that may go then; what a digest holds
    /// waits for it, and once it is due all of it goes, in notes one after
    /// another, as Alertmanager tells a whole group at its interval. The
    /// note goes beside the stream, one at a time: what the daemon answers
    /// comes back to `answered`.
    fn wake(&mut self, client: &Arc<Client>, woken: &Woken) {
        let now = Instant::now();
        if self.sending.is_some() || self.refused(now) {
            return;
        }
        if self.resend.is_empty() && self.heard.is_empty() {
            return;
        }
        if self.overdue() {
            return;
        }
        // The note under way when the lookout stopped goes again first, as
        // it was: the daemon took it already, or takes it now.
        let sent = std::mem::take(&mut self.resend);
        if !sent.is_empty() {
            let unkept = self.unkept_sent.line(self.waiting, epoch_ms() as u64);
            let ready: Vec<&sources::Heard> = (self.heard.iter())
                .filter(|heard| self.ready(heard, now) && !self.blocked(heard))
                .collect();
            let prompt = sources::note(&sent, &ready, unkept.as_deref());
            return self.send_note(client, woken, sent, prompt);
        }
        // What is ready goes at once, unless a note went less than
        // `GROUP_INTERVAL` ago: then it gathers till then, or till
        // something steers. What a due digest let go follows its last
        // note as soon as that landed.
        let grouping = epoch_ms() < self.sent_ms + GROUP_INTERVAL.as_millis();
        let goes = |heard: &sources::Heard| self.ready(heard, now) && !self.blocked(heard);
        let any = match grouping {
            true => self
                .heard
                .iter()
                .any(|heard| (heard.event.steer || heard.due) && goes(heard)),
            false => self.heard.iter().any(goes),
        };
        if !any {
            return;
        }
        // What waits keeps its place: a task's events stay in the order
        // they happened, however their reads finished.
        let (ready, held): (Vec<_>, Vec<_>) = std::mem::take(&mut self.heard)
            .into_iter()
            .enumerate()
            .partition(|(_, heard)| self.ready(heard, now) && !self.blocked(heard));
        // A bounded note, always at least one event: the rest wait for the
        // next.
        let chosen = bounded(&ready);
        let (sent, rest): (Vec<_>, Vec<_>) =
            (ready.into_iter().enumerate()).partition(|(at, _)| chosen[*at]);
        let sent: Vec<sources::Heard> = sent.into_iter().map(|(_, (_, heard))| heard).collect();
        // What a due digest let go and the note had no room for goes in
        // the next, without waiting another window: its window counts
        // from the note it came due for.
        let mut rest: Vec<_> = (rest.into_iter())
            .map(|(_, (place, mut heard))| {
                heard.due |= self.digested(&heard);
                (place, heard)
            })
            .collect();
        // What was not kept is told with it, and again if it is refused;
        // what was ready and did not fit, as waiting for the next note.
        self.unkept_sent = std::mem::take(&mut self.unkept);
        let unkept = self.unkept_sent.line(self.waiting, epoch_ms() as u64);
        let left: Vec<&sources::Heard> = rest.iter().map(|(_, heard)| heard).collect();
        let prompt = sources::note(&sent, &left, unkept.as_deref());
        rest.extend(held);
        rest.sort_unstable_by_key(|(place, _)| *place);
        self.heard = rest.into_iter().map(|(_, heard)| heard).collect();
        self.per_follow = None;
        self.send_note(client, woken, sent, prompt);
    }

    /// Sends `sent` as one note, its request named by the events it tells.
    /// A note sent again after a restart, if the daemon took it before,
    /// answers `idempotency_conflict`, which counts as told.
    fn send_note(
        &mut self,
        client: &Arc<Client>,
        woken: &Woken,
        sent: Vec<sources::Heard>,
        prompt: String,
    ) {
        let prompt = trailed(prompt, &trailer());
        let key = note_key(&sent);
        let request_id = format!("lookout-{}", digest(&key.join(",")));
        let mut asked = json!({"bot": self.lead, "bot_id": self.lead_id, "prompt": prompt,
            "request_id": request_id, "delivery": "steer", "origin": ORIGIN});
        let quotes: Vec<Value> = (sent.iter())
            .filter_map(|heard| heard.event.quote.as_ref())
            .map(|(bot, message)| json!({"bot": bot, "message": message}))
            .collect();
        if !quotes.is_empty() {
            asked["quotes"] = json!(quotes);
        }
        // The digests that came due count from it once it lands, as an
        // Alertmanager group's interval counts from that group's own
        // notification and no other's: an event another follow let go
        // starts no window of the rest that hear it. What steers waits
        // for no digest, so it starts none's window again.
        (self.sourced_subs, self.sourced_sources) = self.came_due(&sent, Instant::now());
        self.charged = self.charges(sent.iter().flat_map(|heard| &heard.subs));
        self.sending = Some((sent, key));
        self.sent_ms = epoch_ms();
        self.keep();
        let (client, woken) = (client.clone(), woken.clone());
        let (lead, id) = (self.lead.clone(), self.id);
        tokio::spawn(async move {
            let submitted = client.request("submit", asked).await;
            let _ = woken
                .send((lead, id, submitted.map(drop).map_err(|e| e.code)))
                .await;
        });
    }

    /// What the daemon answered the note on its way.
    fn answered(&mut self, submitted: Result<(), String>) {
        let now = Instant::now();
        let Some((sent, key)) = self.sending.take() else {
            return;
        };
        match submitted {
            // Its connection dropped: nothing says the daemon refused it.
            // It waits again, as at a reconnect, which comes at once.
            Err(code) if code == DROPPED => {
                self.sending = Some((sent, key));
                self.reconnected();
            }
            // Words it could not quote, gone with their task or too long,
            // are named by their turns instead, and the note goes again.
            Err(code) if code.starts_with("quote_") => {
                // Nothing reached the subscriber: it goes again at once.
                self.sent_ms = 0;
                self.sourced(false);
                let mut back: Vec<sources::Heard> = sent;
                for heard in &mut back {
                    unquote(&mut heard.event);
                }
                back.append(&mut self.heard);
                self.heard = back;
                self.per_follow = None;
                self.unkept.merge(std::mem::take(&mut self.unkept_sent));
                self.write(&json!({"at_ms": epoch_ms(), "lead": self.lead, "unquoted": code}));
            }
            // The same news twice is one note: the daemon took it before,
            // so it was told then.
            Err(code) if code != "idempotency_conflict" => {
                self.sourced(false);
                let mut back = sent;
                back.append(&mut self.heard);
                self.heard = back;
                self.per_follow = None;
                self.unkept.merge(std::mem::take(&mut self.unkept_sent));
                self.write(&json!({"at_ms": epoch_ms(), "lead": self.lead, "wake_failed": code}));
                self.refused = Some(now);
            }
            submitted => {
                self.refused = None;
                self.sourced(true);
                // Each subscription counts the events it heard, and a steer
                // for it: one it set off, or one the source marked, which
                // steers for every subscription.
                let mut heard: Vec<(String, u64)> = Vec::new();
                let mut steered: Vec<&str> = Vec::new();
                for one in &sent {
                    for sub in &one.subs {
                        match heard.iter_mut().find(|(had, _)| had == sub) {
                            Some((_, n)) => *n += 1,
                            None => heard.push((sub.clone(), 1)),
                        }
                        let marked = one.event.steer && one.event.steer_by.is_none();
                        let own = (self.subs.iter().find(|had| had.name == *sub))
                            .and_then(|had| had.steer.as_ref())
                            .is_some_and(|steer| pattern::matches(steer, &one.event.fields));
                        if (marked || own) && !steered.contains(&sub.as_str()) {
                            steered.push(sub);
                        }
                    }
                }
                self.count(&key, &heard, &steered);
                self.spend(&key);
                self.unkept_sent = Unkept::default();
                told_commons(&crate::commons::who(&self.lead, self.lead_id), &sent);
                if submitted.is_ok() {
                    let request_id = format!("lookout-{}", digest(&key.join(",")));
                    self.write(&json!({"at_ms": epoch_ms(), "lead": self.lead, "woke": key,
                        "request_id": request_id, "waiting": self.heard.len(),
                        "read_ms": self.slowest_read.as_millis()}));
                    self.slowest_read = Duration::ZERO;
                }
            }
        }
        self.keep();
    }

    /// Its subscriptions are now `subs`: what only those gone heard goes
    /// with them, and one put in another's place under its name counts
    /// afresh.
    fn resubscribed(&mut self, subs: Vec<subs::Sub>) {
        let gone = gone(&self.subs, &subs);
        // A note under way told what those gone heard: once it lands, it
        // counts for none of them, nor for one put in another's place.
        if let Some((sent, ..)) = &mut self.sending {
            for heard in sent {
                heard.subs.retain(|name| !gone.contains(name));
            }
        }
        self.told_subs.retain(|name, _| !gone.contains(name));
        // What it keeps names its subscriptions: written again when they
        // changed, not when a reconnect read the same again.
        if subs != self.subs {
            self.keep();
        }
        self.subs = subs;
        self.watch_quiet();
        self.counting();
    }

    /// Each subscription with a quiet watches from when it came, or as it
    /// did; one gone no longer does.
    fn watch_quiet(&mut self) {
        let id = self.lead_id;
        let watched: Vec<(String, Duration)> = (self.subs.iter())
            .filter_map(|sub| Some((sub.identity(id), sub.quiet_span()?)))
            .collect();
        self.quiet
            .retain(|identity, _| watched.iter().any(|(id, _)| id == identity));
        let now = Instant::now();
        for (identity, span) in watched {
            self.quiet.entry(identity).or_insert((now, false, span));
        }
    }

    /// The note landed, under `key`: each subscription it charged that
    /// lasts so many notes has one fewer to go, once however often that
    /// note is sent, and one with none left ends, as an automation does
    /// after its `--runs`.
    fn spend(&mut self, key: &[String]) {
        let request = format!("lookout-{}", digest(&key.join(",")));
        let mut spent = false;
        for counter in std::mem::take(&mut self.charged) {
            let Some(sub) = self.subs.iter().find(|sub| sub.counter() == counter) else {
                continue;
            };
            let (Some(runs), sub) = (sub.runs, sub.clone()) else {
                continue;
            };
            let told = self.runs_told.entry(counter.clone()).or_default();
            if told.contains(&request) {
                continue;
            }
            spent = true;
            told.push(request.clone());
            if told.len() as u64 >= runs {
                self.runs_told.remove(&counter);
                if !self.ended.contains(&sub) {
                    self.ended.push(sub);
                }
            }
        }
        if spent {
            self.keep();
        }
    }

    /// The connection dropped: the answer under way is lost with it, so
    /// what its note carried waits again, as when one is refused.
    fn reconnected(&mut self) {
        self.sent_ms = 0;
        if let Some((mut sent, _)) = self.sending.take() {
            self.sourced(false);
            sent.append(&mut self.heard);
            self.heard = sent;
            self.per_follow = None;
            self.unkept.merge(std::mem::take(&mut self.unkept_sent));
        }
    }

    /// The digests that came due for a note of `sent` at `now`: each
    /// subscription with a digest of its own that has passed since a note
    /// last told what it held, and each source whose digest has passed,
    /// for events that go by it (through a subscription with none of its
    /// own, or none at all). One that has not passed let none of them go:
    /// they went by another's, which its window does not count from.
    fn came_due(&self, sent: &[sources::Heard], now: Instant) -> (Vec<String>, Vec<String>) {
        let (mut subs, mut by_source): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for heard in sent.iter().filter(|heard| !heard.event.steer) {
            let event = &heard.event;
            let mut sourced = heard.subs.is_empty();
            for name in &heard.subs {
                match (self.subs.iter()).find(|sub| sub.name == *name && sub.digest.is_some()) {
                    Some(sub) => {
                        let passed = (sub.digest_span()).is_some_and(|digest| {
                            (self.told_subs.get(name)).is_none_or(|at| now >= *at + digest)
                        });
                        if passed && !subs.contains(name) {
                            subs.push(name.clone());
                        }
                    }
                    None => sourced = true,
                }
            }
            let passed = event.digest.is_some_and(|digest| {
                (self.told_sources.get(&event.source)).is_none_or(|at| now >= *at + digest)
            });
            if sourced && passed && !by_source.contains(&event.source) {
                by_source.push(event.source.clone());
            }
        }
        (subs, by_source)
    }

    /// The note landed, `told` if the daemon took it: the digests that
    /// came due for it count from now, or from the note before.
    fn sourced(&mut self, told: bool) {
        let now = Instant::now();
        let subs = std::mem::take(&mut self.sourced_subs);
        let by_source = std::mem::take(&mut self.sourced_sources);
        if told {
            self.told_subs
                .extend(subs.into_iter().map(|sub| (sub, now)));
            self.told_sources
                .extend(by_source.into_iter().map(|source| (source, now)));
        }
    }

    /// Events still waiting, told through the subscriptions that hear
    /// them now: a source no longer heard is dropped.
    fn rehear(&mut self) {
        let mut changed = false;
        let mut rehear = |held: &mut Vec<sources::Heard>, lookout: &Self| {
            held.retain_mut(|heard| {
                let subs = lookout.hearing(&heard.event);
                // Dropped is a change too, though it was read back from
                // the file with no subscriptions named.
                let kept = !subs.is_empty();
                changed |= !kept || subs != heard.subs;
                heard.subs = subs;
                kept
            });
        };
        let mut heard = std::mem::take(&mut self.heard);
        rehear(&mut heard, self);
        self.heard = heard;
        self.per_follow = None;
        let mut resend = std::mem::take(&mut self.resend);
        rehear(&mut resend, self);
        self.resend = resend;
        // Written again only when what it holds changed: a reconnect reads
        // every subscription again, and most hear just what they did.
        if changed {
            self.keep();
        }
    }

    /// What waits to be told, or when each source was last told, has
    /// changed: written on the next tick, off the event loop.
    fn keep(&mut self) {
        self.dirty = self.held.is_some();
    }

    /// What waits to be told, and when each source was last told, as its
    /// file should hold it: none waiting, no file. Taken on the loop as
    /// clones (an event's fields are shared, not copied) and encoded by
    /// the writer, which never encodes one a newer body replaced.
    fn kept(&self) -> Option<(PathBuf, held::Body)> {
        let path = self.held.clone()?;
        let sending: Vec<sources::Heard> = match &self.sending {
            Some((sent, ..)) => sent.clone(),
            None => self.resend.clone(),
        };
        let (unkept, unkept_sending) = (&self.unkept, &self.unkept_sent);
        if self.heard.is_empty()
            && unkept.count == 0
            && unkept_sending.count == 0
            && sending.is_empty()
            && self.told_sources.is_empty()
            && self.told_subs.is_empty()
            && self.runs_told.is_empty()
        {
            return Some((path, held::Body::Gone));
        }
        let (now, epoch) = (Instant::now(), epoch_ms());
        let at_ms = |times: &HashMap<String, Instant>| -> serde_json::Map<String, Value> {
            (times.iter())
                .map(|(name, at)| {
                    let ago = now.duration_since(*at).as_millis();
                    (name.clone(), json!(epoch.saturating_sub(ago) as u64))
                })
                .collect()
        };
        let (told, told_subs) = (at_ms(&self.told_sources), at_ms(&self.told_subs));
        let (lead_id, events) = (self.lead_id, self.heard.clone());
        let runs_told = (!self.runs_told.is_empty()).then(|| json!(self.runs_told));
        let unkept = (unkept.count > 0).then(|| unkept.to_json());
        let unkept_sending = (unkept_sending.count > 0).then(|| unkept_sending.to_json());
        Some((
            path,
            held::Body::later(move || {
                // A task's event keeps its place in the daemon's stream, so
                // one read again after a restart is still told before it.
                let json = |heard: &sources::Heard| {
                    let mut kept = heard.event.to_json();
                    if heard.order > 0 {
                        kept["order"] = json!(heard.order);
                    }
                    // One a digest let go still goes without waiting another.
                    if heard.due {
                        kept["due"] = json!(true);
                    }
                    kept
                };
                let sending: Vec<Value> = sending.iter().map(json).collect();
                let events: Vec<Value> = events.iter().map(json).collect();
                let mut body = json!({"bot_id": lead_id, "sending": sending,
                    "events": events, "told": told});
                // Only when a subscription's own digest told something, so
                // a file reads as it did before there were any.
                if !told_subs.is_empty() {
                    body["told_subs"] = json!(told_subs);
                }
                if let Some(runs_told) = runs_told {
                    body["runs_told"] = runs_told;
                }
                // What the note under way says was not kept stays with it,
                // so the note sent again says the same.
                if let Some(unkept) = unkept {
                    body["unkept"] = unkept;
                }
                if let Some(unkept_sending) = unkept_sending {
                    body["unkept_sending"] = unkept_sending;
                }
                body.to_string().into_bytes()
            }),
        ))
    }

    /// Hands what changed to the writer, once a tick.
    fn flush(&mut self) {
        if std::mem::take(&mut self.dirty)
            && let Some((path, body)) = self.kept()
        {
            held::write(path, body);
        }
        if std::mem::take(&mut self.counts_dirty)
            && let Some(path) = &self.counts_file
        {
            let body = match self.counts.is_empty() {
                true => held::Body::Gone,
                false => held::Body::Bytes(self.counts.to_json().to_string().into_bytes()),
            };
            held::write(path.clone(), body);
        }
    }

    /// The subscriber is gone or subscribed to nothing: what waited for it
    /// is no one's.
    fn unheld(&self) {
        if let Some(path) = &self.held {
            held::write(path.clone(), held::Body::Gone);
        }
        if let Some(path) = &self.counts_file {
            held::write(path.clone(), held::Body::Gone);
        }
    }

    /// What a lookout of this subscriber kept untold before, read back once
    /// it is watched again; one kept for another bot of its name is dropped.
    fn restore(&mut self, path: PathBuf) {
        let kept: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        self.held = Some(path);
        if kept.is_null() || kept["bot_id"] != json!(self.lead_id) {
            self.keep();
            return;
        }
        let (now, epoch) = (Instant::now(), epoch_ms());
        let read = |key: &str| -> Vec<(String, Instant)> {
            (kept[key].as_object().into_iter().flatten())
                .filter_map(|(name, at)| {
                    let ago = epoch.saturating_sub(u128::from(at.as_u64().unwrap_or(0)));
                    let ago = Duration::from_millis(ago.min(u128::from(u32::MAX)) as u64);
                    Some((name.clone(), now.checked_sub(ago)?))
                })
                .collect()
        };
        self.told_sources.extend(read("told"));
        self.told_subs.extend(read("told_subs"));
        self.runs_told
            .extend(
                (kept["runs_told"].as_object().into_iter().flatten()).map(|(sub, told)| {
                    let told = (told.as_array().into_iter().flatten())
                        .filter_map(|request| request.as_str().map(str::to_owned));
                    (sub.clone(), told.collect())
                }),
            );
        let heard = |key: &str| -> Vec<sources::Heard> {
            (kept[key].as_array().into_iter().flatten())
                .filter_map(|kept| {
                    Some(sources::Heard {
                        event: sources::Event::from_json(kept)?,
                        subs: Vec::new(),
                        order: kept["order"].as_i64().unwrap_or(0),
                        due: kept["due"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        };
        self.heard = heard("events");
        self.resend = heard("sending");
        self.unkept = Unkept::from_json(&kept["unkept"]);
        self.unkept_sent = Unkept::from_json(&kept["unkept_sending"]);
        self.rehear();
    }

    /// Whether an event with this one's source and ID waits already, or
    /// is on its way: a source that read it again after a crash, before
    /// its cursor moved, says it again.
    fn holds(&self, event: &sources::Event) -> bool {
        let Some(id) = event.id.as_deref() else {
            return false;
        };
        let sending = self.sending.iter().flat_map(|(sent, ..)| sent);
        (self.heard.iter().chain(&self.resend).chain(sending)).any(|heard| {
            heard.event.source == event.source && heard.event.id.as_deref() == Some(id)
        })
    }

    /// The last note was refused lately: even a steer waits the gap after.
    fn refused(&self, now: Instant) -> bool {
        self.refused
            .is_some_and(|at| now.duration_since(at) < WAKE_GAP)
    }

    fn write(&self, line: &Value) {
        if let Some(path) = &self.log {
            append(path, line);
        }
    }
}

/// What keys a note: each event it tells, by source, ID and when the
/// lookout read it.
fn note_key(sent: &[sources::Heard]) -> Vec<String> {
    (sent.iter())
        .map(|heard| {
            let event = &heard.event;
            match (event.source == activity::SOURCE, event.id.as_deref()) {
                // A task's event is named by its task, turn and kind, as
                // the stream says it again after a restart.
                (true, Some(id)) => format!("{}/{id}", event.source),
                (_, id) => {
                    let id = id.unwrap_or_default();
                    format!("{}/{id}/{}/{}", event.source, event.at_ms, event.seq)
                }
            }
        })
        .collect()
}

/// Which of the ready events, in the order they wait, the next note
/// carries: those that steer first, each with what waits before it in
/// its task, then the rest in order while they fit; never more than a
/// note holds, but always one.
fn bounded(ready: &[(usize, sources::Heard)]) -> Vec<bool> {
    let mut chosen = vec![false; ready.len()];
    let (mut bytes, mut quotes) = (0, 0);
    fn task(heard: &sources::Heard) -> Option<Option<&str>> {
        (heard.event.source == activity::SOURCE).then_some(heard.event.topic.as_deref())
    }
    let mut add = |chosen: &mut [bool], group: &[usize]| {
        let more: usize = group.iter().map(|at| sources::bytes(&ready[*at].1)).sum();
        let quoted: usize = (group.iter())
            .map(|at| usize::from(ready[*at].1.event.quote.is_some()))
            .sum();
        // Only a lone event goes past the bounds, so a note is never empty.
        let alone = group.len() == 1 && !chosen.contains(&true);
        if !alone && (bytes + more > sources::NOTE_BYTES || quotes + quoted > sources::NOTE_QUOTES)
        {
            return false;
        }
        (bytes, quotes) = (bytes + more, quotes + quoted);
        for at in group {
            chosen[*at] = true;
        }
        true
    };
    for (at, (_, heard)) in ready.iter().enumerate() {
        if !heard.event.steer {
            continue;
        }
        let group: Vec<usize> = (0..=at)
            .filter(|before| {
                !chosen[*before]
                    && (*before == at
                        || task(heard).is_some() && task(&ready[*before].1) == task(heard))
            })
            .collect();
        if !add(&mut chosen, &group) {
            // Too much waits before it in its task: what fits goes, in
            // order, and the steer follows in a later note.
            for at in group {
                if !add(&mut chosen, &[at]) {
                    break;
                }
            }
            break;
        }
    }
    for at in 0..ready.len() {
        if !chosen[at] && !add(&mut chosen, &[at]) {
            break;
        }
    }
    chosen
}

/// An event whose quote the daemon refused: it names the person's
/// message instead.
fn unquote(event: &mut sources::Event) {
    if let Some((bot, message)) = event.quote.take() {
        event.text = format!("(their words are in {bot}/{message}, which could not be quoted)");
    }
}

/// The one thread that writes what lookouts hold, so a write and its
/// syncs never hold up the event loop. What waits for it is a mailbox
/// keyed by file, as a keyed mailbox keeps a state topic's latest: a newer
/// body for a file takes the place of one not yet written, so what waits
/// is at most one body a file, however slow the disk, and one replaced is
/// never encoded.
mod held {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Condvar, Mutex, OnceLock};

    /// What is called once the writes handed over before it are done:
    /// whether every file of its store holds what it was last handed.
    type Then = Box<dyn FnOnce(bool) + Send>;

    /// What a file is to hold.
    pub enum Body {
        /// No file.
        Gone,
        Bytes(Vec<u8>),
        /// Encoded by the writer, only if no newer body replaced it first.
        Later(Box<dyn FnOnce() -> Vec<u8> + Send>),
    }

    impl Body {
        pub fn later(encode: impl FnOnce() -> Vec<u8> + Send + 'static) -> Self {
            Body::Later(Box::new(encode))
        }

        fn bytes(self) -> Option<Vec<u8>> {
            match self {
                Body::Gone => None,
                Body::Bytes(bytes) => Some(bytes),
                Body::Later(encode) => Some(encode()),
            }
        }
    }

    /// What waits for the writer: each file's newest body, lines to append
    /// to logs, and what to call once they are written, with the store each
    /// asks about.
    #[derive(Default)]
    struct Mailbox {
        writes: HashMap<PathBuf, Body>,
        appends: Vec<(PathBuf, serde_json::Value)>,
        done: Vec<(PathBuf, Then)>,
        /// What to call once the writes before it are done, only the newest
        /// for each key: by key, with its store.
        newest: HashMap<PathBuf, (PathBuf, Then)>,
    }

    fn mailbox() -> &'static (Mutex<Mailbox>, Condvar) {
        static MAILBOX: OnceLock<(Mutex<Mailbox>, Condvar)> = OnceLock::new();
        MAILBOX.get_or_init(|| {
            std::thread::spawn(|| {
                let (mailbox, wake) = mailbox();
                // Writes that failed, tried again with the next, unless a
                // newer body for the file came since.
                let mut failed: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
                loop {
                    let Mailbox {
                        writes,
                        appends,
                        done,
                        newest,
                    } = {
                        let mut waiting = mailbox.lock().unwrap_or_else(|e| e.into_inner());
                        while waiting.writes.is_empty()
                            && waiting.appends.is_empty()
                            && waiting.done.is_empty()
                            && waiting.newest.is_empty()
                        {
                            waiting = wake.wait(waiting).unwrap_or_else(|e| e.into_inner());
                        }
                        std::mem::take(&mut *waiting)
                    };
                    for path in writes.keys() {
                        failed.remove(path);
                    }
                    let writes = (writes.into_iter())
                        .map(|(path, body)| (path, body.bytes()))
                        .chain(failed.drain())
                        .collect::<Vec<_>>();
                    for (path, body) in writes {
                        if !lands(&path, body.as_deref()) {
                            failed.insert(path, body);
                        }
                    }
                    if !appends.is_empty() {
                        let mut batched: Vec<(PathBuf, Vec<u8>)> = Vec::new();
                        for (path, line) in appends {
                            let buf = match batched.iter_mut().find(|(had, _)| *had == path) {
                                Some((_, buf)) => buf,
                                None => {
                                    batched.push((path, Vec::new()));
                                    &mut batched.last_mut().expect("pushed").1
                                }
                            };
                            let _ = serde_json::to_writer(&mut *buf, &line);
                            buf.push(b'\n');
                        }
                        for (path, bytes) in batched {
                            use std::io::Write;
                            use std::os::unix::fs::OpenOptionsExt;
                            // Owner-only when new, as the store it sits
                            // beside: it carries what bots said.
                            if let Ok(mut file) = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .mode(0o600)
                                .open(&path)
                            {
                                let _ = file.write_all(&bytes);
                            }
                        }
                    }
                    // Another store's write failing is not this one's: one
                    // process holds one store, but tests hold many at once.
                    for (store, then) in newest.into_values().chain(done) {
                        let store = store.as_os_str().as_encoded_bytes();
                        then(
                            !failed
                                .keys()
                                .any(|path| path.as_os_str().as_encoded_bytes().starts_with(store)),
                        );
                    }
                }
            });
            (Mutex::new(Mailbox::default()), Condvar::new())
        })
    }

    /// Whether the file holds `body` now, or is gone for none.
    fn lands(path: &std::path::Path, body: Option<&[u8]>) -> bool {
        match body {
            None => match std::fs::remove_file(path) {
                Ok(()) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            },
            Some(body) => {
                if let Some(dir) = path.parent() {
                    let _ = super::make_dir(dir);
                }
                agent_client::files::replace_mode(path, body, 0o600).is_ok()
            }
        }
    }

    /// Hand the writer `body` for the file at `path`, in place of one it
    /// has not written yet.
    pub fn write(path: PathBuf, body: Body) {
        let (mailbox, wake) = mailbox();
        let replaced = {
            let mut waiting = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            waiting.writes.insert(path, body)
        };
        wake.notify_one();
        // Let go of outside the lock.
        drop(replaced);
    }

    /// Append one JSON line to `path` off the event loop, coalescing bursts
    /// for the same file into a single write.
    pub fn append(path: PathBuf, line: serde_json::Value) {
        let (mailbox, wake) = mailbox();
        {
            let mut waiting = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            waiting.appends.push((path, line));
        }
        wake.notify_one();
    }

    /// Calls `then` once every write handed over before it is done, with
    /// whether each file of `store`, named beside it, holds what it was
    /// last handed.
    pub fn then(store: PathBuf, then: impl FnOnce(bool) + Send + 'static) {
        let (mailbox, wake) = mailbox();
        let mut waiting = mailbox.lock().unwrap_or_else(|e| e.into_inner());
        waiting.done.push((store, Box::new(then)));
        drop(waiting);
        wake.notify_one();
    }

    /// As `then`, in place of the one under `key` still waiting, if any:
    /// handed after it, it is called after the writes that one waited on.
    pub fn then_newest(store: PathBuf, key: PathBuf, then: impl FnOnce(bool) + Send + 'static) {
        let (mailbox, wake) = mailbox();
        let replaced = {
            let mut waiting = mailbox.lock().unwrap_or_else(|e| e.into_inner());
            waiting.newest.insert(key, (store, Box::new(then)))
        };
        wake.notify_one();
        // Let go of outside the lock.
        drop(replaced);
    }

    /// Wait for every write and append handed over before it, bounded by
    /// `timeout` when given.
    pub fn flush(timeout: Option<std::time::Duration>) {
        let (tell, told) = std::sync::mpsc::channel();
        then(PathBuf::new(), move |_| {
            let _ = tell.send(());
        });
        match timeout {
            Some(limit) => {
                let _ = told.recv_timeout(limit);
            }
            None => {
                let _ = told.recv();
            }
        }
    }

    /// The bodies waiting for the writer, for a test to see they stay one
    /// a file.
    #[cfg(test)]
    pub fn waiting(store: &std::path::Path) -> usize {
        let waiting = mailbox().0.lock().unwrap_or_else(|e| e.into_inner());
        (waiting.writes.keys())
            .filter(|path| path.starts_with(store))
            .count()
    }

    /// What waits to be called once its writes are done, of `store`.
    #[cfg(test)]
    pub fn calls_waiting(store: &std::path::Path) -> usize {
        let waiting = mailbox().0.lock().unwrap_or_else(|e| e.into_inner());
        (waiting.done.iter().map(|(of, _)| of))
            .chain(waiting.newest.values().map(|(of, _)| of))
            .filter(|of| *of == store)
            .count()
    }

    /// Waits for every write handed over before it.
    #[cfg(test)]
    pub fn written() {
        flush(None);
    }
}

/// The subscriptions of `had` that `now` no longer holds, by name: one
/// put in another's place under its name ends the one before, so what
/// that heard is not the new one's to tell.
fn gone(had: &[subs::Sub], now: &[subs::Sub]) -> Vec<String> {
    (had.iter())
        .filter(|had| !now.contains(had))
        .map(|had| had.name.clone())
        .collect()
}

/// One line of the lookout's own log on its output, with when it
/// happened: what a lag, a disconnect or a source did is read in time.
pub(crate) fn say(mut line: Value) {
    line["at_ms"] = json!(epoch_ms() as u64);
    println!("{line}");
}

fn epoch_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// The commons posts a note told `lead` (as `commons::who` names it)
/// count as shown to it, as a read does, so its reply after them is
/// posted at once: each event's id is `THREAD/N`, its Nth post from 0.
fn told_commons(lead: &str, sent: &[sources::Heard]) {
    let mut told: Vec<(String, Vec<usize>)> = Vec::new();
    for heard in sent {
        let event = &heard.event;
        if event.source != agent_client::config::COMMONS_SOURCE {
            continue;
        }
        let Some((thread, n)) = (event.id.as_deref())
            .and_then(|id| id.rsplit_once('/'))
            .and_then(|(thread, n)| Some((thread, n.parse::<usize>().ok()?)))
        else {
            continue;
        };
        match told.iter_mut().find(|(had, _)| had == thread) {
            Some((_, posts)) => posts.push(n),
            None => told.push((thread.to_owned(), vec![n])),
        }
    }
    let Some(home) = (!told.is_empty())
        .then(|| std::env::var_os("HOME"))
        .flatten()
    else {
        return;
    };
    // The commons' lock and its file's write wait on other agents' posts
    // and the disk, so they run beside the lookout's loop, never in it.
    let lead = lead.to_owned();
    let mark = move || {
        for (thread, posts) in told {
            crate::commons::told(Path::new(&home), &lead, &thread, &posts);
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(mark)),
        Err(_) => mark(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_note_ends_with_the_trailer_the_config_names_and_none_when_empty() {
        assert_eq!(
            trailed("[slack · ana]\nlunch?".into(), "Reply when it is urgent."),
            "[slack · ana]\nlunch?\n[lookout]\nReply when it is urgent."
        );
        assert_eq!(
            trailed("[slack · ana]\nlunch?".into(), ""),
            "[slack · ana]\nlunch?"
        );
        assert_eq!(
            trailed("[slack · ana]\nlunch?".into(), " \n"),
            "[slack · ana]\nlunch?"
        );
    }

    /// `prompt` untimed, without the trailer that ends every note, which
    /// it checks is there.
    fn told(prompt: &str) -> String {
        let untimed = sources::untimed(prompt);
        let trailer = format!("\n[lookout]\n{}", agent_client::config::LOOKOUT_TRAILER);
        match untimed.strip_suffix(&trailer) {
            Some(note) => note.to_owned(),
            None => panic!("no trailer: {untimed}"),
        }
    }

    /// A carried-out call whose cut arguments a lookout reads whole, as
    /// its pending event of the agent source: the event it builds.
    async fn cut_read(client: &Client, name: &str, whole: &str) -> Option<sources::Event> {
        let mut activity = activity::Activity::new("calc.lead");
        let started = json!({"event": "tool_started", "bot": "calc.quick", "turn": 2, "data": {
            "name": name, "call_id": "c9",
            "arguments": whole[..2048], "arguments_truncated": true}});
        assert!(activity.event(&started, None, 1).is_empty());
        let completed = json!({"event": "tool_completed", "bot": "calc.quick", "turn": 2,
            "data": {"call_id": "c9"}});
        let mut outs = activity.event(&completed, None, 2);
        let Some(activity::Out::Read(pending)) = outs.pop() else {
            panic!("a read owed")
        };
        assert!(outs.is_empty());
        assert_eq!(
            pending.kind,
            activity::Kind::Cut {
                call: "c9".into(),
                name: name.into()
            }
        );
        let read = read(client, &pending).await;
        activity::built("calc.lead", &pending, read)
    }

    #[tokio::test]
    async fn a_long_margin_call_is_read_whole_for_its_note_s_id() {
        // The id after a long text, as a model may write it.
        let whole = format!(r#"{{"markdown": "{}", "id": "results"}}"#, "x".repeat(3000));
        let kept = whole.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_nodes") => json!({"nodes": [{"node": 5}]}),
            _ => json!({"items": [{"node": 5, "item": {"type": "function_call",
                "call_id": "c9", "name": crate::margin::TOOL, "arguments": kept}}]}),
        })
        .await;
        let event = cut_read(&client, crate::margin::TOOL, &whole)
            .await
            .unwrap();
        assert_eq!(event.fields["type"], "margin");
        assert_eq!(event.fields["id"], "results");
        assert_eq!(event.text, "calc.quick/results");
        // Not read in time, a note it cannot name is no event.
        let pending = activity::Pending {
            task: "calc.quick".into(),
            maker: None,
            turn: 2,
            order: 2,
            kind: activity::Kind::Cut {
                call: "c9".into(),
                name: crate::margin::TOOL.into(),
            },
        };
        assert!(activity::built("calc.lead", &pending, unread(&pending)).is_none());
    }

    #[tokio::test]
    async fn a_completed_turn_s_reply_is_read_in_one_request() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            kept.lock().unwrap().push(request["op"].as_str().unwrap_or_default().to_owned());
            match (request["op"].as_str(), request["nodes"][0].as_i64()) {
                (Some("history_nodes"), _) => {
                    json!({"nodes": [{"node": 41, "turn": 4}, {"node": 40, "turn": 4}]})
                }
                (_, Some(42)) => json!({"items": [{"node": 42, "item": {"type": "message",
                    "role": "assistant", "content": [{"type": "output_text", "text": "Fixed avg."}]}}]}),
                _ => json!({"items": [{"node": 41, "item": {"type": "message",
                    "role": "assistant", "content": [{"type": "output_text", "text": "Earlier."}]}}]}),
            }
        })
        .await;
        let read = reply_text(&client, "calc.fix", 4, Some(42), true).await;
        assert_eq!(read.as_deref(), Some("Fixed avg."));
        assert_eq!(*asked.lock().unwrap(), ["history_items"]);
        // A turn that failed may end anywhere: its turn's nodes are looked
        // through, as before.
        asked.lock().unwrap().clear();
        let read = reply_text(&client, "calc.fix", 4, Some(41), false).await;
        assert_eq!(read.as_deref(), Some("Earlier."));
        assert_eq!(*asked.lock().unwrap(), ["history_nodes", "history_items"]);
    }

    /// A turn that wrote a long text, called a tool, then ended on an empty
    /// message completed with no words: its earlier text is not its reply.
    /// One that failed after the same text keeps it, its last words.
    #[tokio::test]
    async fn a_completed_turn_that_ends_on_an_empty_message_replies_nothing() {
        let long = "x".repeat(100_000);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = asked.clone();
        let client = crate::tests::daemon_answering(move |request| {
            kept.lock()
                .unwrap()
                .push(request["op"].as_str().unwrap_or_default().to_owned());
            let item = |node: i64| match node {
                40 => json!({"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": long}]}),
                41 => json!({"type": "function_call", "call_id": "c1", "name": "shell",
                    "arguments": "{}"}),
                42 => json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
                44 => json!({"type": "reasoning", "summary": []}),
                _ => json!({"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": ""}]}),
            };
            match request["op"].as_str() {
                Some("history_nodes") => json!({"nodes": [{"node": 43, "turn": 4},
                    {"node": 42, "turn": 4}, {"node": 41, "turn": 4}, {"node": 40, "turn": 4}]}),
                _ => {
                    let nodes = (request["nodes"].as_array().into_iter().flatten())
                        .filter_map(Value::as_i64)
                        .map(|node| json!({"node": node, "item": item(node)}));
                    json!({"items": nodes.collect::<Vec<_>>()})
                }
            }
        })
        .await;
        let read = reply_text(&client, "calc.fix", 4, Some(43), true).await;
        assert_eq!(read.as_deref(), Some(""));
        assert_eq!(*asked.lock().unwrap(), ["history_items"]);
        // A turn whose last call wrote only reasoning reads the same.
        let read = reply_text(&client, "calc.fix", 4, Some(44), true).await;
        assert_eq!(read.as_deref(), Some(""));
        // A turn that failed may end anywhere: its last words are its own.
        let read = reply_text(&client, "calc.fix", 4, None, false).await;
        assert_eq!(read.map(|text| text.len()), Some(100_000));
    }

    #[tokio::test]
    async fn a_reply_that_shows_nothing_reads_as_no_words() {
        let client = crate::tests::daemon_answering(move |request| {
            match request["op"].as_str() {
                Some("history_nodes") => json!({"nodes": [{"node": 42, "turn": 4}]}),
                _ => json!({"items": [{"node": 42, "item": {"type": "message",
                    "role": "assistant", "content": [{"type": "output_text", "text": "\u{200B}"}]}}]}),
            }
        })
        .await;
        for completed in [true, false] {
            let read = reply_text(&client, "calc.fix", 4, Some(42), completed).await;
            assert_eq!(read.as_deref(), Some(""), "completed: {completed}");
        }
    }

    #[tokio::test]
    async fn a_long_ask_call_is_read_whole_for_its_lead() {
        let whole = json!({"question": "Ship?", "why": "x".repeat(3000), "recommended": 1,
            "reason": "r", "options": [{"label": "Yes", "explanation": "a"},
                {"label": "No", "explanation": "b"}]})
        .to_string();
        let kept = whole.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_nodes") => json!({"nodes": [{"node": 5}]}),
            _ => json!({"items": [{"node": 5, "item": {"type": "function_call",
                "call_id": "c9", "name": crate::asks::TOOL, "arguments": kept}}]}),
        })
        .await;
        let event = cut_read(&client, crate::asks::TOOL, &whole).await.unwrap();
        assert_eq!(event.fields["type"], "question");
        assert_eq!(event.text, "Ship?\n1 Yes (recommended) · 2 No");
        assert!(event.steer);
        // Not read in time, it is told without its words.
        let pending = activity::Pending {
            task: "calc.quick".into(),
            maker: None,
            turn: 2,
            order: 2,
            kind: activity::Kind::Cut {
                call: "c9".into(),
                name: crate::asks::TOOL.into(),
            },
        };
        let event = activity::built("calc.lead", &pending, unread(&pending)).unwrap();
        assert_eq!(
            (event.fields["type"].as_str(), event.text.as_str()),
            (Some("question"), "")
        );
        assert_eq!(event.id.as_deref(), Some("calc.quick/2/question/c9"));
    }

    /// A cut call a lookout hears is read as any other read, beside the
    /// stream, once it is carried out; the events of its task after it
    /// wait for it, and those of other tasks go on.
    #[test]
    fn a_cut_call_is_read_beside_the_stream_and_holds_only_its_own_task() {
        let mut lookout = seated();
        let cut = |bot: &str, turn: i64, cursor: i64, call: &str| {
            let started = json!({"name": crate::asks::TOOL, "call_id": call,
                "arguments": format!("{{\"question\": \"{}", "x".repeat(2040)),
                "arguments_truncated": true});
            vec![
                at(ev(bot, turn, "tool_started", started), cursor),
                at(
                    ev(bot, turn, "tool_completed", json!({"call_id": call})),
                    cursor + 1,
                ),
            ]
        };
        for event in cut("calc.fix", 1, 10, "c9") {
            lookout.event(&event, None);
        }
        // A call that failed is no question, and nothing to read.
        let failed = json!({"call_id": "c8", "failed": true});
        for event in [
            at(
                ev(
                    "calc.fix",
                    1,
                    "tool_started",
                    json!({"name": crate::asks::TOOL,
                "call_id": "c8", "arguments": "{", "arguments_truncated": true}),
                ),
                12,
            ),
            at(ev("calc.fix", 1, "tool_completed", failed), 13),
        ] {
            lookout.event(&event, None);
        }
        let kinds: Vec<_> = lookout.due.iter().map(|due| due.kind.clone()).collect();
        assert_eq!(
            kinds,
            [activity::Kind::Cut {
                call: "c9".into(),
                name: crate::asks::TOOL.into()
            }]
        );
        // Being read: the task's next event waits for it.
        let owed = std::mem::take(&mut lookout.due);
        let started = Instant::now();
        lookout.reading.push((started, owed[0].clone()));
        let finished = json!({"status": "completed"});
        lookout.event(&at(ev("calc.fix", 1, "turn_finished", finished), 14), None);
        read_due(&mut lookout, says("done"));
        assert_eq!(lookout.heard.len(), 1);
        assert!(lookout.blocked(&lookout.heard[0]));
        // The question is told before the task's end, in the order they
        // happened.
        let asked = json!({"question": "Ship?"}).to_string();
        lookout.read(started, &owed[0], activity::Read::Cut(Some(asked)));
        let ids: Vec<&str> = (lookout.heard.iter())
            .filter_map(|heard| heard.event.id.as_deref())
            .collect();
        assert_eq!(ids, ["calc.fix/1/question/c9", "calc.fix/1/ended"]);
        assert!(!lookout.heard.iter().any(|heard| lookout.blocked(heard)));
    }

    /// How a stand-in daemon answers a request.
    enum Answer {
        Now(Value),
        /// The connection drops, as when the daemon lets it go.
        Drop,
    }

    /// A stand-in daemon on `socket` taking any number of connections:
    /// each answers its requests one at a time, in order, as the daemon
    /// serves a session; each request goes to `seen` with its connection's
    /// number first. One for the bot `slow` waits for a permit of `gate`.
    fn standing(
        socket: &Path,
        seen: tokio::sync::mpsc::UnboundedSender<(usize, Value)>,
        gate: Arc<tokio::sync::Semaphore>,
        answer: impl Fn(&Value) -> Answer + Send + Sync + 'static,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            let mut connections = 0;
            while let Ok((stream, _)) = listener.accept().await {
                connections += 1;
                let (number, seen, gate, answer) =
                    (connections, seen.clone(), gate.clone(), answer.clone());
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    let _ = write.write_all(format!("{ready}\n").as_bytes()).await;
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let _ = seen.send((number, request.clone()));
                        if request["bot"] == "slow" {
                            gate.acquire().await.unwrap().forget();
                        }
                        let result = match answer(&request) {
                            Answer::Now(result) => result,
                            Answer::Drop => return,
                        };
                        let answer = json!({"id": request["id"], "result": result});
                        let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
                    }
                });
            }
        });
    }

    /// A folder of its own for a test's sockets and store.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lookout-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The history a stand-in keeps: one call, `c9`, an ask whose
    /// arguments are `whole`.
    fn history(whole: String) -> impl Fn(&Value) -> Answer + Send + Sync + 'static {
        move |request| match request["op"].as_str() {
            Some("history_nodes") => Answer::Now(json!({"nodes": [{"node": 5}]})),
            Some("history_items") => Answer::Now(json!({"items": [{"node": 5,
                "item": {"type": "function_call", "call_id": "c9",
                    "name": crate::asks::TOOL, "arguments": whole}}]})),
            _ => Answer::Now(json!({})),
        }
    }

    fn cut_pending(task: &str) -> activity::Pending {
        activity::Pending {
            task: task.into(),
            maker: None,
            turn: 1,
            order: 1,
            kind: activity::Kind::Cut {
                call: "c9".into(),
                name: crate::asks::TOOL.into(),
            },
        }
    }

    fn spawn_read(
        readers: &Arc<Readers>,
        task: &str,
        within: Duration,
    ) -> tokio::task::JoinHandle<activity::Read> {
        let (readers, pending) = (readers.clone(), cut_pending(task));
        tokio::spawn(async move { read_within(&readers, &pending, within).await })
    }

    /// A connection carries `DEPTH` reads at most: the one the daemon
    /// serves and the next. One whose deadline comes while it waits for
    /// room is never sent, so nothing more piles up at the daemon behind
    /// the read under way; once that read ends, the next goes at once.
    #[tokio::test]
    async fn a_read_waits_for_room_on_a_connection_and_one_out_of_time_is_never_sent() {
        let dir = test_dir("checkout");
        let socket = dir.join("agent.sock");
        let (seen, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let whole = json!({"question": "Ship?"}).to_string();
        standing(&socket, seen, gate.clone(), history(whole.clone()));
        let (client, events) = Client::connect(&socket).await.unwrap();
        let readers = Arc::new(Readers::of(vec![client], vec![events]));
        // A read the daemon is slow to answer, and the next behind it.
        let slow = spawn_read(&readers, "slow", Duration::from_secs(30));
        let (_, first) = asked.recv().await.unwrap();
        assert_eq!(first["bot"], "slow");
        let behind = spawn_read(&readers, "slow", Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(readers.lendable.available_permits(), 0);
        // Another, out of time before there is room: never sent.
        let late = read_within(&readers, &cut_pending("fast"), Duration::from_millis(200)).await;
        assert!(matches!(late, activity::Read::Cut(None)));
        // The slow ones end, and the connection takes the next.
        gate.add_permits(4);
        for read in [slow, behind] {
            assert!(
                matches!(read.await.unwrap(), activity::Read::Cut(Some(read)) if read == whole)
            );
        }
        let next = read_within(&readers, &cut_pending("fast"), Duration::from_secs(30)).await;
        assert!(matches!(next, activity::Read::Cut(Some(read)) if read == whole));
        let bots: Vec<String> = std::iter::from_fn(|| asked.try_recv().ok())
            .map(|(_, request)| format!("{} {}", request["bot"], request["op"]))
            .collect();
        assert_eq!(
            bots,
            [
                // The second read, sent behind the first, is served once
                // the first's opening request was answered.
                r#""slow" "history_nodes""#,
                r#""slow" "history_items""#,
                r#""slow" "history_items""#,
                r#""fast" "history_nodes""#,
                r#""fast" "history_items""#
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reads out of time mid-flight are let go by the lookout, but they
    /// keep their room on the connection till the daemon answered them:
    /// the next waits in the lookout, not at the daemon.
    #[tokio::test]
    async fn a_read_out_of_time_keeps_its_room_till_it_is_answered() {
        let dir = test_dir("lent");
        let socket = dir.join("agent.sock");
        let (seen, _asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&socket, seen, gate.clone(), history("{}".into()));
        let (client, events) = Client::connect(&socket).await.unwrap();
        let readers = Arc::new(Readers::of(vec![client], vec![events]));
        for _ in 0..DEPTH {
            let late =
                read_within(&readers, &cut_pending("slow"), Duration::from_millis(200)).await;
            assert!(matches!(late, activity::Read::Cut(None)));
        }
        assert_eq!(readers.lendable.available_permits(), 0);
        let next = spawn_read(&readers, "fast", Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!next.is_finished());
        gate.add_permits(2 * DEPTH);
        assert!(matches!(next.await.unwrap(), activity::Read::Cut(Some(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reads the daemon never answers are let go when their watch ends:
    /// nothing holds the old pool, so its connections close, and it lends
    /// no more.
    #[tokio::test]
    async fn reads_never_answered_let_go_of_the_pool_when_their_watch_ends() {
        let dir = test_dir("retire");
        let socket = dir.join("agent.sock");
        let (seen, _asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&socket, seen, gate, history("{}".into()));
        let (client, events) = Client::connect(&socket).await.unwrap();
        let readers = Arc::new(Readers::of(vec![client], vec![events]));
        for _ in 0..DEPTH {
            let late =
                read_within(&readers, &cut_pending("slow"), Duration::from_millis(100)).await;
            assert!(matches!(late, activity::Read::Cut(None)));
        }
        assert_eq!(Arc::strong_count(&readers), 1 + DEPTH);
        drop(Retire(readers.clone()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&readers) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reads still hold the pool after their watch ended");
        let after = read_within(&readers, &cut_pending("fast"), Duration::from_secs(30)).await;
        assert!(matches!(after, activity::Read::Cut(None)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A read goes on the connection carrying fewest: a second connection
    /// takes the next read before the first takes its second.
    #[tokio::test]
    async fn a_read_goes_on_the_connection_carrying_fewest() {
        let dir = test_dir("fewest");
        let socket = dir.join("agent.sock");
        let (seen, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&socket, seen, gate.clone(), history("{}".into()));
        let (one, its_events) = Client::connect(&socket).await.unwrap();
        let (two, two_events) = Client::connect(&socket).await.unwrap();
        let readers = Arc::new(Readers::of(vec![one, two], vec![its_events, two_events]));
        let _first = spawn_read(&readers, "slow", Duration::from_secs(30));
        let _second = spawn_read(&readers, "slow", Duration::from_secs(30));
        let (a, _) = asked.recv().await.unwrap();
        let (b, _) = asked.recv().await.unwrap();
        assert_ne!(a, b);
        gate.add_permits(4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stream on `socket`: the bots listed, then on `follow` the events
    /// (cursors after where it follows from), and then the connection
    /// stays till `close` comes. Nothing else it is asked is answered.
    fn streaming(
        socket: &Path,
        bots: Value,
        events: Vec<Value>,
        close: tokio::sync::oneshot::Receiver<()>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let mut close = Some(close);
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["op"].as_str() {
                    Some("bots") => json!({"bots": bots, "next_after": null}),
                    Some("follow") => json!({}),
                    _ => continue,
                };
                let answer = json!({"id": request["id"], "result": result});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
                if request["op"] == "follow" {
                    let after = request["after"].as_i64().unwrap();
                    for (at, mut event) in (after + 1..).zip(events.clone()) {
                        event["cursor"] = json!(at);
                        write
                            .write_all(format!("{event}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    let _ = close.take().unwrap().await;
                    return;
                }
            }
        });
    }

    /// The fleet of the service tests below: calc.lead hears calc.fix;
    /// `other` is no one's to hear.
    fn fleet(dir: &Path) -> Service {
        let store = dir.join("state.sqlite");
        subs::put(&store, "calc.lead", subs::Sub::lead("calc.lead", "calc")).unwrap();
        let mut service = service(store, &[]);
        service.socket = dir.join("agent.sock");
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = (Some(100), Some(100));
        service
    }

    fn fleet_bots() -> Value {
        json!([{"name": "calc.lead", "bot_id": 1},
            {"name": "calc.fix", "bot_id": 2, "created_by": "calc.lead"},
            {"name": "other", "bot_id": 3}])
    }

    /// A cut call's start and end, `c9`, an ask by `bot`.
    fn cut_ask(bot: &str) -> Vec<Value> {
        let started = json!({"name": crate::asks::TOOL, "call_id": "c9",
            "arguments": format!("{{\"question\": \"{}", "x".repeat(2040)),
            "arguments_truncated": true});
        vec![
            json!({"event": "tool_started", "bot": bot, "turn": 1, "data": started}),
            json!({"event": "tool_completed", "bot": bot, "turn": 1, "data": {"call_id": "c9"}}),
        ]
    }

    /// The stream never waits on a read: a cut ask no lookout hears is
    /// never read, and one two lookouts hear is read once beside the
    /// stream, for both. Each note goes on a connection of its own, though
    /// the stream's answers nothing: it lands while the stream still holds
    /// what it brought.
    #[tokio::test]
    async fn the_stream_never_waits_on_a_cut_call_and_its_note_goes_on_its_own_connection() {
        let dir = test_dir("own-notes");
        let mut service = fleet(&dir);
        subs::put(&service.store, "ops.lead", sub("fixes", &[], &["calc.fix"])).unwrap();
        let mut bots = fleet_bots();
        bots.as_array_mut()
            .unwrap()
            .push(json!({"name": "ops.lead", "bot_id": 4}));
        let (seen, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let whole = json!({"question": "Ship?", "why": "x".repeat(3000)}).to_string();
        standing(&service.socket, seen, gate, history(whole));
        let stream = dir.join("stream.sock");
        let (close, closed) = tokio::sync::oneshot::channel();
        let mut events = cut_ask("other");
        events.extend(cut_ask("calc.fix"));
        events.push(
            json!({"event": "turn_finished", "bot": "calc.fix", "turn": 1,
            "data": {"status": "completed", "checkpoint": 5}}),
        );
        events.push(json!({"event": "follow_live"}));
        streaming(&stream, bots, events, closed);
        let (client, events) = Client::connect_paced(&stream).await.unwrap();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        let watching = async {
            service.watch(client, events, &mut from_sources).await;
        };
        let landed = async {
            let (mut notes, mut calls_read) = (Vec::new(), 0);
            let mut close = Some(close);
            loop {
                let (connection, request) = asked.recv().await.unwrap();
                assert_ne!(request["bot"], "other", "{request}");
                if request["op"] == "history_nodes" {
                    calls_read += 1;
                }
                // Each lead's question, then each its reply.
                if request["op"] == "submit" {
                    notes.push((connection, request));
                    if notes.len() == 4 {
                        let _ = close.take().unwrap().send(());
                        return (notes, calls_read);
                    }
                }
            }
        };
        let (_, (notes, calls_read)) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(watching, landed)
        })
        .await
        .expect("the notes land while the stream waits");
        assert_eq!(calls_read, 1);
        let asked = |note: &Value| {
            let prompt = told(note["prompt"].as_str().unwrap());
            prompt.contains("· calc.fix · calc.fix asked the person]\nShip?\n")
        };
        let mut questions: Vec<&str> = (notes.iter())
            .filter(|(_, note)| asked(note))
            .map(|(_, note)| note["bot"].as_str().unwrap())
            .collect();
        questions.sort();
        assert_eq!(questions, ["calc.lead", "ops.lead"]);
        // Not on a reader's connection either: the pool's came first.
        assert!(
            notes
                .iter()
                .all(|(connection, _)| *connection == pool_size() + 1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A call id is a turn's own: the same id cut in two turns of a task
    /// is read twice, never once for both.
    #[tokio::test]
    async fn a_cut_call_id_in_two_turns_is_read_for_each() {
        let dir = test_dir("cut-turns");
        let mut service = fleet(&dir);
        let mut bots = fleet_bots();
        bots.as_array_mut()
            .unwrap()
            .push(json!({"name": "slow", "bot_id": 5, "created_by": "calc.lead"}));
        let (seen, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&service.socket, seen, gate.clone(), history("{}".into()));
        let stream = dir.join("stream.sock");
        let (close, closed) = tokio::sync::oneshot::channel();
        let mut events = vec![json!({"event": "follow_live"})];
        for turn in [1, 2] {
            for mut event in cut_ask("slow") {
                event["turn"] = json!(turn);
                events.push(event);
            }
        }
        streaming(&stream, bots, events, closed);
        let (client, events) = Client::connect_paced(&stream).await.unwrap();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        let watching = async {
            service.watch(client, events, &mut from_sources).await;
        };
        let read = async {
            let mut turns_read = 0;
            while turns_read < 2 {
                let (_, request) = asked.recv().await.unwrap();
                if request["bot"] == "slow" && request["op"] == "history_nodes" {
                    turns_read += 1;
                }
            }
            gate.add_permits(16);
            let _ = close.send(());
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(watching, read)
        })
        .await
        .expect("each turn's call is read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The notes' connection dropping is no refusal: the note waits again
    /// with no gap, and the lookout connects again at once, though the
    /// stream's connection still stands.
    #[tokio::test]
    async fn a_note_lost_with_its_connection_ends_the_watch_and_is_no_refusal() {
        let dir = test_dir("notes-dropped");
        let mut service = fleet(&dir);
        let (seen, _asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&service.socket, seen, gate, |request| {
            match request["op"].as_str() {
                Some("submit") => Answer::Drop,
                Some("history_items") => Answer::Now(json!({"items": [{"node": 5, "item":
                {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "Fixed."}]}}]})),
                _ => Answer::Now(json!({})),
            }
        });
        let stream = dir.join("stream.sock");
        let (_close, closed) = tokio::sync::oneshot::channel();
        let events = vec![
            json!({"event": "turn_finished", "bot": "calc.fix", "turn": 1,
                "data": {"status": "completed", "checkpoint": 5}}),
            json!({"event": "follow_live"}),
        ];
        streaming(&stream, fleet_bots(), events, closed);
        let (client, events) = Client::connect_paced(&stream).await.unwrap();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        tokio::time::timeout(
            Duration::from_secs(20),
            service.watch(client, events, &mut from_sources),
        )
        .await
        .expect("the watch ends with the notes' connection");
        let lookout = &service.lookouts["calc.lead"];
        assert!(lookout.sending.is_none());
        assert!(!lookout.refused(Instant::now()));
        let ids: Vec<&str> = (lookout.heard.iter())
            .filter_map(|heard| heard.event.id.as_deref())
            .collect();
        assert_eq!(ids, ["calc.fix/1/ended"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bounce whose notes' connection dropped ends the watch too, though
    /// the stream's connection still stands: the next connection's replay
    /// tells it again, as when the bounce rode the stream's.
    #[tokio::test]
    async fn a_bounce_lost_with_the_notes_connection_ends_the_watch() {
        let dir = test_dir("bounce-dropped");
        let mut service = fleet(&dir);
        let (seen, _asked) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        standing(&service.socket, seen, gate, |request| {
            match request["op"].as_str() {
                Some("submit") => Answer::Drop,
                _ => Answer::Now(json!({})),
            }
        });
        let stream = dir.join("stream.sock");
        let (_close, closed) = tokio::sync::oneshot::channel();
        let from = json!({"from": {"bot": "other", "turn": 1, "bot_id": 3}});
        let events = vec![
            json!({"event": "follow_live"}),
            json!({"event": "accepted", "bot": "calc.fix", "turn": 4, "data": from}),
            json!({"event": "turn_finished", "bot": "calc.fix", "turn": 4,
                "data": {"status": "failed", "error": "provider_http_400"}}),
        ];
        streaming(&stream, fleet_bots(), events, closed);
        let (client, events) = Client::connect_paced(&stream).await.unwrap();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        tokio::time::timeout(
            Duration::from_secs(20),
            service.watch(client, events, &mut from_sources),
        )
        .await
        .expect("the watch ends with the notes' connection");
        // Still under way, for the next connection's replay to tell again.
        assert_eq!(service.bouncing.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A note refused for a reason the daemon gives still waits out the
    /// gap; one whose connection dropped does not.
    #[tokio::test]
    async fn only_a_refusal_holds_the_next_note_back() {
        let (client, _got) = submits().await;
        for (code, refused) in [("bot_busy", true), (DROPPED, false)] {
            let mut lookout = seated();
            let finished = json!({"status": "completed"});
            lookout.event(&at(ev("calc.fix", 1, "turn_finished", finished), 3), None);
            read_due(&mut lookout, says("done"));
            let (woken, _woke) = tokio::sync::mpsc::channel(4);
            lookout.wake(&client, &woken);
            assert!(lookout.sending.is_some());
            lookout.answered(Err(code.to_owned()));
            assert_eq!(lookout.refused(Instant::now()), refused, "{code}");
            assert!(lookout.sending.is_none());
            assert_eq!(lookout.heard.len(), 1, "{code}");
        }
    }

    #[test]
    fn a_replay_a_lag_cuts_short_goes_on_from_where_it_got_to() {
        // No lookout before it and nothing under way: from the start, once.
        assert_eq!(follow_after(None, None), 0);
        // A restart: before the oldest turn under way.
        assert_eq!(follow_after(Some(9_000), Some(8_000)), 8_000);
        // A reconnect goes on from what it read, history or news.
        assert_eq!(follow_after(Some(4_096), None), 4_096);
        // A bounce under way still has its start read again.
        assert_eq!(follow_after(Some(4_096), Some(1_500)), 1_500);
    }

    /// A stand-in daemon for one connection: it lists `bots`, answers
    /// every other request with `{}`, sends where each follow asked to
    /// start, and after a follow sends `events` with cursors after it, then
    /// lets the connection go, as a lag cuts a replay short.
    async fn replaying(
        bots: Value,
        events: Vec<Value>,
        asked: tokio::sync::mpsc::UnboundedSender<i64>,
    ) -> (Arc<Client>, agent_client::Events) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lookout-replay-{}-{}",
            std::process::id(),
            STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["op"].as_str() {
                    Some("bots") => json!({"bots": bots, "next_after": null}),
                    _ => json!({}),
                };
                let answer = json!({"id": request["id"], "result": result});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
                if request["op"] == "follow" {
                    let after = request["after"].as_i64().unwrap();
                    let _ = asked.send(after);
                    for (at, mut event) in (after + 1..).zip(events) {
                        event["cursor"] = json!(at);
                        write
                            .write_all(format!("{event}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    // Let go, as for a lag.
                    return;
                }
            }
        });
        Client::connect(&socket).await.unwrap()
    }

    /// The replay loop of a lookout started again behind a turn long under
    /// way: its stream starts before that turn, and a lag cuts the replay
    /// short before the news. Each reconnect went back to the same turn's
    /// start, was cut short again and never went live, its sources never
    /// read. A reconnect goes on after what it read, and gets live.
    #[tokio::test]
    async fn a_replay_cut_short_behind_a_turn_long_under_way_goes_on_and_gets_live() {
        let dir = std::env::temp_dir().join(format!("lookout-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut service = service(dir.join("state.sqlite"), &[]);
        // The last lookout told news up to 500; calc.fix's turn 7, which
        // calc.lead's message started at 101, is still under way.
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = (Some(500), Some(100));
        let bots = json!([{"name": "calc.lead", "bot_id": 1},
            {"name": "calc.fix", "bot_id": 2, "created_by": "calc.lead", "running_turn": 7}]);
        let started = json!({"event": "accepted", "bot": "calc.fix", "turn": 7,
            "data": {"from": {"bot": "calc.lead", "turn": 1, "bot_id": 1}}});
        let filler = |n: i64| {
            json!({"event": "turn_finished", "bot": "other", "turn": n,
            "data": {"status": "completed"}})
        };
        let (asked, mut afters) = tokio::sync::mpsc::unbounded_channel();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        // Each connection carries 150 events before the lag lets it go.
        let mut first = vec![started];
        first.extend((0..149).map(filler));
        let (client, events) = replaying(bots.clone(), first, asked.clone()).await;
        service.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(100));
        assert!(service.in_flight.contains_key(&("calc.fix".to_owned(), 7)));
        assert!(!service.live);
        let mut follows = Vec::new();
        for _ in 0..4 {
            let (client, events) =
                replaying(bots.clone(), (0..150).map(filler).collect(), asked.clone()).await;
            service.watch(client, events, &mut from_sources).await;
            follows.push(afters.recv().await.unwrap());
        }
        // On from where each got to, not from 100 again; past 500 the news
        // makes it live, the turn under way still known.
        assert_eq!(follows, [250, 400, 550, 700]);
        assert!(service.live);
        assert!(service.in_flight.contains_key(&("calc.fix".to_owned(), 7)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in daemon that takes every connection at `socket` and
    /// answers nothing on it, as reads the daemon is slow to answer.
    fn unanswered(socket: PathBuf) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
                    let _ = write.write_all(format!("{ready}\n").as_bytes()).await;
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(_)) = lines.next_line().await {}
                });
            }
        });
    }

    /// The same loop past the news: a backlog of news longer than a
    /// connection carries, whose reads the daemon is slow to answer. Each
    /// reconnect went back to the oldest news not told yet, the first read
    /// still under way, was cut short there again and never got further.
    /// A reconnect goes on after what it read, and starts again only the
    /// reads it cut short: each read once, none lost.
    #[tokio::test]
    async fn news_longer_than_a_connection_carries_goes_on_with_its_reads_under_way() {
        let dir = std::env::temp_dir().join(format!("lookout-news-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        subs::put(&store, "calc.lead", subs::Sub::lead("calc.lead", "calc")).unwrap();
        let mut service = service(store, &[]);
        service.socket = dir.join("readers.sock");
        unanswered(service.socket.clone());
        // The last lookout told news up to 100: what follows is news.
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = (Some(100), Some(100));
        let bots = json!([{"name": "calc.lead", "bot_id": 1},
            {"name": "calc.fix", "bot_id": 2, "created_by": "calc.lead"}]);
        // Each a reply to read.
        let finished = |turn: i64| {
            json!({"event": "turn_finished", "bot": "calc.fix", "turn": turn,
            "data": {"status": "completed"}})
        };
        let (asked, mut afters) = tokio::sync::mpsc::unbounded_channel();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        let mut follows = Vec::new();
        // Each connection carries 150 events before the lag lets it go.
        for pass in 0..5 {
            let events = (0..150).map(|n| finished(pass * 150 + n)).collect();
            let (client, events) = replaying(bots.clone(), events, asked.clone()).await;
            service.watch(client, events, &mut from_sources).await;
            follows.push(afters.recv().await.unwrap());
        }
        assert_eq!(follows, [100, 250, 400, 550, 700]);
        assert!(service.live);
        // One more cut short before any event: what it heard is history to
        // it, but no mark kept for a restart passes a read still owed.
        let (client, events) = replaying(bots.clone(), Vec::new(), asked.clone()).await;
        service.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(850));
        let floor = service.floor();
        assert_eq!(floor, Some(100));
        let cursor = service.cursor;
        let lookout = &service.lookouts["calc.lead"];
        assert_eq!(lookout.read_to, Some(850));
        assert!(lookout.mark(cursor) <= floor);
        // Every reply read, once, still under way or cut short.
        let mut orders: Vec<i64> = (lookout.reading.iter())
            .map(|(_, pending)| pending.order)
            .chain(
                lookout
                    .cut_short
                    .iter()
                    .chain(&lookout.due)
                    .map(|pending| pending.order),
            )
            .collect();
        orders.sort_unstable();
        assert_eq!(orders, (101..=850).collect::<Vec<i64>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a lookout restarted from: the last one's state, after it
    /// stopped behind a turn long under way. calc.fix's turn 7, which
    /// shop.lead's message started at 101, is still under way; news was
    /// told up to 500. calc.lead hears calc.fix, and a read it owed for
    /// event 480 had not ended.
    fn stopped_behind_a_turn_under_way(store: &Path) {
        subs::put(store, "calc.lead", subs::Sub::lead("calc.lead", "calc")).unwrap();
        let mut first = service(store.to_owned(), &[]);
        let mut calc = seated();
        calc.lead_id = Some(1);
        let started = ev(
            "calc.fix",
            7,
            "accepted",
            json!({"from": {"bot": "shop.lead", "turn": 1, "bot_id": 3}, "node": 4}),
        );
        calc.event(&at(started.clone(), 101), Some("calc.lead"));
        calc.due.clear();
        let owed = activity::Pending {
            task: "calc.fix".into(),
            maker: Some("calc.lead".into()),
            turn: 6,
            order: 480,
            kind: activity::Kind::Words {
                from: activity::PERSON.into(),
                node: Some(2),
                brief: None,
            },
        };
        calc.reading.push((Instant::now(), owed));
        first.lookouts.insert("calc.lead".into(), calc);
        first.track(&at(started.clone(), 101), true, Some(101));
        first.sent(&at(started, 101), true);
        (first.cursor, first.read) = (Some(500), Some(500));
        first.save_cursor();
        held::written();
    }

    #[tokio::test]
    async fn a_checkpoint_keeps_what_the_lookout_held_and_where_it_had_read_to() {
        let dir = std::env::temp_dir().join(format!("lookout-checkpoint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        stopped_behind_a_turn_under_way(&store);
        // The news mark waits on the read owed; the replay floor on the
        // turn under way, for a lookout with no checkpoint.
        assert_eq!(marks(&store), (Some(479), Some(100)));
        let kept = checkpoint(&store).unwrap();
        assert_eq!(kept.offset, 500);
        assert_eq!(kept.bounces, None);
        assert_eq!(
            kept.in_flight,
            HashMap::from([(("calc.fix".to_owned(), 7), 101)])
        );
        assert_eq!(
            kept.senders[&("calc.fix".to_owned(), 7)],
            vec![("shop.lead".to_owned(), Some(3))]
        );
        assert_eq!(
            kept.askers[&("calc.fix".to_owned(), 7)].from.as_deref(),
            Some("shop.lead")
        );
        assert_eq!(kept.lookouts["calc.lead"].bot_id, Some(1));
        assert_eq!(kept.lookouts["calc.lead"].reads.len(), 1);
        let mut again = service(store.clone(), &[]);
        again.resume = marks(&store).0;
        assert_eq!(again.take_up(), Some(500));
        assert_eq!(again.read, Some(500));
        assert_eq!(again.in_flight, kept.in_flight);
        // Seated for the bot it was kept for, the lookout holds it again;
        // for another bot of the name, nothing.
        again.subscribers = subs::all(&store).into_iter().collect();
        again.seat(&json!({"name": "calc.lead", "bot_id": 1}));
        let calc = &again.lookouts["calc.lead"];
        assert_eq!(
            calc.cut_short.iter().map(|p| p.order).collect::<Vec<_>>(),
            [480]
        );
        assert_eq!(
            serde_json::to_value(&*calc.activity).unwrap(),
            serde_json::to_value(&*kept.lookouts["calc.lead"].activity).unwrap()
        );
        let mut other = service(store.clone(), &[]);
        other.resume = marks(&store).0;
        other.take_up();
        other.subscribers = subs::all(&store).into_iter().collect();
        other.seat(&json!({"name": "calc.lead", "bot_id": 2}));
        assert!(other.lookouts["calc.lead"].cut_short.is_empty());
        // One that does not read, or whose offset is behind the news mark,
        // is replayed from the turn under way as before.
        let text = std::fs::read_to_string(cursor_path(&store)).unwrap();
        let first = text.lines().next().unwrap();
        for last in [
            "{\"offset\":",
            "{\"offset\":400,\"bounces\":null,\"in_flight\":[],\"senders\":[],\"askers\":[],\"lookouts\":{}}",
        ] {
            std::fs::write(cursor_path(&store), format!("{first}\n{last}\n")).unwrap();
            let mut fallback = service(store.clone(), &[]);
            fallback.resume = marks(&store).0;
            assert_eq!(fallback.take_up(), None);
            assert_eq!(fallback.read, None);
        }
        // A file from before checkpoints: the same.
        std::fs::write(cursor_path(&store), format!("{first}\n")).unwrap();
        let mut before = service(store.clone(), &[]);
        before.resume = marks(&store).0;
        assert_eq!(before.take_up(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A restart behind a turn long under way read the stream again from
    /// that turn's start, every event since history to replay before any
    /// news: on George's machine, half a million. From a checkpoint it
    /// goes on after the event the checkpoint reflects, and still knows
    /// who asked for the turn, and that a sender waits on its end.
    #[tokio::test]
    async fn a_restart_from_a_checkpoint_goes_on_after_it_not_from_the_turn_under_way() {
        let dir = std::env::temp_dir().join(format!("lookout-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        stopped_behind_a_turn_under_way(&store);
        let bots = json!([{"name": "calc.lead", "bot_id": 1},
            {"name": "calc.fix", "bot_id": 2, "created_by": "calc.lead", "running_turn": 7},
            {"name": "shop.lead", "bot_id": 3}]);
        let failed = json!({"event": "turn_finished", "bot": "calc.fix", "turn": 7,
            "data": {"status": "failed", "error": "provider_http_400"}});
        let (asked, mut afters) = tokio::sync::mpsc::unbounded_channel();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        // As the next lookout starts.
        let mut service = service(store.clone(), &[]);
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = marks(&store);
        service.kept = told_marks(&store);
        service.subscribers = subs::all(&store).into_iter().collect();
        assert_eq!(service.take_up(), Some(500));
        let (client, events) = replaying(bots.clone(), vec![failed], asked.clone()).await;
        service.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(500));
        // The turn's end, at 501, is news: its sender is told, and the
        // lead reads its reply knowing who asked, from what was kept.
        assert!(service.live);
        assert!(!service.in_flight.contains_key(&("calc.fix".to_owned(), 7)));
        assert!(!service.senders.contains_key(&("calc.fix".to_owned(), 7)));
        let calc = &service.lookouts["calc.lead"];
        let owed: Vec<&activity::Pending> = (calc.reading.iter().map(|(_, p)| p))
            .chain(&calc.cut_short)
            .chain(&calc.due)
            .collect();
        assert!(owed.iter().any(|p| p.order == 480), "{owed:?}");
        assert!(
            owed.iter().any(|p| p.order == 501
                && matches!(
                    &p.kind,
                    activity::Kind::Reply {
                        asked_by: Some(_),
                        ..
                    }
                )),
            "{owed:?}"
        );
        // Without the checkpoint, the stream starts again before the turn.
        let text = std::fs::read_to_string(cursor_path(&store)).unwrap();
        let first = text.lines().next().unwrap().to_owned();
        std::fs::write(cursor_path(&store), format!("{first}\n")).unwrap();
        let mut replayed = super::tests::service(store.clone(), &[]);
        (replayed.live, replayed.replay_over) = (false, false);
        (replayed.resume, replayed.replay) = marks(&store);
        replayed.subscribers = subs::all(&store).into_iter().collect();
        assert_eq!(replayed.take_up(), None);
        let (client, events) = replaying(bots, Vec::new(), asked).await;
        replayed.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(100));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A daemon that answers the first page of the listing, `page`, and
    /// drops on the next request; each one asked goes to `asked`.
    async fn listing_cut_short(
        page: Value,
        asked: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> (Arc<Client>, agent_client::Events) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = std::env::temp_dir().join(format!("lookout-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            let mut pages = 0;
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let _ = asked.send(request["op"].as_str().unwrap_or_default().to_owned());
                pages += 1;
                if pages > 1 {
                    return;
                }
                let result = json!({"bots": page, "next_after": "calc.fix"});
                let answer = json!({"id": request["id"], "result": result});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        Client::connect(&socket).await.unwrap()
    }

    /// The daemon drops while a restart lists the bots: what the listing
    /// missed, calc.lead, was let go, its checkpoint seat with the read it
    /// owed for 480 cleared, while the stream went on after 500, past it.
    /// Nothing changes on a listing cut short: the next connection lists
    /// the bots again, and the read is still owed.
    #[tokio::test]
    async fn a_listing_cut_short_at_a_restart_keeps_the_reads_owed() {
        let dir = std::env::temp_dir().join(format!("lookout-listing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        stopped_behind_a_turn_under_way(&store);
        let fix = json!({"name": "calc.fix", "bot_id": 2, "created_by": "calc.lead",
            "running_turn": 7});
        let bots = json!([{"name": "calc.lead", "bot_id": 1}, fix,
            {"name": "shop.lead", "bot_id": 3}]);
        let (asked, mut afters) = tokio::sync::mpsc::unbounded_channel();
        let (_sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        let mut service = service(store.clone(), &[]);
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = marks(&store);
        service.kept = told_marks(&store);
        service.subscribers = subs::all(&store).into_iter().collect();
        assert_eq!(service.take_up(), Some(500));
        let (ops, mut asked_ops) = tokio::sync::mpsc::unbounded_channel();
        let (client, events) = listing_cut_short(json!([fix]), ops).await;
        service.watch(client, events, &mut from_sources).await;
        // Nothing followed, seated or let go of.
        let mut ops = Vec::new();
        while let Some(op) = asked_ops.recv().await {
            ops.push(op);
        }
        assert_eq!(ops, ["bots", "bots"]);
        assert!(service.lookouts.is_empty());
        assert!(service.restored.contains_key("calc.lead"));
        assert_eq!(service.read, Some(500));
        assert!(service.in_flight.contains_key(&("calc.fix".to_owned(), 7)));
        let (client, events) = replaying(bots, Vec::new(), asked).await;
        service.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(500));
        let calc = &service.lookouts["calc.lead"];
        let owed: Vec<i64> = (calc.reading.iter().map(|(_, p)| p))
            .chain(&calc.cut_short)
            .chain(&calc.due)
            .map(|p| p.order)
            .collect();
        assert!(owed.contains(&480), "{owed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A source says something while the stream replays history: it is
    /// read off the channel now, not left there till the stream is live,
    /// where every source waited on its next line, its finished run never
    /// reaped, for as long as the replay took. It reaches the lookouts once
    /// the stream is live, so a subscriber the replay shows deleted and
    /// made again still hears it.
    #[tokio::test]
    async fn a_source_is_heard_while_the_stream_still_replays() {
        let dir = std::env::temp_dir().join(format!("lookout-sources-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        subs::put(&store, "calc.lead", hears("chat")).unwrap();
        let mut service = service(store, &[]);
        // News starts past 5,000: the 2,000 events this connection carries
        // are history, calc.lead deleted and made again among them.
        (service.live, service.replay_over) = (false, false);
        (service.resume, service.replay) = (Some(5_000), Some(100));
        let bots = json!([{"name": "calc.lead", "bot_id": 1}]);
        let mut events = vec![
            json!({"event": "deleted", "bot": "calc.lead"}),
            json!({"event": "created", "bot": "calc.lead", "data": {"bot_id": 1}}),
        ];
        events.extend((0..1_998).map(|n| {
            json!({"event": "turn_finished", "bot": "other", "turn": n,
            "data": {"status": "completed"}})
        }));
        let (asked, mut afters) = tokio::sync::mpsc::unbounded_channel();
        let (sent, mut from_sources) = tokio::sync::mpsc::channel(1);
        sent.send(sources::Said::Event(Box::new(slack("deploy done", false))))
            .await
            .unwrap();
        let (client, events) = replaying(bots, events, asked).await;
        service.watch(client, events, &mut from_sources).await;
        assert_eq!(afters.recv().await, Some(100));
        assert!(!service.live);
        // Read, so the source could say more; held till the stream is live.
        assert!(from_sources.try_recv().is_err());
        assert_eq!(service.early.len(), 1);
        assert!(service.lookouts["calc.lead"].heard.is_empty());
        service.go_live();
        let heard = &service.lookouts["calc.lead"].heard;
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].event.text, "deploy done");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While the stream replays, sources are read only as far as a lookout
    /// keeps waiting: past that they wait on the channel, as before, not
    /// in the lookout's memory.
    #[test]
    fn a_replay_reads_sources_no_further_than_a_lookout_keeps_waiting() {
        let dir = std::env::temp_dir().join(format!("lookout-early-{}", std::process::id()));
        let mut service = service(dir.join("state.sqlite"), &[]);
        (service.live, service.waiting) = (false, 2);
        let said = || sources::Said::Event(Box::new(slack("news", false)));
        assert!(service.reads_sources());
        service.early.extend([said(), said()]);
        assert!(!service.reads_sources());
        // No limit, or live: read on.
        service.waiting = 0;
        assert!(service.reads_sources());
        (service.live, service.waiting) = (true, 2);
        assert!(service.reads_sources());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn lookout() -> Lookout {
        let mut lookout = Lookout::new("calc.lead");
        lookout.subs = vec![subs::Sub::lead("calc.lead", "calc")];
        lookout.lineage.insert("calc.fix".to_owned());
        lookout
    }

    /// A lookout whose task is watched, live.
    fn seated() -> Lookout {
        let mut lookout = lookout();
        lookout.lead_id = Some(1);
        lookout.sync(&["calc.fix".to_owned()]);
        lookout.live = true;
        lookout.replay_over = true;
        lookout
    }

    fn ev(bot: &str, turn: i64, kind: &str, data: Value) -> Value {
        json!({"bot": bot, "turn": turn, "event": kind, "data": data})
    }

    /// `event` at `cursor` in the stream.
    fn at(mut event: Value, cursor: i64) -> Value {
        event["cursor"] = json!(cursor);
        event
    }

    /// Reads what a lookout has due as `read` answers, as the service
    /// would beside the stream.
    fn read_due(lookout: &mut Lookout, read: impl Fn(&activity::Pending) -> activity::Read) {
        for pending in std::mem::take(&mut lookout.due) {
            let started = Instant::now();
            (lookout.reading).push((started, pending.clone()));
            let answer = read(&pending);
            lookout.read(started, &pending, answer);
        }
    }

    /// What reads answer in tests: `text` for words and replies, and who
    /// asked unknown.
    fn says(text: &str) -> impl Fn(&activity::Pending) -> activity::Read + '_ {
        move |pending| match &pending.kind {
            activity::Kind::Words { .. } | activity::Kind::Answered { .. } => {
                activity::Read::Words {
                    text: text.to_owned(),
                    someone: false,
                }
            }
            activity::Kind::Reply { .. } => activity::Read::Reply {
                text: text.to_owned(),
                asker: None,
            },
            activity::Kind::Call { name, .. } => activity::Read::Call {
                name: name.clone(),
                text: text.to_owned(),
            },
            activity::Kind::Steps { .. } => activity::Read::Steps(Vec::new()),
            activity::Kind::Cut { .. } => activity::Read::Cut(Some(text.to_owned())),
        }
    }

    /// An event about a message in line, which no turn has taken.
    fn in_line(bot: &str, message: i64, kind: &str, data: Value) -> Value {
        json!({"bot": bot, "turn": null, "message": message, "event": kind, "data": data})
    }

    fn sub(name: &str, tasks_of: &[&str], bots: &[&str]) -> subs::Sub {
        subs::Sub {
            name: name.into(),
            tasks_of: tasks_of.iter().map(|b| b.to_string()).collect(),
            agents: bots.iter().map(|b| b.to_string()).collect(),
            sources: Vec::new(),
            filter: None,
            digest: None,
            steer: None,
            owner: None,
            until: None,
            runs: None,
            made: None,
            outlives_close: false,
            quiet: None,
            about: None,
        }
    }

    #[test]
    fn what_lookouts_hear_of_agents_is_kept_once_to_test_follows_on() {
        let store =
            std::env::temp_dir().join(format!("lookout-kept-agents-{}", std::process::id()));
        let sources_dir = beside(&store, ".sources");
        let _ = std::fs::remove_dir_all(&sources_dir);
        let records = [
            json!({"name": "home.lead"}),
            json!({"name": "calc.lead"}),
            json!({"name": "calc.parser", "created_by": "calc.lead"}),
            json!({"name": "calc.side", "created_by": "calc.lead", "expire_ms": 60_000}),
        ];
        let mut service = service(store.clone(), &records);
        let file = sources::recent_file(&sources_dir, activity::SOURCE);
        service.agents_kept = Some(activity::Kept::read(&sources_dir));
        // Two lookouts watch the parser: the lead its task, the superlead
        // by name.
        let mut superlead = Lookout::new("home.lead");
        superlead.subs = vec![sub("calcs", &[], &["calc.*"])];
        let mut lead = Lookout::new("calc.lead");
        lead.subs = vec![subs::Sub::lead("calc.lead", "calc")];
        for (name, mut lookout) in [("home.lead", superlead), ("calc.lead", lead)] {
            lookout.roots(&service.records, &service.made);
            lookout.live = true;
            lookout.replay_over = true;
            service.lookouts.insert(name.into(), lookout);
        }
        service.index();
        let feed = |service: &mut Service, event: Value, cursor: i64| {
            let event = at(event, cursor);
            let hearing = service.hearing(&event);
            service.hand(&event, &hearing, Some(cursor), true);
            for lookout in service.lookouts.values_mut() {
                read_due(lookout, says("parsed"));
            }
        };
        // The lead briefs the parser, which replies: the superlead hears
        // the lead's words and the reply, the lead the reply alone.
        let brief = json!({"from": {"bot": "calc.lead"}, "node": 3});
        feed(&mut service, ev("calc.parser", 6, "accepted", brief), 40);
        let done = json!({"status": "completed", "checkpoint": 9});
        feed(
            &mut service,
            ev("calc.parser", 6, "turn_finished", done),
            41,
        );
        let heard: usize = (service.lookouts.values()).map(|l| l.sampled.len()).sum();
        assert_eq!(heard, 3);
        // What the service takes of each, kept once.
        let mut sampled = Vec::new();
        for lookout in service.lookouts.values_mut() {
            for event in lookout.sampled.drain(..) {
                sampled.push((lookout.lead.clone(), event));
            }
        }
        service.keep_agents(sampled);
        // Written whole, as a shape is.
        service.agents_kept.as_mut().unwrap().flush(true);
        sources::kept_written();
        let kept: Vec<Value> = (std::fs::read_to_string(&file).unwrap().lines())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let kinds: Vec<&str> = (kept.iter())
            .map(|k| k["fields"]["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["wrote", "turn.ended"], "{kept:?}");
        for kept in &kept {
            assert_eq!(kept["topic"], "calc.parser");
            assert_eq!(kept["makers"], json!(["calc.lead"]));
        }
        // Who asked for the turn is named for whoever tests, not `you`.
        assert_eq!(kept[1]["fields"]["asked_by"], "calc.lead", "{:?}", kept[1]);
        // A follow's test hears them, as the lookout would.
        let test = |subscriber: &str, add: Value| {
            subs::tried(&store, subscriber, &add, &[]).unwrap()["test"].clone()
        };
        // The lead's own words to its task are no news to it.
        let tasks = json!({"name": "t", "tasks_of": ["calc.lead"]});
        assert_eq!(test("calc.lead", tasks.clone())["heard"], 1);
        assert_eq!(test("home.lead", tasks)["heard"], 2);
        let asked =
            json!({"name": "t", "tasks_of": ["calc.lead"], "filter": {"asked_by": ["you"]}});
        assert_eq!(test("calc.lead", asked.clone())["heard"], 1);
        assert_eq!(test("home.lead", asked)["heard"], 0);
        // What it heard is kept once, whoever hears it again.
        let again = service.lookouts["home.lead"].heard[0].event.clone();
        service.keep_agents(vec![("home.lead".into(), again)]);
        service.agents_kept.as_mut().unwrap().flush(true);
        sources::kept_written();
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 2);
        // A lookout started again takes up what was kept.
        let mut again = sources::Kept::read(file.clone());
        let event = &service.lookouts["calc.lead"].heard[0].event;
        again.add(event.at_ms, sources::recent_kept(event).to_string());
        again.flush(true);
        sources::kept_written();
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 3);
        // A side chat is no one's task: what it made is its own.
        let above =
            |service: &Service, bot: &str| tasks_above(&service.records, &service.made, bot);
        assert_eq!(above(&service, "calc.side"), Vec::<String>::new());
        assert_eq!(above(&service, "calc.parser"), ["calc.lead"]);
        // An answer in a side chat the parser opened rises to the parser,
        // as the lookout carries it up: kept with its makers all the way
        // up, and which of them are side chats.
        let chat = json!({"name": "calc.chat", "created_by": "calc.parser", "expire_ms": 60_000});
        service.records.insert("calc.chat".into(), chat.clone());
        service.made.add("calc.chat", &chat);
        let answer = sources::Event::from_json(&json!({"source": activity::SOURCE,
            "id": "calc.parser/answered/calc.chat/2", "topic": "calc.parser", "text": "yes",
            "at_ms": epoch_ms(), "seq": 0,
            "fields": {"type": "answered", "bot": "calc.parser", "maker": "calc.lead",
                "asker": "calc.chat", "turn": 2, "text": "yes"}}))
        .unwrap();
        service.keep_agents(vec![("calc.lead".into(), answer)]);
        service.agents_kept.as_mut().unwrap().flush(true);
        sources::kept_written();
        let last: Value = serde_json::from_str(
            std::fs::read_to_string(&file)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            last["makers"],
            json!(["calc.parser", "calc.lead"]),
            "{last}"
        );
        assert_eq!(last["sides"], json!(["calc.chat"]), "{last}");
        let tasks = json!({"name": "t", "tasks_of": ["calc.lead"]});
        let said = subs::tried(&store, "home.lead", &tasks, &[]).unwrap();
        assert_eq!(said["test"]["heard"], 3, "{said}");
        assert_eq!(
            said["test"]["examples"][0]["topic"], "calc.parser",
            "{said}"
        );
        // A task deleted while what it made runs on is among that one's
        // makers still, as the lead's lineage keeps it, until that is gone.
        let lexer = json!({"name": "calc.lexer", "created_by": "calc.parser"});
        service.records.insert("calc.lexer".into(), lexer.clone());
        service.made.add("calc.lexer", &lexer);
        let parser = service.records.remove("calc.parser").unwrap();
        service.made.remove("calc.parser", &parser);
        assert_eq!(above(&service, "calc.lexer"), ["calc.parser", "calc.lead"]);
        // Through two deleted, as far as the lead, whichever goes first.
        let token = json!({"name": "calc.token", "created_by": "calc.lexer"});
        service.records.insert("calc.token".into(), token.clone());
        service.made.add("calc.token", &token);
        service.records.remove("calc.lexer");
        service.made.remove("calc.lexer", &lexer);
        assert_eq!(
            above(&service, "calc.token"),
            ["calc.lexer", "calc.parser", "calc.lead"]
        );
        let mut made = Made::of(&service.records);
        let mut records = service.records.clone();
        for (name, record) in [("calc.parser", &parser), ("calc.lexer", &lexer)] {
            records.insert(name.into(), record.clone());
            made.add(name, record);
        }
        for (name, record) in [("calc.lexer", &lexer), ("calc.parser", &parser)] {
            records.remove(name);
            made.remove(name, record);
        }
        assert_eq!(
            tasks_above(&records, &made, "calc.token"),
            ["calc.lexer", "calc.parser", "calc.lead"]
        );
        // Listed again, as at a reconnect: the same.
        let made = Made::again(&service.records, service.made.gone.clone());
        assert_eq!(
            tasks_above(&service.records, &made, "calc.token"),
            ["calc.lexer", "calc.parser", "calc.lead"]
        );
        service.records.remove("calc.token");
        service.made.remove("calc.token", &token);
        // The side chat it opened is listed still.
        assert_eq!(service.made.gone.len(), 1, "{:?}", service.made.gone);
        let chat = service.records.remove("calc.chat").unwrap();
        service.made.remove("calc.chat", &chat);
        assert!(service.made.gone.is_empty(), "{:?}", service.made.gone);
        let _ = std::fs::remove_dir_all(&sources_dir);
    }

    #[test]
    fn an_answer_below_a_lead_reaches_who_follows_the_lead_by_name_once() {
        let records = [
            json!({"name": "home.lead"}),
            json!({"name": "calc.lead"}),
            json!({"name": "calc.parser", "created_by": "calc.lead"}),
            json!({"name": "calc.parser-tests", "created_by": "calc.parser"}),
        ];
        let mut service = service(PathBuf::from("/nonexistent"), &records);
        let mut superlead = Lookout::new("home.lead");
        superlead.subs = vec![sub("leads", &[], &["calc.lead"])];
        let mut lead = Lookout::new("calc.lead");
        lead.subs = vec![subs::Sub::lead("calc.lead", "calc")];
        for (name, mut lookout) in [("home.lead", superlead), ("calc.lead", lead)] {
            lookout.roots(&service.records, &service.made);
            lookout.live = true;
            lookout.replay_over = true;
            service.lookouts.insert(name.into(), lookout);
        }
        service.index();
        assert!(service.lookouts["home.lead"].watches("calc.lead"));
        assert!(!service.lookouts["home.lead"].watches("calc.parser"));
        let answered = "You asked (ask:4/c1): Which grammar?\n\nThe spec";
        let feed = |service: &mut Service, event: Value, cursor: i64| {
            let event = at(event, cursor);
            let hearing = service.hearing(&event);
            service.track(&event, !hearing.is_empty(), Some(cursor));
            service.hand(&event, &hearing, Some(cursor), true);
            for lookout in service.lookouts.values_mut() {
                read_due(lookout, says(answered));
            }
        };
        let heard = |service: &Service, name: &str| -> Vec<(String, String)> {
            (service.lookouts[name].heard.iter())
                .map(|heard| {
                    let kind = heard.event.fields["type"].as_str().unwrap_or("").to_owned();
                    (kind, heard.event.topic.clone().unwrap_or_default())
                })
                .collect()
        };
        // The person answers the lead's task: who follows the lead by name
        // hears it on the lead, quoted from the task; the lead, which
        // watches the task, hears the task's own words and not again.
        let answer = json!({"request_id": "answer-0a1b", "node": 12});
        feed(
            &mut service,
            ev("calc.parser", 5, "accepted", answer.clone()),
            30,
        );
        assert_eq!(
            heard(&service, "home.lead"),
            [("answered".into(), "calc.lead".into())]
        );
        let told = &service.lookouts["home.lead"].heard[0].event;
        assert_eq!(told.quote, Some(("calc.parser".into(), 5)));
        assert_eq!(told.fields["asker"], "calc.parser");
        assert_eq!(told.fields["from"], activity::PERSON);
        assert_eq!(told.fields["text"], answered);
        assert!(!told.text.contains("The spec"), "the daemon quotes it");
        assert!(!told.steer);
        assert_eq!(
            heard(&service, "calc.lead"),
            [("wrote".into(), "calc.parser".into())]
        );
        // From a task's own task, steered in: still once, on the lead.
        let steer = json!({"request_id": "answer-2c3d", "delivery": "steer"});
        let queued = json!({"bot": "calc.parser-tests", "turn": null, "message": 8,
            "event": "queued", "data": steer});
        feed(&mut service, queued, 31);
        assert_eq!(
            heard(&service, "home.lead").len(),
            1,
            "told once it is taken in"
        );
        // Until then a restart reads the stream again from where it waits.
        let waits = ("calc.parser-tests".to_owned(), 8);
        assert_eq!(service.in_flight.get(&waits), Some(&31));
        // The daemon names the message taken in on the event and its data.
        let mut steered = ev(
            "calc.parser-tests",
            7,
            "steered",
            json!({"message": 8, "node": 20}),
        );
        steered["message"] = json!(8);
        feed(&mut service, steered, 32);
        assert!(!service.in_flight.contains_key(&waits));
        let superlead = heard(&service, "home.lead");
        assert_eq!(superlead.len(), 2);
        assert_eq!(superlead[1], ("answered".into(), "calc.lead".into()));
        let told = &service.lookouts["home.lead"].heard[1].event;
        assert_eq!(told.quote, Some(("calc.parser-tests".into(), 8)));
        assert_eq!(told.fields["maker"], json!(null));
        // The person's other words, and an agent's, are no answer.
        let plain = json!({"request_id": "r-9", "node": 30});
        feed(&mut service, ev("calc.parser", 9, "accepted", plain), 33);
        let agent = json!({"request_id": "answer-ffff", "from": {"bot": "calc.lead", "turn": 2}});
        feed(&mut service, ev("calc.parser", 10, "accepted", agent), 34);
        assert_eq!(heard(&service, "home.lead").len(), 2);
    }

    #[test]
    fn a_lead_made_again_while_no_one_watched_starts_afresh() {
        let seated = json!({"name": "calc.lead", "bot_id": 4});
        assert!(!replaced(
            &seated,
            &json!({"name": "calc.lead", "bot_id": 4})
        ));
        assert!(replaced(
            &seated,
            &json!({"name": "calc.lead", "bot_id": 9})
        ));
        assert!(!replaced(&json!({"name": "calc.lead"}), &seated));
    }

    #[test]
    fn a_bot_seated_late_watches_what_it_made_already() {
        let mut lookout = Lookout::new("reviewer");
        lookout.subs = vec![sub("mine", &["reviewer"], &[])];
        let records: HashMap<String, Value> = [("r.a", "reviewer"), ("r.b", "r.a")]
            .into_iter()
            .map(|(name, by)| (name.to_owned(), json!({"name": name, "created_by": by})))
            .collect();
        lookout.roots(&records, &Made::of(&records));
        assert!(lookout.watches("r.a") && lookout.watches("r.b"));
    }

    #[tokio::test]
    async fn a_lead_whose_filter_hears_no_failure_still_gets_its_bounce() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        service
            .watchers
            .insert("calc.fix".into(), vec!["calc.lead".into()]);
        let from = json!({"from": {"bot": "calc.lead", "turn": 1, "bot_id": 1}});
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        // Its filter hears the end as the agent source tells it, with who
        // asked: the lead, as `you`.
        for (filter, bounces) in [
            (
                json!({"type": ["turn.ended"], "status": ["completed"]}),
                true,
            ),
            (json!({"type": ["turn.ended"], "status": ["failed"]}), false),
            (json!({"type": ["turn.ended"], "asked_by": ["you"]}), false),
            (
                json!({"type": ["turn.ended"], "asked_by": ["the person"]}),
                true,
            ),
            (json!({"type": ["turn.ended"], "done": [false]}), false),
        ] {
            let mut lookout = seated();
            lookout.subs[0].filter = Some(filter);
            let accepted = ev("calc.fix", 4, "accepted", from.clone());
            let finished = ev("calc.fix", 4, "turn_finished", failed.clone());
            service.lookouts.insert("calc.lead".into(), lookout);
            service.bounced(&accepted, true);
            let told = service.bounced(&finished, true);
            assert_eq!(told.len(), usize::from(bounces));
        }
    }

    #[tokio::test]
    async fn a_workflow_workers_failed_turn_reaches_its_caller_only_through_the_run() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        // The run's host submits each worker's prompt from its caller.
        let from = json!({"from": {"bot": "calc.lead", "turn": 7, "bot_id": 1}});
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        let worker = "calc.wf-18097bfc-8dc30c0d0fb6";
        let queued = ev(worker, 8, "queued", from.clone());
        service.bounced(&queued, true);
        service.track(&queued, false, Some(40));
        let told = service.bounced(&ev(worker, 8, "turn_finished", failed.clone()), true);
        assert!(told.is_empty());
        assert!(service.senders.is_empty() && service.in_flight.is_empty());
        // Any other agent's message still goes back to its sender.
        service.bounced(&ev("calc.fix", 4, "accepted", from), true);
        let told = service.bounced(&ev("calc.fix", 4, "turn_finished", failed), true);
        assert_eq!(told.len(), 1);
    }

    #[tokio::test]
    async fn a_reconnect_keeps_the_start_of_a_message_still_waiting_in_line() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        let from = json!({"from": {"bot": "calc.lead", "turn": 1, "bot_id": 1}});
        service.bounced(&ev("calc.fix", 4, "queued", from), true);
        for key in [
            ("calc.fix", 4),
            ("calc.docs", 2),
            ("shop.fix", 3),
            ("gone", 5),
        ] {
            service.in_flight.insert((key.0.into(), key.1), 10);
        }
        // calc.fix runs nothing, its message still in line; calc.docs's
        // turn and shop.fix's earlier one ended unseen; gone was deleted.
        let bots = [
            json!({"name": "calc.fix"}),
            json!({"name": "calc.docs"}),
            json!({"name": "shop.fix", "running_turn": 6}),
        ];
        service.ended_unseen(&bots);
        let kept: HashSet<(String, i64)> = service.in_flight.keys().cloned().collect();
        assert_eq!(kept, HashSet::from([("calc.fix".to_owned(), 4)]));
    }

    #[tokio::test]
    async fn a_message_taken_into_a_running_turn_is_tracked_by_that_turn() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        let from = json!({"from": {"bot": "api.lead", "turn": 1, "bot_id": 7}});
        // Another agent's message waits in line for docs's running turn 3.
        let queued = in_line("docs", 5, "queued", from.clone());
        service.bounced(&queued, true);
        service.track(&queued, false, Some(40));
        assert!(service.in_flight.contains_key(&("docs".into(), 5)));
        // Turn 3 takes it in: nothing waits on message 5 any more, and
        // turn 3's end is what tells its sender.
        let mut steered = json!({"bot": "docs", "turn": 3, "message": 5, "event": "steered",
            "data": {"message": 5, "node": 9}});
        steered["data"]["from"] = from["from"].clone();
        service.bounced(&steered, true);
        service.track(&steered, false, Some(41));
        assert!(!service.in_flight.contains_key(&("docs".into(), 5)));
        assert!(!service.senders.contains_key(&("docs".into(), 5)));
        assert_eq!(service.in_flight.get(&("docs".into(), 3)), Some(&41));
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        let told = service.bounced(&ev("docs", 3, "turn_finished", failed.clone()), true);
        assert_eq!(told.len(), 1);
        service.track(&ev("docs", 3, "turn_finished", failed), false, Some(42));
        assert!(service.in_flight.is_empty() && service.replay_floor().is_none());
    }

    #[tokio::test]
    async fn a_message_that_ends_in_line_keeps_where_it_began_for_its_bounce() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        let from = json!({"from": {"bot": "api.lead", "turn": 1, "bot_id": 7}});
        let queued = in_line("docs", 5, "queued", from.clone());
        service.bounced(&queued, true);
        service.track(&queued, false, Some(40));
        // It fails before any turn takes it: its bounce restarts from where
        // it was queued, not from its end.
        let mut ended = in_line(
            "docs",
            5,
            "message_ended",
            json!({"status": "failed", "error": "provider_http_400"}),
        );
        ended["data"]["from"] = from["from"].clone();
        assert_eq!(service.began(&ended), Some(40));
        assert_eq!(service.bounced(&ended, true).len(), 1);
    }

    #[tokio::test]
    async fn a_message_that_ends_in_line_bounces_though_its_sender_hears_every_end() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        service
            .watchers
            .insert("calc.fix".into(), vec!["calc.lead".into()]);
        service.lookouts.insert("calc.lead".into(), seated());
        let from = json!({"from": {"bot": "calc.lead", "turn": 1, "bot_id": 1}});
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        // A turn that ends is told by the tasks source: no bounce.
        service.bounced(&ev("calc.fix", 4, "accepted", from.clone()), true);
        let told = service.bounced(&ev("calc.fix", 4, "turn_finished", failed.clone()), true);
        assert!(told.is_empty());
        // A message that fails before any turn takes it is no event there,
        // so only its bounce tells its sender.
        let queued = in_line("calc.fix", 5, "queued", from.clone());
        service.bounced(&queued, true);
        let mut ended = in_line("calc.fix", 5, "message_ended", failed);
        ended["data"]["from"] = from["from"].clone();
        assert_eq!(service.bounced(&ended, true).len(), 1);
    }

    #[tokio::test]
    async fn a_message_steered_into_a_commons_invite_s_failed_turn_bounces() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        service
            .watchers
            .insert("calc.fix".into(), vec!["calc.lead".into()]);
        service.lookouts.insert("calc.lead".into(), seated());
        let from = json!({"from": {"bot": "calc.lead", "turn": 1, "bot_id": 1}});
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        // The lead steers into a turn: the person's turn ends as the tasks
        // source tells it, but an invite's ends with no event, so the lead
        // hears it fail only by its bounce, as for a lookout note's turn.
        for (turn, started, bounces) in [
            (4, json!({"node": 2}), false),
            (
                6,
                json!({"origin": "commons", "request_id": "commons.invite.t"}),
                true,
            ),
            (8, json!({"request_id": "lookout-abc"}), true),
        ] {
            service.bounced(&ev("calc.fix", turn, "accepted", started), true);
            let mut steered = json!({"bot": "calc.fix", "turn": turn, "message": turn + 1,
                "event": "steered", "data": {"message": turn + 1, "node": 9}});
            steered["data"]["from"] = from["from"].clone();
            service.bounced(&steered, true);
            let ended = ev("calc.fix", turn, "turn_finished", failed.clone());
            assert_eq!(service.bounced(&ended, true).len(), usize::from(bounces));
        }
    }

    #[tokio::test]
    async fn a_message_a_failed_turn_never_carried_out_goes_back_to_its_sender() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        let from = |bot: &str| json!({"from": {"bot": bot, "turn": 1, "bot_id": 7}});
        let failed = json!({"status": "failed", "error": "provider_http_400"});
        // A message from another agent starts the turn; one more joins it.
        assert!(
            service
                .bounced(&ev("docs", 4, "accepted", from("api.lead")), true)
                .is_empty()
        );
        service.bounced(&ev("docs", 4, "steered", from("web.lead")), true);
        service.bounced(&ev("docs", 4, "steered", from("api.lead")), true);
        let told = service.bounced(&ev("docs", 4, "turn_finished", failed.clone()), true);
        let to: Vec<(&str, Option<i64>, i64, &str)> = (told.iter())
            .map(|(to, id, _, turn, error)| (to.as_str(), *id, *turn, error.as_str()))
            .collect();
        assert_eq!(
            to,
            [
                ("api.lead", Some(7), 4, "provider_http_400"),
                ("web.lead", Some(7), 4, "provider_http_400")
            ]
        );
        assert!(
            service
                .bounced(&ev("docs", 4, "turn_finished", failed.clone()), true)
                .is_empty()
        );
        // Not a completed turn, one that said nothing, the replay's, nor a
        // message the bot sent itself.
        for (turn, end, live, sender) in [
            (5, json!({"status": "completed"}), true, "api.lead"),
            (
                6,
                json!({"status": "failed", "error": "empty_completion"}),
                true,
                "api.lead",
            ),
            (7, failed.clone(), false, "api.lead"),
            (8, failed.clone(), true, "docs"),
        ] {
            service.bounced(&ev("docs", turn, "queued", from(sender)), live);
            assert!(
                service
                    .bounced(&ev("docs", turn, "turn_finished", end), live)
                    .is_empty()
            );
        }
        // Nor a lead whose lookout hears the bot: its task's end reaches it.
        service
            .watchers
            .insert("docs".into(), vec!["api.lead".into()]);
        service.bounced(&ev("docs", 9, "accepted", from("api.lead")), true);
        assert!(
            service
                .bounced(&ev("docs", 9, "turn_finished", failed), true)
                .is_empty()
        );
        assert_eq!(
            bounce_note("docs", 4, "provider_http_400"),
            "[your message to docs was not carried out: turn 4 ended provider_http_400]"
        );
    }

    fn service(store: PathBuf, records: &[Value]) -> Service {
        Service {
            runner: sources::Runner::new(store.join("sources"), tokio::sync::mpsc::channel(1).0),
            store,
            waiting: WAITING,
            records: (records.iter())
                .map(|r| (r["name"].as_str().unwrap().to_owned(), r.clone()))
                .collect(),
            made: Made::of(
                &(records.iter())
                    .map(|r| (r["name"].as_str().unwrap().to_owned(), r.clone()))
                    .collect(),
            ),
            subscribers: HashMap::new(),
            files: subs::Read::default(),
            read_at: HashMap::new(),
            follows: None,
            next_until: None,
            unwatched_why: None,
            socket: PathBuf::new(),
            lookouts: HashMap::new(),
            log: PathBuf::new(),
            seated: 0,
            live: true,
            replay_over: true,
            cursor: None,
            saved: None,
            saved_steady: None,
            changed: false,
            restored: HashMap::new(),
            restored_bounces: None,
            kept: HashMap::new(),
            resume: None,
            read: None,
            replay: None,
            in_flight: HashMap::new(),
            bouncing: HashMap::new(),
            watchers: HashMap::new(),
            source_watchers: HashMap::new(),
            rewriting: HashSet::new(),
            early: Vec::new(),
            agents_kept: None,
            senders: BoundedMap::new(),
            askers: BoundedMap::new(),
        }
    }

    #[test]
    fn a_bot_is_watched_while_its_file_lasts() {
        let mut service = service(PathBuf::new(), &[]);
        service.lookouts.insert("calc.lead".into(), lookout());
        service
            .lookouts
            .insert("reviewer".into(), Lookout::new("reviewer"));
        let file = sub("calc", &["calc.lead"], &[]);
        service
            .subscribers
            .insert("reviewer".into(), vec![file.clone()]);
        service
            .subscribers
            .insert("calc.lead".into(), vec![sub("ops", &[], &["ops.*"])]);
        service.resubscribe(true);
        assert_eq!(service.lookouts["reviewer"].subs, [file]);
        let names: Vec<&str> = service.lookouts["calc.lead"]
            .subs
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["ops"]);
        assert!(
            service.lookouts["reviewer"]
                .others
                .contains_key("calc.lead")
        );
        // A lead is no different: without its file, nothing is watched for
        // it, and what waited for it goes.
        let held = std::env::temp_dir().join(format!("sonny-unheld-{}.json", std::process::id()));
        std::fs::write(&held, "{}").unwrap();
        service.lookouts.get_mut("calc.lead").unwrap().held = Some(held.clone());
        service.subscribers.clear();
        service.resubscribe(true);
        assert!(service.lookouts.is_empty());
        self::held::written();
        assert!(!held.exists());
    }

    #[test]
    fn a_slow_disk_holds_one_body_a_file_and_the_newest_lands() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        /// A body not yet written or dropped: what a slow disk keeps.
        struct Live(Arc<AtomicUsize>, Vec<u8>);
        impl Drop for Live {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let dir = std::env::temp_dir().join(format!("sonny-slow-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("held.json");
        // The writer is held up, as by a disk that stalls: what the
        // lookouts hand it meanwhile waits.
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let (stalling, writer) = std::sync::mpsc::channel();
        held::then(PathBuf::new(), move |_| {
            let _ = stalling.send(());
            let _ = stalled.recv();
        });
        writer.recv().unwrap();
        let (live, most, encoded) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        // A lookout busier than the disk: a body of 64 KiB a tick, many
        // ticks while the disk is stalled.
        for tick in 0..2_000u32 {
            live.fetch_add(1, Ordering::SeqCst);
            let body = Live(live.clone(), tick.to_be_bytes().repeat(16 * 1024));
            let encoded = encoded.clone();
            held::write(
                path.clone(),
                held::Body::later(move || {
                    encoded.fetch_add(1, Ordering::SeqCst);
                    body.1.clone()
                }),
            );
            most.fetch_max(live.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        // What waits levelled off at one body, never encoded until written.
        assert_eq!(most.load(Ordering::SeqCst), 1);
        assert_eq!(held::waiting(&dir), 1);
        assert_eq!(encoded.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
        held::written();
        // The newest is on disk, and only it was encoded.
        assert_eq!(encoded.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            1_999u32.to_be_bytes().repeat(16 * 1024)
        );
        assert_eq!(live.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slow_disk_holds_one_checkpoint_and_the_newest_lands() {
        let dir =
            std::env::temp_dir().join(format!("sonny-slow-checkpoint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let mut service = service(store.clone(), &[]);
        service.lookouts.insert("calc.lead".into(), seated());
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let (stalling, writer) = std::sync::mpsc::channel();
        held::then(PathBuf::new(), move |_| {
            let _ = stalling.send(());
            let _ = stalled.recv();
        });
        writer.recv().unwrap();
        // A tick a checkpoint, many ticks while the disk is stalled: each
        // waits in place of the one before, the clone it holds let go.
        for tick in 1..=500 {
            (service.cursor, service.read) = (Some(tick), Some(tick));
            service.changed = true;
            service.save_cursor();
        }
        assert_eq!(held::calls_waiting(&store), 1);
        release.send(()).unwrap();
        held::written();
        assert_eq!(checkpoint(&store).unwrap().offset, 500);
        assert_eq!(marks(&store), (Some(500), Some(500)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lookout_holds_as_many_from_sources_as_the_settings_say() {
        let record = json!({"name": "calc.fix", "bot_id": 4, "workspace": "/", "status": "idle"});
        let mut service = service(PathBuf::new(), std::slice::from_ref(&record));
        service.waiting = 0;
        let sub = subs::Sub::commons("tidy", Some(4));
        (service.subscribers).insert("calc.fix".into(), vec![sub]);
        assert!(service.place(&record));
        assert_eq!(service.lookouts["calc.fix"].waiting, 0);
    }

    #[test]
    fn a_subscription_made_for_another_bot_of_the_name_is_not_held() {
        let record = json!({"name": "calc.fix", "bot_id": 4, "workspace": "/", "status": "idle"});
        let mut service = service(PathBuf::new(), std::slice::from_ref(&record));
        let theirs = subs::Sub::commons("flaky", Some(2));
        let own = subs::Sub::commons("tidy", Some(4));
        (service.subscribers).insert("calc.fix".into(), vec![theirs, own.clone()]);
        assert!(service.place(&record));
        assert_eq!(
            service.lookouts["calc.fix"].subs,
            std::slice::from_ref(&own)
        );
        service.resubscribe(true);
        assert_eq!(service.lookouts["calc.fix"].subs, [own]);
    }

    #[tokio::test]
    async fn a_task_s_events_are_told_in_the_order_they_happened_though_read_out_of_it() {
        let (client, mut got) = submits().await;
        let mut lookout = seated();
        let from = json!({"from": {"bot": "calc.docs"}, "node": 4});
        lookout.event(&at(ev("calc.fix", 5, "queued", from), 10), None);
        let finished = json!({"status": "completed"});
        lookout.event(&at(ev("calc.fix", 4, "turn_finished", finished), 11), None);
        let mut due = std::mem::take(&mut lookout.due);
        assert_eq!(due.len(), 2);
        let later = due.pop().unwrap();
        let earlier = due.pop().unwrap();
        // Both reads start; the later one ends first.
        let started = Instant::now();
        for pending in [&earlier, &later] {
            (lookout.reading).push((started, (*pending).clone()));
        }
        lookout.read(started, &later, says("done")(&later));
        assert!(
            lookout.blocked(&lookout.heard[0]),
            "an earlier read is under way"
        );
        lookout.read(started, &earlier, says("look at this")(&earlier));
        let froms: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.from.as_deref().unwrap())
            .collect();
        assert_eq!(froms, ["calc.docs", "calc.fix replied, completed"]);
        assert!(!lookout.blocked(&lookout.heard[1]));
        // Waiting out a group interval keeps that order, and so does the
        // note once it goes.
        let (woken, _woke) = tokio::sync::mpsc::channel(4);
        lookout.sent_ms = epoch_ms();
        lookout.wake(&client, &woken);
        let froms: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.from.as_deref().unwrap())
            .collect();
        assert_eq!(froms, ["calc.docs", "calc.fix replied, completed"]);
        lookout.sent_ms = 0;
        lookout.wake(&client, &woken);
        let prompt = got.recv().await.unwrap()["prompt"].clone();
        assert_eq!(
            told(prompt.as_str().unwrap()),
            "[tasks · calc.fix · calc.docs]\nlook at this\n\
             [tasks · calc.fix · calc.fix replied, completed]\ndone"
        );
    }

    #[test]
    fn a_task_s_event_kept_on_disk_keeps_its_place_for_one_read_again() {
        let dir = std::env::temp_dir().join(format!("sonny-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calc.lead.json");
        let mut lookout = seated();
        lookout.restore(path.clone());
        let from = json!({"from": {"bot": "calc.docs"}, "node": 4});
        lookout.event(&at(ev("calc.fix", 5, "queued", from), 10), None);
        let finished = json!({"status": "completed"});
        lookout.event(&at(ev("calc.fix", 4, "turn_finished", finished), 11), None);
        let mut due = std::mem::take(&mut lookout.due);
        let later = due.pop().unwrap();
        let earlier = due.pop().unwrap();
        let started = Instant::now();
        for pending in [&earlier, &later] {
            (lookout.reading).push((started, (*pending).clone()));
        }
        // The later read ends and is kept; the lookout stops before the
        // earlier one does.
        lookout.read(started, &later, says("done")(&later));
        lookout.flush();
        held::written();
        let mut again = seated();
        again.replay_over = false;
        again.restore(path.clone());
        assert_eq!(again.heard.len(), 1);
        assert_eq!(again.heard[0].order, later.order);
        // While the replay has not reached the earlier one, nothing has
        // begun reading it: the kept event waits all the same.
        assert!(again.blocked(&again.heard[0]));
        again.caught_up();
        assert!(!again.blocked(&again.heard[0]));
        // Read again from the stream, the earlier one holds it back while
        // under way, and is told before it.
        again.reading.push((started, earlier.clone()));
        assert!(again.blocked(&again.heard[0]));
        again.read(started, &earlier, says("look at this")(&earlier));
        let froms: Vec<&str> = (again.heard.iter())
            .map(|heard| heard.event.from.as_deref().unwrap())
            .collect();
        assert_eq!(froms, ["calc.docs", "calc.fix replied, completed"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steer_goes_in_the_next_note_with_what_waits_before_it_in_its_task() {
        let big = "x".repeat(sources::NOTE_BYTES / 2);
        let heard = |event: sources::Event, order| {
            let subs = vec!["chat".to_owned()];
            let due = false;
            (
                0,
                sources::Heard {
                    event,
                    subs,
                    order,
                    due,
                },
            )
        };
        let task = |text: &str, steer| sources::Event {
            source: activity::SOURCE.into(),
            topic: Some("calc.fix".into()),
            steer,
            ..slack(text, false)
        };
        let ready = [
            heard(slack(&big, false), 0),
            heard(slack(&big, false), 0),
            heard(task("asked", false), 1),
            heard(slack(&big, false), 0),
            heard(task("the person wrote", true), 2),
        ];
        // The steer and what came before it in its task, then the rest
        // in order while they fit.
        assert_eq!(bounded(&ready), [true, false, true, false, true]);
        // One that fits nothing else still goes.
        assert_eq!(bounded(&ready[..1]), [true]);
        // A steer with more before it in its task than a note holds: the
        // task's events go in order while they fit, the steer later.
        let third = "x".repeat(sources::NOTE_BYTES / 3);
        let much = [
            heard(task(&third, false), 1),
            heard(task(&third, false), 2),
            heard(task(&third, false), 3),
            heard(task("the person wrote", true), 4),
        ];
        assert_eq!(bounded(&much), [true, true, false, false]);
    }

    #[test]
    fn a_subscription_s_filter_reads_the_task_events_fields() {
        let mut lookout = seated();
        lookout.subs[0].filter = Some(json!({"type": ["turn.ended"], "status": ["failed"]}));
        for (turn, status) in [(1, "completed"), (2, "failed")] {
            let finished = json!({"status": status});
            lookout.event(
                &at(ev("calc.fix", turn, "turn_finished", finished), turn),
                None,
            );
        }
        lookout.event(
            &at(ev("calc.fix", 3, "accepted", json!({"node": 2})), 9),
            None,
        );
        read_due(&mut lookout, says("it broke"));
        let told: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.from.as_deref().unwrap())
            .collect();
        assert_eq!(told, ["calc.fix replied, failed"]);
        // A turn it sent a message into ends for it as the filter hears
        // it, asked for by whom the turn's start named.
        let asked = |from: Option<&str>| Asked {
            from: from.map(str::to_owned),
            origin: None,
            note: false,
        };
        let sent = |bot: &str, status: &str, asker: Option<Asked>| Sent {
            from: "calc.lead".into(),
            id: None,
            bot: bot.into(),
            turn: 7,
            status: status.into(),
            error: status.into(),
            asker,
            taken: true,
        };
        let you = Some(asked(Some("calc.lead")));
        assert!(lookout.hears_end(&sent("calc.fix", "failed", you.clone())));
        assert!(!lookout.hears_end(&sent("calc.fix", "completed", you.clone())));
        assert!(!lookout.hears_end(&sent("calc.other", "failed", you.clone())));
        // Asked for by the person, its end does not pass a filter for the
        // subscriber's own turns: the message bounces.
        lookout.subs[0].filter = Some(json!({"type": ["turn.ended"], "asked_by": ["you"]}));
        assert!(lookout.hears_end(&sent("calc.fix", "failed", you)));
        assert!(!lookout.hears_end(&sent("calc.fix", "failed", Some(asked(None)))));
        // Nor does a turn a lookout note started, which ends with no event.
        let note = Asked {
            note: true,
            ..asked(Some("calc.lead"))
        };
        assert!(!lookout.hears_end(&sent("calc.fix", "failed", Some(note))));
    }

    #[test]
    fn a_lead_is_watched_only_for_what_its_file_subscribes_it_to() {
        let record = |name: &str, id: i64, by: Option<&str>| {
            json!({"name": name, "bot_id": id, "workspace": "/", "status": "idle",
                "created_by": by, "created_by_id": by.map(|_| 1)})
        };
        let lead = record("calc.lead", 1, None);
        let mut service = service(
            PathBuf::new(),
            &[
                lead.clone(),
                record("calc.fix", 2, Some("calc.lead")),
                record("calc.review", 3, Some("calc.lead")),
                record("calc.ops", 4, Some("calc.lead")),
            ],
        );
        // Named like a lead, it is a bot like any other.
        assert!(!service.place(&lead));
        assert!(service.lookouts.is_empty());
        let tasks = vec![subs::Sub::lead("calc.lead", "calc")];
        service
            .subscribers
            .insert("calc.lead".into(), tasks.clone());
        // A task that subscribes for itself is still its lead's task.
        let own = vec![sub("own", &["calc.review"], &[])];
        service.subscribers.insert("calc.review".into(), own);
        assert!(service.place(&lead));
        let turn = |lookout: &mut Lookout, bot: &str, n: i64| {
            let asked = json!({"from": {"bot": "calc.lead"}});
            lookout.event(&ev(bot, n, "accepted", asked), Some("calc.lead"));
            let ended = json!({"status": "completed"});
            lookout.event(&ev(bot, n, "turn_finished", ended), Some("calc.lead"));
        };
        let lookout = service.lookouts.get_mut("calc.lead").unwrap();
        lookout.live = true;
        assert!(lookout.watches("calc.fix"));
        // Made before the lead was seated, its turn's end is news, with
        // the reply to read; and one that subscribes for itself is still
        // its lead's task: the lookout judges no one.
        turn(lookout, "calc.fix", 1);
        turn(lookout, "calc.review", 1);
        let read: Vec<(&str, i64)> = (lookout.due.iter())
            .map(|pending| (pending.task.as_str(), pending.turn))
            .collect();
        assert_eq!(read, [("calc.fix", 1), ("calc.review", 1)]);
        // Its own turns are never its news.
        lookout.due.clear();
        turn(lookout, "calc.lead", 2);
        assert!(lookout.due.is_empty());
    }

    #[test]
    fn each_event_reaches_only_the_lookouts_that_hear_its_bot() {
        let record = |name: &str, id: i64, by: Option<&str>| {
            json!({"name": name, "bot_id": id, "workspace": "/", "status": "idle",
                "created_by": by, "created_by_id": by.map(|_| 1)})
        };
        let mut service = service(
            PathBuf::new(),
            &[
                record("calc.lead", 1, None),
                record("calc.fix", 2, Some("calc.lead")),
                record("shop.lead", 3, None),
                record("shop.cart", 4, Some("shop.lead")),
            ],
        );
        for (lead, project) in [("calc.lead", "calc"), ("shop.lead", "shop")] {
            let tasks = vec![subs::Sub::lead(lead, project)];
            service.subscribers.insert(lead.into(), tasks);
        }
        for record in service.records.values().cloned().collect::<Vec<_>>() {
            service.place(&record);
        }
        service.index();
        let delta = |bot: &str| json!({"event": "text_delta", "bot": bot, "turn": 1, "data": {}});
        assert_eq!(service.hearing(&delta("calc.fix")), ["calc.lead"]);
        // Its own events are no one's news, its own lookout's either.
        assert!(service.hearing(&delta("shop.lead")).is_empty());
        assert!(service.hearing(&delta("stray")).is_empty());
        // Each keeps only the bots it watches.
        let calc = &service.lookouts["calc.lead"];
        assert!(calc.hears("calc.fix") && !calc.hears("shop.cart") && !calc.hears("calc.lead"));
        // A bot made reaches every lookout, and each checks that bot alone.
        let made = json!({"event": "created", "bot": "calc.docs",
            "data": {"bot_id": 5, "created_by": "calc.lead", "created_by_id": 1}});
        let mut all = service.hearing(&made);
        all.sort();
        assert_eq!(all, ["calc.lead", "shop.lead"]);
        let tell = |service: &mut Service, event: &Value| {
            for name in service.hearing(event) {
                service.lookouts.get_mut(&name).unwrap().event(event, None);
            }
            service.index_bot(event["bot"].as_str().unwrap());
        };
        tell(&mut service, &made);
        assert_eq!(service.hearing(&delta("calc.docs")), ["calc.lead"]);
        assert!(service.lookouts["calc.lead"].hears("calc.docs"));
        assert!(!service.lookouts["shop.lead"].hears("calc.docs"));
        // Deleted, it is heard by no one, and seated nowhere.
        tell(
            &mut service,
            &json!({"event": "deleted", "bot": "calc.docs", "data": {}}),
        );
        assert!(service.hearing(&delta("calc.docs")).is_empty());
        assert!(!service.lookouts["calc.lead"].hears("calc.docs"));
    }

    #[tokio::test]
    async fn every_subscription_steer_counts_though_its_note_joins_no_turn() {
        let (client, _got) = submits().await;
        let mut lookout = seated();
        for bot in ["calc.fix", "calc.docs"] {
            lookout.globbed.insert(bot.to_owned());
        }
        let failed = Some(json!({"status": ["failed"]}));
        let mut fixes = sub("fixes", &[], &["calc.fix"]);
        fixes.steer = failed.clone();
        let mut docs = sub("docs", &[], &["calc.docs"]);
        docs.steer = failed;
        lookout.subs = vec![fixes, docs.clone()];
        lookout.sync(&["calc.fix".to_owned(), "calc.docs".to_owned()]);
        for (n, bot) in ["calc.fix", "calc.docs"].into_iter().enumerate() {
            let ask = json!({"from": {"bot": "calc.lead"}});
            let cursor = 10 * n as i64;
            lookout.event(&at(ev(bot, 5, "accepted", ask), cursor + 1), None);
            let failed = json!({"status": "failed"});
            lookout.event(&at(ev(bot, 5, "turn_finished", failed), cursor + 2), None);
        }
        read_due(&mut lookout, says("it broke"));
        let (woken, _woke) = tokio::sync::mpsc::channel(4);
        lookout.wake(&client, &woken);
        let (told, ..) = lookout.sending.as_ref().unwrap();
        let mut steered: Vec<&str> = (told.iter())
            .filter_map(|heard| heard.event.steer_by.as_deref())
            .collect();
        steered.sort_unstable();
        assert_eq!(steered, ["docs", "fixes"]);
        // One put in another's place while the note is under way counts
        // nothing of it once it lands.
        docs.steer = None;
        let fixes = lookout.subs[0].clone();
        lookout.resubscribed(vec![fixes, docs]);
        lookout.answered(Ok(()));
        let now = epoch_ms() as u64;
        assert_eq!(
            lookout
                .counts
                .of("fixes", &lookout.of("fixes").unwrap_or_default(), now)
                .unwrap()["steers"],
            1
        );
        assert!(
            lookout
                .counts
                .of("docs", &lookout.of("docs").unwrap_or_default(), now)
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_note_goes_beside_the_stream_and_one_lost_with_the_connection_is_news_again() {
        let (client, mut got) = submits().await;
        let mut lookout = seated();
        let ended = |lookout: &mut Lookout, turn: i64| {
            let from = json!({"from": {"bot": "calc.lead"}});
            lookout.event(&at(ev("calc.fix", turn, "accepted", from), 2 * turn), None);
            let finished = json!({"status": "completed"});
            lookout.event(
                &at(
                    ev("calc.fix", turn, "turn_finished", finished),
                    2 * turn + 1,
                ),
                None,
            );
            read_due(lookout, says(&format!("done {turn}")));
        };
        ended(&mut lookout, 1);
        let (woken, _woke) = tokio::sync::mpsc::channel(4);
        lookout.wake(&client, &woken);
        assert!(lookout.sending.is_some() && lookout.heard.is_empty());
        // What it carries is kept on disk with what waits: the cursor may
        // pass it.
        assert!(!lookout.untold());
        // One note at a time: what comes meanwhile waits for the answer.
        ended(&mut lookout, 2);
        lookout.wake(&client, &woken);
        let prompt = got.recv().await.unwrap()["prompt"].clone();
        assert_eq!(
            told(prompt.as_str().unwrap()),
            "[tasks · calc.fix · calc.fix replied, completed]\ndone 1"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(got.try_recv().is_err());
        // The connection dropped before the answer came: what the note
        // carried waits again, before what came since.
        lookout.reconnected();
        assert!(lookout.sending.is_none());
        let ids: Vec<&str> = (lookout.heard.iter())
            .filter_map(|heard| heard.event.id.as_deref())
            .collect();
        assert_eq!(ids, ["calc.fix/1/ended", "calc.fix/2/ended"]);
    }

    #[tokio::test]
    async fn a_subscriptions_call_s_end_rereads_before_the_events_after_it() {
        let mut service = service(PathBuf::from("/nonexistent"), &[]);
        let event = |kind: &str, call: &str, data: Value| {
            let mut data = data;
            data["call_id"] = json!(call);
            json!({"event": kind, "bot": "reviewer", "turn": 2, "data": data})
        };
        let started = |name: &str, call: &str| {
            event(
                "tool_started",
                call,
                json!({"name": name, "answered_by": "sonny"}),
            )
        };
        assert!(!service.rewrote(&started("follows", "a")));
        assert!(!service.rewrote(&started("memory", "b")));
        assert!(!service.rewrote(&event("tool_started", "c", json!({"name": "memory"}))));
        assert!(!service.rewrote(&event("tool_completed", "b", json!({}))));
        assert!(service.rewrote(&event("tool_completed", "a", json!({}))));
        assert!(!service.rewrote(&event("tool_completed", "a", json!({}))));
        // A turn that ends forgets a call it never ended.
        assert!(!service.rewrote(&started("follows", "d")));
        assert!(!service.rewrote(&event("turn_finished", "", json!({}))));
        assert!(service.rewriting.is_empty());
        // Posting in the commons subscribes the poster.
        assert!(!service.rewrote(&started("commons", "e")));
        assert!(service.rewrote(&event("tool_completed", "e", json!({}))));
    }

    /// Who hears whom, sorted, to compare two services' indexes.
    fn index_of(service: &Service) -> Vec<(String, Vec<String>)> {
        let mut index: Vec<(String, Vec<String>)> = (service.watchers.iter())
            .map(|(bot, watchers)| {
                let mut watchers = watchers.clone();
                watchers.sort();
                (bot.clone(), watchers)
            })
            .collect();
        index.sort();
        index
    }

    #[tokio::test]
    async fn a_follow_written_is_live_before_the_next_event_as_a_whole_read_makes_it() {
        let dir = std::env::temp_dir().join(format!("lookout-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let records = [
            json!({"name": "shop.lead", "bot_id": 1}),
            json!({"name": "shop.fix", "bot_id": 2, "created_by": "shop.lead"}),
            json!({"name": "shop.docs", "bot_id": 3}),
        ];
        let mut watching = service(store.clone(), &records);
        watching.watch_follows();
        assert!(watching.follows.is_some(), "the folder is made and watched");
        assert_eq!(watching.noticed(), Some(Vec::new()));
        // Written as start_task or a person's script would, not by a call
        // the lookout sees: live at the next event, with no timer.
        subs::put(&store, "shop.lead", subs::Sub::lead("shop.lead", "shop")).unwrap();
        let changed = watching.noticed();
        if cfg!(target_os = "linux") {
            assert_eq!(changed, Some(vec!["shop.lead".to_owned()]));
        }
        assert!(watching.lookouts.contains_key("shop.lead"));
        assert_eq!(
            watching.watchers.get("shop.fix").map(Vec::as_slice),
            Some(&["shop.lead".to_owned()][..])
        );
        // The same as reading every file.
        let mut whole = service(store.clone(), &records);
        whole.reread();
        assert_eq!(whole.subscribers, watching.subscribers);
        assert_eq!(index_of(&whole), index_of(&watching));
        // Another follow beside it, then the first one's file removed.
        subs::put(&store, "shop.docs", subs::Sub::lead("shop.docs", "shop")).unwrap();
        watching.noticed();
        std::fs::remove_file(subs::dir(&store).join("shop.lead.json")).unwrap();
        watching.noticed();
        assert!(!watching.lookouts.contains_key("shop.lead"));
        assert!(!watching.watchers.contains_key("shop.fix"));
        let mut whole = service(store.clone(), &records);
        whole.reread();
        assert_eq!(whole.subscribers, watching.subscribers);
        assert_eq!(index_of(&whole), index_of(&watching));
        // The lookout's own write, read at once, is not read a second time.
        let sub = watching.subscribers["shop.docs"][0].clone();
        watching.end_sub("shop.docs", &sub, "a test ended it");
        watching.reread();
        assert!(watching.subscribers.is_empty());
        let follows = watching.follows.as_ref().unwrap();
        assert_eq!(follows.take(), watch::Changed::None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_follows_folder_removed_while_watched_is_watched_again() {
        let dir = std::env::temp_dir().join(format!("lookout-rewatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let mut watching = service(store.clone(), &[json!({"name": "shop.lead", "bot_id": 1})]);
        watching.watch_follows();
        subs::put(&store, "shop.lead", subs::Sub::lead("shop.lead", "shop")).unwrap();
        watching.noticed();
        assert!(watching.lookouts.contains_key("shop.lead"));
        std::fs::remove_dir_all(subs::dir(&store)).unwrap();
        // Every file read again, and the folder made and watched anew.
        assert_eq!(watching.noticed(), None);
        assert!(watching.subscribers.is_empty() && watching.follows.is_some());
        subs::put(&store, "shop.lead", subs::Sub::lead("shop.lead", "shop")).unwrap();
        watching.noticed();
        assert!(watching.lookouts.contains_key("shop.lead"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_note_is_the_lookout_s_and_quotes_the_person_s_words() {
        let (client, mut got) = submits().await;
        let mut lookout = seated();
        lookout.event(
            &at(ev("calc.fix", 5, "accepted", json!({"node": 9})), 1),
            None,
        );
        read_due(&mut lookout, says("yes, ship it"));
        let docs = json!({"from": {"bot": "calc.docs"}, "node": 10});
        lookout.event(&at(ev("calc.fix", 6, "queued", docs), 2), None);
        read_due(&mut lookout, says("ship it"));
        let (woken, _woke) = tokio::sync::mpsc::channel(4);
        lookout.wake(&client, &woken);
        let submit = got.recv().await.unwrap();
        assert_eq!(submit["origin"], ORIGIN);
        assert_eq!(submit["delivery"], "steer");
        assert_eq!(submit["quotes"], json!([{"bot": "calc.fix", "message": 5}]));
        // The person's words only as the daemon quotes them; an agent's as
        // it wrote them.
        assert_eq!(
            told(submit["prompt"].as_str().unwrap()),
            "[tasks · calc.fix · the person]\n\
             (their words are quoted below, from calc.fix/5)\n\
             [tasks · calc.fix · calc.docs]\nship it"
        );
    }

    #[tokio::test]
    async fn words_the_daemon_will_not_quote_go_again_named_by_their_turn() {
        let (client, mut got) = submits().await;
        let mut lookout = seated();
        lookout.event(
            &at(ev("calc.fix", 5, "accepted", json!({"node": 9})), 1),
            None,
        );
        read_due(&mut lookout, says("ship it"));
        let (woken, _woke) = tokio::sync::mpsc::channel(4);
        lookout.wake(&client, &woken);
        got.recv().await.unwrap();
        lookout.answered(Err("quote_too_large".into()));
        assert!(lookout.refused.is_none());
        lookout.wake(&client, &woken);
        let submit = got.recv().await.unwrap();
        assert!(submit.get("quotes").is_none());
        assert_eq!(
            told(submit["prompt"].as_str().unwrap()),
            "[tasks · calc.fix · the person]\n\
             (their words are in calc.fix/5, which could not be quoted)"
        );
    }

    #[tokio::test]
    async fn the_stream_starts_again_before_the_oldest_turn_still_under_way() {
        let dir = std::env::temp_dir().join(format!("lookout-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let mut service = service(store.clone(), &[]);
        service.cursor = Some(90);
        service.in_flight.insert(("calc.fix".into(), 7), 40);
        service.in_flight.insert(("calc.docs".into(), 9), 60);
        service.save_cursor();
        held::written();
        assert_eq!(marks(&store), (Some(90), Some(39)));
        // Nothing under way: it starts again where its news ended.
        service.in_flight.clear();
        service.save_cursor();
        held::written();
        assert_eq!(marks(&store), (Some(90), Some(90)));
        // A bounce whose note is under way is told again from its start:
        // its end is news and its start names whose message it carried.
        let telling = Telling {
            note: tokio::spawn(async {}).abort_handle(),
            began: Some(30),
            ended: Some(50),
        };
        service
            .bouncing
            .insert(("calc.fix".into(), 7, "calc.lead".into()), telling);
        service.save_cursor();
        held::written();
        assert_eq!(marks(&store), (Some(49), Some(29)));
        // The daemon took it: nothing holds the stream.
        service.bouncing.clear();
        service.save_cursor();
        held::written();
        assert_eq!(marks(&store), (Some(90), Some(90)));
        std::fs::write(cursor_path(&store), "12").unwrap();
        assert_eq!(marks(&store), (Some(12), Some(12)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_restart_tells_each_subscriber_only_what_came_after_its_own_mark() {
        let dir = std::env::temp_dir().join(format!("lookout-told-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        // Each lead and its task, seated, as a lookout starting holds them.
        let lead = |lead: &str, task: &str| {
            let mut lookout = Lookout::new(lead);
            let project = lead.split('.').next().unwrap();
            lookout.subs = vec![subs::Sub::lead(lead, project)];
            lookout.lineage.insert(task.to_owned());
            lookout.sync(&[task.to_owned()]);
            lookout
        };
        let at = |bot: &str, turn: i64, kind: &str, cursor: i64| {
            at(ev(bot, turn, kind, json!({"status": "completed"})), cursor)
        };
        let hearing = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let pending = |turn: i64| activity::Pending {
            task: "calc.fix".into(),
            maker: None,
            turn,
            order: 50,
            kind: activity::Kind::Words {
                from: activity::PERSON.into(),
                node: None,
                brief: None,
            },
        };
        // calc.lead's news from event 50 waits untold; shop.lead was told
        // everything up to 90.
        let mut first = service(store.clone(), &[]);
        let mut calc = lead("calc.lead", "calc.fix");
        calc.due.push(pending(5));
        calc.from = Some(50);
        first.lookouts.insert("calc.lead".into(), calc);
        first
            .lookouts
            .insert("shop.lead".into(), lead("shop.lead", "shop.fix"));
        first.cursor = Some(90);
        first.save_cursor();
        held::written();
        // The stream starts again before calc.lead's news; shop.lead's own
        // mark is kept beside it.
        assert_eq!(marks(&store), (Some(49), Some(49)));
        assert_eq!(
            told_marks(&store),
            HashMap::from([("shop.lead".to_owned(), 90)])
        );
        // Nothing waits: no mark of its own past where the stream starts.
        first.lookouts.get_mut("calc.lead").unwrap().due.clear();
        first.save_cursor();
        held::written();
        assert_eq!(marks(&store), (Some(90), Some(90)));
        assert!(told_marks(&store).is_empty());
        first
            .lookouts
            .get_mut("calc.lead")
            .unwrap()
            .due
            .push(pending(5));
        first.lookouts.get_mut("calc.lead").unwrap().from = Some(50);
        first.save_cursor();
        held::written();

        // The next lookout, as it starts.
        let mut again = service(store.clone(), &[]);
        again.live = false;
        again.resume = marks(&store).0;
        again.kept = told_marks(&store);
        again
            .lookouts
            .insert("calc.lead".into(), lead("calc.lead", "calc.fix"));
        again
            .lookouts
            .insert("shop.lead".into(), lead("shop.lead", "shop.fix"));
        again.resume = again.floor().or(again.resume);
        again.mark_told();
        assert_eq!(again.resume, Some(49));
        assert_eq!(again.lookouts["calc.lead"].told_to, None);
        assert_eq!(again.lookouts["shop.lead"].told_to, Some(90));
        again.go_live();
        // A task's turn that ended between the two marks is news to the
        // lead that never heard it, and history to the one told it.
        for cursor in [60, 61] {
            let kind = if cursor == 60 {
                "accepted"
            } else {
                "turn_finished"
            };
            again.hand(
                &at("calc.fix", 7, kind, cursor),
                &hearing(&["calc.lead"]),
                Some(cursor),
                true,
            );
            again.hand(
                &at("shop.fix", 3, kind, cursor),
                &hearing(&["shop.lead"]),
                Some(cursor),
                true,
            );
        }
        // The person's words and the turn's reply, to read.
        assert_eq!(again.lookouts["calc.lead"].due.len(), 2);
        assert_eq!(again.lookouts["calc.lead"].from, Some(60));
        let shop = &again.lookouts["shop.lead"];
        assert!(shop.due.is_empty() && !shop.untold() && !shop.live);
        // Its mark kept while the stream is behind it.
        assert_eq!(again.lookouts["shop.lead"].mark(again.cursor), Some(90));
        // Past its mark, what it hears is news again.
        for (cursor, kind) in [(91, "accepted"), (92, "turn_finished")] {
            again.hand(
                &at("shop.fix", 4, kind, cursor),
                &hearing(&["shop.lead"]),
                Some(cursor),
                true,
            );
        }
        let shop = &again.lookouts["shop.lead"];
        assert_eq!(shop.due.len(), 2);
        assert!(shop.told_to.is_none() && shop.live);
        // The replay's end catches up any mark still ahead.
        let calc = again.lookouts.get_mut("calc.lead").unwrap();
        calc.told_to = Some(500);
        calc.live = false;
        calc.caught_up();
        assert!(calc.told_to.is_none() && calc.live);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lookout_runs_while_one_holds_its_lock_whatever_pid_it_names() {
        let dir = std::env::temp_dir().join(format!("lookout-running-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        assert!(!running(&store));
        // A lookout gone before a restart, its pid now another process's.
        std::fs::write(dir.join("state.sqlite.lookout.lock"), "1").unwrap();
        assert!(!running(&store));
        let held = lock(&store).unwrap().unwrap();
        assert!(running(&store));
        // Asking leaves it held.
        assert!(lock(&store).unwrap().is_none());
        drop(held);
        // A process another test starts at that instant may share the lock
        // until it runs its command, which closes it.
        let let_go = (0..100).any(|_| {
            let gone = !running(&store);
            if !gone {
                std::thread::sleep(Duration::from_millis(10));
            }
            gone
        });
        assert!(let_go);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_the_lookout_writes_beside_the_store_is_its_owner_s_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = std::env::temp_dir().join(format!("lookout-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A folder it makes is owner-only; the one it was given keeps its mode.
        let made = dir.join("state.sqlite.sources").join("deep");
        make_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700);
        assert_eq!(mode(made.parent().unwrap()), 0o700);
        make_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o755);
        // A file is owner-only from its making, and the partial is gone.
        let (partial, path) = (dir.join(".cursor.partial"), dir.join("cursor"));
        std::fs::write(&partial, "stale").unwrap();
        write_moved(&partial, &path, "12 10").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "12 10");
        assert_eq!(mode(&path), 0o600);
        assert!(!partial.exists());
        let held = hold(&dir.join("state.sqlite.lookout.lock")).unwrap();
        assert!(held.is_some());
        assert_eq!(mode(&dir.join("state.sqlite.lookout.lock")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_says_whether_it_watches_from_the_start() {
        let dir = std::env::temp_dir().join(format!("lookout-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        assert_eq!(status(&store, "calc.lead"), "Lookout · not running");
        let held = lock(&store).unwrap().unwrap();
        let now = epoch_ms();
        let log = dir.join("state.sqlite.lookout.jsonl");
        append(
            &log,
            &json!({"at_ms": now, "lead": "calc.lead", "seated": true}),
        );
        held::written();
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        append(
            &log,
            &json!({"at_ms": now, "lead": "calc.lead", "woke": []}),
        );
        append(
            &log,
            &json!({"at_ms": now - 2 * 24 * 60 * 60 * 1000, "lead": "calc.lead", "woke": []}),
        );
        held::written();
        assert_eq!(
            status(&store, "calc.lead"),
            "Lookout · watching · 1 update in the last day"
        );
        // What a full lookout left waiting, and did not keep, shows too.
        append(
            &log,
            &json!({"at_ms": now, "lead": "calc.lead", "woke": [], "waiting": 40}),
        );
        append(
            &log,
            &json!({"at_ms": now, "lead": "calc.lead", "source": "chat", "skipped": "full"}),
        );
        held::written();
        assert_eq!(
            status(&store, "calc.lead"),
            "Lookout · watching · 2 updates in the last day · 40 waiting · 1 not kept"
        );
        assert_eq!(
            status(&store, "shop.lead"),
            "Lookout · not watching this lead yet"
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn side_chats_are_never_tasks() {
        let mut lookout = lookout();
        lookout.subs = vec![subs::Sub::lead("shop.lead", "shop")];
        lookout.lead = "shop.lead".into();
        lookout.lineage_of(&json!({"event": "forked", "bot": "shop.fix", "data": {}}));
        lookout.lineage_of(&json!({"event": "forked", "bot": "shop.fix.side-1a2b3c",
            "data": {"expire_ms": 900_000}}));
        lookout.lineage_of(&json!({"event": "forked", "bot": "shop.lead.side-4d5e6f",
            "data": {"created_by": "shop.lead", "expire_ms": 900_000}}));
        assert!(lookout.watches("shop.fix"));
        assert!(!lookout.watches("shop.fix.side-1a2b3c"));
        assert!(!lookout.watches("shop.lead.side-4d5e6f"));
    }

    #[test]
    fn another_lead_and_its_tasks_are_heard_only_when_asked_for() {
        let mut lookout = lookout();
        lookout.subs = vec![subs::Sub::lead("shop.lead", "shop")];
        lookout.lead = "shop.lead".into();
        lookout.lineage_of(&json!({"event": "created", "bot": "shop.lead.billing", "data": {}}));
        lookout.lineage_of(&json!({"event": "created", "bot": "shop.invoices",
            "data": {"created_by": "shop.lead.billing"}}));
        lookout.lineage_of(&json!({"event": "created", "bot": "shop.stray", "data": {}}));
        // The project's names, as the first lead hears them: not the other
        // lead's, nor its task's.
        assert!(lookout.watches("shop.stray"));
        assert!(!lookout.watches("shop.lead.billing"));
        assert!(!lookout.watches("shop.invoices"));
        // A subscription that names it is heard.
        lookout
            .subs
            .push(sub("billing", &[], &["shop.lead.billing"]));
        let records = HashMap::from([
            ("shop.lead.billing".to_owned(), json!({})),
            (
                "shop.invoices".to_owned(),
                json!({"created_by": "shop.lead.billing"}),
            ),
            ("shop.stray".to_owned(), json!({})),
        ]);
        lookout.roots(&records, &Made::of(&records));
        assert!(lookout.watches("shop.lead.billing"));
        assert!(!lookout.watches("shop.invoices"));
    }

    #[test]
    fn a_gone_leads_tasks_stay_off_the_first_lead() {
        let mut lookout = lookout();
        lookout.subs = vec![subs::Sub::lead("shop.lead", "shop")];
        lookout.lead = "shop.lead".into();
        // shop.lead.billing was deleted; its task and the task's own task
        // live on.
        let records = HashMap::from([
            (
                "shop.invoices".to_owned(),
                json!({"created_by": "shop.lead.billing"}),
            ),
            (
                "shop.invoices-pdf".to_owned(),
                json!({"created_by": "shop.invoices"}),
            ),
            ("shop.stray".to_owned(), json!({})),
        ]);
        lookout.roots(&records, &Made::of(&records));
        assert!(lookout.watches("shop.stray"));
        assert!(!lookout.watches("shop.invoices"));
        assert!(!lookout.watches("shop.invoices-pdf"));
        // One the gone lead's name makes later is theirs too.
        lookout.lineage_of(&json!({"event": "created", "bot": "shop.receipts",
            "data": {"created_by": "shop.lead.billing"}}));
        assert!(!lookout.watches("shop.receipts"));
    }

    fn slack(text: &str, urgent: bool) -> sources::Event {
        sources::Event {
            source: "slack".into(),
            id: None,
            topic: None,
            text: text.into(),
            from: Some("ana".into()),
            details: None,
            quote: None,
            steer: urgent,
            steer_by: None,
            digest: None,
            fields: std::sync::Arc::new(json!({"text": text})),
            lookout: false,
            at_ms: 1,
            seq: 0,
        }
    }

    #[test]
    fn the_lookout_s_word_on_a_source_reaches_every_subscription_to_it() {
        let source = agent_client::config::Source {
            name: "slack".into(),
            command: "true".into(),
            every: None,
            digest: None,
            steer: None,
            watch: Vec::new(),
            icon: None,
            wants: None,
        };
        let down = sources::Event::of_lookout(&source, "down", "down".into(), json!({}));
        // A topic of it, and a filter the notice never matches, hear it.
        let mut topical = hears("eng");
        topical.sources = vec!["slack:eng".into()];
        topical.filter = Some(json!({"from": ["boss"]}));
        assert!(topical.hears(&down));
        assert!(!topical.hears(&slack("lunch?", false)));
        // Another source's subscription does not.
        let mut other = hears("ci");
        other.sources = vec!["ci".into()];
        assert!(!other.hears(&down));
    }

    fn hears(name: &str) -> subs::Sub {
        let mut sub = sub(name, &[], &[]);
        sub.sources = vec!["slack".into()];
        sub
    }

    #[test]
    fn a_quiet_follow_says_once_when_nothing_came_and_its_own_words_count() {
        let mut lookout = lookout();
        let mut held = hears("held");
        held.sources = vec!["slack:eng".into()];
        held.quiet = Some("15m".into());
        held.steer = Some(json!({}));
        held.about = Some("you hold this".into());
        lookout.resubscribed(vec![held]);
        let start = Instant::now();
        // Not yet: nothing is told before the span passes.
        lookout.quiet_check(start + Duration::from_secs(14 * 60));
        assert!(lookout.heard.is_empty());
        lookout.quiet_check(start + Duration::from_secs(15 * 60 + 1));
        assert_eq!(lookout.heard.len(), 1);
        let told = &lookout.heard[0];
        assert_eq!(told.subs, ["held"]);
        assert!(told.event.steer);
        assert_eq!(told.event.source, "slack");
        assert_eq!(told.event.topic.as_deref(), Some("eng"));
        assert_eq!(told.event.fields["quiet"], "15m");
        assert_eq!(told.event.details.as_deref(), Some("(you hold this)"));
        // Said once a silence.
        lookout.quiet_check(start + Duration::from_secs(60 * 60));
        assert_eq!(lookout.heard.len(), 1);
        // The subscriber's own words, never told it, still count as
        // something coming: it watches afresh from them.
        let mut own = slack("on it", false);
        own.topic = Some("eng".into());
        own.from = Some(lookout.lead.clone());
        lookout.heard_from(&own);
        assert_eq!(lookout.heard.len(), 1);
        let after = Instant::now();
        lookout.quiet_check(after + Duration::from_secs(14 * 60));
        assert_eq!(lookout.heard.len(), 1);
        lookout.quiet_check(after + Duration::from_secs(15 * 60 + 1));
        assert_eq!(lookout.heard.len(), 2);
        // What others say there comes with what the follow is about.
        let mut other = slack("ping", false);
        other.topic = Some("eng".into());
        lookout.heard_from(&other);
        assert_eq!(
            lookout.heard[2].event.details.as_deref(),
            Some("(you hold this)")
        );
    }

    /// A quiet alert is its follow's, through any filter, when what waits
    /// is heard again, as a change of follows has it, and kept and read
    /// back so.
    #[test]
    fn a_quiet_alert_stays_its_follows_when_heard_again() {
        let mut lookout = lookout();
        let mut held = hears("held");
        held.sources = vec!["ci".into()];
        held.filter = Some(json!({"branch": ["main"]}));
        held.quiet = Some("15m".into());
        let mut other = hears("other");
        other.sources = vec!["ci".into()];
        lookout.resubscribed(vec![held, other]);
        lookout.quiet_check(Instant::now() + Duration::from_secs(15 * 60 + 1));
        assert_eq!(lookout.heard.len(), 1);
        let kept = lookout.heard[0].event.to_json();
        lookout.heard[0].event = sources::Event::from_json(&kept).unwrap();
        lookout.rehear();
        assert_eq!(lookout.heard.len(), 1);
        assert_eq!(lookout.heard[0].subs, ["held"]);
    }

    /// A quiet alert waits within `lookout_waiting` as any event does.
    #[test]
    fn a_quiet_alert_is_not_kept_past_what_may_wait() {
        let mut lookout = lookout();
        let mut held = hears("held");
        held.sources = vec!["ci".into(), "slack".into()];
        held.quiet = Some("15m".into());
        let mut chat = hears("chat");
        chat.sources = vec!["slack".into()];
        lookout.resubscribed(vec![held, chat]);
        lookout.waiting = 1;
        lookout.heard_from(&slack("lunch?", false));
        lookout.quiet_check(Instant::now() + Duration::from_secs(15 * 60 + 1));
        assert_eq!(lookout.heard.len(), 1);
        assert_eq!(lookout.heard[0].event.text, "lunch?");
        assert_eq!(lookout.unkept.count, 1);
    }

    /// A bot first seated with a quiet follow watches for silence from
    /// then, as one whose follows change does.
    #[test]
    fn a_quiet_follow_is_watched_from_the_first_seating() {
        let record = json!({"name": "shop.w1", "bot_id": 5, "workspace": "/", "status": "idle"});
        let mut service = service(PathBuf::new(), std::slice::from_ref(&record));
        let mut held = hears("held");
        held.sources = vec!["slack:eng".into()];
        held.quiet = Some("15m".into());
        service.subscribers.insert("shop.w1".into(), vec![held]);
        let start = Instant::now();
        assert!(service.place(&record));
        let lookout = service.lookouts.get_mut("shop.w1").unwrap();
        lookout.quiet_check(start + Duration::from_secs(15 * 60 + 1));
        assert_eq!(lookout.heard.len(), 1);
        assert_eq!(lookout.heard[0].subs, ["held"]);
    }

    #[test]
    fn a_source_is_told_to_the_subscriptions_that_hear_it() {
        let mut lookout = lookout();
        // A source no subscription names is no one's news.
        lookout.heard_from(&slack("hi", false));
        assert!(lookout.heard.is_empty());
        // Every event is told, with each subscription it came through.
        lookout.subs.push(hears("chat"));
        lookout.subs.push(hears("eng"));
        lookout.heard_from(&slack("lunch?", false));
        assert_eq!(lookout.heard.len(), 1);
        assert_eq!(lookout.heard[0].subs, ["chat", "eng"]);
        // A subscriber that never rests keeps the oldest it can hold, and
        // counts what it did not keep for its next note.
        lookout.waiting = 8;
        for n in 1..8 + 5 {
            lookout.heard_from(&slack(&n.to_string(), false));
        }
        assert_eq!(lookout.heard.len(), 8);
        assert_eq!(lookout.heard[0].event.text, "lunch?");
        assert_eq!(lookout.heard[7].event.text, "7");
        assert_eq!(lookout.unkept.count, 5);
        assert_eq!(lookout.unkept.sources, ["slack".to_owned()].into());
        // One that steers takes the place of the newest that does not.
        lookout.heard_from(&slack("prod is down", true));
        assert_eq!(lookout.heard.len(), 8);
        assert_eq!(lookout.heard[6].event.text, "6");
        assert_eq!(lookout.heard[7].event.text, "prod is down");
        assert_eq!(lookout.unkept.count, 6);
        // Events still waiting follow the subscriptions as they change.
        lookout.subs.retain(|sub| sub.name == "eng");
        lookout.rehear();
        assert_eq!(lookout.heard.len(), 8);
        assert!(lookout.heard.iter().all(|heard| heard.subs == ["eng"]));
        lookout.subs.clear();
        lookout.rehear();
        assert!(lookout.heard.is_empty());
    }

    #[test]
    fn a_subscription_s_digest_and_urgent_read_its_sources_too() {
        let mut lookout = lookout();
        let mut chat = hears("chat");
        chat.digest = Some("1h".into());
        chat.steer = Some(json!({"text": [{"prefix": "down"}]}));
        lookout.subs.push(chat);
        lookout.subs.push(hears("eng"));
        let now = Instant::now();
        lookout.heard_from(&slack("lunch?", false));
        assert!(lookout.ready(&lookout.heard[0], now));
        // Told lately, the subscription's own digest holds what only it
        // hears, though its source has none.
        lookout.told_subs.insert("chat".into(), now);
        lookout.subs.retain(|sub| sub.name == "chat");
        lookout.rehear();
        assert!(!lookout.ready(&lookout.heard[0], now));
        assert!(lookout.ready(&lookout.heard[0], now + Duration::from_secs(3600)));
        // `0` says it waits for none, though its source digests.
        lookout.subs[0].digest = Some("0".into());
        lookout.heard[0].event.digest = Some(Duration::from_secs(3600));
        lookout.told_sources.insert("slack".into(), now);
        assert!(lookout.ready(&lookout.heard[0], now));
        lookout.subs[0].digest = None;
        assert!(!lookout.ready(&lookout.heard[0], now));
        lookout.subs[0].digest = Some("1h".into());
        // What it marks urgent is, and is counted as its steer.
        lookout.heard_from(&slack("down: prod", false));
        let down = &lookout.heard[1];
        assert!(down.event.steer && lookout.ready(down, now));
        assert_eq!(down.event.steer_by.as_deref(), Some("chat"));
        assert_eq!(
            sources::untimed(&sources::line(down)),
            "[slack · ana]\ndown: prod"
        );
    }

    #[test]
    fn a_topic_is_heard_by_its_subscriptions_and_the_source_s() {
        let mut lookout = lookout();
        let mut thread = sub("commons.flaky", &[], &[]);
        thread.sources = vec!["commons:flaky".into()];
        let mut all = sub("all", &[], &[]);
        all.sources = vec!["commons".into()];
        lookout.subs = vec![thread, all];
        let post = |topic: &str, from: &str| sources::Event {
            source: "commons".into(),
            topic: Some(topic.into()),
            from: Some(from.into()),
            ..slack("x", false)
        };
        assert_eq!(
            lookout.hearing(&post("flaky", "b.y")),
            ["commons.flaky", "all"]
        );
        assert_eq!(lookout.hearing(&post("other", "b.y")), ["all"]);
        // What the subscriber said itself is no news to it.
        assert!(lookout.hearing(&post("flaky", "calc.lead")).is_empty());
        let untopical = sources::Event {
            source: "commons".into(),
            ..slack("x", false)
        };
        assert_eq!(lookout.hearing(&untopical), ["all"]);
    }

    /// A reconnect reads every subscription again: a lookout whose
    /// subscriptions and what it holds are the same writes nothing, so a
    /// reconnect never rewrites every lead's file; one whose changed does.
    #[test]
    fn what_it_holds_is_written_again_only_when_it_changed() {
        let mut lookout = lookout();
        lookout.subs.push(hears("chat"));
        lookout.held = Some(PathBuf::from("/nonexistent/calc.lead.json"));
        lookout.heard_from(&slack("one", false));
        assert!(std::mem::take(&mut lookout.dirty));
        // The same again, as every reconnect reads them.
        lookout.resubscribed(lookout.subs.clone());
        lookout.rehear();
        assert!(!lookout.dirty);
        assert_eq!(lookout.heard.len(), 1);
        // Another that hears it too: what waits is heard by both.
        let mut more = lookout.subs.clone();
        more.push(hears("also"));
        lookout.resubscribed(more);
        lookout.rehear();
        assert!(std::mem::take(&mut lookout.dirty));
        assert_eq!(lookout.heard[0].subs, ["chat", "also"]);
        // None that hears it: it goes.
        lookout.resubscribed(Vec::new());
        assert!(std::mem::take(&mut lookout.dirty));
        lookout.rehear();
        assert!(lookout.dirty && lookout.heard.is_empty());
        // One read back from its file names no subscriptions: dropped as
        // no longer heard, the file is written again all the same.
        lookout.subs.push(hears("chat"));
        lookout.heard_from(&slack("two", false));
        lookout.subs.clear();
        lookout.heard[0].subs.clear();
        lookout.dirty = false;
        lookout.rehear();
        assert!(lookout.dirty && lookout.heard.is_empty());
    }

    #[test]
    fn what_waits_to_be_told_outlasts_the_lookout() {
        let dir = std::env::temp_dir().join(format!("sonny-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calc.lead.json");
        let made = || {
            let mut lookout = lookout();
            lookout.subs.push(hears("chat"));
            lookout.lead_id = Some(1);
            lookout
        };
        let mut lookout = made();
        lookout.restore(path.clone());
        assert!(!path.exists());
        lookout.heard_from(&slack("one", false));
        let told = Instant::now() - Duration::from_secs(60);
        lookout.told_sources.insert("slack".into(), told);
        lookout.flush();
        held::written();
        // Watched again, it hears what waited, and when its source was told.
        let mut again = made();
        again.restore(path.clone());
        assert_eq!(again.heard.len(), 1);
        assert_eq!(again.heard[0].event.text, "one");
        assert_eq!(again.heard[0].subs, ["chat"]);
        let ago = again.told_sources["slack"].elapsed().as_secs();
        assert!((59..=61).contains(&ago), "{ago}");
        // A note under way when it stopped goes again first, as it was,
        // under the same request.
        let mut sending = made();
        sending.heard_from(&slack("two", false));
        let asked = sources::note(&sending.heard, &[], None);
        let sent = std::mem::take(&mut sending.heard);
        sending.sending = Some((sent, vec!["k".into()]));
        sending.heard_from(&slack("three", false));
        sending.held = Some(path.clone());
        sending.keep();
        sending.flush();
        held::written();
        let mut back = made();
        back.restore(path.clone());
        assert_eq!(back.resend.len(), 1);
        assert_eq!(back.resend[0].event.text, "two");
        assert_eq!(back.heard.len(), 1);
        assert_eq!(sources::note(&back.resend, &[], None), asked);
        // Another bot of the name hears none of it.
        let mut other = Lookout::new("calc.lead");
        other.subs.push(hears("chat"));
        other.lead_id = Some(2);
        other.restore(path.clone());
        other.flush();
        held::written();
        assert!(other.heard.is_empty());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subscription_that_lasts_so_many_notes_ends_after_them_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("sonny-runs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calc.lead.json");
        let made = || {
            let mut lookout = lookout();
            let mut twice = hears("twice");
            twice.runs = Some(2);
            twice.made = Some(7);
            lookout.subs.push(twice);
            lookout.subs.push(hears("always"));
            lookout.lead_id = Some(1);
            lookout.restore(path.clone());
            lookout.counting();
            lookout
        };
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        let key = |k: &str| vec![k.to_owned()];
        let mut lookout = made();
        // One that lasts is never charged; one note told is one spent.
        lookout.charged = lookout.charges(names(&["always", "twice"]).iter());
        assert_eq!(lookout.charged, ["twice@7"]);
        lookout.spend(&key("a"));
        assert_eq!(lookout.runs_told["twice@7"].len(), 1);
        assert!(lookout.ended.is_empty());
        lookout.flush();
        held::written();
        // Watched again, it has one note to go. The same note sent again
        // after the restart is that one note, not another.
        let mut again = made();
        assert_eq!(again.runs_told["twice@7"].len(), 1);
        again.charged = again.charges(names(&["twice"]).iter());
        again.spend(&key("a"));
        assert!(again.ended.is_empty());
        again.charged = again.charges(names(&["twice"]).iter());
        again.spend(&key("b"));
        assert_eq!(again.ended[0].name, "twice");
        assert!(again.runs_told.is_empty());
        again.ended.clear();
        // One whose `until` came before the files are read again holds
        // every note back until the service ends it.
        assert!(!again.overdue());
        let mut late = hears("late");
        late.until = Some("2020-01-01 00:00".into());
        again.subs.push(late);
        assert!(again.overdue());
        assert_eq!(again.over[0].name, "late");
        // Replaced while its note is on the way, even in one call, the new
        // one is not charged for it and counts afresh.
        again.charged = again.charges(names(&["twice"]).iter());
        let twice = again
            .subs
            .iter_mut()
            .find(|sub| sub.name == "twice")
            .unwrap();
        twice.made = Some(8);
        again.counting();
        assert!(again.runs_told.is_empty());
        again.spend(&key("c"));
        assert!(again.runs_told.is_empty() && again.ended.is_empty());
        again
            .runs_told
            .insert("twice@8".into(), vec!["lookout-d".into()]);
        again.subs.retain(|sub| sub.name != "twice");
        again.counting();
        assert!(again.runs_told.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_bot_ends_its_subscriptions_and_those_that_watched_only_it() {
        let dir = std::env::temp_dir().join(format!("sonny-ended-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let add = |subscriber: &str, owner: i64, sub: Value| {
            subs::change(
                &store,
                subscriber,
                Some(owner),
                Some(&sub),
                None,
                &["ci".into()],
            )
            .unwrap();
        };
        add(
            "shop.fix",
            2,
            json!({"name": "mine", "agents": ["shop.lead"]}),
        );
        add(
            "shop.lead",
            1,
            json!({"name": "fix", "tasks_of": ["shop.fix"]}),
        );
        add(
            "shop.lead",
            1,
            json!({"name": "both", "agents": ["shop.fix", "shop.docs"]}),
        );
        add(
            "shop.lead",
            1,
            json!({"name": "glob", "agents": ["shop.*"]}),
        );
        add(
            "shop.lead",
            1,
            json!({"name": "ci", "agents": ["shop.fix"], "sources": ["ci"]}),
        );
        let lead = json!({"name": "shop.lead", "bot_id": 1});
        let docs = json!({"name": "shop.docs", "bot_id": 3});
        let mut service = service(store.clone(), &[lead, docs]);
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(service.ended_with("shop.fix", Some(2)));
        assert!(subs::read(&store, "shop.fix").is_empty());
        let names = |store: &Path| -> Vec<String> {
            subs::read(store, "shop.lead")
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        // One bot of two still there, a glob, a source, or the tasks a
        // maker made, which outlive it, keeps it.
        assert_eq!(names(&store), ["fix", "both", "glob", "ci"]);
        service.records.remove("shop.docs");
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(service.ended_with("shop.docs", Some(3)));
        assert_eq!(names(&store), ["fix", "glob", "ci"]);
        // Nothing left that it ends: the files are not read again for it.
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(!service.ended_with("shop.docs", Some(3)));
        // A delete the lookout was away for: a subscriber no longer listed
        // ends whole, and one still listed keeps what its bot holds.
        add(
            "shop.gone",
            4,
            json!({"name": "old", "agents": ["shop.lead"]}),
        );
        service.subscribers = subs::all(&store).into_iter().collect();
        let after = std::time::SystemTime::now() + Duration::from_secs(5);
        assert!(service.unheld(after));
        assert!(subs::read(&store, "shop.gone").is_empty());
        assert_eq!(names(&store), ["fix", "glob", "ci"]);
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(!service.unheld(after), "nothing more");
        // A file written since the listing is left: a bot made since may
        // have written it.
        add(
            "shop.new",
            5,
            json!({"name": "new", "agents": ["shop.lead"]}),
        );
        service.subscribers = subs::all(&store).into_iter().collect();
        let before = std::time::SystemTime::now() - Duration::from_secs(5);
        assert!(!service.unheld(before));
        assert_eq!(subs::read(&store, "shop.new").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_bot_keeps_only_its_commons_follows_and_others_keep_watching_it() {
        let dir = std::env::temp_dir().join(format!("sonny-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let add = |subscriber: &str, owner: i64, sub: Value| {
            subs::change(
                &store,
                subscriber,
                Some(owner),
                Some(&sub),
                None,
                &["ci".into(), "commons".into()],
            )
            .unwrap();
        };
        add(
            "shop.fix",
            2,
            json!({"name": "mine", "agents": ["shop.lead"]}),
        );
        add("shop.fix", 2, json!({"name": "ci", "sources": ["ci"]}));
        add(
            "shop.fix",
            2,
            json!({"name": "both", "sources": ["ci", "commons:t2"]}),
        );
        // As posting in a commons thread subscribes it.
        subs::ensure(&store, "shop.fix", subs::Sub::commons("t1", Some(2))).unwrap();
        add(
            "shop.fix",
            2,
            json!({"name": "threads", "sources": ["commons"]}),
        );
        add(
            "shop.lead",
            1,
            json!({"name": "fix", "agents": ["shop.fix"]}),
        );
        let lead = json!({"name": "shop.lead", "bot_id": 1});
        let fix = json!({"name": "shop.fix", "bot_id": 2});
        let mut service = service(store.clone(), &[lead, fix]);
        service.log = dir.join("state.sqlite.lookout.jsonl");
        service.subscribers = subs::all(&store).into_iter().collect();
        // A close the replay tells, of a bot the listing shows open, a
        // turn having opened it again since, is not its to end.
        assert!(!service.listed_closed("shop.fix"));
        assert!(service.closed("shop.fix"));
        let names = |subscriber: &str| -> Vec<String> {
            (subs::read(&store, subscriber).into_iter())
                .map(|s| s.name)
                .collect()
        };
        // What posting in a thread subscribed outlives it; a follow of the
        // commons it added itself does not.
        assert_eq!(names("shop.fix"), ["commons.t1"]);
        // It still is, and may be sent work again: who watches it still does.
        assert_eq!(names("shop.lead"), ["fix"]);
        // Closed again, nothing more ends.
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(!service.closed("shop.fix"));
        // One with no follows of its own ends nothing.
        assert!(!service.closed("shop.docs"));
        // Closed while the lookout was away, or before it first watched:
        // the listing shows it closed still.
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(!service.closed_unheard());
        assert_eq!(names("shop.lead"), ["fix"]);
        (service.records).insert(
            "shop.lead".into(),
            json!({"name": "shop.lead", "bot_id": 1, "closed_ms": 1_000}),
        );
        assert!(service.listed_closed("shop.lead"));
        assert!(service.closed_unheard());
        assert!(names("shop.lead").is_empty());
        held::written();
        let log = std::fs::read_to_string(&service.log).unwrap();
        assert!(log.contains("its subscriber was closed"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_lead_keeps_its_tasks_follow_and_hears_its_tasks_work() {
        let dir = std::env::temp_dir().join(format!("sonny-lead-closed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        subs::ensure(&store, "calc.lead", subs::Sub::lead("calc.lead", "calc")).unwrap();
        subs::change(
            &store,
            "calc.lead",
            Some(1),
            Some(&json!({"name": "ci", "sources": ["ci"]})),
            None,
            &["ci".into()],
        )
        .unwrap();
        // Closed while its task still works.
        let lead = json!({"name": "calc.lead", "bot_id": 1, "workspace": "/",
            "status": "idle", "closed_ms": 1_000});
        let fix = json!({"name": "calc.fix", "bot_id": 2, "workspace": "/",
            "status": "running", "created_by": "calc.lead", "created_by_id": 1});
        let mut service = service(store.clone(), &[lead.clone(), fix]);
        service.log = dir.join("state.sqlite.lookout.jsonl");
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(service.listed_closed("calc.lead"));
        assert!(service.closed("calc.lead"));
        let names: Vec<String> = (subs::read(&store, "calc.lead").into_iter())
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["tasks"]);
        // Closed again, or as the listing shows it at a start, it keeps it.
        service.subscribers = subs::all(&store).into_iter().collect();
        assert!(!service.closed("calc.lead"));
        assert!(!service.closed_unheard());
        // Its lookout still watches the task, whose turn's end is news to
        // it: the note, a message, opens it again.
        assert!(service.place(&lead));
        service.index();
        let ended = json!({"status": "completed"});
        let finished = ev("calc.fix", 1, "turn_finished", ended.clone());
        assert_eq!(service.hearing(&finished), ["calc.lead"]);
        let lookout = service.lookouts.get_mut("calc.lead").unwrap();
        lookout.live = true;
        let asked = json!({"from": {"bot": "calc.lead"}});
        lookout.event(&ev("calc.fix", 1, "accepted", asked), Some("calc.lead"));
        lookout.event(&finished, Some("calc.lead"));
        let read: Vec<(&str, i64)> = (lookout.due.iter())
            .map(|pending| (pending.task.as_str(), pending.turn))
            .collect();
        assert_eq!(read, [("calc.fix", 1)]);
        // A task that closed and works no more tells it nothing: it stays
        // closed.
        lookout.due.clear();
        lookout.event(
            &ev("calc.fix", 1, "closed", json!({"closed_ms": 2_000})),
            None,
        );
        assert!(lookout.due.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_event_goes_at_once_and_what_follows_it_closely_goes_together() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.subs.push(hears("chat"));
        let (woken, mut woke) = tokio::sync::mpsc::channel(4);
        let answer = |lookout: &mut Lookout, woke: &mut tokio::sync::mpsc::Receiver<_>| {
            let (_, _, answer) = woke.try_recv().unwrap();
            lookout.answered(answer);
        };
        // None went lately: the first goes as it comes.
        lookout.heard_from(&slack("one", false));
        lookout.wake(&client, &woken);
        assert_eq!(
            told(got.recv().await.unwrap()["prompt"].as_str().unwrap()),
            "[slack · ana]\none"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        answer(&mut lookout, &mut woke);
        // What comes within the group interval waits for it to end, together.
        lookout.heard_from(&slack("two", false));
        lookout.heard_from(&slack("three", false));
        lookout.wake(&client, &woken);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(got.try_recv().is_err());
        // A steer waits for none, and takes along what waits.
        lookout.heard_from(&slack("down", true));
        lookout.wake(&client, &woken);
        let prompt = got.recv().await.unwrap()["prompt"].clone();
        assert_eq!(
            told(prompt.as_str().unwrap()),
            "[slack · ana]\ntwo\n[slack · ana]\nthree\n[slack · ana]\ndown"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        answer(&mut lookout, &mut woke);
        lookout.heard_from(&slack("four", false));
        lookout.wake(&client, &woken);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(got.try_recv().is_err());
        // Once the group interval has passed it goes.
        lookout.sent_ms -= GROUP_INTERVAL.as_millis();
        lookout.wake(&client, &woken);
        assert_eq!(
            told(got.recv().await.unwrap()["prompt"].as_str().unwrap()),
            "[slack · ana]\nfour"
        );
    }

    #[tokio::test]
    async fn a_digest_tells_its_source_at_most_once_a_while() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.subs.push(hears("chat"));
        lookout.lead_id = Some(1);
        let hour = Duration::from_secs(3600);
        let digested = |text: &str, urgent| sources::Event {
            digest: Some(hour),
            ..slack(text, urgent)
        };
        // The first is told as it comes.
        lookout.heard_from(&digested("one", false));
        wake(&mut lookout, &client).await;
        assert!(
            got.recv().await.unwrap()["prompt"]
                .as_str()
                .unwrap()
                .contains("one")
        );
        // The next waits out the digest.
        lookout.heard_from(&digested("two", false));
        wake(&mut lookout, &client).await;
        assert_eq!(lookout.heard.len(), 1);
        assert!(got.try_recv().is_err());
        // What is urgent does not, and the held one waits on.
        lookout.heard_from(&digested("down", true));
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(
            prompt.contains("down") && !prompt.contains("two"),
            "{prompt}"
        );
        assert_eq!(lookout.heard.len(), 1);
        // Once it has passed, what waited is told.
        let past = Instant::now() - hour;
        lookout.told_sources.insert("slack".into(), past);
        wake(&mut lookout, &client).await;
        assert!(
            got.recv().await.unwrap()["prompt"]
                .as_str()
                .unwrap()
                .contains("two")
        );
        assert!(lookout.heard.is_empty());
    }

    #[tokio::test]
    async fn what_steers_starts_no_digest_s_window_again() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        let mut chat = hears("chat");
        chat.digest = Some("1h".into());
        chat.steer = Some(json!({"text": [{"prefix": "down"}]}));
        lookout.subs.push(chat);
        lookout.lead_id = Some(1);
        let hour = Duration::from_secs(3600);
        // Its own digest and its source's both told a while ago, a
        // minute of each window left.
        let then = Instant::now() - (hour - Duration::from_secs(60));
        lookout.told_subs.insert("chat".into(), then);
        lookout.told_sources.insert("slack".into(), then);
        let digested = |text: &str| sources::Event {
            digest: Some(hour),
            ..slack(text, false)
        };
        lookout.heard_from(&digested("lunch?"));
        wake(&mut lookout, &client).await;
        assert!(got.try_recv().is_err());
        // A steer goes at once, alone, and both windows still end when
        // they would have: what they hold waits a minute more, not an
        // hour after the last steer.
        for text in ["down: prod", "down: api"] {
            lookout.heard_from(&digested(text));
            wake(&mut lookout, &client).await;
            let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
            assert!(
                prompt.contains(text) && !prompt.contains("lunch"),
                "{prompt}"
            );
        }
        assert_eq!(lookout.told_subs["chat"], then);
        assert_eq!(lookout.told_sources["slack"], then);
        assert!(lookout.ready(&lookout.heard[0], then + hour));
        // Once the window ends, what it held goes, and the next counts
        // from that note.
        let ended = Instant::now();
        lookout.told_subs.insert("chat".into(), ended - hour);
        lookout.told_sources.insert("slack".into(), ended - hour);
        wake(&mut lookout, &client).await;
        let prompt = got.recv().await.unwrap()["prompt"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(prompt.contains("lunch?"), "{prompt}");
        assert!(lookout.told_subs["chat"] >= ended);
        // Its own digest took its source's place: the source's clock was
        // not what let it go.
        assert!(lookout.told_sources["slack"] < ended);
    }

    /// Two follows hear one source, each at most once a digest of its own:
    /// "near" what starts "near:", each minute, "far" all of it, hourly.
    /// What both hear goes as near's digest lets it, every ten minutes for
    /// seven hours, and far's own news still goes once an hour, as an
    /// Alertmanager group's interval counts from that group's own
    /// notification and no other's.
    #[tokio::test]
    async fn each_follow_s_digest_counts_from_its_own_notes() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.lead_id = Some(1);
        let mut near = hears("near");
        near.filter = Some(json!({"text": [{"prefix": "near:"}]}));
        near.digest = Some("1m".into());
        let mut far = hears("far");
        far.digest = Some("1h".into());
        lookout.subs = vec![near, far];
        let (minute, hour) = (Duration::from_secs(60), Duration::from_secs(3600));
        let step = Duration::from_secs(600);
        // Ten-minute steps of a pretend clock: each says how long ago near
        // and far were last told. Far was told half an hour before.
        let (mut clock, mut far_told) = (Duration::ZERO, Duration::from_secs(1800));
        let mut held: Vec<(usize, Duration)> = Vec::new();
        let mut longest = Duration::ZERO;
        for k in 0..42 {
            clock += step;
            far_told += step;
            let now = Instant::now();
            lookout.told_subs.insert("near".into(), now - minute);
            lookout
                .told_subs
                .insert("far".into(), now - far_told.min(hour));
            lookout.heard_from(&slack(&format!("near: deploy {k:02}"), false));
            lookout.heard_from(&slack(&format!("standup {k:02}"), false));
            held.push((k, clock));
            wake(&mut lookout, &client).await;
            let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
            assert!(prompt.contains(&format!("near: deploy {k:02}")), "{prompt}");
            assert!(lookout.told_subs["near"] >= now);
            held.retain(|(i, heard)| {
                let gone = prompt.contains(&format!("standup {i:02}"));
                if gone {
                    longest = longest.max(clock - *heard);
                }
                !gone
            });
            // Far's window counts from the notes far's digest let go.
            match lookout.told_subs["far"] >= now {
                true => far_told = Duration::ZERO,
                false => assert!(far_told < hour, "far was due at step {k}"),
            }
            assert!(
                held.len() <= 6,
                "{} of far's own wait at step {k}",
                held.len()
            );
        }
        assert!(longest > Duration::ZERO && longest <= hour, "{longest:?}");
    }

    /// A source's digest counts only from the notes it let go: what a
    /// follow that waits for none let go starts no window of the source's
    /// for what goes by it.
    #[tokio::test]
    async fn a_source_s_digest_counts_only_from_notes_it_let_go() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.lead_id = Some(1);
        let mut at_once = hears("now");
        at_once.filter = Some(json!({"text": [{"prefix": "now:"}]}));
        at_once.digest = Some("0".into());
        lookout.subs = vec![at_once, hears("plain")];
        let hour = Duration::from_secs(3600);
        let half = Instant::now() - hour / 2;
        lookout.told_sources.insert("slack".into(), half);
        let digested = |text: &str| sources::Event {
            digest: Some(hour),
            ..slack(text, false)
        };
        lookout.heard_from(&digested("lunch?"));
        wake(&mut lookout, &client).await;
        assert!(got.try_recv().is_err());
        lookout.heard_from(&digested("now: deploy"));
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(
            prompt.contains("now: deploy") && !prompt.contains("lunch"),
            "{prompt}"
        );
        assert_eq!(lookout.told_sources["slack"], half);
        // Its window ends when it would have, and what it held goes.
        let ended = Instant::now();
        lookout.told_sources.insert("slack".into(), ended - hour);
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(prompt.contains("lunch?"), "{prompt}");
        assert!(lookout.told_sources["slack"] >= ended);
    }

    #[test]
    fn a_filtered_subscription_hears_only_the_events_it_matches() {
        let mut lookout = lookout();
        let mut billing = hears("billing");
        billing.filter = Some(json!({"paths": [{"prefix": "src/billing/"}]}));
        lookout.subs.push(billing);
        lookout.subs.push(hears("all"));
        let change = |paths: Value| {
            let line = json!({"text": "CR-7", "id": paths.to_string(), "paths": paths});
            sources::Event::parse("slack", &line.to_string(), 1).unwrap()
        };
        lookout.heard_from(&change(json!(["src/billing/tax.rs", "README.md"])));
        lookout.heard_from(&change(json!(["src/search/index.rs"])));
        let subs: Vec<_> = lookout.heard.iter().map(|h| h.subs.clone()).collect();
        assert_eq!(subs, [vec!["billing", "all"], vec!["all"]]);
        // Without the subscription that hears all, the other is dropped.
        lookout.subs.retain(|sub| sub.name == "billing");
        lookout.rehear();
        assert_eq!(lookout.heard.len(), 1);
        assert_eq!(lookout.heard[0].subs, ["billing"]);
        // A filter matches nothing on a plain line that lacks its field.
        lookout.heard_from(&slack("src/billing/ is down", false));
        assert_eq!(lookout.heard.len(), 1);
    }

    /// A daemon that greets, answers each request with `{}` and sends each
    /// `submit` it was asked for.
    async fn submits() -> (Arc<Client>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lookout-daemon-{}-{}",
            std::process::id(),
            STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (sent, got) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let asked: Value = serde_json::from_str(&line).unwrap();
                if asked["op"] == "submit" {
                    let _ = sent.send(asked.clone());
                }
                let answer = json!({"id": asked["id"], "result": {}});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        (Client::connect(&socket).await.unwrap().0, got)
    }

    /// A daemon that lists `bots` by name from `rows` (a name it holds as
    /// `null` refuses the read) and takes every submit, sending each on.
    async fn lists(rows: Value) -> (Arc<Client>, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lookout-lists-{}-{}",
            std::process::id(),
            STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (sent, got) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let asked: Value = serde_json::from_str(&line).unwrap();
                let answer = match asked["op"].as_str() {
                    Some("bots") => {
                        let name = asked["names"][0].as_str().unwrap_or_default();
                        match &rows[name] {
                            Value::Null if rows.get(name).is_some() => json!({"id": asked["id"],
                                "error": {"code": "store_busy"}}),
                            Value::Null => json!({"id": asked["id"], "result": {"bots": []}}),
                            row => json!({"id": asked["id"], "result": {"bots": [row]}}),
                        }
                    }
                    _ => {
                        let _ = sent.send(asked.clone());
                        json!({"id": asked["id"], "result": {}})
                    }
                };
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        (Client::connect(&socket).await.unwrap().0, got)
    }

    #[tokio::test]
    async fn a_closed_sender_is_never_bounced_and_stays_closed() {
        let (client, mut got) = lists(json!({
            "calc.old": {"name": "calc.old", "bot_id": 3, "closed_ms": 1_000},
            "calc.fix": {"name": "calc.fix", "bot_id": 4},
            // Made again under the name since it sent: another bot.
            "calc.docs": {"name": "calc.docs", "bot_id": 9, "closed_ms": 1_000},
            "calc.slow": null,
        }))
        .await;
        // An interrupted turn and a failed one: only senders not closed
        // are told, and a closed one gets nothing that would open it.
        for (turn, error) in [(4, "interrupted"), (6, "provider_http_400")] {
            for (to, id) in [
                ("calc.old", Some(3)),
                ("calc.fix", Some(4)),
                ("calc.docs", Some(5)),
                ("calc.gone", None),
                ("calc.slow", Some(7)),
            ] {
                tell_bounced(&client, (to, id), ("calc.lead", turn), error)
                    .await
                    .unwrap();
            }
            let mut told = Vec::new();
            while let Ok(submit) = got.try_recv() {
                assert_eq!(submit["delivery"], "steer");
                told.push(submit["bot"].as_str().unwrap().to_owned());
            }
            // A row it cannot read is told as before.
            assert_eq!(told, ["calc.fix", "calc.docs", "calc.gone", "calc.slow"]);
        }
    }

    /// `wake_sources`, and what the daemon answered it, if it sent.
    async fn wake(lookout: &mut Lookout, client: &Arc<Client>) {
        // As if the group interval since the last note had passed.
        lookout.sent_ms = 0;
        let (woken, mut woke) = tokio::sync::mpsc::channel(4);
        lookout.wake(client, &woken);
        drop(woken);
        while let Some((_, _, answer)) = woke.recv().await {
            lookout.answered(answer);
        }
    }

    #[tokio::test]
    async fn a_note_under_way_at_a_stop_goes_again_first_as_it_was() {
        let (client, mut got) = submits().await;
        let mut before = lookout();
        before.live = true;
        before.subs.push(hears("chat"));
        before.heard_from(&slack("first", false));
        wake(&mut before, &client).await;
        let first = got.recv().await.unwrap();
        // As if it stopped before the daemon's answer came: the same note,
        // under the same request.
        let event = slack("first", false);
        let sent = vec![sources::Heard {
            event,
            subs: vec!["chat".into()],
            order: 0,
            due: false,
        }];
        let mut again = lookout();
        again.live = true;
        again.subs.push(hears("chat"));
        again.resend = sent;
        again.heard_from(&slack("down", true));
        wake(&mut again, &client).await;
        let resent = got.recv().await.unwrap();
        assert_eq!(resent["request_id"], first["request_id"]);
        // What came since goes next.
        wake(&mut again, &client).await;
        let urgent = got.recv().await.unwrap();
        assert_eq!(urgent["delivery"], "steer");
        assert!(urgent["prompt"].as_str().unwrap().contains("down"));
    }

    /// A follow a digest holds past `lookout_waiting` loses only its own
    /// newest events: another follow's are all kept and told, and a steer
    /// takes the place of the full follow's newest plain one.
    #[tokio::test]
    async fn a_full_follow_crowds_out_none_of_the_others() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.lead_id = Some(1);
        let mut chat = hears("chat");
        chat.digest = Some("1h".into());
        let mut eng = hears("eng");
        eng.sources = vec!["ci".into()];
        lookout.subs = vec![chat, eng];
        lookout.told_subs.insert("chat".into(), Instant::now());
        lookout.waiting = 4;
        for n in 1..=6 {
            lookout.heard_from(&slack(&format!("s{n}"), false));
        }
        lookout.heard_from(&slack("down: prod", true));
        for n in 1..=4 {
            let ci = sources::Event {
                source: "ci".into(),
                ..slack(&format!("c{n}"), false)
            };
            lookout.heard_from(&ci);
        }
        let texts: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.text.as_str())
            .collect();
        assert_eq!(
            texts,
            ["s1", "s2", "s3", "down: prod", "c1", "c2", "c3", "c4"]
        );
        assert_eq!(lookout.unkept.count, 3);
        assert_eq!(lookout.unkept.sources, ["slack".to_owned()].into());
        // What is ready goes; what the digest holds waits for it.
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        for text in ["down: prod", "c1", "c4"] {
            assert!(prompt.contains(&format!("\n{text}\n")), "{prompt}");
        }
        assert!(!prompt.contains("\ns1\n"), "{prompt}");
        assert!(
            prompt.contains("3 more events from slack came less than a minute ago"),
            "{prompt}"
        );
        let texts: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.text.as_str())
            .collect();
        assert_eq!(texts, ["s1", "s2", "s3"]);
        // The full follow has room again once what it held is told, and
        // only then.
        lookout.heard_from(&slack("s7", false));
        assert_eq!(lookout.heard.len(), 4);
        lookout.heard_from(&slack("s8", false));
        assert_eq!((lookout.heard.len(), lookout.unkept.count), (4, 1));
    }

    /// A steer never takes the place of an event a follow with room
    /// still hears.
    #[test]
    fn a_steer_spares_what_a_follow_with_room_hears() {
        let mut lookout = lookout();
        let mut b = hears("b");
        b.filter = Some(json!({"text": ["shared"]}));
        lookout.subs = vec![hears("a"), b];
        lookout.waiting = 4;
        for text in ["a1", "a2", "a3", "shared"] {
            lookout.heard_from(&slack(text, false));
        }
        lookout.heard_from(&slack("down: prod", true));
        let texts: Vec<&str> = (lookout.heard.iter())
            .map(|heard| heard.event.text.as_str())
            .collect();
        assert_eq!(texts, ["a1", "a2", "shared", "down: prod"]);
    }

    #[tokio::test]
    async fn what_a_full_lookout_did_not_keep_is_told_until_a_note_lands() {
        let dir = std::env::temp_dir().join(format!("sonny-unkept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calc.lead.json");
        let made = || {
            let mut lookout = lookout();
            lookout.live = true;
            lookout.subs.push(hears("chat"));
            lookout.lead_id = Some(1);
            lookout.waiting = 2;
            lookout
        };
        let mut lookout = made();
        lookout.restore(path.clone());
        for text in ["one", "two", "three", "four"] {
            lookout.heard_from(&slack(text, false));
        }
        assert_eq!(lookout.unkept.count, 2);
        // Kept on disk with what waits, so a restart still tells it.
        lookout.flush();
        held::written();
        let mut lookout = made();
        lookout.restore(path.clone());
        assert_eq!(lookout.heard.len(), 2);
        assert_eq!(lookout.unkept.count, 2);
        // The next note says it, once.
        let (client, mut got) = submits().await;
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(prompt.starts_with("[slack · ana]\none\n"), "{prompt}");
        assert!(
            prompt.ends_with(
                "[lookout]\n2 more events from slack came less than a minute ago, and they were \
                 not kept: 2 were waiting for you already"
            ),
            "{prompt}"
        );
        assert_eq!(lookout.unkept.count + lookout.unkept_sent.count, 0);
        // A note refused says it again in the next.
        lookout.heard_from(&slack("five", false));
        lookout.heard_from(&slack("six", false));
        let sent = std::mem::take(&mut lookout.heard);
        lookout.unkept.add("slack", epoch_ms() as u64);
        lookout.unkept_sent = std::mem::take(&mut lookout.unkept);
        lookout.sending = Some((sent, vec!["k".into()]));
        lookout.answered(Err("bot_busy".into()));
        assert_eq!(lookout.unkept.count, 1);
        assert_eq!(lookout.heard.len(), 2);
        // A note under way when the lookout stops says it again when it goes
        // again, even with nothing else waiting.
        let sent = std::mem::take(&mut lookout.heard);
        lookout.unkept_sent = std::mem::take(&mut lookout.unkept);
        lookout.sending = Some((sent, vec!["k".into()]));
        lookout.keep();
        lookout.flush();
        held::written();
        let mut lookout = made();
        lookout.restore(path.clone());
        assert_eq!((lookout.resend.len(), lookout.unkept.count), (2, 0));
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(prompt.starts_with("[slack · ana]\nfive\n"), "{prompt}");
        assert!(
            prompt.contains("[lookout]\n1 more event from slack came"),
            "{prompt}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_the_daemon_already_took_starts_the_digest() {
        let mut lookout = lookout();
        let sent = vec![sources::Heard {
            event: sources::Event {
                digest: Some(Duration::from_secs(3600)),
                ..slack("first", false)
            },
            subs: vec!["chat".into()],
            order: 0,
            due: false,
        }];
        (lookout.sourced_subs, lookout.sourced_sources) = lookout.came_due(&sent, Instant::now());
        lookout.sending = Some((sent, vec!["k".into()]));
        lookout.answered(Err("idempotency_conflict".into()));
        assert!(lookout.told_sources.contains_key("slack"));
        assert!(lookout.heard.is_empty());
    }

    #[tokio::test]
    async fn sources_are_told_with_the_lookout_s_origin_as_a_steer() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.subs.push(hears("chat"));
        lookout.heard_from(&slack("lunch?", false));
        wake(&mut lookout, &client).await;
        let submit = got.recv().await.unwrap();
        assert_eq!(submit["origin"], ORIGIN);
        assert_eq!(submit["delivery"], "steer");
        assert!(
            submit["request_id"]
                .as_str()
                .unwrap()
                .starts_with("lookout-")
        );
        // The events, each under its header, and the trailer: no other words.
        assert_eq!(
            told(submit["prompt"].as_str().unwrap()),
            "[slack · ana]\nlunch?"
        );
        assert!(lookout.heard.is_empty());
        // A note stays under its bytes however long the text; the rest
        // waits for the next, and the note says so.
        let long = "x".repeat(sources::TEXT_CHARS);
        for _ in 0..12 {
            lookout.heard_from(&slack(&long, true));
        }
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert!(prompt.len() <= sources::NOTE_BYTES, "{}", prompt.len());
        let told = prompt.matches("[slack · ana]").count();
        assert!(told > 0 && lookout.heard.len() == 12 - told, "{told}");
        assert!(
            prompt.contains(&format!(
                "[lookout]\n{} more events wait for the next note, the first heard ",
                12 - told
            )),
            "{prompt}"
        );
    }

    /// What a digest holds is not said to wait for the next note: only
    /// what was ready and did not fit is.
    #[tokio::test]
    async fn what_a_digest_holds_is_not_said_to_wait() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        let mut chat = hears("chat");
        chat.digest = Some("1h".into());
        let mut eng = hears("eng");
        eng.sources = vec!["ci".into()];
        lookout.subs = vec![chat, eng];
        lookout.told_subs.insert("chat".into(), Instant::now());
        lookout.heard_from(&slack("lunch?", false));
        lookout.heard_from(&sources::Event {
            source: "ci".into(),
            ..slack("build failed", false)
        });
        wake(&mut lookout, &client).await;
        let prompt = told(got.recv().await.unwrap()["prompt"].as_str().unwrap());
        assert_eq!(prompt, "[ci · ana]\nbuild failed");
        assert_eq!(lookout.heard.len(), 1);
    }

    #[tokio::test]
    async fn a_due_digest_tells_all_it_held_in_notes_one_after_another() {
        let (client, mut got) = submits().await;
        let mut lookout = lookout();
        lookout.live = true;
        lookout.subs.push(hears("chat"));
        let hour = Duration::from_secs(3600);
        lookout
            .told_sources
            .insert("slack".into(), Instant::now() - hour);
        // More than a note holds, held by an hour's digest that is due.
        let long = "x".repeat(sources::TEXT_CHARS - 4);
        let event = |i: usize| sources::Event {
            digest: Some(hour),
            ..slack(&format!("e{i:02} {long}"), false)
        };
        for i in 0..12 {
            lookout.heard_from(&event(i));
        }
        // Each note goes as soon as the one before landed, though its
        // group interval has not passed, till none is left.
        let (woken, mut woke) = tokio::sync::mpsc::channel(4);
        let mut notes = Vec::new();
        while !lookout.heard.is_empty() && notes.len() < 12 {
            lookout.wake(&client, &woken);
            let next = tokio::time::timeout(Duration::from_secs(5), got.recv());
            let prompt = next.await.expect("the next note waits").unwrap()["prompt"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(prompt.len() <= sources::NOTE_BYTES, "{}", prompt.len());
            let (_, _, answer) = woke.recv().await.unwrap();
            lookout.answered(answer);
            notes.push(told(&prompt));
        }
        assert!(lookout.heard.is_empty(), "{} wait", lookout.heard.len());
        assert!(notes.len() > 1, "{}", notes.len());
        // In the order they came.
        let told: Vec<usize> = (notes.iter())
            .flat_map(|note| {
                note.match_indices("\ne")
                    .map(|(at, _)| &note[at + 2..at + 4])
            })
            .map(|i| i.parse().unwrap())
            .collect();
        assert_eq!(told, (0..12).collect::<Vec<_>>());
        // Its next window counts from the note it came due for: what
        // comes now waits for it.
        lookout.heard_from(&event(12));
        lookout.sent_ms = 0;
        lookout.wake(&client, &woken);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(got.try_recv().is_err());
        assert_eq!(lookout.heard.len(), 1);
    }

    #[test]
    fn what_a_due_digest_let_go_stays_due_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("sonny-due-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calc.lead.json");
        let made = || {
            let mut lookout = lookout();
            lookout.live = true;
            lookout.subs.push(hears("chat"));
            lookout.lead_id = Some(1);
            lookout.restore(path.clone());
            lookout
        };
        let mut lookout = made();
        lookout.heard_from(&slack("due", false));
        lookout.heard_from(&slack("not yet", false));
        lookout.heard[0].due = true;
        lookout.keep();
        lookout.flush();
        held::written();
        let again = made();
        let due: Vec<bool> = again.heard.iter().map(|heard| heard.due).collect();
        assert_eq!(due, [true, false]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Where the crash tests keep their commons, store and cursor.
    struct Crash {
        home: PathBuf,
        store: PathBuf,
    }

    impl Crash {
        fn held(&self) -> PathBuf {
            beside(&self.store, ".sources")
                .join(".held")
                .join("calc.lead.json")
        }

        fn cursor(&self) -> PathBuf {
            beside(&self.store, ".sources").join("commons")
        }

        /// The subscriber's lookout as a restarted lookout makes it: what
        /// it held read back.
        fn lookout(&self) -> Lookout {
            let mut lookout = Lookout::new("calc.lead");
            lookout.subs = vec![subs::Sub::commons("t", Some(1))];
            lookout.lead_id = Some(1);
            lookout.restore(self.held());
            lookout
        }

        fn service(&self) -> Service {
            let mut service = service(self.store.clone(), &[]);
            service.lookouts.insert("calc.lead".into(), self.lookout());
            service.index();
            service
        }
    }

    /// The commons source, as `sources::configured` makes it.
    fn commons_source() -> agent_client::config::Source {
        agent_client::config::Source {
            name: agent_client::config::COMMONS_SOURCE.into(),
            command: String::new(),
            every: Some("1h".into()),
            digest: None,
            steer: None,
            watch: Vec::new(),
            icon: None,
            wants: None,
        }
    }

    /// One side of the crash tests, run in a process of its own by
    /// `commons_news_outlives_a_crash_at_every_step`: a lookout whose
    /// commons source reads two new replies, killed at `SONNY_CRASH_STEP`
    /// with no chance to clean up. Run on its own, it does nothing.
    #[tokio::test]
    async fn commons_crash_child() {
        let (Some(step), Some(store)) = (
            std::env::var("SONNY_CRASH_STEP").ok(),
            std::env::var_os("SONNY_CRASH_STORE"),
        ) else {
            return;
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let crash = Crash {
            home,
            store: PathBuf::from(store),
        };
        let mut service = crash.service();
        let (sent, mut got) = tokio::sync::mpsc::channel(16);
        let mut runner = sources::Runner::new(beside(&crash.store, ".sources"), sent);
        runner.set(vec![commons_source()]);
        while let Some(said) = got.recv().await {
            match (said, step.as_str()) {
                // Read and on its way to the lookout, held by no one yet.
                (said @ sources::Said::Event(_), "heard") => {
                    service.said(said);
                    std::process::abort();
                }
                (said @ sources::Said::Event(_), _) => {
                    service.said(said);
                }
                // Every event in the lookout's memory, none on disk.
                (sources::Said::Kept(_), "kept") => std::process::abort(),
                // On disk, the cursor not moved yet.
                (sources::Said::Kept(_), "written") => {
                    let (kept, answer) = tokio::sync::oneshot::channel();
                    service.said(sources::Said::Kept(kept));
                    assert!(answer.await.unwrap());
                    std::process::abort();
                }
                // On disk, and the cursor moved past it.
                (sources::Said::Kept(kept), _) => {
                    service.said(sources::Said::Kept(kept));
                    let read = crash.cursor().join("read.json");
                    let moved = || {
                        let read: Value = std::fs::read_to_string(&read)
                            .ok()
                            .and_then(|text| serde_json::from_str(&text).ok())
                            .unwrap_or_default();
                        read["t"]["posts"] == 3
                    };
                    let until = Instant::now() + Duration::from_secs(10);
                    while !moved() && Instant::now() < until {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(moved());
                    std::process::abort();
                }
            }
        }
        panic!("the commons source stopped");
    }

    #[test]
    fn commons_news_outlives_a_crash_at_every_step() {
        // (step, whether the subscriber's file holds the replies after the
        // crash, whether the commons tells them again)
        let steps = [
            ("heard", false, true),
            ("kept", false, true),
            ("written", true, true),
            ("marked", true, false),
        ];
        for (step, kept, again) in steps {
            let root =
                std::env::temp_dir().join(format!("sonny-crash-{step}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let crash = Crash {
                home: root.join("home"),
                store: root.join("state.sqlite"),
            };
            let post = |by: &str, arguments: Value| {
                crate::commons::call(&crash.home, by, None, by, None, None, &arguments).unwrap()
            };
            post(
                "calc.lead",
                json!({"post": {"name": "t", "title": "T", "text": "x"}}),
            );
            // The first look tells none of the past.
            let first = crate::commons::news(&crash.home, &crash.cursor());
            assert!(first.lines.is_empty());
            assert!(first.mark_read());
            // Each had read the thread, so its reply is posted.
            crate::commons::told(&crash.home, "b.y", "t", &[0]);
            post("b.y", json!({"reply": {"thread": "t", "text": "one"}}));
            crate::commons::told(&crash.home, "c.z", "t", &[0, 1]);
            post("c.z", json!({"reply": {"thread": "t", "text": "two"}}));
            let child = agent_client::process::output(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "lookout::tests::commons_crash_child",
                        "--exact",
                        "--nocapture",
                    ])
                    .env("HOME", &crash.home)
                    .env("SONNY_CRASH_STEP", step)
                    .env("SONNY_CRASH_STORE", &crash.store),
            )
            .unwrap();
            assert!(
                !child.status.success(),
                "{step}: the child ran to the end: {}",
                String::from_utf8_lossy(&child.stdout)
            );
            assert!(
                std::os::unix::process::ExitStatusExt::signal(&child.status) == Some(libc::SIGABRT),
                "{step}: {:?} {}",
                child.status,
                String::from_utf8_lossy(&child.stderr)
            );
            // Restarted: what the subscriber held, then what the commons
            // reads again, which it holds once.
            let mut lookout = crash.lookout();
            assert_eq!(lookout.heard.len(), if kept { 2 } else { 0 }, "{step}");
            let news = crate::commons::news(&crash.home, &crash.cursor());
            assert_eq!(news.lines.len(), if again { 2 } else { 0 }, "{step}");
            for line in &news.lines {
                lookout.heard_from(&sources::Event::parse("commons", line, epoch_ms()).unwrap());
            }
            let mut ids: Vec<_> = (lookout.heard.iter())
                .map(|heard| heard.event.id.clone().unwrap())
                .collect();
            ids.sort();
            assert_eq!(ids, ["t/1", "t/2"], "{step}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[tokio::test]
    async fn a_source_waits_for_what_lookouts_hold_to_be_written() {
        let root = std::env::temp_dir().join(format!("sonny-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let crash = Crash {
            home: root.join("home"),
            store: root.join("state.sqlite"),
        };
        let mut service = crash.service();
        let event = |text: &str| {
            sources::Event::parse(
                "commons",
                &json!({"id": text, "topic": "t", "text": text}).to_string(),
                1,
            )
            .unwrap()
        };
        service.said(sources::Said::Event(Box::new(event("t/1"))));
        // Asked, it writes what it holds at once and answers once written.
        let (kept, answer) = tokio::sync::oneshot::channel();
        service.said(sources::Said::Kept(kept));
        assert!(answer.await.unwrap());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(crash.held()).unwrap()).unwrap();
        assert_eq!(written["events"][0]["id"], "t/1");
        // Said again, as after a crash before the cursor moved, it is held once.
        service.said(sources::Said::Event(Box::new(event("t/1"))));
        assert_eq!(service.lookouts["calc.lead"].heard.len(), 1);
        // A write that fails says so, and is tried again with the next.
        std::fs::remove_file(crash.held()).unwrap();
        std::fs::create_dir(crash.held()).unwrap();
        service.said(sources::Said::Event(Box::new(event("t/2"))));
        let (kept, answer) = tokio::sync::oneshot::channel();
        service.said(sources::Said::Kept(kept));
        assert!(!answer.await.unwrap());
        std::fs::remove_dir(crash.held()).unwrap();
        let (kept, answer) = tokio::sync::oneshot::channel();
        service.said(sources::Said::Kept(kept));
        assert!(answer.await.unwrap());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(crash.held()).unwrap()).unwrap();
        assert_eq!(written["events"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bounded_senders_and_askers_evict_oldest_without_wiping_active() {
        let mut service = service(PathBuf::new(), &[]);
        // Fill askers and senders past TRACKED with distinct turns.
        for n in 0..(TRACKED + 10) {
            let event = ev(
                "worker",
                n as i64,
                "accepted",
                json!({"from": {"bot": "caller", "bot_id": 7}}),
            );
            service.sent(&event, true);
        }
        assert_eq!(service.senders.len(), TRACKED);
        assert_eq!(service.askers.len(), TRACKED);
        // Oldest turns were evicted; active turns past TRACKED survive and bounce on failure.
        assert!(!service.senders.contains_key(&("worker".into(), 0)));
        assert!(service.senders.contains_key(&("worker".into(), 10)));
        assert!(
            service
                .senders
                .contains_key(&("worker".into(), (TRACKED + 9) as i64))
        );
        // Person-originated turns filling askers past TRACKED must NOT wipe active senders.
        for n in 0..(TRACKED + 5) {
            let event = ev("other", n as i64, "accepted", json!({}));
            service.sent(&event, true);
        }
        assert_eq!(service.askers.len(), TRACKED);
        assert!(
            service
                .senders
                .contains_key(&("worker".into(), (TRACKED + 9) as i64))
        );
        let bounced = service.bounced(
            &ev(
                "worker",
                (TRACKED + 9) as i64,
                "turn_finished",
                json!({"status": "failed", "error": "boom"}),
            ),
            true,
        );
        assert_eq!(bounced.len(), 1);
        assert_eq!(bounced[0].0, "caller");
    }

    #[test]
    fn source_routing_and_incremental_delete_match_full_rebuild() {
        let mut service = service(
            PathBuf::new(),
            &[
                json!({"name": "a.lead", "bot_id": 1}),
                json!({"name": "b.lead", "bot_id": 2}),
                json!({"name": "c.lead", "bot_id": 3}),
                json!({"name": "a.task", "bot_id": 4, "created_by": "a.lead"}),
                json!({"name": "b.task", "bot_id": 5, "created_by": "b.lead"}),
            ],
        );
        let mut a = Lookout::new("a.lead");
        a.subs = vec![
            subs::Sub::lead("a.lead", "a"),
            subs::Sub::commons("t1", Some(1)),
            subs::Sub {
                name: "all-slack".into(),
                sources: vec!["slack".into(), "slack:ops".into()],
                ..subs::Sub::lead("a.lead", "a")
            },
        ];
        a.roots(&service.records, &service.made);
        let mut b = Lookout::new("b.lead");
        b.subs = vec![
            subs::Sub::lead("b.lead", "b"),
            subs::Sub::commons("t2", Some(2)),
        ];
        b.roots(&service.records, &service.made);
        let mut c = Lookout::new("c.lead");
        c.subs = vec![subs::Sub::lead("c.lead", "c")];
        c.roots(&service.records, &service.made);
        service.lookouts.insert("a.lead".into(), a);
        service.lookouts.insert("b.lead".into(), b);
        service.lookouts.insert("c.lead".into(), c);
        service.index();

        // Topic-specific commons event reaches only a.lead.
        let t1 = sources::Event::parse(
            "commons",
            &json!({"id": "t1/1", "topic": "t1", "text": "hi"}).to_string(),
            1,
        )
        .unwrap();
        let heard = service.said(sources::Said::Event(Box::new(t1)));
        assert_eq!(heard, ["a.lead"]);
        assert_eq!(service.lookouts["a.lead"].heard.len(), 1);
        assert!(service.lookouts["b.lead"].heard.is_empty());
        assert!(service.lookouts["c.lead"].heard.is_empty());

        // Event matching both all-topic and topic sub on a.lead is delivered once.
        let ops = sources::Event::parse(
            "slack",
            &json!({"topic": "ops", "text": "alert"}).to_string(),
            2,
        )
        .unwrap();
        let heard = service.said(sources::Said::Event(Box::new(ops)));
        assert_eq!(heard, ["a.lead"]);
        assert_eq!(service.lookouts["a.lead"].heard.len(), 2);

        // Source-wide lookout status event reaches both topic subscribers (a.lead & b.lead), not c.lead.
        let mut down =
            sources::Event::parse("commons", &json!({"text": "down"}).to_string(), 3).unwrap();
        down.lookout = true;
        let mut heard = service.said(sources::Said::Event(Box::new(down)));
        heard.sort();
        assert_eq!(heard, ["a.lead", "b.lead"]);

        // Incrementally deleting a.lead produces the exact same watchers and source_watchers as full index().
        let removed = service.lookouts.remove("a.lead").unwrap();
        service.unindex("a.lead", &removed.watched);
        unindex_sources(&mut service.source_watchers, "a.lead", &removed.subs);
        let inc_watchers = service.watchers.clone();
        let inc_t1 = service.source_hearing(
            &sources::Event::parse(
                "commons",
                &json!({"topic": "t1", "text": "x"}).to_string(),
                4,
            )
            .unwrap(),
        );
        let inc_t2 = service.source_hearing(
            &sources::Event::parse(
                "commons",
                &json!({"topic": "t2", "text": "x"}).to_string(),
                4,
            )
            .unwrap(),
        );
        service.index();
        assert_eq!(inc_watchers, service.watchers);
        assert!(inc_t1.is_empty());
        assert_eq!(inc_t2, ["b.lead"]);
    }

    #[test]
    fn cursor_steady_state_and_idle_seat_skipping_preserve_checkpoint_reload() {
        let dir = std::env::temp_dir().join(format!("sonny-cursor-opt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let mut svc = service(
            store.clone(),
            &[
                json!({"name": "idle.lead", "bot_id": 1}),
                json!({"name": "busy.lead", "bot_id": 2}),
                json!({"name": "busy.task", "bot_id": 3, "created_by": "busy.lead"}),
            ],
        );
        let mut idle = Lookout::new("idle.lead");
        idle.lead_id = Some(1);
        let mut busy = Lookout::new("busy.lead");
        busy.lead_id = Some(2);
        busy.subs = vec![subs::Sub::lead("busy.lead", "busy")];
        busy.roots(&svc.records, &svc.made);
        busy.event(
            &at(
                ev(
                    "busy.task",
                    4,
                    "accepted",
                    json!({"from": {"bot": "busy.lead"}}),
                ),
                100,
            ),
            Some("busy.lead"),
        );
        svc.lookouts.insert("idle.lead".into(), idle);
        svc.lookouts.insert("busy.lead".into(), busy);
        svc.cursor = Some(100);
        svc.read = Some(100);
        svc.changed = true;
        svc.save_cursor();
        held::written();

        let kept = checkpoint(&store).unwrap();
        assert_eq!(kept.offset, 100);
        assert!(
            !kept.lookouts.contains_key("idle.lead"),
            "idle lookout should be omitted from checkpoint"
        );
        assert!(kept.lookouts.contains_key("busy.lead"));

        // Steady-state save_cursor() with no changes does not rewrite the file.
        let before = std::fs::metadata(cursor_path(&store))
            .unwrap()
            .modified()
            .unwrap();
        svc.save_cursor();
        held::written();
        let after = std::fs::metadata(cursor_path(&store))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);

        // Reload via take_up() restores exact active state and idle defaults cleanly.
        let mut reloaded = service(store.clone(), &[]);
        reloaded.resume = marks(&store).0;
        assert_eq!(reloaded.take_up(), Some(100));
        assert!(reloaded.restored.contains_key("busy.lead"));
        assert!(!reloaded.restored.contains_key("idle.lead"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
