//! What waits on the person, said one way for every surface that counts
//! it: the footer, a task's tab, `/status`, the started list and the sky.
//! An agent needs the person while a call of its waits on their approval
//! (gated `manual`, or handed to them by a reviewer, [`person_call`]) or
//! a question it put to them with the ask tool is open, as
//! [`crate::asks::open`] reads its history.
//!
//! The daemon keeps both. A surface reads them whole when it starts or
//! comes back ([`listing`], [`scan`]) into a [`Needs`], which its events
//! keep current after ([`Needs::event`]). An event says for sure when a
//! call waits and when its wait ends, and when a question is asked; that
//! the person's words answered one it only suggests, so the agent is read
//! again then ([`Needs::due`]): words that answer none leave every
//! question open, as only a pick or the agent's close settles one. A pick
//! waiting in the agent's line answers its question for every surface
//! already ([`crate::asks::InLine`]): the read says which wait, and the
//! line's events keep them, so an answer read or taken back settles or
//! opens its question with nothing read again. A restart, a reconnect or a
//! lost event is mended at the next read, never carried.
use std::collections::{BTreeSet, HashMap, HashSet};

use agent_client::Client;
use serde_json::{Value, json};

/// Whether a call the daemon lists as waiting on a gate waits on the
/// person: one gated `manual`, or one a reviewer handed over (`asked`).
/// A call a reviewer still weighs waits on a program.
pub fn person_call(call: &Value) -> bool {
    !call["asked"].is_null()
        || (call["gates"].as_array()).is_some_and(|gates| gates.iter().any(|g| g == "manual"))
}

/// A call waiting on the person: its bot, turn and id, the call it is a
/// step of, and whether it waits past its turn, as a call a message lifted
/// (and its steps) does.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Held {
    pub bot: String,
    pub turn: i64,
    pub call: String,
    pub step_of: Option<String>,
    pub lifted: bool,
}

impl Held {
    pub fn new(bot: &str, turn: i64, call: &str) -> Self {
        Held {
            bot: bot.to_owned(),
            turn,
            call: call.to_owned(),
            step_of: None,
            lifted: false,
        }
    }

    /// `bot`'s call as the daemon lists it.
    pub fn listed(bot: &str, call: &Value) -> Option<Self> {
        Some(Held {
            step_of: call["step_of"].as_str().map(str::to_owned),
            lifted: call["handle"].is_string(),
            ..Held::new(bot, call["turn"].as_i64()?, call["call_id"].as_str()?)
        })
    }
}

/// Every call in the daemon, or only `bot`'s, that waits on the person
/// now, every page of them.
pub async fn listing(client: &Client, bot: Option<&str>) -> agent_client::Result<Vec<Held>> {
    let mut held = Vec::new();
    let mut after = Value::Null;
    loop {
        let mut asked = json!({"limit": 256});
        if let Some(bot) = bot {
            asked["bot"] = json!(bot);
        }
        if !after.is_null() {
            asked["after"] = after;
        }
        let page = client.request("approvals", asked).await?;
        for call in (page["approvals"].as_array().into_iter().flatten()).filter(|c| person_call(c))
        {
            if let Some(listed) = call["bot"].as_str().and_then(|bot| Held::listed(bot, call)) {
                held.push(listed);
            }
        }
        after = page["next_after"].clone();
        if after.is_null() {
            return Ok(held);
        }
    }
}

/// What an agent's history says: the questions it has open, whole,
/// oldest first, whether its last turn resolved it, and that turn, the
/// newest its history holds.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Seen {
    pub asks: Vec<crate::asks::Ask>,
    pub itself: bool,
    pub turn: Option<i64>,
    /// The node a later read goes on from ([`scan_since`]): the newest
    /// read, or the one before a close whose result is not written yet.
    pub through: Option<i64>,
    /// When this read began, in milliseconds since the epoch: one begun
    /// before the store's asks were related ([`crate::asks::backfilled`])
    /// may say an ask answered before then is open. Goes with
    /// [`crate::asks::RELATED`].
    #[serde(default)]
    pub began: u64,
}

/// A read of an agent's history ([`scan`]) with the person's answers to
/// its questions waiting in its line as it was read. Only the [`Seen`] is
/// kept, as the line moves on without a turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Read {
    pub seen: Seen,
    /// The answers waiting in its line to the questions read, as the line
    /// was read with them; none where the line was not read.
    pub in_line: Option<Vec<crate::asks::InLine>>,
}

impl std::ops::Deref for Read {
    type Target = Seen;

    fn deref(&self) -> &Seen {
        &self.seen
    }
}

impl From<Seen> for Read {
    /// A read kept from before, its line unread.
    fn from(seen: Seen) -> Self {
        Read {
            seen,
            in_line: None,
        }
    }
}

impl Read {
    /// The questions still open as [`Seen::open`] reads them, but those an
    /// answer waiting in the agent's line answers.
    pub fn open(self, closed: bool, running: bool) -> Vec<crate::asks::Ask> {
        let in_line = self.in_line.unwrap_or_default();
        let mut asks = self.seen.open(closed, running);
        asks.retain(|ask| !in_line.iter().any(|answer| answer.answers(ask)));
        asks
    }
}

impl Seen {
    /// Whether this read still stands, the store's asks related at `since`
    /// ([`crate::asks::backfilled`]): a read begun in the same millisecond
    /// may have begun before.
    pub fn stands(&self, since: Option<u64>) -> bool {
        since.is_none_or(|since| self.began > since)
    }

    /// The questions still open, oldest first, as every surface reads
    /// them: none for an agent done, closed by its own call in the turn
    /// read, or `closed` as the daemon lists it while nothing `running`.
    /// A lead closed is done as a task is. One whose answer waits in the
    /// agent's line stays: [`Read::open`] leaves it out.
    pub fn open(self, closed: bool, running: bool) -> Vec<crate::asks::Ask> {
        match self.itself || crate::resolved::done(closed, running) {
            true => Vec::new(),
            false => self.asks,
        }
    }
}

/// The answers waiting in `bot`'s line to `asks`, read when it holds any.
pub(crate) async fn in_line_of(
    client: &Client,
    bot: &str,
    asks: &[crate::asks::Ask],
) -> Option<Vec<crate::asks::InLine>> {
    if asks.is_empty() {
        return Some(Vec::new());
    }
    let mut in_line = crate::asks::in_line(client, bot).await.ok()?;
    in_line.retain(|answer| asks.iter().any(|ask| answer.answers(ask)));
    Some(in_line)
}

/// How this build reads a history for its question: a hash of the files
/// that read one, so a build that changed none of them takes what the one
/// before read and kept ([`crate::seen_stamp`]), and one that changed any
/// reads every agent again. A change elsewhere to what a read finds bumps
/// [`READ_AS`].
pub const READS: u64 = {
    let mut hash = fnv(0xcbf2_9ce4_8422_2325, &READ_AS.to_le_bytes());
    hash = fnv(hash, include_bytes!("needs.rs"));
    hash = fnv(hash, include_bytes!("asks.rs"));
    fnv(hash, include_bytes!("resolved.rs"))
};

/// Bumped when what a question read finds changes outside the files
/// [`READS`] hashes.
const READ_AS: u32 = 2;

/// FNV-1a over `bytes`, going on from `hash`.
const fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut at = 0;
    while at < bytes.len() {
        hash ^= bytes[at] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        at += 1;
    }
    hash
}

/// How many of an agent's newest nodes are read for its open question.
const SCANNED: usize = 400;

/// How many nodes one `history_items` read takes.
const READ: usize = 100;

/// Read `bot`'s newest history for the question it has open, and whether
/// its turn `last`, or with none its newest, resolved it: newest first, as
/// far back as [`SCANNED`] nodes. None unless every read it needed came
/// back whole: a history that could not be listed, or items a read gave up
/// on, may hold the open question or the mark, so what was read is no
/// answer, and nobody keeps it as one.
pub async fn scan(client: &Client, bot: &str, last: Option<i64>) -> Option<Read> {
    scan_over(client, bot, last, None).await
}

/// [`scan`], keeping each of `held`, the questions read open before, that
/// is asked before the nodes it reads, unless something since settled it.
pub async fn rescan(
    client: &Client,
    bot: &str,
    last: Option<i64>,
    held: Vec<crate::asks::Ask>,
) -> Option<Read> {
    let was = Seen {
        asks: held,
        ..Seen::default()
    };
    scan_over(client, bot, last, Some(&was)).await
}

/// [`scan`], keeping what `was` held open from before the nodes it reads,
/// unless they answer or close it: a question open further back than one
/// scan reads stays open, as nothing since settled it.
async fn scan_over(
    client: &Client,
    bot: &str,
    last: Option<i64>,
    was: Option<&Seen>,
) -> Option<Read> {
    let began = crate::home::now_ms() as u64;
    let page = client
        .request("history_nodes", json!({"bot": bot, "limit": SCANNED}))
        .await
        .ok()?;
    let listed = page["nodes"].as_array().cloned().unwrap_or_default();
    let nodes: Vec<i64> = listed.iter().filter_map(|n| n["node"].as_i64()).collect();
    // Each node's turn, which names an ask with its call.
    let turns: HashMap<i64, i64> = (listed.iter())
        .filter_map(|n| Some((n["node"].as_i64()?, n["turn"].as_i64()?)))
        .collect();
    let newest = listed.iter().filter_map(|n| n["turn"].as_i64()).max();
    let last = last.or(newest);
    let in_last: HashSet<i64> = (listed.iter())
        .filter(|n| last.is_some() && n["turn"].as_i64() == last)
        .filter_map(|n| n["node"].as_i64())
        .collect();
    let (mut items, mut at, mut turn) = (Vec::new(), Vec::new(), Vec::new());
    for chunk in nodes.chunks(READ) {
        let (read, short) = self::items(client, bot, chunk).await;
        if short {
            return None;
        }
        newest_first(read, &turns, &in_last, (&mut items, &mut at, &mut turn));
    }
    let mut asks = crate::asks::opens(&items);
    // Those asked before the oldest node read, each read where it stands
    // as a pick's check reads it, all its history after it: still open
    // unless something since settled it.
    if let (Some(was), Some(oldest)) = (was, nodes.iter().copied().min()) {
        let first = turns.get(&oldest).copied().unwrap_or(i64::MIN);
        let mut before = Vec::new();
        for ask in &was.asks {
            let Some((turn, call)) = crate::asks::named(&ask.id).filter(|(turn, _)| *turn < first)
            else {
                continue;
            };
            // Open by its history, its answer may wait in the line: it
            // stays, the line read below answering it.
            let read = crate::asks::standing(client, bot, turn, call).await.ok()?;
            if matches!(
                read,
                Some((_, crate::asks::State::Open | crate::asks::State::InLine(_)))
            ) {
                before.push(ask.clone());
            }
        }
        asks.splice(0..0, before);
    }
    let in_line = in_line_of(client, bot, &asks).await?;
    let seen = Seen {
        asks,
        itself: resolved_itself(&turn, bot),
        turn: last,
        through: read_through(&items, &at, last, nodes.iter().copied().max()),
        began,
    };
    Some(Read {
        seen,
        in_line: Some(in_line),
    })
}

/// `read`, the items of nodes asked for newest first, put newest first
/// in `items`, each node's items newest first too and marked with its
/// turn, its node in `at`; those of the `last` turn's nodes kept in
/// `turn` as read.
fn newest_first(
    read: Vec<(i64, Value)>,
    turns: &HashMap<i64, i64>,
    last: &HashSet<i64>,
    (items, at, turn): (&mut Vec<Value>, &mut Vec<i64>, &mut Vec<Value>),
) {
    let mut read = read.into_iter().peekable();
    while let Some((node, item)) = read.next() {
        let mut kept = vec![item];
        while let Some((_, item)) = read.next_if(|(next, _)| *next == node) {
            kept.push(item);
        }
        for item in &mut kept {
            item["node"] = json!(node);
            if let Some(&of) = turns.get(&node) {
                item["turn"] = json!(of);
            }
        }
        if last.contains(&node) {
            turn.extend(kept.iter().cloned());
        }
        at.extend(std::iter::repeat_n(node, kept.len()));
        items.extend(kept.into_iter().rev());
    }
}

/// Where `asks`, open as read before, stand now: their calls read again,
/// for the relations on them, as an answer or a close since put its
/// relation there, not on the nodes written since.
async fn ledger_of(
    client: &Client,
    bot: &str,
    asks: &[crate::asks::Ask],
) -> Option<crate::asks::Ledger> {
    let mut ledger = crate::asks::Ledger::cut();
    let mut nodes: Vec<i64> = asks.iter().filter_map(|ask| ask.node).collect();
    nodes.sort_unstable();
    nodes.dedup();
    if nodes.is_empty() {
        return Some(ledger);
    }
    let (read, short) = items(client, bot, &nodes).await;
    if short {
        return None;
    }
    for (node, item) in read {
        let turn = (asks.iter())
            .filter(|ask| ask.node == Some(node))
            .find_map(|ask| crate::asks::named(&ask.id).map(|(turn, _)| turn));
        ledger.read(turn, &item);
    }
    Some(ledger)
}

/// The asks whose call `items` say failed or was refused, as [`crate::asks::id`]
/// names them.
fn failed_of(items: &[Value]) -> impl Iterator<Item = String> + '_ {
    (items.iter())
        .filter(|item| item["type"] == "function_call_output")
        .filter(|item| item["failed"] == true || crate::reactions::refused(item))
        .filter_map(|item| {
            Some(crate::asks::id(
                item["turn"].as_i64()?,
                item["call_id"].as_str()?,
            ))
        })
}

/// How far the next scan may go on from: up to `newest`, but before an
/// ask or a close in the `last` turn whose result is not written yet, so
/// the next scan reads it with its result: whether a close was taken (its
/// relation on the ask written with it), what Sonny took an ask as. Older
/// turns' results are written.
fn read_through(
    items: &[Value],
    at: &[i64],
    last: Option<i64>,
    newest: Option<i64>,
) -> Option<i64> {
    let result = |call: &Value| {
        (items.iter()).any(|item| {
            item["type"] == "function_call_output"
                && item["turn"] == call["turn"]
                && item["call_id"] == call["call_id"]
        })
    };
    let waiting = (items.iter().zip(at))
        .filter(|(item, _)| last.is_some() && item["turn"].as_i64() == last)
        .filter(|(item, _)| item["type"] == "function_call")
        .filter(|(item, _)| item["name"] == crate::asks::TOOL || item["name"] == crate::asks::CLOSE)
        .filter(|(item, _)| !result(item))
        .map(|(_, node)| *node)
        .min();
    match waiting {
        Some(node) => Some(node - 1),
        None => newest,
    }
}

/// [`scan`], going on from what was read before (`was`): only the nodes
/// written since are read. The questions open are those open before that
/// the nodes since do not answer or close, then those they ask, and the
/// newest turn says whether it resolved it. More nodes than one scan
/// reads are read whole again, keeping what was open further back.
pub async fn scan_since(client: &Client, bot: &str, last: Option<i64>, was: &Seen) -> Option<Read> {
    let Some(through) = was.through else {
        return scan_over(client, bot, last, Some(was)).await;
    };
    let began = crate::home::now_ms() as u64;
    let page = client
        .request(
            "history_nodes",
            json!({"bot": bot, "limit": SCANNED, "min_node": through + 1}),
        )
        .await
        .ok()?;
    if !page["next_from"].is_null() {
        return scan_over(client, bot, last, Some(was)).await;
    }
    let listed = page["nodes"].as_array().cloned().unwrap_or_default();
    let nodes: Vec<i64> = listed.iter().filter_map(|n| n["node"].as_i64()).collect();
    let newest = listed.iter().filter_map(|n| n["turn"].as_i64()).max();
    let last = last.or(newest).or(was.turn);
    // The turn that says whether it resolved its question: read before, or
    // whole among the nodes since.
    let in_last: HashSet<i64> = (listed.iter())
        .filter(|n| last.is_some() && n["turn"].as_i64() == last)
        .filter_map(|n| n["node"].as_i64())
        .collect();
    if in_last.is_empty() && last != was.turn {
        return scan_over(client, bot, last, Some(was)).await;
    }
    let (read, short) = items(client, bot, &nodes).await;
    if short {
        return None;
    }
    let turns: HashMap<i64, i64> = (listed.iter())
        .filter_map(|n| Some((n["node"].as_i64()?, n["turn"].as_i64()?)))
        .collect();
    let (mut since, mut at, mut turn) = (Vec::new(), Vec::new(), Vec::new());
    newest_first(read, &turns, &in_last, (&mut since, &mut at, &mut turn));
    // What was open stays so unless the nodes since answer or close it, or
    // say the call that asked it failed, read again where they say more of
    // it (what Sonny took it as); what they ask is open after it.
    let ledger = ledger_of(client, bot, &was.asks).await?;
    let failed: Vec<String> = failed_of(&since).collect();
    let mut fresh = crate::asks::opens(&since);
    let mut asks: Vec<crate::asks::Ask> = (was.asks.iter())
        .filter(|ask| !ledger.state(&ask.id).settled() && !failed.contains(&ask.id))
        .map(
            |ask| match fresh.iter().position(|again| again.id == ask.id) {
                Some(at) => fresh.remove(at),
                None => ask.clone(),
            },
        )
        .collect();
    asks.extend(fresh);
    let in_line = in_line_of(client, bot, &asks).await?;
    let seen = Seen {
        asks,
        itself: match in_last.is_empty() {
            true => was.itself,
            false => resolved_itself(&turn, bot),
        },
        turn: last,
        through: read_through(&since, &at, last, nodes.iter().copied().max()).or(Some(through)),
        began,
    };
    Some(Read {
        seen,
        in_line: Some(in_line),
    })
}

/// `bot`'s items kept at `nodes`, each with its node, as the transcript
/// reads them: who sent a prompt marked on it. The note the daemon leaves
/// the model after a stopped turn is left out: the window already says
/// the turn was interrupted. Whether the read came back short too, the
/// daemon gone or the nodes pruned.
pub async fn items(client: &Client, bot: &str, nodes: &[i64]) -> (Vec<(i64, Value)>, bool) {
    read_items(client, bot, nodes, false).await
}

/// A transcript keeps an oversized node in order as a null item. Normal
/// provider items never normalize to null. Content-only readers skip it.
pub async fn read_items(
    client: &Client,
    bot: &str,
    nodes: &[i64],
    show_gaps: bool,
) -> (Vec<(i64, Value)>, bool) {
    let mut items = Vec::new();
    let mut rest = nodes;
    while !rest.is_empty() {
        // The daemon reads at most `HISTORY_NODES` nodes a call.
        let ask = &rest[..rest.len().min(crate::HISTORY_NODES)];
        let Ok(read) = crate::history_items(client, json!({"bot": bot, "nodes": ask})).await else {
            return (items, true);
        };
        let Some(entries) = read["items"]
            .as_array()
            .filter(|entries| !entries.is_empty())
        else {
            return (items, true);
        };
        rest = &rest[entries.len().min(rest.len())..];
        let shown = entries.iter().filter(|entry| entry["stop_note"] != true);
        for entry in shown {
            let node = entry["node"].as_i64().unwrap_or(0);
            // The steps a call's script ran come before its answer, each as
            // a call of its own and its output, as the model's own calls read.
            for step in steps_before(client, bot, entry).await {
                items.push((node, step));
            }
            let Some(raw) = entry.get("item") else {
                if show_gaps && entry["error"] == "item_too_large" {
                    items.push((node, Value::Null));
                }
                continue;
            };
            // Who sent a prompt, when another bot did, a client from
            // outside (the commons, an automation) or another person.
            let from = crate::transcript::sender(
                entry["from"]["bot"].as_str(),
                entry["origin"].as_str(),
                entry["person"].as_str(),
            );
            for mut item in crate::responses(raw) {
                // What the history says of it: an ask's answer and close.
                crate::asks::related_to(entry, &mut item);
                if let Some(from) = from.as_ref().filter(|_| item["role"] == "user") {
                    item["from"] = json!(from);
                    // A person, not an agent or a client, wrote it.
                    if entry["person"].is_string() && entry["from"].is_null() {
                        item["person"] = json!(true);
                    }
                    // An agent sent it: its name opens it.
                    if entry["from"]["bot"].is_string() {
                        item["agent"] = json!(true);
                    }
                }
                // It rode along on a call rather than coming as a message.
                if entry["attached"] == true && item["role"] == "user" {
                    item["attached"] = json!(true);
                }
                // The person said it out loud.
                if entry["spoken"] == true && item["role"] == "user" {
                    item["spoken"] = json!(true);
                }
                // Where its quoted words are among its parts, and who
                // wrote them.
                if let Some(quotes) = entry.get("quotes").filter(|_| item["role"] == "user") {
                    item["quotes"] = quotes.clone();
                }
                // When a message joined the history, which the window
                // shows on hover, and when a call's output did, which
                // dates the margin note it put up.
                if (item["role"].is_string() || item["type"] == "function_call_output")
                    && entry["written_ms"].is_i64()
                {
                    item["written_ms"] = entry["written_ms"].clone();
                }
                // The message it holds, by its handle, which the window
                // shows beside that time.
                if item["role"] == "user" && entry["handle"].is_string() {
                    item["handle"] = entry["handle"].clone();
                }
                items.push((node, item));
            }
        }
    }
    (items, false)
}

/// The tools whose calls change what the window shows of the agent past a
/// row of its own: a question and its closing, the plan, a margin note, a
/// live block, a reaction, and what starts, messages or ends another
/// agent. A script's call of one is drawn as the same call made directly;
/// a script's other steps (its commands, its reads) stay inside its row.
pub const DRAWN_STEPS: [&str; 12] = [
    crate::asks::TOOL,
    crate::asks::CLOSE,
    crate::plan::TOOL,
    crate::margin::TOOL,
    crate::live::TOOL,
    crate::reactions::TOOL,
    crate::served::START,
    crate::served::REMOVE,
    crate::served::WORKFLOW,
    "send_message",
    "spawn_agent",
    crate::resolved::TOOL,
];

/// The items of the steps the calls `entry` answers ran, of the tools
/// [`DRAWN_STEPS`] names, each step its call and, once it ended, its
/// output, marked `step_of` its call: read from the daemon, which keeps
/// them with the call. None for an entry answering no call that ran
/// steps, or when a read fails.
pub async fn steps_before(client: &Client, bot: &str, entry: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    let _ = read_steps_before(client, bot, entry, &mut items).await;
    items
}

/// [`steps_before`] into `items`: whether every page was read.
pub async fn read_steps_before(
    client: &Client,
    bot: &str,
    entry: &Value,
    items: &mut Vec<Value>,
) -> bool {
    let (Some(node), Some(calls)) = (entry["node"].as_i64(), entry["stepped"].as_array()) else {
        return true;
    };
    for call in calls.iter().filter_map(Value::as_str) {
        let asked = json!({"bot": bot, "node": node, "call_id": call, "names": DRAWN_STEPS});
        if read_steps(client, asked, call, items).await.is_err() {
            return false;
        }
    }
    true
}

/// The items of the steps call `call` of `turn` ran, as [`steps_before`]
/// reads them at its node: for a call a message lifted, whose steps are
/// kept when its wait ends.
pub async fn steps_of_turn(client: &Client, bot: &str, turn: i64, call: &str) -> Vec<Value> {
    steps_of(client, bot, turn, call, &DRAWN_STEPS).await
}

/// The items of the steps of tools `names` that call `call` of `turn`
/// ran, so far for one still running, as [`steps_of_turn`] reads them.
pub async fn steps_of(
    client: &Client,
    bot: &str,
    turn: i64,
    call: &str,
    names: &[&str],
) -> Vec<Value> {
    let asked = json!({"bot": bot, "turn": turn, "call_id": call, "names": names});
    kept_steps(client, asked, call).await
}

/// The items of the steps `asked` reads of call `call`, page by page; as
/// far as it read when a read fails.
async fn kept_steps(client: &Client, asked: Value, call: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let _ = read_steps(client, asked, call, &mut items).await;
    items
}

/// [`kept_steps`] into `items`, every page or the code of the read that
/// failed.
pub async fn read_steps(
    client: &Client,
    mut asked: Value,
    call: &str,
    items: &mut Vec<Value>,
) -> Result<(), String> {
    loop {
        let page =
            (client.request("step_calls", asked.clone()).await).map_err(|error| error.code)?;
        for step in page["steps"].as_array().into_iter().flatten() {
            items.extend(step_items(step, call));
        }
        match page["next_after"].as_i64() {
            Some(after) => asked["after"] = json!(after),
            None => return Ok(()),
        }
    }
}

/// A kept step of call `of`, as the items of a call the model made: its
/// call, with the relations on it, and its output once it ended.
pub fn step_items(step: &Value, of: &str) -> Vec<Value> {
    let mut call = json!({"type": "function_call", "call_id": step["call_id"],
        "name": step["name"], "arguments": step["arguments"], "step_of": of});
    // What the history says of it: an ask's answer and close.
    if let Some(relations) = step.get("relations") {
        call["relations"] = relations.clone();
    }
    match step.get("output") {
        Some(output) => vec![
            call,
            json!({"type": "function_call_output", "call_id": step["call_id"],
                "output": output, "failed": step["failed"] == true, "step_of": of}),
        ],
        None => vec![call],
    }
}

/// Whether `items`, one turn of `bot`'s, hold a `close_agent` call that
/// closed `bot` itself and was not refused.
pub fn resolved_itself(items: &[Value], bot: &str) -> bool {
    items.iter().any(|call| {
        call["type"] == "function_call"
            && call["name"] == crate::resolved::TOOL
            && crate::resolved::itself(
                &call["arguments"]
                    .as_str()
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or(Value::Null),
                bot,
            )
            && items.iter().any(|done| {
                done["type"] == "function_call_output"
                    && done["call_id"] == call["call_id"]
                    && !crate::output(done).1
                    && !crate::reactions::refused(done)
            })
    })
}

/// What waits on the person, by agent: the calls waiting on their approval
/// and the question each has open.
#[derive(Clone, Debug, Default)]
pub struct Needs {
    calls: HashMap<String, BTreeSet<(i64, String)>>,
    /// The calls a message lifted out of their turn, by agent: they, and
    /// the steps their clients ask for, wait on past its end, until their
    /// verdict.
    lifted: HashMap<String, HashSet<(i64, String)>>,
    /// Of `calls`, the steps, by agent, each with the call it is a step
    /// of: an event for one agent touches no other's.
    steps: HashMap<String, HashMap<(i64, String), String>>,
    /// Each agent with a question open.
    asks: HashMap<String, Open>,
    /// The person's answers to those questions waiting in each agent's
    /// line: each answers its question for every surface already.
    in_line: HashMap<String, Vec<crate::asks::InLine>>,
    /// Agents whose questions an event left unsure, to read again once
    /// their turn ends.
    unsure: HashSet<String>,
    /// The scripts, by agent, that asked or closed a question as a step:
    /// read again once the call ends, when its history holds the steps.
    script_asks: HashMap<String, HashSet<(i64, String)>>,
    /// Those whose turn ended since, with the turn.
    due: Vec<(String, Option<i64>)>,
    /// For each agent, how many events changed its question: a read begun
    /// before one of them is older than what the events said.
    stirred: HashMap<String, u64>,
    /// Counts every change to the questions open, so a window showing
    /// them reads them again only when they changed.
    version: u64,
}

/// An agent's questions open: the call that asked the newest, when an
/// event said, and each question whole, oldest first, once read, as a
/// window that answers it shows it.
#[derive(Clone, Debug, Default)]
struct Open {
    call: Option<String>,
    asks: Vec<crate::asks::Ask>,
}

impl Needs {
    /// Whether `bot` waits on the person: a call held, or a question open
    /// that no answer in its line answers, or one asked not read yet.
    pub fn waits(&self, bot: &str) -> bool {
        self.holds(bot)
            || self
                .asks
                .get(bot)
                .is_some_and(|open| self.open(bot, open).next().is_some() || open.asks.is_empty())
    }

    /// `open`'s questions, of `bot`, that no answer in its line answers.
    fn open<'a>(&'a self, bot: &str, open: &'a Open) -> impl Iterator<Item = &'a crate::asks::Ask> {
        let in_line = self.in_line.get(bot).map_or(&[][..], Vec::as_slice);
        (open.asks.iter()).filter(move |ask| !in_line.iter().any(|answer| answer.answers(ask)))
    }

    /// Whether an answer of the person's waits in `bot`'s line: its events
    /// say when it is read or taken back.
    pub fn answering(&self, bot: &str) -> bool {
        self.in_line.contains_key(bot)
    }

    /// The person's answers waiting in the agents' lines, by agent.
    pub fn in_line(&self) -> impl Iterator<Item = (&str, &crate::asks::InLine)> {
        (self.in_line.iter())
            .flat_map(|(bot, answers)| answers.iter().map(move |a| (bot.as_str(), a)))
    }

    /// Every agent an answer of the person's waits in the line of.
    pub fn answered_in_line(&self) -> impl Iterator<Item = &str> {
        self.in_line.keys().map(String::as_str)
    }

    /// Whether a call of `bot`'s waits on the person's approval.
    pub fn holds(&self, bot: &str) -> bool {
        self.calls.get(bot).is_some_and(|calls| !calls.is_empty())
    }

    /// The calls waiting on the person as the daemon lists them now, in
    /// place of every one kept for the agents `listed` covers.
    pub fn held(&mut self, held: Vec<Held>, listed: impl Fn(&str) -> bool) {
        self.calls.retain(|bot, _| !listed(bot));
        self.steps.retain(|bot, _| !listed(bot));
        for held in held.into_iter().filter(|held| listed(&held.bot)) {
            let key = (held.turn, held.call.clone());
            if held.lifted {
                let call = held.step_of.clone().unwrap_or_else(|| held.call.clone());
                (self.lifted.entry(held.bot.clone()).or_default()).insert((held.turn, call));
            }
            if let Some(of) = held.step_of {
                visit(1);
                (self.steps.entry(held.bot.clone()).or_default()).insert(key, of);
            }
            (self.calls.entry(held.bot).or_default()).insert((held.turn, held.call));
        }
        self.calls.retain(|_, calls| !calls.is_empty());
    }

    /// Which of `bot`'s calls wait on the person's approval, by turn and
    /// id: none for most, so a copy to compare costs nothing then.
    pub fn held_by(&self, bot: &str) -> Option<BTreeSet<(i64, String)>> {
        self.calls
            .get(bot)
            .filter(|calls| !calls.is_empty())
            .cloned()
    }

    /// Every call waiting on the person's approval: its agent, turn and id.
    pub fn calls(&self) -> impl Iterator<Item = (&str, i64, &str)> {
        (self.calls.iter()).flat_map(|(bot, calls)| {
            (calls.iter()).map(move |(turn, call)| (bot.as_str(), *turn, call.as_str()))
        })
    }

    /// Every agent that waits on the person, once each.
    pub fn waiting(&self) -> impl Iterator<Item = &str> {
        let asking = (self.asks.keys()).filter(|bot| !self.holds(bot) && self.waits(bot));
        (self.calls.iter())
            .filter(|(_, calls)| !calls.is_empty())
            .map(|(bot, _)| bot)
            .chain(asking)
            .map(String::as_str)
    }

    /// Every question each agent has open, whole, where it was read,
    /// each agent's oldest first.
    /// Those answered in the agent's line are not.
    pub fn asks(&self) -> impl Iterator<Item = (&str, &crate::asks::Ask)> {
        (self.asks.iter())
            .flat_map(|(bot, open)| self.open(bot, open).map(move |ask| (bot.as_str(), ask)))
    }

    /// `bot`'s questions its history holds open, oldest first, as last
    /// read, those answered in its line too.
    pub fn open_of(&self, bot: &str) -> Vec<crate::asks::Ask> {
        (self.asks.get(bot)).map_or_else(Vec::new, |open| open.asks.clone())
    }

    /// What [`Needs::asks`] says changes whenever this does.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// `bot`'s open questions, oldest first, as its history reads now. An
    /// answer in its line to none of them is let go.
    pub fn asked(&mut self, bot: &str, asks: Vec<crate::asks::Ask>) {
        self.version += 1;
        if let Some(in_line) = self.in_line.get_mut(bot) {
            in_line.retain(|answer| asks.iter().any(|ask| answer.answers(ask)));
            if in_line.is_empty() {
                self.in_line.remove(bot);
            }
        }
        match asks.is_empty() {
            false => self.asks.entry(bot.to_owned()).or_default().asks = asks,
            true => {
                self.asks.remove(bot);
            }
        }
        self.unsure.remove(bot);
    }

    /// `bot`'s questions open as `read` read them, none for one `closed`
    /// ([`Seen::open`]): whether it has any.
    pub fn read(&mut self, bot: &str, read: &Read, closed: bool, running: bool) -> bool {
        self.seen(bot, read.clone(), closed, running);
        self.waits(bot)
    }

    /// `bot`'s questions as `seen` read them, and the answers in its line
    /// to them: as its line was read with them, an answer gone since it
    /// was last heard of gone with it; else those its events told, kept.
    /// Those it holds open stay, answered in line, so an answer taken back
    /// opens its question again with nothing read. A read begun before an
    /// answer came or went is older than it ([`Needs::stirred`]).
    pub fn seen(&mut self, bot: &str, read: Read, closed: bool, running: bool) {
        let Read { seen, in_line } = read;
        if let Some(in_line) = in_line {
            match in_line.is_empty() {
                true => self.in_line.remove(bot),
                false => self.in_line.insert(bot.to_owned(), in_line),
            };
        }
        self.asked(bot, seen.open(closed, running));
    }

    /// What `other` read, newer, in place of what this kept: the calls of
    /// the agents `calls` names and the questions of those `asks` does.
    pub fn adopt(&mut self, other: &Needs, calls: &[String], asks: &[String]) {
        for bot in calls {
            match other.calls.get(bot) {
                Some(calls) => self.calls.insert(bot.clone(), calls.clone()),
                None => self.calls.remove(bot),
            };
            match other.lifted.get(bot) {
                Some(lifted) => self.lifted.insert(bot.clone(), lifted.clone()),
                None => self.lifted.remove(bot),
            };
            match other.steps.get(bot) {
                Some(steps) => {
                    visit(steps.len());
                    self.steps.insert(bot.clone(), steps.clone())
                }
                None => self.steps.remove(bot),
            };
        }
        for bot in asks {
            self.version += 1;
            match other.asks.get(bot) {
                Some(asked) => self.asks.insert(bot.clone(), asked.clone()),
                None => self.asks.remove(bot),
            };
            match other.in_line.get(bot) {
                Some(in_line) => self.in_line.insert(bot.clone(), in_line.clone()),
                None => self.in_line.remove(bot),
            };
        }
    }

    /// `bot` is gone, or resolved: nothing of its waits now.
    pub fn forget(&mut self, bot: &str) {
        self.calls.remove(bot);
        self.lifted.remove(bot);
        self.steps.remove(bot);
        self.script_asks.remove(bot);
        self.in_line.remove(bot);
        if self.asks.remove(bot).is_some() {
            self.version += 1;
        }
        self.unsure.remove(bot);
    }

    /// `bot` is done, closed: its question is set aside, while a call of
    /// its held for the person still waits, as the daemon holds it and the
    /// person's answer runs it. Whether it had one.
    pub fn done(&mut self, bot: &str) -> bool {
        self.unsure.remove(bot);
        self.in_line.remove(bot);
        let had = self.asks.remove(bot).is_some();
        if had {
            self.version += 1;
        }
        had
    }

    /// Whether an event left `bot`'s questions unsure, to be read again
    /// once its turn ends.
    pub fn unsure(&self, bot: &str) -> bool {
        self.unsure.contains(bot)
    }

    /// `bot`'s turn runs, its start unseen: its history, read once the
    /// turn ends, says what is open.
    pub fn read_at_end(&mut self, bot: &str) {
        self.unsure.insert(bot.to_owned());
    }

    /// `bot`'s turn is over, its end unseen: its history, read next, says
    /// what is open.
    pub fn sure(&mut self, bot: &str) {
        self.unsure.remove(bot);
    }

    /// How many events changed `bot`'s question: the same before and after
    /// a read of it, none came between.
    pub fn stirred(&self, bot: &str) -> u64 {
        self.stirred.get(bot).copied().unwrap_or(0)
    }

    /// The agents to read again, their turn over, with that turn.
    pub fn due(&mut self) -> Vec<(String, Option<i64>)> {
        std::mem::take(&mut self.due)
    }

    /// A read of `bot`, from `turn`, older than an event since: read
    /// again, unless a read of it is due already.
    pub fn again(&mut self, bot: &str, turn: Option<i64>) {
        if !self.due.iter().any(|(due, _)| due == bot) {
            self.due.push((bot.to_owned(), turn));
        }
    }

    /// One of the daemon's events, `{bot, turn, event, data}`: whether it
    /// changed what waits on the person.
    pub fn event(&mut self, event: &Value) -> bool {
        let Some(bot) = event["bot"].as_str() else {
            return false;
        };
        let was = self.waits(bot);
        let data = &event["data"];
        let turn = event["turn"].as_i64().unwrap_or(-1);
        let kind = event["event"].as_str().unwrap_or("");
        self.script_asked(bot, turn, kind, data);
        match kind {
            "approval_requested" => {
                for call in data["calls"].as_array().into_iter().flatten() {
                    if person_call(call)
                        && let Some(id) = call["call_id"].as_str()
                    {
                        self.wait(bot, turn, id, call["step_of"].as_str());
                    }
                }
            }
            // A reviewer handed the call to the person, a step with the
            // call it is a step of.
            "approval_asked" => {
                if let Some(id) = data["call_id"].as_str() {
                    self.wait(bot, turn, id, data["step_of"].as_str());
                }
            }
            // A call allowed starts; a question is asked as it starts, and
            // an ask with none lists what was asked, as other calls run.
            "tool_started"
                if data["name"] != crate::asks::TOOL || crate::asks::lists_started(data) =>
            {
                if let Some(id) = data["call_id"].as_str() {
                    self.let_go(bot, turn, id);
                }
                // An agent closing a question of its own: which one, the
                // history says once the turn ends.
                if data["name"] == crate::asks::CLOSE && self.asks.contains_key(bot) {
                    self.unsure.insert(bot.to_owned());
                    self.stir(bot);
                }
            }
            // A new question leaves the oldest open one the oldest: it
            // stays until the read says which is open.
            "tool_started" => {
                let call = data["call_id"].as_str().map(str::to_owned);
                self.asks.entry(bot.to_owned()).or_default().call = call;
                self.version += 1;
                self.unsure.insert(bot.to_owned());
                self.stir(bot);
            }
            // A message lifted the call out of its turn: it waits on, and
            // so do the steps its client asks for, then or later.
            "call_lifted" => {
                if let Some(id) = data["call_id"].as_str() {
                    let lifted = self.lifted.entry(bot.to_owned()).or_default();
                    lifted.insert((turn, id.to_owned()));
                }
            }
            // Allowed, one its client answers waits on for that answer: no
            // longer for the person, but lifted still, as its steps are.
            "lifted_ended" if data["waits_for"] == "answer" => {
                if let Some(id) = data["call_id"].as_str() {
                    self.let_go(bot, turn, id);
                }
            }
            // Its verdict, or its agent, ended a lifted call, and its steps.
            "lifted_ended" => {
                if let Some(id) = data["call_id"].as_str() {
                    let steps = self.steps.get(bot);
                    let ended: Vec<String> = (self.turn_calls(bot, turn))
                        .filter(|call| {
                            *call == id
                                || steps
                                    .and_then(|steps| {
                                        visit(1);
                                        steps.get(&(turn, (*call).to_owned()))
                                    })
                                    .is_some_and(|of| of == id)
                        })
                        .map(str::to_owned)
                        .collect();
                    for call in ended {
                        self.let_go(bot, turn, &call);
                    }
                    if let Some(lifted) = self.lifted.get_mut(bot) {
                        lifted.remove(&(turn, id.to_owned()));
                        if lifted.is_empty() {
                            self.lifted.remove(bot);
                        }
                    }
                }
            }
            // Each answer lets go of its call alone, but a lifted call's
            // turn going on is no answer, nor is a parked turn resuming:
            // a message wakes it too. A question refused was never asked.
            "step_decided" | "tool_completed" => {
                if let Some(id) = data["call_id"].as_str() {
                    let lifted =
                        kind != "step_decided" && lifted(&self.lifted, &self.steps, bot, turn, id);
                    if !lifted {
                        self.let_go(bot, turn, id);
                    }
                    let refused = data["failed"] == true || data["denied"] == true;
                    let asking =
                        (self.asks.get(bot)).is_some_and(|a| a.call.as_deref() == Some(id));
                    if refused && asking {
                        // An older question still open stays so.
                        match self.asks.get_mut(bot) {
                            Some(open) if !open.asks.is_empty() => open.call = None,
                            _ => {
                                self.asks.remove(bot);
                                self.version += 1;
                                self.stir(bot);
                            }
                        }
                    }
                    // Taken, the question is in its history whole, with what
                    // Sonny took it as: read now, not when the turn ends,
                    // as a turn may go on meanwhile.
                    if asking && !refused && kind == "tool_completed" {
                        self.due.push((bot.to_owned(), event["turn"].as_i64()));
                    }
                }
            }
            // The person's answer to one of its questions waits in its
            // line: answered for every surface now. One to a question not
            // read yet is kept for when it is, and the agent read again.
            // Either way a read begun before it is older than it.
            "queued" => {
                let answer = (event["message"].as_i64())
                    .and_then(|message| crate::asks::InLine::of(message, &data["relates_to"]));
                if let Some(answer) = answer {
                    if !self.asks.contains_key(bot) {
                        self.due.push((bot.to_owned(), None));
                    }
                    self.stir(bot);
                    self.in_line.entry(bot.to_owned()).or_default().push(answer);
                    self.version += 1;
                }
            }
            // An answer taken back unread, or failed, answers nothing: its
            // question is open again, as its history still says.
            "message_ended" => {
                let message = event["message"].as_i64();
                if let Some(in_line) = self.in_line.get_mut(bot)
                    && let Some(at) = in_line
                        .iter()
                        .position(|answer| Some(answer.message) == message)
                {
                    in_line.remove(at);
                    if in_line.is_empty() {
                        self.in_line.remove(bot);
                    }
                    self.stir(bot);
                    self.version += 1;
                }
            }
            // An answer or a close related to one of its questions settles
            // it where it is: the relation names its call. One about a
            // question not held, or not read yet, is read again at once.
            // Either way a read begun before it may say the question is
            // open, and is older than it.
            "related" if crate::asks::state_of(data).is_some() => {
                if !self.related(bot, data) {
                    self.due.push((bot.to_owned(), event["turn"].as_i64()));
                }
                self.stir(bot);
            }
            // The person's answer taken in: the relation that comes with it
            // settles its question. Their own words may answer one or be
            // words of their own that leave it open: their history says
            // which, read at once.
            "accepted" | "steered" if from_person(data) => {
                let answer = (event["message"].as_i64())
                    .and_then(|message| crate::asks::InLine::of(message, &data["relates_to"]));
                if answer.is_none() && self.asks.contains_key(bot) {
                    self.due.push((bot.to_owned(), event["turn"].as_i64()));
                    self.stir(bot);
                }
            }
            // Only a turn's end lets go of its calls; a message that ended
            // in line ends as a message.
            "turn_finished" => {
                let (kept, steps) = (&self.lifted, &self.steps);
                let ended: Vec<String> = (self.turn_calls(bot, turn))
                    .filter(|call| !lifted(kept, steps, bot, turn, call))
                    .map(str::to_owned)
                    .collect();
                for call in ended {
                    self.let_go(bot, turn, &call);
                }
                if self.unsure.remove(bot) {
                    self.due.push((bot.to_owned(), event["turn"].as_i64()));
                }
            }
            "deleted" => self.forget(bot),
            _ => {}
        }
        if self.calls.get(bot).is_some_and(BTreeSet::is_empty) {
            self.calls.remove(bot);
        }
        was != self.waits(bot)
    }

    /// A relation, `data`, that answers or closes one of `bot`'s questions
    /// held: settled, and an answer to it in line let go. Whether it named
    /// one.
    fn related(&mut self, bot: &str, data: &Value) -> bool {
        let (Some(node), Some(call)) = (data["node"].as_i64(), data["call_id"].as_str()) else {
            return false;
        };
        let about = crate::asks::InLine {
            message: 0,
            node,
            call: call.to_owned(),
            words: String::new(),
        };
        let Some(open) = self.asks.get_mut(bot) else {
            return false;
        };
        let Some(at) = open.asks.iter().position(|ask| about.answers(ask)) else {
            return false;
        };
        let settled = open.asks.remove(at);
        if open.asks.is_empty() && open.call.is_none() {
            self.asks.remove(bot);
        }
        if let Some(in_line) = self.in_line.get_mut(bot) {
            in_line.retain(|answer| !answer.answers(&settled));
            if in_line.is_empty() {
                self.in_line.remove(bot);
            }
        }
        self.version += 1;
        true
    }

    /// A script's question, or its close, a step of its call: the agent's
    /// questions are read again once the call ends, its history then
    /// holding the steps.
    fn script_asked(&mut self, bot: &str, turn: i64, kind: &str, data: &Value) {
        // A turn's end lets go of its scripts that never ended answered,
        // all but those a message lifted, which end later.
        if kind == "turn_finished"
            && let Some(asked) = self.script_asks.get_mut(bot)
        {
            let (kept, steps) = (&self.lifted, &self.steps);
            asked.retain(|(at, call)| *at != turn || lifted(kept, steps, bot, turn, call));
            if asked.is_empty() {
                self.script_asks.remove(bot);
            }
            return;
        }
        let Some(id) = data["call_id"].as_str() else {
            return;
        };
        match kind {
            "step_decided"
                if ((data["name"] == crate::asks::TOOL && !crate::asks::lists_started(data))
                    || data["name"] == crate::asks::CLOSE)
                    && data["decision"] != "deny" =>
            {
                if let Some(of) = data["step_of"].as_str() {
                    let asked = self.script_asks.entry(bot.to_owned()).or_default();
                    asked.insert((turn, of.to_owned()));
                }
            }
            "tool_completed" | "lifted_ended" if data["stepped"] == true => {
                let Some(asked) = self.script_asks.get_mut(bot) else {
                    return;
                };
                let ended = asked.remove(&(turn, id.to_owned()));
                if asked.is_empty() {
                    self.script_asks.remove(bot);
                }
                if ended {
                    self.due.push((bot.to_owned(), Some(turn)));
                    self.stir(bot);
                }
            }
            _ => {}
        }
    }

    /// `bot`'s call `id` of `turn` waits on the person, a step of `of`
    /// where it is one.
    fn wait(&mut self, bot: &str, turn: i64, id: &str, of: Option<&str>) {
        let calls = self.calls.entry(bot.to_owned()).or_default();
        calls.insert((turn, id.to_owned()));
        if let Some(of) = of {
            visit(1);
            let steps = self.steps.entry(bot.to_owned()).or_default();
            steps.insert((turn, id.to_owned()), of.to_owned());
        }
    }

    /// `bot`'s call `id` of `turn` waits on the person no more, nor as a
    /// step.
    fn let_go(&mut self, bot: &str, turn: i64, id: &str) {
        let key = (turn, id.to_owned());
        if let Some(calls) = self.calls.get_mut(bot) {
            calls.remove(&key);
        }
        if let Some(steps) = self.steps.get_mut(bot) {
            visit(1);
            steps.remove(&key);
            if steps.is_empty() {
                self.steps.remove(bot);
            }
        }
    }

    /// The calls of `bot`'s `turn` that wait on the person.
    /// Whether `bot`'s turn `turn` ending lets go a step held for the
    /// person whose call no event said was lifted: one lifted before these
    /// events were followed waits on past the turn, as the daemon says.
    pub fn ends_steps_of_unseen(&self, bot: &str, turn: i64) -> bool {
        let Some(steps) = self.steps.get(bot) else {
            return false;
        };
        (self.turn_calls(bot, turn)).any(|call| {
            steps.contains_key(&(turn, call.to_owned()))
                && !lifted(&self.lifted, &self.steps, bot, turn, call)
        })
    }

    fn turn_calls(&self, bot: &str, turn: i64) -> impl Iterator<Item = &str> {
        (self.calls.get(bot).into_iter())
            .flat_map(move |calls| calls.range((turn, String::new())..))
            .take_while(move |(of, _)| *of == turn)
            .map(|(_, call)| call.as_str())
    }

    fn stir(&mut self, bot: &str) {
        *self.stirred.entry(bot.to_owned()).or_default() += 1;
    }
}

// Counts the steps an event looks at, in tests: an event for one agent
// looks at none of another's.
#[cfg(test)]
thread_local!(static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// `entries` of the steps looked at.
fn visit(entries: usize) {
    #[cfg(test)]
    VISITED.with(|visited| visited.set(visited.get() + entries));
    #[cfg(not(test))]
    let _ = entries;
}

/// Whether `bot`'s call `id` of `turn` waits past its turn: a message
/// lifted it, or the call it is a step of.
fn lifted(
    lifted: &HashMap<String, HashSet<(i64, String)>>,
    steps: &HashMap<String, HashMap<(i64, String), String>>,
    bot: &str,
    turn: i64,
    id: &str,
) -> bool {
    let Some(lifted) = lifted.get(bot) else {
        return false;
    };
    let key = (turn, id.to_owned());
    lifted.contains(&key)
        || (steps.get(bot))
            .and_then(|steps| {
                visit(1);
                steps.get(&key)
            })
            .is_some_and(|of| lifted.contains(&(turn, of.clone())))
}

/// Whether a turn's prompt, as `accepted` or `steered` tells it, is the
/// person's: no agent sent it, nor a client from outside, nor another
/// person.
pub fn from_person(data: &Value) -> bool {
    data["from"]["bot"].is_null()
        && data["origin"].as_str().is_none_or(str::is_empty)
        && data["person"].is_null()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn event(bot: &str, turn: i64, kind: &str, data: Value) -> Value {
        json!({"bot": bot, "turn": turn, "event": kind, "data": data})
    }

    fn whole(question: &str) -> crate::asks::Ask {
        let arguments = json!({"question": question, "options": [{"label": "a"}]});
        crate::asks::call(&crate::asks::id(1, "c"), &arguments).unwrap()
    }

    fn ask(call: &str, question: &str) -> Value {
        let arguments = json!({"question": question, "why": "w", "options": [{"label": "a"}]});
        json!({"name": "ask", "call_id": call, "arguments": arguments.to_string()})
    }

    #[tokio::test]
    async fn a_question_asked_further_back_than_a_scan_reads_stays_open_until_closed() {
        // The history, oldest first: each node's turn and item.
        let history: Arc<Mutex<Vec<(i64, Value)>>> = Arc::default();
        let kept = history.clone();
        let client = crate::tests::daemon_answering(move |asked| {
            let history = kept.lock().unwrap();
            match asked["op"].as_str() {
                Some("history_nodes") => {
                    // Newest first from `from`, down to `min_node`, a page
                    // at a time.
                    let least = asked["min_node"].as_i64().unwrap_or(1);
                    let most = asked["from"].as_i64().unwrap_or(history.len() as i64);
                    let limit = asked["limit"].as_u64().unwrap() as usize;
                    let since: Vec<Value> = (least..=most)
                        .rev()
                        .map(|node| json!({"node": node, "turn": history[node as usize - 1].0}))
                        .collect();
                    let next = (since.get(limit)).map_or(Value::Null, |n| n["node"].clone());
                    json!({"nodes": since[..since.len().min(limit)], "next_from": next})
                }
                Some("history_items") => {
                    let nodes: Vec<(i64, i64, Value)> = (history.iter().enumerate())
                        .map(|(at, (turn, item))| (at as i64 + 1, *turn, item.clone()))
                        .collect();
                    crate::tests::history_read(&nodes, asked).unwrap()
                }
                _ => json!({"error": {"code": "unexpected", "message": asked.to_string()}}),
            }
        })
        .await;
        let call = |call: &str, name: &str, arguments: Value| {
            json!({"type": "function_call", "name": name, "call_id": call,
                "arguments": arguments.to_string()})
        };
        let output =
            |call: &str| json!({"type": "function_call_output", "call_id": call, "output": "ok"});
        let said = |text: &str| {
            json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]})
        };
        let add = |turn: i64, item: Value| history.lock().unwrap().push((turn, item));
        let asking = json!({"question": "Ship it?", "options": [{"label": "Yes"}]});
        add(1, call("a1", crate::asks::TOOL, asking));
        add(1, output("a1"));
        let was = scan(&client, "p.lead", None).await.unwrap();
        assert_eq!(was.asks.len(), 1);
        // It stands unless the asks were related after it began.
        assert!(was.stands(None) && was.stands(Some(0)) && !was.stands(Some(u64::MAX)));
        // More than one scan reads is written since: read whole again, the
        // question asked before it is still open.
        for turn in 2..(SCANNED as i64 + 52) {
            add(turn, said("working"));
        }
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        let open: Vec<&str> = was.asks.iter().map(|ask| ask.id.as_str()).collect();
        assert_eq!(open, [crate::asks::id(1, "a1")]);
        // Read again from the questions held alone, as the fleet does on an
        // event: kept too, where a fresh read does not reach it.
        assert!(scan(&client, "p.lead", None).await.unwrap().asks.is_empty());
        let again = rescan(&client, "p.lead", None, was.asks.clone())
            .await
            .unwrap();
        assert_eq!(again.asks, was.asks);
        // The agent closes it; until the close's result is written, it
        // stands, and the next read reads the close again.
        let closing =
            json!({"id": crate::asks::id(1, "a1"), "outcome": "withdrawn", "note": "moot"});
        add(500, call("c1", crate::asks::CLOSE, closing));
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        assert_eq!(was.asks.len(), 1);
        add(500, output("c1"));
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        assert!(was.asks.is_empty(), "{:?}", was.asks);
        assert_eq!(was.through, Some(history.lock().unwrap().len() as i64));
        // Two asks at nodes of their own, the newer before its result:
        // oldest first, as a whole read finds them, and once its result
        // is written, the deadline Sonny set is read with it.
        let asking = |question: &str| json!({"question": question, "options": [{"label": "Yes"}]});
        add(501, call("a2", crate::asks::TOOL, asking("First?")));
        add(501, output("a2"));
        add(501, call("a3", crate::asks::TOOL, asking("Second?")));
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        let whole = scan(&client, "p.lead", None).await.unwrap();
        let questions = |seen: &Seen| -> Vec<String> {
            seen.asks.iter().map(|ask| ask.question.clone()).collect()
        };
        assert_eq!(questions(&was), ["First?", "Second?"]);
        assert_eq!(questions(&was), questions(&whole));
        add(
            501,
            json!({"type": "function_call_output", "call_id": "a3",
            "output": json!({"deadline_s": 1234}).to_string()}),
        );
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        assert_eq!(questions(&was), ["First?", "Second?"]);
        assert_eq!(was.asks[1].deadline, Some(1234));
        // Answered, then more written than one read reads: the answer the
        // read leaves out still settles it.
        add(
            502,
            json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "You asked (ask:501/a2): First?\n\nYes"}]}),
        );
        for turn in 503..(503 + SCANNED as i64 + 10) {
            add(turn, said("working"));
        }
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        assert_eq!(questions(&was), ["Second?"]);
        // A close whose call is further back than one read reads, its
        // result among the newest: closed all the same.
        let turn = 503 + SCANNED as i64 + 10;
        let closing =
            json!({"id": crate::asks::id(501, "a3"), "outcome": "withdrawn", "note": "moot"});
        add(turn, call("c9", crate::asks::CLOSE, closing));
        for _ in 0..(SCANNED + 10) {
            add(turn, said("working"));
        }
        add(turn, output("c9"));
        let was = scan_since(&client, "p.lead", None, &was).await.unwrap();
        assert!(was.asks.is_empty(), "{:?}", was.asks);
    }

    #[tokio::test]
    async fn the_note_a_stopped_turn_leaves_the_model_is_not_drawn() {
        let said =
            |text: &str| json!({"role": "user", "content": [{"type": "input_text", "text": text}]});
        let read = json!({"items": [
            {"node": 3, "item": said("fix it")},
            {"node": 4, "stop_note": true, "item": said("<turn_aborted>...</turn_aborted>")},
            {"node": 5, "item": said("go on")}]});
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("history_items") => read.clone(),
            _ => json!({"error": {"code": "unexpected", "message": asked.to_string()}}),
        })
        .await;
        let (items, short) = items(&client, "p.lead", &[3, 4, 5]).await;
        assert!(!short);
        let drawn: Vec<(i64, String)> = (items.iter())
            .map(|(node, item)| (*node, crate::text(item)))
            .collect();
        assert_eq!(drawn, [(3, "fix it".into()), (5, "go on".into())]);
    }

    #[test]
    fn a_call_waits_on_the_person_only_when_gated_for_them_or_handed_over() {
        assert!(person_call(&json!({"gates": ["manual"], "asked": null})));
        assert!(person_call(
            &json!({"gates": ["auto"], "asked": {"tag": "auto"}})
        ));
        assert!(!person_call(&json!({"gates": ["auto"], "asked": null})));
        let mut needs = Needs::default();
        let gated = |call: &str, gate: &str| json!({"call_id": call, "gates": [gate]});
        needs.event(&event(
            "p.fix",
            3,
            "approval_requested",
            json!({"calls": [gated("c1", "auto"), gated("c2", "manual")]}),
        ));
        assert!(needs.waits("p.fix"));
        needs.event(&event("p.fix", 3, "step_decided", json!({"call_id": "c2"})));
        assert!(
            !needs.waits("p.fix"),
            "the reviewer's own call waits on no one"
        );
        needs.event(&event(
            "p.fix",
            3,
            "approval_asked",
            json!({"call_id": "c1", "tag": "auto"}),
        ));
        assert!(needs.waits("p.fix"));
        needs.event(&event(
            "p.fix",
            3,
            "tool_started",
            json!({"name": "shell", "call_id": "c1"}),
        ));
        assert!(!needs.waits("p.fix"), "a call allowed starts");
    }

    #[test]
    fn a_parked_turn_resuming_after_a_restart_still_waits_on_its_call() {
        let mut needs = Needs::default();
        needs.held(vec![Held::new("p.fix", 4, "c1")], |_| true);
        assert!(needs.waits("p.fix"));
        // The turn picks up again with no call's verdict.
        needs.event(&event("p.fix", 4, "turn_resumed", json!({})));
        assert!(needs.waits("p.fix"));
        // A message ends in line; the running turn goes on waiting.
        needs.event(&event(
            "p.fix",
            5,
            "message_ended",
            json!({"status": "withdrawn"}),
        ));
        assert!(needs.waits("p.fix"));
        needs.event(&event(
            "p.fix",
            4,
            "turn_finished",
            json!({"status": "failed"}),
        ));
        assert!(!needs.waits("p.fix"));
    }

    #[test]
    fn a_listing_replaces_only_what_it_covers() {
        let mut needs = Needs::default();
        needs.held(
            vec![Held::new("a.x", 1, "c"), Held::new("b.y", 1, "c")],
            |_| true,
        );
        needs.held(Vec::new(), |bot| bot == "a.x");
        assert!(!needs.waits("a.x"));
        assert!(needs.waits("b.y"));
    }

    #[test]
    fn a_lifted_call_waits_past_its_turn_until_its_verdict() {
        let mut needs = Needs::default();
        let manual = json!({"calls": [{"call_id": "c1", "gates": ["manual"]}]});
        needs.event(&event("p.fix", 3, "approval_requested", manual.clone()));
        // A message lifts it: its turn goes on and ends, and it still waits.
        for (kind, data) in [
            ("turn_resumed", json!({"call_id": "c1"})),
            ("call_lifted", json!({"call_id": "c1", "handle": "proc:1"})),
            ("tool_completed", json!({"call_id": "c1"})),
            ("turn_finished", json!({"status": "completed"})),
        ] {
            needs.event(&event("p.fix", 3, kind, data));
        }
        assert_eq!(needs.calls().collect::<Vec<_>>(), [("p.fix", 3, "c1")]);
        // Its verdict ends it.
        needs.event(&event(
            "p.fix",
            3,
            "lifted_ended",
            json!({"call_id": "c1", "outcome": "denied"}),
        ));
        assert!(!needs.waits("p.fix"));
        // Allowed, it starts as its command.
        needs.event(&event("p.fix", 4, "approval_requested", manual));
        needs.event(&event("p.fix", 4, "call_lifted", json!({"call_id": "c1"})));
        needs.event(&event(
            "p.fix",
            4,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert!(needs.waits("p.fix"));
        needs.event(&event(
            "p.fix",
            4,
            "lifted_ended",
            json!({"call_id": "c1", "handle": "proc:2", "outcome": "allowed"}),
        ));
        assert!(!needs.waits("p.fix"));
        assert!(needs.lifted.is_empty());
    }

    #[test]
    fn a_step_of_a_call_lifted_unseen_is_read_again_at_its_turns_end() {
        let mut needs = Needs::default();
        let step = json!({"calls": [{"call_id": "c1/1", "step_of": "c1", "gates": ["manual"]}]});
        needs.event(&event("p.fix", 3, "approval_requested", step));
        // The lift came before these events: its turn's end would let the
        // step go, so what the daemon holds is read again.
        assert!(needs.ends_steps_of_unseen("p.fix", 3));
        assert!(!needs.ends_steps_of_unseen("p.fix", 4));
        needs.event(&event("p.fix", 3, "call_lifted", json!({"call_id": "c1"})));
        assert!(!needs.ends_steps_of_unseen("p.fix", 3));
        // A call of its own, not a step, ends with its turn.
        let manual = json!({"calls": [{"call_id": "c2", "gates": ["manual"]}]});
        needs.event(&event("p.ask", 5, "approval_requested", manual));
        assert!(!needs.ends_steps_of_unseen("p.ask", 5));
        // Listed lifted, the step waits on past the turn.
        let mut lifted = Held::new("p.new", 6, "c3/1");
        (lifted.step_of, lifted.lifted) = (Some("c3".into()), true);
        let step = json!({"calls": [{"call_id": "c3/1", "step_of": "c3", "gates": ["manual"]}]});
        needs.event(&event("p.new", 6, "approval_requested", step));
        needs.held(vec![lifted], |bot| bot == "p.new");
        let end = event("p.new", 6, "turn_finished", json!({"status": "completed"}));
        needs.event(&end);
        assert!(needs.waits("p.new"));
    }

    #[test]
    fn a_lifted_answers_steps_wait_past_its_turn_and_end_with_it() {
        let mut needs = Needs::default();
        let step = |n: u32| json!({"calls": [{"call_id": format!("c1/{n}"), "step_of": "c1", "gates": ["manual"]}]});
        // One step waits as the message lifts its call; another comes after.
        needs.event(&event("p.fix", 3, "approval_requested", step(1)));
        needs.event(&event("p.fix", 3, "call_lifted", json!({"call_id": "c1"})));
        needs.event(&event(
            "p.fix",
            3,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        needs.event(&event("p.fix", 3, "approval_requested", step(2)));
        assert_eq!(
            needs.calls().collect::<Vec<_>>(),
            [("p.fix", 3, "c1/1"), ("p.fix", 3, "c1/2")]
        );
        // A later turn's call of the same id is its own.
        let manual = json!({"calls": [{"call_id": "c1/1", "gates": ["manual"]}]});
        needs.event(&event("p.fix", 4, "approval_requested", manual));
        needs.event(&event(
            "p.fix",
            4,
            "tool_started",
            json!({"call_id": "c1/1"}),
        ));
        needs.event(&event(
            "p.fix",
            4,
            "tool_completed",
            json!({"call_id": "c1/1"}),
        ));
        assert_eq!(
            needs.calls().collect::<Vec<_>>(),
            [("p.fix", 3, "c1/1"), ("p.fix", 3, "c1/2")]
        );
        // Its call's end is theirs.
        needs.event(&event(
            "p.fix",
            3,
            "lifted_ended",
            json!({"call_id": "c1", "outcome": "answered"}),
        ));
        assert!(!needs.waits("p.fix"));
        assert!(needs.steps.is_empty() && needs.lifted.is_empty());
        // Listed, a lifted call's step waits past its turn too.
        let listed = Held {
            step_of: Some("c2".into()),
            lifted: true,
            ..Held::new("p.fix", 5, "c2/1")
        };
        needs.held(vec![listed], |_| true);
        needs.event(&event(
            "p.fix",
            5,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert_eq!(needs.calls().collect::<Vec<_>>(), [("p.fix", 5, "c2/1")]);
    }

    #[test]
    fn an_allowed_lifted_answers_steps_wait_until_its_answer() {
        let mut needs = Needs::default();
        let manual = json!({"calls": [{"call_id": "c1", "gates": ["manual"]}]});
        needs.event(&event("p.fix", 3, "approval_requested", manual));
        needs.event(&event("p.fix", 3, "call_lifted", json!({"call_id": "c1"})));
        // Allowed, it waits for its client's answer, not the person.
        needs.event(&event(
            "p.fix",
            3,
            "lifted_ended",
            json!({"call_id": "c1", "outcome": "allowed", "waits_for": "answer"}),
        ));
        assert!(!needs.waits("p.fix"));
        // A step its client asks for then outlives the turn.
        let step = json!({"calls": [{"call_id": "c1/1", "step_of": "c1", "gates": ["manual"]}]});
        needs.event(&event("p.fix", 3, "approval_requested", step));
        needs.event(&event(
            "p.fix",
            3,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert_eq!(needs.calls().collect::<Vec<_>>(), [("p.fix", 3, "c1/1")]);
        // Its answer ends both.
        needs.event(&event(
            "p.fix",
            3,
            "lifted_ended",
            json!({"call_id": "c1", "outcome": "answered"}),
        ));
        assert!(!needs.waits("p.fix"));
        assert!(needs.steps.is_empty() && needs.lifted.is_empty());
    }

    #[test]
    fn a_step_a_reviewer_hands_over_waits_with_its_lifted_call() {
        let mut needs = Needs::default();
        needs.event(&event("p.fix", 3, "call_lifted", json!({"call_id": "c1"})));
        // Announced for the reviewer only, then handed to the person.
        let auto = json!({"calls": [{"call_id": "c1/1", "step_of": "c1", "gates": ["auto"]}]});
        needs.event(&event("p.fix", 3, "approval_requested", auto));
        assert!(!needs.waits("p.fix"));
        needs.event(&event(
            "p.fix",
            3,
            "approval_asked",
            json!({"call_id": "c1/1", "step_of": "c1", "tag": "auto"}),
        ));
        needs.event(&event(
            "p.fix",
            3,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert_eq!(needs.calls().collect::<Vec<_>>(), [("p.fix", 3, "c1/1")]);
    }

    #[test]
    fn a_script_s_question_is_read_again_once_its_call_ends() {
        let asked = || {
            json!({"call_id": "c9/1", "step_of": "c9", "name": crate::asks::TOOL,
            "decision": "allow"})
        };
        let mut needs = Needs::default();
        needs.event(&event("p.fix", 3, "step_decided", asked()));
        needs.event(&event(
            "p.fix",
            3,
            "step_decided",
            json!({"call_id": "c9/2", "step_of": "c9", "name": "shell", "decision": "allow"}),
        ));
        assert!(needs.due().is_empty());
        needs.event(&event(
            "p.fix",
            3,
            "tool_completed",
            json!({"call_id": "c9", "stepped": true}),
        ));
        assert_eq!(needs.due(), [("p.fix".to_owned(), Some(3))]);
        // A script that asked nothing is not read for it.
        needs.event(&event(
            "p.fix",
            3,
            "tool_completed",
            json!({"call_id": "c8", "stepped": true}),
        ));
        assert!(needs.due().is_empty());
        // One a message lifted: its yield answers it with no steps named,
        // its turn ends, and its end reads them.
        needs.event(&event("p.fix", 4, "call_lifted", json!({"call_id": "c7"})));
        needs.event(&event("p.fix", 4, "step_decided",
            json!({"call_id": "c7/1", "step_of": "c7", "name": crate::asks::CLOSE, "decision": "allow"})));
        needs.event(&event(
            "p.fix",
            4,
            "tool_completed",
            json!({"call_id": "c7"}),
        ));
        needs.event(&event(
            "p.fix",
            4,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert!(needs.due().is_empty());
        needs.event(&event(
            "p.fix",
            4,
            "lifted_ended",
            json!({"call_id": "c7", "outcome": "answered", "stepped": true}),
        ));
        assert_eq!(needs.due(), [("p.fix".to_owned(), Some(4))]);
        assert!(needs.script_asks.is_empty());
    }

    #[test]
    fn an_event_for_one_agent_looks_at_none_of_another_agents_steps() {
        let step = || json!({"call_id": "c1/1", "step_of": "c1"});
        // Every one of `agents` with a step waiting on the person: the
        // steps looked at to hand them over, then for one more agent's
        // step handed over, decided and its turn ended.
        let looked = |agents: usize| {
            let mut needs = Needs::default();
            VISITED.with(|visited| visited.set(0));
            for n in 0..agents {
                needs.event(&event(&format!("b{n}"), 1, "approval_asked", step()));
            }
            let all = VISITED.with(|visited| visited.replace(0));
            needs.event(&event("a", 1, "approval_asked", step()));
            needs.event(&event("a", 1, "step_decided", json!({"call_id": "c1/1"})));
            needs.event(&event("a", 1, "turn_finished", json!({})));
            assert!(!needs.waits("a") && needs.waits("b0"));
            (all, VISITED.with(|visited| visited.get()))
        };
        let (all, one) = looked(10_000);
        assert_eq!(all, 10_000, "one look a step handed over");
        assert_eq!(one, looked(1).1);
        assert!(one <= 3, "{one}");
    }

    #[test]
    fn a_question_waits_through_its_turns_end_and_is_read_again_then() {
        let mut needs = Needs::default();
        needs.event(&event("p.fix", 2, "tool_started", ask("q1", "Ship it?")));
        assert!(needs.waits("p.fix"));
        assert_eq!(needs.asks["p.fix"].call.as_deref(), Some("q1"));
        // Not whole yet: its history says it, with what Sonny took it as,
        // once the call is taken.
        assert!(needs.asks().next().is_none());
        needs.event(&event(
            "p.fix",
            2,
            "tool_completed",
            json!({"call_id": "q1"}),
        ));
        // Taken, it is read at once, its turn going on or not.
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), Some(2))]);
        needs.event(&event(
            "p.fix",
            2,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert!(
            needs.waits("p.fix"),
            "a task that ended on a question needs you"
        );
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), Some(2))]);
        needs.asked("p.fix", vec![whole("Ship it?")]);
        assert!(needs.waits("p.fix"));
        let read: Vec<_> = needs
            .asks()
            .map(|(bot, a)| (bot, a.question.as_str()))
            .collect();
        assert_eq!(read, [("p.fix", "Ship it?")]);
    }

    #[test]
    fn a_refused_question_was_never_asked() {
        let mut needs = Needs::default();
        needs.event(&event("p.fix", 2, "tool_started", ask("q1", "Ship it?")));
        needs.event(&event(
            "p.fix",
            2,
            "tool_completed",
            json!({"call_id": "q1", "denied": true}),
        ));
        assert!(!needs.waits("p.fix"));
    }

    #[test]
    fn a_new_question_leaves_the_older_one_open_in_view() {
        let mut needs = Needs::default();
        needs.asked("p.fix", vec![whole("Ship it?")]);
        // Every window above draws what this says: the older question
        // never leaves it while the new one is read.
        needs.event(&event("p.fix", 3, "tool_started", ask("q2", "Tag it?")));
        let open: Vec<_> = needs.asks().map(|(_, a)| a.question.as_str()).collect();
        assert_eq!(open, ["Ship it?"]);
        assert_eq!(needs.asks["p.fix"].call.as_deref(), Some("q2"));
        // Refused, the new one was never asked: the older one stays.
        needs.event(&event(
            "p.fix",
            3,
            "tool_completed",
            json!({"call_id": "q2", "denied": true}),
        ));
        let open: Vec<_> = needs.asks().map(|(_, a)| a.question.as_str()).collect();
        assert_eq!(open, ["Ship it?"]);
        assert!(needs.asks["p.fix"].call.is_none());
    }

    #[test]
    fn a_read_keeps_every_question_open() {
        let mut needs = Needs::default();
        let seen = |asks: &[&str]| Read {
            seen: Seen {
                asks: asks.iter().map(|question| whole(question)).collect(),
                ..Default::default()
            },
            in_line: None,
        };
        let open = |needs: &Needs| -> Vec<String> {
            needs.asks().map(|(_, a)| a.question.clone()).collect()
        };
        assert!(needs.read("p.fix", &seen(&["Ship it?", "Tag it?"]), false, false));
        assert_eq!(open(&needs), ["Ship it?", "Tag it?"]);
        // A new question keeps them all in view while it is read; the read
        // says anew.
        needs.event(&event("p.fix", 3, "tool_started", ask("q4", "Pin it?")));
        assert_eq!(open(&needs), ["Ship it?", "Tag it?"]);
        needs.read("p.fix", &seen(&["Tag it?", "Pin it?"]), false, false);
        assert_eq!(open(&needs), ["Tag it?", "Pin it?"]);
        // Closed, none is open.
        assert!(!needs.read("p.fix", &seen(&["Tag it?"]), true, false));
        assert!(!needs.waits("p.fix"));
    }

    #[test]
    fn an_answer_related_settles_its_question_where_it_is_and_one_unheld_is_read() {
        let mut needs = Needs::default();
        needs.asked(
            "p.fix",
            vec![whole("Ship it?"), whole_at("Tag it?", 7, "c2")],
        );
        let related =
            |bot: &str, data: Value| json!({"bot": bot, "event": "related", "data": data});
        needs.event(&related(
            "p.fix",
            json!({"kind": "reaction", "node": 4, "body": {"key": "+1"}}),
        ));
        assert!(needs.due().is_empty(), "a reaction says nothing of it");
        // An answer names its call: settled where it is, nothing read, but
        // a read begun before it is older than it.
        let stirred = needs.stirred("p.fix");
        needs.event(&related(
            "p.fix",
            json!({"kind": "answer", "node": 7, "call_id": "c2", "body": {"words": "Yes"}}),
        ));
        assert!(needs.due().is_empty(), "nothing read");
        assert_ne!(needs.stirred("p.fix"), stirred);
        assert_eq!(questions(&needs), ["Ship it?"]);
        // That read, found older, is read again, once.
        needs.again("p.fix", Some(6));
        needs.again("p.fix", None);
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), Some(6))]);
        // One about a question not held, or not read yet, is read at
        // once, and a read begun before it is older than it.
        needs.event(&related(
            "p.other",
            json!({"kind": "answer", "node": 3, "call_id": "a1", "body": {"words": "Yes"}}),
        ));
        assert_eq!(needs.due(), vec![("p.other".to_owned(), None)]);
        assert_eq!(needs.stirred("p.other"), 1);
    }

    fn whole_at(question: &str, node: i64, call: &str) -> crate::asks::Ask {
        let arguments = json!({"question": question, "options": [{"label": "a"}]});
        let mut ask = crate::asks::call(&crate::asks::id(6, call), &arguments).unwrap();
        ask.node = Some(node);
        ask
    }

    fn questions(needs: &Needs) -> Vec<String> {
        needs.asks().map(|(_, ask)| ask.question.clone()).collect()
    }

    fn answer_queued(bot: &str, message: i64, node: i64, call: &str) -> Value {
        json!({"bot": bot, "message": message, "event": "queued",
            "data": {"status": "queued", "relates_to": {"kind": "answer",
                "target": {"node": node, "call_id": call}, "body": {"words": "Now"}}}})
    }

    #[test]
    fn an_answer_in_line_answers_its_question_until_taken_back() {
        let mut needs = Needs::default();
        needs.asked("p.fix", vec![whole_at("Ship it?", 7, "c2")]);
        assert!(needs.waits("p.fix"));
        // Picked from another window while the agent is busy: answered
        // for every surface now, nothing read, and a read begun before it
        // older than it.
        let stirred = needs.stirred("p.fix");
        assert!(needs.event(&answer_queued("p.fix", 40, 7, "c2")));
        assert_ne!(needs.stirred("p.fix"), stirred);
        assert!(!needs.waits("p.fix") && needs.answering("p.fix"));
        assert!(questions(&needs).is_empty());
        assert_eq!(needs.waiting().count(), 0);
        assert!(needs.due().is_empty());
        // A message of anyone else's in line says nothing of it.
        let plain =
            json!({"bot": "p.fix", "message": 41, "event": "queued", "data": {"status": "queued"}});
        assert!(!needs.event(&plain));
        // Taken back unread: open again, as its history still says.
        let ended = |message: i64| {
            json!({"bot": "p.fix", "message": message,
            "event": "message_ended", "data": {"status": "withdrawn"}})
        };
        // A read begun before it is older than it.
        let stirred = needs.stirred("p.fix");
        assert!(needs.event(&ended(40)));
        assert_ne!(needs.stirred("p.fix"), stirred);
        assert!(needs.waits("p.fix") && !needs.answering("p.fix"));
        assert_eq!(questions(&needs), ["Ship it?"]);
        assert!(needs.due().is_empty());
        // Sent again and taken in: the relation that comes with it
        // settles it, and the person's answer reads nothing.
        needs.event(&answer_queued("p.fix", 42, 7, "c2"));
        let taken = json!({"bot": "p.fix", "turn": 42, "message": 42, "event": "accepted",
            "data": {"relates_to": {"kind": "answer", "target": {"node": 7, "call_id": "c2"}}}});
        needs.event(&taken);
        needs.event(&json!({"bot": "p.fix", "turn": 42, "message": 42, "event": "related",
            "data": {"kind": "answer", "node": 7, "call_id": "c2", "at": 9, "body": {"words": "Now"}}}));
        assert!(needs.due().is_empty(), "nothing read");
        assert!(!needs.waits("p.fix") && !needs.answering("p.fix"));
        assert!(needs.open_of("p.fix").is_empty());
    }

    #[test]
    fn an_answer_heard_before_its_question_is_read_holds_once_it_is() {
        let mut needs = Needs::default();
        // A window's first read of the agent is in flight as the answer
        // comes: the read is older than it, and the agent read again.
        let stirred = needs.stirred("p.fix");
        needs.event(&answer_queued("p.fix", 40, 7, "c2"));
        assert_ne!(needs.stirred("p.fix"), stirred);
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), None)]);
        // That read, its line not read, says the question is open by its
        // history: answered.
        let seen = Read {
            seen: Seen {
                asks: vec![whole_at("Ship it?", 7, "c2")],
                ..Seen::default()
            },
            in_line: None,
        };
        assert!(!needs.read("p.fix", &seen, false, false));
        assert!(questions(&needs).is_empty() && needs.answering("p.fix"));
        // A read with the line read too says the same, for any surface.
        let in_line = crate::asks::InLine::of(
            40,
            &answer_queued("p.fix", 40, 7, "c2")["data"]["relates_to"],
        );
        let seen = Read {
            in_line: Some(in_line.into_iter().collect()),
            ..seen
        };
        assert!(seen.clone().open(false, false).is_empty());
        let mut fresh = Needs::default();
        fresh.seen("p.fix", seen.clone(), false, false);
        assert!(!fresh.waits("p.fix") && fresh.answering("p.fix"));
        // Taken back while no event was heard, a read of the line without
        // it opens the question again.
        let gone = Read {
            in_line: Some(Vec::new()),
            ..seen
        };
        needs.seen("p.fix", gone, false, false);
        assert!(needs.waits("p.fix") && !needs.answering("p.fix"));
        assert_eq!(questions(&needs), ["Ship it?"]);
        // A read with nothing open lets an answer to nothing go.
        fresh.asked("p.fix", Vec::new());
        assert!(!fresh.answering("p.fix"));
    }

    #[test]
    fn the_persons_words_answer_and_agents_words_do_not() {
        let mut needs = Needs::default();
        needs.asked("p.fix", vec![whole("Ship it?")]);
        needs.event(&event(
            "p.fix",
            3,
            "accepted",
            json!({"from": {"bot": "p.lead"}}),
        ));
        needs.event(&event("p.fix", 3, "accepted", json!({"origin": "trigger"})));
        needs.event(&event("p.fix", 3, "accepted", json!({"person": "dana"})));
        assert!(needs.waits("p.fix"), "only the person answers it");
        assert!(needs.due().is_empty());
        // The person's words: whether they answer it, its history, read
        // at once, says. Until then it waits on them still.
        assert!(!needs.event(&event("p.fix", 4, "accepted", json!({}))));
        assert!(needs.waits("p.fix"));
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), Some(4))]);
        needs.event(&event(
            "p.fix",
            4,
            "turn_finished",
            json!({"status": "completed"}),
        ));
        assert!(needs.due().is_empty(), "read already");
        // Words of their own answer nothing: the read keeps it open.
        needs.asked("p.fix", vec![whole("Ship it?")]);
        assert!(needs.waits("p.fix"));
        // Their answer: the read lets it go.
        needs.event(&event("p.fix", 5, "steered", json!({})));
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), Some(5))]);
        needs.asked("p.fix", Vec::new());
        assert!(!needs.waits("p.fix"));
    }

    #[test]
    fn what_another_read_replaces_only_the_agents_it_read() {
        let mut kept = Needs::default();
        kept.asked("p.a", vec![whole("A?")]);
        kept.asked("p.b", vec![whole("B?")]);
        let mut read = Needs::default();
        read.held(vec![Held::new("p.c", 1, "c")], |_| true);
        let bots = ["p.a".to_owned(), "p.c".to_owned()];
        kept.adopt(&read, &bots, &bots);
        assert!(!kept.waits("p.a"));
        assert!(kept.waits("p.b"));
        assert!(kept.waits("p.c"));
        kept.forget("p.b");
        assert!(!kept.waits("p.b"));
    }
}
