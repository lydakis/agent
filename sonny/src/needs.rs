//! What waits on the person, said one way for every surface that counts
//! it: the footer, a task's tab, `/status`, the started list and the sky.
//! An agent needs the person while a call of its waits on their approval
//! (gated `manual`, or handed to them by a reviewer, [`person_call`]) or
//! a question it put to them with the ask tool is open: put, as the
//! relation its call's result wrote says, and neither answered nor closed,
//! as no relation on that call says, however far back it was asked. A
//! secret request open is the same: flagged open by its call's relation,
//! until the person's answer lowers the flag.
//!
//! The daemon keeps both. A surface reads them whole when it starts or
//! comes back ([`listing`], [`scan`], every agent at once with
//! [`scan_all`]) into a [`Needs`], which its events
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
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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

/// What an agent's history holds open for the person: the questions it
/// put that nothing answered or closed, whole, oldest first, and its
/// secret requests not answered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    pub asks: Vec<crate::asks::Ask>,
    /// The secret requests open, by node and call.
    pub secrets: Vec<(i64, String)>,
}

/// A read of an agent's questions ([`scan`]) with the person's answers to
/// them waiting in its line as it was read. Only the [`Seen`] is kept, as
/// the line moves on without a turn.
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
    /// Whether nothing is open: no question and no secret request.
    pub fn is_empty(&self) -> bool {
        self.asks.is_empty() && self.secrets.is_empty()
    }

    /// The questions still open, oldest first, as every surface reads
    /// them: none for an agent done, `closed` as the daemon lists it while
    /// nothing `running`. A lead closed is done as a task is. One whose
    /// answer waits in the agent's line stays: [`Read::open`] leaves it
    /// out.
    pub fn open(self, closed: bool, running: bool) -> Vec<crate::asks::Ask> {
        match crate::resolved::done(closed, running) {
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

/// Where each ask its relations settle stands, by the node and call they
/// name ([`scan_whole`]).
pub type Settled = Vec<(i64, String, crate::asks::State)>;

/// The asks a bot's relations hold open: node, call and turn.
pub(crate) type Asked = Vec<(i64, String, i64)>;

/// The kinds of relation that say where an ask stands: put, answered or
/// closed.
const ASKED: [&str; 3] = [
    crate::asks::OPENED,
    crate::asks::ANSWERED,
    crate::asks::CLOSED,
];

/// The asks one agent's relations hold open: each call that put one, by
/// its node and call, with the turn that made it, that no answer or close
/// settles. Read in any order, the fold is the same.
#[derive(Debug, Default)]
struct Opened {
    /// The asks put that nothing taken in yet settles.
    put: BTreeMap<(i64, String), i64>,
    /// The asks an answer or a close settles, by node and their call's
    /// hash: every ask ever settled is taken in, so each costs little.
    settled: HashSet<(i64, u64)>,
    /// Where each settled ask stands, when asked for ([`scan_whole`]).
    states: Option<HashMap<(i64, String), crate::asks::State>>,
}

impl Opened {
    /// Takes in `relation`, one of [`ASKED`].
    fn take(&mut self, relation: &Value) {
        let (Some(node), Some(call)) = (relation["node"].as_i64(), relation["call_id"].as_str())
        else {
            return;
        };
        let settled = (node, std::hash::BuildHasher::hash_one(&FIXED, call));
        if relation["kind"] == crate::asks::OPENED {
            if let Some(turn) = relation["by"]["from"]["turn"].as_i64()
                && !self.settled.contains(&settled)
            {
                self.put.insert((node, call.to_owned()), turn);
            }
        } else if let Some(state) = crate::asks::state_of(relation) {
            self.put.remove(&(node, call.to_owned()));
            self.settled.insert(settled);
            // The person's answer stands, whatever closed the ask after.
            if let Some(states) = &mut self.states {
                let answered =
                    |was: &crate::asks::State| matches!(was, crate::asks::State::Answered(_));
                let key = (node, call.to_owned());
                if !states.get(&key).is_some_and(answered) {
                    states.insert(key, state);
                }
            }
        }
    }

    /// The asks open, oldest first: node, call and turn.
    fn open(&self) -> Asked {
        (self.put.iter())
            .map(|((node, call), turn)| (*node, call.clone(), *turn))
            .collect()
    }
}

/// The same hash of a call in every fold.
const FIXED: std::hash::BuildHasherDefault<std::hash::DefaultHasher> =
    std::hash::BuildHasherDefault::new();

/// The relations of [`ASKED`] the histories of the bots `bot` names, a
/// name or a GLOB pattern, hold, folded by bot. None unless every page
/// came back.
async fn opened(client: &Client, bot: &str) -> Option<HashMap<String, Opened>> {
    let mut by_bot: HashMap<String, Opened> = HashMap::new();
    let mut before = Value::Null;
    // A pattern's page may look at more, as many bots' relations are read.
    let limit = match bot.contains(['*', '?', '[']) {
        true => 1024,
        false => 256,
    };
    loop {
        let page = client
            .request(
                "relations",
                json!({"bot": bot, "kinds": ASKED, "before": before, "limit": limit}),
            )
            .await
            .ok()?;
        for relation in page["relations"].as_array().into_iter().flatten() {
            let of = relation["bot"].as_str().unwrap_or(bot);
            (by_bot.entry(of.to_owned()).or_default()).take(relation);
        }
        before = page["next_before"].clone();
        if before.is_null() {
            return Some(by_bot);
        }
    }
}

/// The asks the relations of the bots `bot` names, a name or a GLOB
/// pattern, hold open, by bot, each by node and call: what
/// [`crate::asks::raise_open`] flags open once a store, as no relation
/// raised a flag before.
pub async fn open_by_relations(
    client: &Client,
    bot: &str,
) -> Option<HashMap<String, HashSet<(i64, String)>>> {
    let opened = opened(client, bot).await?;
    Some(
        (opened.into_iter())
            .map(|(of, opened)| {
                let open = opened.open().into_iter();
                (of, open.map(|(node, call, _)| (node, call)).collect())
            })
            .collect(),
    )
}

/// An ask the relations of a store say an agent put ([`taken_since`]).
#[derive(Debug)]
pub struct Taken {
    pub bot: String,
    /// Its `opened` relation's ID, which a fork's copy of its source's
    /// ask shares.
    pub relation: i64,
    pub node: i64,
    pub call: String,
    pub turn: i64,
    pub written_ms: Option<i64>,
    /// Where its relations say it stands: none while open.
    pub settled: Option<crate::asks::State>,
}

/// Every ask the relations of the bots `pattern` names say was put since
/// `since_ms`, newest first, each with where they say it stands: one paged
/// read of the store's ask relations, back to the first written before
/// then, as an ask is settled after it is put. A fork's copy of its
/// source's ask follows the source's. None unless every page came back.
pub async fn taken_since(client: &Client, pattern: &str, since_ms: i64) -> Option<Vec<Taken>> {
    let mut by_bot: HashMap<String, Opened> = HashMap::new();
    let mut taken = Vec::new();
    let mut before = Value::Null;
    'pages: loop {
        let page = client
            .request(
                "relations",
                json!({"bot": pattern, "kinds": ASKED, "before": before, "limit": 1024}),
            )
            .await
            .ok()?;
        for relation in page["relations"].as_array().into_iter().flatten() {
            if relation["written_ms"]
                .as_i64()
                .is_some_and(|ms| ms < since_ms)
            {
                break 'pages;
            }
            let of = relation["bot"].as_str().unwrap_or(pattern);
            let opened = by_bot.entry(of.to_owned()).or_insert_with(|| Opened {
                states: Some(HashMap::new()),
                ..Opened::default()
            });
            opened.take(relation);
            if relation["kind"] == crate::asks::OPENED
                && let (Some(id), Some(node), Some(call), Some(turn)) = (
                    relation["id"].as_i64(),
                    relation["node"].as_i64(),
                    relation["call_id"].as_str(),
                    relation["by"]["from"]["turn"].as_i64(),
                )
            {
                taken.push(Taken {
                    bot: of.to_owned(),
                    relation: id,
                    node,
                    call: call.to_owned(),
                    turn,
                    written_ms: relation["written_ms"].as_i64(),
                    settled: None,
                });
            }
        }
        before = page["next_before"].clone();
        if before.is_null() {
            break;
        }
    }
    for taken in &mut taken {
        let states = by_bot.get(&taken.bot).and_then(|of| of.states.as_ref());
        taken.settled =
            states.and_then(|states| states.get(&(taken.node, taken.call.clone())).cloned());
    }
    Some(taken)
}

/// A missing row means no open questions only after a complete read.
/// Failed checks belong to the affected bot, not the rest of a batch.
#[derive(Default)]
struct Candidates {
    open: HashMap<String, Asked>,
    unread: HashSet<String>,
}

/// Repairs and single-bot reads need every candidate accounted for.
pub(crate) async fn flagged(
    client: &Client,
    bot: &str,
    wanted: impl Fn(&str) -> bool,
) -> Option<HashMap<String, Asked>> {
    let found = candidates(client, bot, wanted).await?;
    found.unread.is_empty().then_some(found.open)
}

/// The asks flagged open ([`crate::asks::FLAG`]) in the histories of the
/// bots `bot` names, a name or a GLOB pattern, by bot, of those `wanted`
/// keeps: each by its node, call and turn, oldest first, less those their
/// own relations settle ([`crate::asks::settles`]). What is open now is
/// read, never every ask there was. None unless every page came.
async fn candidates(
    client: &Client,
    bot: &str,
    wanted: impl Fn(&str) -> bool,
) -> Option<Candidates> {
    let mut by_bot = flags(client, bot, crate::asks::FLAG, &wanted).await?;
    // The flag nominates; each ask's own relations decide.
    let asked: Vec<(String, i64, String)> = (by_bot.iter())
        .flat_map(|(of, open)| {
            (open.iter()).map(move |(node, call, _)| (of.clone(), *node, call.clone()))
        })
        .collect();
    let settled = together(
        (asked.iter()).map(|(of, node, call)| crate::asks::settles(client, of, *node, call)),
    )
    .await;
    let mut unread = HashSet::new();
    for ((of, node, call), settled) in asked.iter().zip(settled) {
        match settled {
            Some(false) => {}
            Some(true) => by_bot
                .get_mut(of)?
                .retain(|(at, asked, _)| (at, asked) != (node, call)),
            None => {
                unread.insert(of.clone());
            }
        }
    }
    by_bot.retain(|bot, open| !open.is_empty() && !unread.contains(bot));
    for open in by_bot.values_mut() {
        open.sort_unstable();
    }
    Some(Candidates {
        open: by_bot,
        unread,
    })
}

/// The secret requests open in the histories of the bots `bot` names, by
/// bot, of those `wanted` keeps: each by its node and call. The answer
/// lowers the flag its request raised ([`crate::secrets::FLAG`]), so the
/// flag alone says. None unless every page came.
async fn secrets_open(
    client: &Client,
    bot: &str,
    wanted: impl Fn(&str) -> bool,
) -> Option<HashMap<String, Vec<(i64, String)>>> {
    let flagged = flags(client, bot, crate::secrets::FLAG, &wanted).await?;
    Some(
        (flagged.into_iter())
            .map(|(of, open)| (of, open.into_iter().map(|(n, c, _)| (n, c)).collect()))
            .collect(),
    )
}

/// What `flag` marks in the histories of the bots `bot` names, by bot, of
/// those `wanted` keeps: each by its node, call and turn. None unless
/// every page came.
async fn flags(
    client: &Client,
    bot: &str,
    flag: &str,
    wanted: &impl Fn(&str) -> bool,
) -> Option<HashMap<String, Asked>> {
    let mut by_bot: HashMap<String, Asked> = HashMap::new();
    let mut after = Value::Null;
    loop {
        let page = client
            .request(
                "flagged",
                json!({"bot": bot, "flag": flag, "after": after, "limit": 1024}),
            )
            .await
            .ok()?;
        for flagged in page["flagged"].as_array().into_iter().flatten() {
            let of = flagged["bot"].as_str().unwrap_or(bot);
            let (Some(node), Some(call), Some(turn)) = (
                flagged["node"].as_i64(),
                flagged["call_id"].as_str(),
                flagged["relation"]["by"]["from"]["turn"].as_i64(),
            ) else {
                continue;
            };
            if wanted(of) {
                (by_bot.entry(of.to_owned()).or_default()).push((node, call.to_owned(), turn));
            }
        }
        after = page["next_after"].clone();
        if after.is_null() {
            return Some(by_bot);
        }
    }
}

/// `bot`'s questions open, oldest first, and the answers in its line to
/// them: those flagged open, each question read whole at the call that
/// put it, however far back. None unless every read it needed came back
/// whole.
pub async fn scan(client: &Client, bot: &str) -> Option<Read> {
    scan_whole(client, bot, &[]).await.map(|(read, _)| read)
}

/// Where replay has no refresh of its own, give a transient failure one
/// more chance. The live follow runs alongside it and supersedes it.
pub async fn scan_recover(client: &Client, bot: &str) -> Option<Read> {
    let read = scan(client, bot).await;
    if read.is_some() || client.is_closed() {
        return read;
    }
    tokio::time::sleep(crate::STATUS_AGAIN).await;
    scan(client, bot).await
}

/// [`scan`], with where each of the asks `held` stands that is open no
/// longer: those a window drew open before, each by its id and, read
/// where it was asked, its call's node; read at their calls' relations.
pub async fn scan_whole(
    client: &Client,
    bot: &str,
    held: &[(String, Option<i64>)],
) -> Option<(Read, Settled)> {
    let open = (flagged(client, bot, |of| of == bot).await?)
        .remove(bot)
        .unwrap_or_default();
    let secrets = (secrets_open(client, bot, |of| of == bot).await?)
        .remove(bot)
        .unwrap_or_default();
    let ids: HashSet<String> = (open.iter())
        .map(|(_, call, turn)| crate::asks::id(*turn, call))
        .collect();
    let mut settled = Settled::new();
    for (asked, node) in held.iter().filter(|(asked, _)| !ids.contains(asked)) {
        let Some((_, call)) = crate::asks::named(asked) else {
            continue;
        };
        let node = match node.filter(|_| !call.contains('/')) {
            Some(node) => node,
            None => match crate::asks::call_node(client, bot, asked).await {
                Some(node) => node,
                None => continue,
            },
        };
        let mut opened = Opened {
            states: Some(HashMap::new()),
            ..Opened::default()
        };
        let mut before = Value::Null;
        loop {
            let asked = json!({"bot": bot, "kinds": ASKED, "nodes": [node], "before": before,
                "limit": 256});
            let page = client.request("relations", asked).await.ok()?;
            for relation in page["relations"].as_array().into_iter().flatten() {
                opened.take(relation);
            }
            before = page["next_before"].clone();
            if before.is_null() {
                break;
            }
        }
        let key = (node, call.to_owned());
        if let Some(state) = opened.states.and_then(|mut states| states.remove(&key)) {
            settled.push((node, key.1, state));
        }
    }
    let asks = asks_at(client, bot, open).await?;
    let in_line = in_line_of(client, bot, &asks).await?;
    let read = Read {
        seen: Seen { asks, secrets },
        in_line: Some(in_line),
    };
    Some((read, settled))
}

/// A successful enumeration of a scope. Take each requested agent once:
/// omission means confirmed empty, an explicit failed row means unknown.
/// No empty row is allocated for the common case of an idle agent.
#[derive(Default)]
pub struct Batch(HashMap<String, Option<Read>>);

impl Batch {
    pub fn take(&mut self, bot: &str) -> Option<Read> {
        self.0.remove(bot).unwrap_or_else(|| {
            Some(Read {
                seen: Seen::default(),
                in_line: Some(Vec::new()),
            })
        })
    }
}

/// Failed reads, coalesced at the window's usual refresh interval.
/// One deadline per reader, none while healthy. A fresh event needn't
/// wait for it. A reconnect discards the reader and its pending work.
#[derive(Default, Clone, Debug)]
pub struct Retry {
    bots: HashSet<String>,
    at: Option<std::time::Instant>,
    backoff: u32,
}

impl Retry {
    pub fn failed(&mut self, bot: &str) {
        self.bots.insert(bot.to_owned());
        self.at.get_or_insert_with(|| {
            std::time::Instant::now() + crate::STATUS_AGAIN * (1 << self.backoff)
        });
    }

    pub fn clear(&mut self, bot: &str) {
        self.bots.remove(bot);
        if self.bots.is_empty() {
            self.backoff = 0;
            self.at = None;
        }
    }

    pub fn ready(&mut self, now: std::time::Instant) -> HashSet<String> {
        if self.at.take_if(|at| *at <= now).is_some() {
            self.backoff = (self.backoff + 1).min(5);
            return std::mem::take(&mut self.bots);
        }
        HashSet::new()
    }

    pub async fn wait(&self) {
        match self.at {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    }

    pub fn pending(&self) -> &HashSet<String> {
        &self.bots
    }
}

/// [`scan`] of every bot `pattern` names that `wanted` keeps, at once: one
/// paged read of what is flagged open, the questions of those with any
/// read together, and one read of their lines. Those with none open are
/// left out; one whose questions could not be read whole is none.
pub async fn scan_all(
    client: &Client,
    pattern: &str,
    wanted: impl Fn(&str) -> bool,
) -> Option<Batch> {
    let mut secrets = secrets_open(client, pattern, &wanted).await?;
    let Candidates { open, unread } = candidates(client, pattern, wanted).await?;
    let mut by_bot: HashMap<_, _> = unread.into_iter().map(|bot| (bot, None)).collect();
    // Those with no question open but a secret request.
    for (bot, secrets) in secrets.extract_if(|bot, _| !open.contains_key(bot)) {
        let seen = Seen {
            secrets,
            ..Seen::default()
        };
        by_bot.entry(bot).or_insert(Some(Read {
            seen,
            in_line: Some(Vec::new()),
        }));
    }
    if open.is_empty() {
        return Some(Batch(by_bot));
    }
    let read = together((open.into_iter()).map(|(bot, open)| async move {
        let asks = asks_at(client, &bot, open).await;
        (bot, asks)
    }))
    .await;
    let lines = crate::asks::in_lines(client, pattern).await.ok();
    for (bot, asks) in read {
        let (Some(asks), Some(lines)) = (asks, lines.as_ref()) else {
            by_bot.insert(bot, None);
            continue;
        };
        let in_line = (lines.iter())
            .filter(|(of, answer)| *of == bot && asks.iter().any(|ask| answer.answers(ask)))
            .map(|(_, answer)| answer.clone())
            .collect();
        let secrets = secrets.remove(&bot).unwrap_or_default();
        by_bot.insert(
            bot,
            Some(Read {
                seen: Seen { asks, secrets },
                in_line: Some(in_line),
            }),
        );
    }
    Some(Batch(by_bot))
}

/// For a stand-in daemon that reads one call's steps at a time: its
/// answer to a read of many calls' (`step_calls` with `calls`), each
/// call's first page as `answer` gives it to a read of that call alone;
/// any other request answered as `answer` does.
#[cfg(test)]
pub fn steps_of_calls(asked: &Value, answer: &dyn Fn(&Value) -> Value) -> Value {
    let Some(calls) = asked["calls"]
        .as_array()
        .filter(|_| asked["op"] == "step_calls")
    else {
        return answer(asked);
    };
    let mut pages = Vec::new();
    for call in calls {
        let mut one = asked.clone();
        if let Some(one) = one.as_object_mut() {
            one.remove("calls");
            one.insert("node".into(), call["node"].clone());
            one.insert("call_id".into(), call["call_id"].clone());
        }
        let mut page = answer(&one);
        if page.get("error").is_some() {
            return page;
        }
        page["node"] = call["node"].clone();
        page["call_id"] = call["call_id"].clone();
        pages.push(page);
    }
    json!({"calls": pages})
}

/// For a stand-in daemon that lists relations: its answer to a `flagged`
/// read of what [`crate::asks::FLAG`] marks open, unless `answer` lists
/// flags itself, the relations of [`ASKED`] it lists folded as the
/// daemon's flags keep them; any other request answered as `answer` does.
#[cfg(test)]
pub fn flags_of_relations(asked: &Value, answer: &dyn Fn(&Value) -> Value) -> Value {
    if asked["op"] != "flagged" {
        return answer(asked);
    }
    let listed = answer(asked);
    if listed.get("flagged").is_some() {
        return listed;
    }
    // Only the asks' flags are kept from their relations here.
    if asked["flag"] != crate::asks::FLAG {
        return json!({"flagged": [], "next_after": null});
    }
    let bot = asked["bot"].as_str().unwrap_or_default();
    let mut by_bot: BTreeMap<String, Opened> = BTreeMap::new();
    let mut before = Value::Null;
    for _ in 0..64 {
        let page = answer(&json!({"op": "relations", "id": asked["id"], "bot": bot,
            "kinds": ASKED, "before": before, "limit": 256}));
        if page.get("error").is_some() {
            return page;
        }
        for relation in page["relations"].as_array().into_iter().flatten() {
            let of = relation["bot"].as_str().unwrap_or(bot).to_owned();
            by_bot.entry(of).or_default().take(relation);
        }
        before = page["next_before"].clone();
        if before.is_null() {
            break;
        }
    }
    let flagged: Vec<Value> = (by_bot.into_iter())
        .flat_map(|(of, opened)| {
            (opened.open().into_iter()).map(move |(node, call, turn)| {
                json!({"bot": of, "node": node, "call_id": call,
                    "relation": {"kind": crate::asks::OPENED, "node": node, "call_id": call,
                        "at": node, "by": {"from": {"bot": of, "turn": turn}},
                        "raise": crate::asks::FLAG}})
            })
        })
        .collect();
    json!({"flagged": flagged, "next_after": null})
}

/// The questions `bot`'s calls `open` put (node, call and turn, oldest
/// first), each whole, as its card shows it, with what Sonny took it as:
/// read at the call's entry, or for a script's step among the steps kept
/// with its call; its result read after it. A call that put no question
/// is passed by.
pub(crate) async fn asks_at(
    client: &Client,
    bot: &str,
    open: Asked,
) -> Option<Vec<crate::asks::Ask>> {
    // What this process read whole before is read no more: an ask's call
    // and its result do not change once both are there. Those of the bot
    // no longer open go.
    let store = client.identity().map(str::to_owned);
    let known: HashMap<(i64, String), crate::asks::Ask> = match &store {
        Some(store) => {
            let mut kept = READ
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let of = kept.entry((store.clone(), bot.to_owned())).or_default();
            of.retain(|(node, call), _| {
                (open.iter()).any(|(at, asked, _)| (at, asked) == (node, call))
            });
            of.clone()
        }
        None => HashMap::new(),
    };
    let unread: Asked = (open.iter())
        .filter(|(node, call, _)| !known.contains_key(&(*node, call.clone())))
        .cloned()
        .collect();
    let mut nodes: Vec<i64> = (unread.iter())
        .filter(|(_, call, _)| !call.contains('/'))
        .map(|(node, _, _)| *node)
        .collect();
    nodes.dedup();
    let mut entries: HashMap<i64, Value> = HashMap::new();
    for chunk in nodes.chunks(crate::HISTORY_NODES) {
        let mut rest = chunk;
        while !rest.is_empty() {
            let read = (client.request("history_items", json!({"bot": bot, "nodes": rest})))
                .await
                .ok()?;
            // Fewer than asked when they are large; at least one.
            let read = read["items"].as_array().cloned().unwrap_or_default();
            if read.is_empty() {
                return None;
            }
            rest = &rest[read.len().min(rest.len())..];
            for entry in read {
                if let Some(node) = entry["node"].as_i64() {
                    entries.insert(node, entry);
                }
            }
        }
    }
    let read = together((unread.into_iter()).map(|(node, call, turn)| {
        let entry = entries.get(&node);
        async move {
            let ask = ask_at(client, bot, entry, node, &call, turn).await;
            ((node, call), ask)
        }
    }))
    .await;
    let mut read: HashMap<(i64, String), Option<(crate::asks::Ask, bool)>> = (read.into_iter())
        .map(|(key, ask)| Some((key, ask?)))
        .collect::<Option<_>>()?;
    if let Some(store) = store {
        let mut kept = READ
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let of = kept.entry((store, bot.to_owned())).or_default();
        for (key, ask) in &read {
            if let Some((ask, true)) = ask {
                of.insert(key.clone(), ask.clone());
            }
        }
    }
    Some(
        (open.into_iter())
            .filter_map(|(node, call, _)| {
                let key = (node, call);
                (known.get(&key).cloned()).or_else(|| Some(read.remove(&key)??.0))
            })
            .collect(),
    )
}

/// The asks [`asks_at`] read whole with their result, by store file and
/// bot, each by node and call: kept for the process, as they no longer
/// change.
type Kept = HashMap<(String, String), HashMap<(i64, String), crate::asks::Ask>>;
static READ: std::sync::LazyLock<std::sync::Mutex<Kept>> =
    std::sync::LazyLock::new(Default::default);

/// The question call `call` of `turn` put at `node` ([`asks_at`]): with
/// `entry`, the node's own, for a call the model made. None when a read
/// failed; inside, none when the call put no question.
async fn ask_at(
    client: &Client,
    bot: &str,
    entry: Option<&Value>,
    node: i64,
    call: &str,
    turn: i64,
) -> Option<Option<(crate::asks::Ask, bool)>> {
    let is_call = |item: &Value| item["type"] == "function_call" && item["call_id"] == call;
    let (made, result, at) = match call.split_once('/') {
        // A script's step, kept with the script's call at its result, its
        // output with it: read there, as a fork holds the result but not
        // the turn; by the turn while the script runs. The question is at
        // the result, as the window reads it, at none while it runs.
        Some((script, _)) => {
            let ended = result_of(client, bot, node, turn, script).await?;
            let asked = match &ended {
                Some((at, _)) => json!({"bot": bot, "node": at, "call_id": script,
                    "names": [crate::asks::TOOL]}),
                None => json!({"bot": bot, "turn": turn, "call_id": script,
                    "names": [crate::asks::TOOL]}),
            };
            let mut steps = Vec::new();
            read_steps(client, asked, script, &mut steps).await.ok()?;
            let result = (steps.iter())
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
                .map(|item| crate::output(item).0);
            let at = ended.map(|(at, _)| at);
            (steps.into_iter().find(is_call), result, at)
        }
        // A call the model made, at its entry; or after it, where a
        // switch of family split the entry: the question stays at the
        // entry its relations name.
        None => {
            let made = entry.and_then(|entry| {
                (crate::responses(&entry["item"]).into_iter()).find(|item| is_call(item))
            });
            let (at, made) = match made {
                Some(made) => (node, made),
                None => match after(client, bot, node, turn, is_call).await? {
                    Some(found) => found,
                    None => return Some(None),
                },
            };
            let result = result_of(client, bot, at, turn, call).await?;
            (Some(made), result.map(|(_, said)| said), Some(node))
        }
    };
    let Some(made) = made.filter(|made| made["name"] == crate::asks::TOOL) else {
        return Some(None);
    };
    let ask = (made["arguments"].as_str())
        .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
        .and_then(|arguments| crate::asks::call(&crate::asks::id(turn, call), &arguments))
        .map(|ask| crate::asks::Ask { node: at, ..ask });
    Some(ask.map(|ask| match result {
        Some(said) => (crate::asks::settled(ask, &said), true),
        None => (ask, false),
    }))
}

/// How many nodes after a call are read at a time for its result: the
/// results of a step's calls follow them.
const AFTER: usize = 8;

/// Where the result of `bot`'s call `call` of `turn`, made at `node`, is
/// kept and what it says: read in the nodes of that turn after it. None
/// when a read failed; inside, none when no result there answers it.
async fn result_of(
    client: &Client,
    bot: &str,
    node: i64,
    turn: i64,
    call: &str,
) -> Option<Option<(i64, String)>> {
    let result = |item: &Value| item["type"] == "function_call_output" && item["call_id"] == call;
    let found = after(client, bot, node, turn, result).await?;
    Some(found.map(|(at, item)| (at, crate::output(&item).0)))
}

/// The first item of `bot`'s turn `turn` after `node` that is `wanted`,
/// with its node. None when a read failed; inside, none when the turn
/// holds none after it.
async fn after(
    client: &Client,
    bot: &str,
    node: i64,
    turn: i64,
    wanted: impl Fn(&Value) -> bool,
) -> Option<Option<(i64, Value)>> {
    let mut from = node;
    loop {
        let page = (client.request(
            "history_nodes",
            json!({"bot": bot, "min_node": from + 1, "oldest_first": true, "limit": 64}),
        ))
        .await
        .ok()?;
        // The oldest nodes after it, listed newest first.
        let mut listed: Vec<(i64, Option<i64>)> = (page["nodes"].as_array().into_iter().flatten())
            .filter_map(|n| Some((n["node"].as_i64()?, n["turn"].as_i64())))
            .filter(|(at, _)| *at > from)
            .collect();
        listed.sort_unstable();
        let Some(&(last, _)) = listed.last() else {
            return Some(None);
        };
        let after: Vec<i64> = (listed.iter())
            .take_while(|(_, of)| of.is_none_or(|of| of == turn))
            .map(|(node, _)| *node)
            .collect();
        let ended = after.len() < listed.len();
        for chunk in after.chunks(AFTER) {
            let mut rest = chunk;
            while !rest.is_empty() {
                let read = (client.request("history_items", json!({"bot": bot, "nodes": rest})))
                    .await
                    .ok()?;
                // Fewer than asked when they are large; at least one.
                let read = read["items"].as_array().cloned().unwrap_or_default();
                if read.is_empty() {
                    return None;
                }
                rest = &rest[read.len().min(rest.len())..];
                for entry in read {
                    let found = crate::responses(&entry["item"]).into_iter().find(&wanted);
                    if let Some(item) = found {
                        return Some(Some((entry["node"].as_i64().unwrap_or(node), item)));
                    }
                }
            }
        }
        if ended {
            return Some(None);
        }
        from = last;
    }
}

/// Runs `futures` together on this task, so their requests go out on one
/// connection at once rather than each after the last's answer: their
/// outputs, in order.
pub async fn together<F: std::future::Future>(
    futures: impl IntoIterator<Item = F>,
) -> Vec<F::Output> {
    let mut running: Vec<std::pin::Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut done: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all = true;
        for (future, done) in running.iter_mut().zip(done.iter_mut()) {
            if done.is_some() {
                continue;
            }
            match future.as_mut().poll(cx) {
                std::task::Poll::Ready(output) => *done = Some(output),
                std::task::Poll::Pending => all = false,
            }
        }
        match all {
            true => std::task::Poll::Ready(()),
            false => std::task::Poll::Pending,
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

/// `bot`'s items kept at `nodes`, each with its node, as the transcript
/// reads them: who sent a prompt marked on it. The note the daemon leaves
/// the model after a stopped turn is left out: the window already says
/// the turn was interrupted. Whether the read came back short too, the
/// daemon gone, the nodes pruned or a script's steps not all read.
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
    let mut short = false;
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
        let shown: Vec<&Value> = (entries.iter())
            .filter(|entry| entry["stop_note"] != true)
            .collect();
        // The steps the page's scripts ran, read together; a read that
        // fails leaves the page short.
        let (mut stepped, whole) =
            read_entries_steps(client, bot, shown.iter().copied(), &DRAWN_STEPS).await;
        short |= !whole;
        for entry in shown {
            let node = entry["node"].as_i64().unwrap_or(0);
            // The steps a call's script ran come before its answer, each as
            // a call of its own and its output, as the model's own calls read.
            for step in stepped.remove(&node).unwrap_or_default() {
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
                // The metadata it was sent with: a task's title it began.
                if let Some(metadata) = entry.get("metadata").filter(|_| item["role"] == "user") {
                    item["metadata"] = metadata.clone();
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
    (items, short)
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
/// steps; as far as it read when a read fails.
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
    let (mut read, whole) = read_entries_steps(client, bot, [entry], &DRAWN_STEPS).await;
    let node = entry["node"].as_i64().unwrap_or(0);
    items.extend(read.remove(&node).unwrap_or_default());
    whole
}

/// [`steps_before`] of each of `entries`, by node: the first page of
/// every call's steps in one read (in reads of up to 400 calls), and the
/// rest of a call with more after it; and whether every page was read.
/// A read that fails leaves what the others read.
pub async fn read_entries_steps<'a>(
    client: &Client,
    bot: &str,
    entries: impl IntoIterator<Item = &'a Value>,
    names: &[&str],
) -> (HashMap<i64, Vec<Value>>, bool) {
    let calls: Vec<(i64, &str)> = (entries.into_iter())
        .filter_map(|entry| Some((entry["node"].as_i64()?, entry["stepped"].as_array()?)))
        .flat_map(|(node, calls)| {
            calls
                .iter()
                .filter_map(move |call| Some((node, call.as_str()?)))
        })
        .collect();
    let mut steps: HashMap<i64, Vec<Value>> = HashMap::new();
    let mut whole = true;
    for asked in calls.chunks(400) {
        let listed: Vec<Value> = (asked.iter())
            .map(|(node, call)| json!({"node": node, "call_id": call}))
            .collect();
        let asked = json!({"bot": bot, "calls": listed, "names": names});
        let read = client.request("step_calls", asked).await;
        let Some(pages) = read.as_ref().ok().and_then(|read| read["calls"].as_array()) else {
            whole = false;
            continue;
        };
        for page in pages {
            let (Some(node), Some(call)) = (page["node"].as_i64(), page["call_id"].as_str()) else {
                whole = false;
                continue;
            };
            let items = steps.entry(node).or_default();
            for step in page["steps"].as_array().into_iter().flatten() {
                items.extend(step_items(step, call));
            }
            if let Some(after) = page["next_after"].as_i64() {
                let rest = json!({"bot": bot, "node": node, "call_id": call,
                    "names": names, "after": after});
                whole &= read_steps(client, rest, call, items).await.is_ok();
            }
        }
    }
    (steps, whole)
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
    /// Each agent with a secret request open, by node and call.
    secrets: HashMap<String, BTreeSet<(i64, String)>>,
    /// The person's answers to those questions waiting in each agent's
    /// line: each answers its question for every surface already.
    in_line: HashMap<String, Vec<crate::asks::InLine>>,
    /// Agents whose questions an event left unsure, to read again once
    /// their turn ends.
    unsure: HashSet<String>,
    /// Only a reader with failed work has a retry queue.
    retry: Option<Box<Retry>>,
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

/// An agent's questions open: the newest ask call still running, and
/// each question whole, oldest first, once read, as a
/// window that answers it shows it.
#[derive(Clone, Debug, Default)]
struct Open {
    call: Option<String>,
    asks: Vec<crate::asks::Ask>,
}

impl Needs {
    pub fn unread(&self) -> impl Iterator<Item = &String> {
        self.retry.iter().flat_map(|retry| retry.pending())
    }

    pub fn failed(&mut self, bot: &str) {
        self.retry.get_or_insert_with(Default::default).failed(bot);
    }

    fn recovered(&mut self, bot: &str) {
        if let Some(retry) = &mut self.retry {
            retry.clear(bot);
            if retry.bots.is_empty() {
                self.retry = None;
            }
        }
    }

    pub async fn retry_due(&self) {
        match self.retry.as_ref() {
            None => std::future::pending().await,
            Some(retry) => retry.wait().await,
        }
    }

    /// Keep this set unread while the repair runs. A fresh read or
    /// deletion cancels its result, and any intervening event invalidates it.
    pub fn retrying(&mut self) -> HashMap<String, u64> {
        let Some(retry) = self.retry.as_mut() else {
            return HashMap::new();
        };
        retry.at = None;
        retry.backoff = (retry.backoff + 1).min(5);
        self.unread()
            .map(|bot| (bot.clone(), self.stirred(bot)))
            .collect()
    }

    pub fn repair(&mut self, bot: &str, started: u64, read: Option<Read>, closed: bool) {
        if !self
            .retry
            .as_ref()
            .is_some_and(|retry| retry.bots.contains(bot))
        {
            return;
        }
        match read {
            Some(read) if self.stirred(bot) == started => {
                let running = self.unsure(bot);
                self.seen(bot, read, closed, running);
                if running {
                    self.read_at_end(bot);
                }
            }
            _ => self.failed(bot),
        }
    }

    /// Whether `bot` waits on the person: a call held, or a question open
    /// that no answer in its line answers, or one asked not read yet.
    pub fn waits(&self, bot: &str) -> bool {
        self.holds(bot)
            || self.secrets.contains_key(bot)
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

    /// A queued answer heard locally suppresses the matching card even
    /// before the shared follow has heard the same event.
    pub fn queued(&self, bot: &str, ask: &crate::asks::Ask) -> bool {
        self.in_line
            .get(bot)
            .is_some_and(|answers| answers.iter().any(|a| a.answers(ask)))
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
    #[cfg(test)]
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
        self.recovered(bot);
        let Read { mut seen, in_line } = read;
        let secrets = std::mem::take(&mut seen.secrets);
        match secrets.is_empty() || crate::resolved::done(closed, running) {
            true => self.secrets.remove(bot),
            false => (self.secrets).insert(bot.to_owned(), secrets.into_iter().collect()),
        };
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
            match other.secrets.get(bot) {
                Some(secrets) => self.secrets.insert(bot.clone(), secrets.clone()),
                None => self.secrets.remove(bot),
            };
            match other.in_line.get(bot) {
                Some(in_line) => self.in_line.insert(bot.clone(), in_line.clone()),
                None => self.in_line.remove(bot),
            };
        }
    }

    /// `bot` is gone, or resolved: nothing of its waits now.
    pub fn forget(&mut self, bot: &str) {
        // A reused name has no claim on the deleted bot's in-flight read.
        if self
            .retry
            .as_ref()
            .is_some_and(|retry| retry.bots.contains(bot))
        {
            self.recovered(bot);
            self.version += 1;
            self.stir(bot);
        }
        self.calls.remove(bot);
        self.lifted.remove(bot);
        self.steps.remove(bot);
        self.script_asks.remove(bot);
        self.in_line.remove(bot);
        if self.asks.remove(bot).is_some() | self.secrets.remove(bot).is_some() {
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
        let had = self.asks.remove(bot).is_some() | self.secrets.remove(bot).is_some();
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
                        // The call no longer holds a place of its own.
                        // Otherwise settling the last question leaves an
                        // empty Open counting as a question yet to read.
                        if let Some(open) = self.asks.get_mut(bot) {
                            open.call = None;
                        }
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
                    // Kept once: a read of its line may have had it first.
                    let in_line = self.in_line.entry(bot.to_owned()).or_default();
                    if !in_line.contains(&answer) {
                        in_line.push(answer);
                    }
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
            // An ask put that is not held, as a backfill of the store's
            // relations puts one asked before they were kept: read again.
            "related" if data["kind"] == crate::asks::OPENED => {
                let (node, call) = (data["node"].as_i64(), data["call_id"].as_str());
                let held = (self.asks.get(bot)).is_some_and(|open| {
                    (open.asks.iter()).any(|ask| {
                        node.zip(call)
                            .is_some_and(|(node, call)| crate::asks::about(ask, node, call))
                    })
                });
                if !held {
                    self.due.push((bot.to_owned(), event["turn"].as_i64()));
                    self.stir(bot);
                }
            }
            // A secret request put waits on the person until answered.
            "related"
                if data["kind"] == crate::secrets::ASKED
                    || data["kind"] == crate::secrets::ANSWERED =>
            {
                if let (Some(node), Some(call)) = (data["node"].as_i64(), data["call_id"].as_str())
                {
                    let open = self.secrets.entry(bot.to_owned()).or_default();
                    let key = (node, call.to_owned());
                    match data["kind"] == crate::secrets::ASKED {
                        true => open.insert(key),
                        false => open.remove(&key),
                    };
                    if open.is_empty() {
                        self.secrets.remove(bot);
                    }
                    self.version += 1;
                    self.stir(bot);
                }
            }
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

    /// A secret request open waits on the person, as a question does,
    /// until its answer: read from its flag, kept by its relations, and
    /// gone with its agent closed.
    #[tokio::test]
    async fn a_secret_request_open_needs_the_person_until_answered() {
        let client = crate::tests::daemon_answering(|asked| {
            match (asked["op"].as_str(), asked["flag"].as_str()) {
                (Some("flagged"), Some(crate::secrets::FLAG)) => json!({"flagged": [
                    {"bot": "p.fix", "node": 8, "call_id": "c1",
                     "relation": {"by": {"from": {"turn": 4}}}}], "next_after": null}),
                (Some("flagged"), _) => json!({"flagged": [], "next_after": null}),
                _ => json!({"messages": [], "next_after": null}),
            }
        })
        .await;
        let mut needs = Needs::default();
        let mut batch = scan_all(&client, "p.*", |_| true).await.unwrap();
        needs.seen("p.fix", batch.take("p.fix").unwrap(), false, false);
        assert!(needs.waits("p.fix") && !needs.waits("p.lead"));
        let mut closed = Needs::default();
        closed.seen("p.fix", scan(&client, "p.fix").await.unwrap(), true, false);
        assert!(!closed.waits("p.fix"), "closed at rest, it went away");
        let related = |kind: &str, node: i64| {
            json!({"bot": "p.fix", "turn": 5, "event": "related",
                "data": {"kind": kind, "node": node, "call_id": "c1"}})
        };
        // Another put, the same call named in a later turn: each waits
        // until its own answer.
        assert!(!needs.event(&related(crate::secrets::ASKED, 9)));
        assert!(!needs.event(&related(crate::secrets::ANSWERED, 8)));
        assert!(needs.event(&related(crate::secrets::ANSWERED, 9)));
        assert!(!needs.waits("p.fix"));
        needs.event(&related(crate::secrets::ASKED, 10));
        assert!(needs.done("p.fix") && !needs.waits("p.fix"));
    }

    /// A page's items are read with the rest of every entry's relations
    /// in one read and every script's steps in one more, each step before
    /// the answer of the call that ran it.
    #[tokio::test]
    async fn a_page_s_steps_and_relations_are_each_read_at_once() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let output =
            |call: &str| json!({"type": "function_call_output", "call_id": call, "output": "ok"});
        let said = json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "done"}]});
        let reaction = |id: i64, node: i64| {
            json!({"id": id, "kind": crate::reactions::KIND,
            "node": node, "at": node, "body": {"key": "+1"}})
        };
        let client = crate::tests::daemon_answering_as_asked(move |asked| {
            seen.lock().unwrap().push(asked.clone());
            match asked["op"].as_str() {
                Some("history_items") => json!({"items": [
                    {"node": 2, "item": output("a"), "stepped": ["a"]},
                    {"node": 4, "item": output("b"), "stepped": ["b", "c"]},
                    {"node": 5, "item": said, "relations": [reaction(1, 5)], "relations_more": true},
                    {"node": 6, "item": said, "relations_more": true}]}),
                Some("step_calls") => {
                    let pages: Vec<Value> = (asked["calls"].as_array().unwrap().iter())
                        .map(|call| {
                            let id = call["call_id"].as_str().unwrap();
                            json!({"node": call["node"], "call_id": id, "next_after": null,
                                "steps": [{"id": 1, "call_id": format!("{id}/1"),
                                    "name": crate::plan::TOOL, "arguments": "{}", "output": "ok"}]})
                        })
                        .collect();
                    json!({"calls": pages})
                }
                Some("relations") => json!({"relations": [reaction(9, 6), reaction(8, 5), reaction(1, 5)],
                    "next_before": null}),
                _ => json!({"error": "unexpected"}),
            }
        })
        .await;
        let (items, short) = read_items(&client, "b", &[2, 4, 5, 6], true).await;
        assert!(!short);
        let asked = asked.lock().unwrap();
        let ops: Vec<&str> = asked
            .iter()
            .map(|asked| asked["op"].as_str().unwrap())
            .collect();
        assert_eq!(ops, ["history_items", "relations", "step_calls"]);
        assert_eq!(asked[1]["nodes"], json!([5, 6]));
        assert_eq!(
            asked[2]["calls"],
            json!([{"node": 2, "call_id": "a"},
            {"node": 4, "call_id": "b"}, {"node": 4, "call_id": "c"}])
        );
        let order: Vec<(i64, &str)> = (items.iter())
            .map(|(node, item)| (*node, item["call_id"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(
            order,
            [
                (2, "a/1"),
                (2, "a/1"),
                (2, "a"),
                (4, "b/1"),
                (4, "b/1"),
                (4, "c/1"),
                (4, "c/1"),
                (4, "b"),
                (5, ""),
                (6, "")
            ]
        );
    }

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

    #[test]
    fn retries_coalesce_and_back_off_even_without_another_event() {
        let mut retry = Retry::default();
        retry.failed("p.a");
        let first = retry.at.unwrap();
        retry.failed("p.a");
        retry.failed("p.b");
        assert!(retry.ready(std::time::Instant::now()).is_empty());
        assert_eq!(
            retry.ready(first),
            HashSet::from(["p.a".into(), "p.b".into()])
        );
        retry.failed("p.b");
        assert!(retry.at.unwrap() > first);
        retry.clear("p.b");
        assert!(retry.at.is_none() && retry.pending().is_empty());
    }

    #[test]
    fn a_repair_cannot_overwrite_a_newer_event_or_a_new_incarnation() {
        let mut view = Needs::default();
        let stale = || {
            Some(Read::from(Seen {
                asks: vec![whole("Ship?")],
                ..Default::default()
            }))
        };
        view.failed("p.a");
        let started = view.retrying()["p.a"];
        view.event(&event(
            "p.a",
            1,
            "related",
            crate::asks::closed_relation("c", 3, "done"),
        ));
        view.repair("p.a", started, stale(), false);
        assert!(!view.waits("p.a"));
        assert_eq!(view.unread().count(), 1);
        let again = view.retrying()["p.a"];
        view.forget("p.a");
        view.failed("p.a");
        view.repair("p.a", again, stale(), false);
        assert!(!view.waits("p.a"));
        let current = view.retrying()["p.a"];
        view.repair("p.a", current, stale(), false);
        assert!(view.waits("p.a"));
        assert!(view.unread().next().is_none());
        view.failed("p.a");
        let old_empty = view.retrying()["p.a"];
        view.seen("p.a", stale().unwrap(), false, false);
        view.repair("p.a", old_empty, Some(Read::default()), false);
        assert!(view.waits("p.a"));
    }

    /// A window reads one agent; the project follow reads that agent and
    /// its sibling in one batch. Neither can infer a verdict from a failed
    /// relation read, even if the question text was available.
    #[tokio::test]
    async fn two_readers_agree_on_an_unread_candidate_and_its_recovery() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let stage = Arc::new(AtomicUsize::new(0));
        let now = stage.clone();
        let client = crate::tests::daemon_answering(move |q| {
            let flagged = |bot: &str| {
                json!({"bot":bot, "node":16, "call_id":"c1",
                "relation":{"by":{"from":{"turn":4}}}})
            };
            match q["op"].as_str() {
                Some("flagged") => json!({"flagged":[flagged("p.a"),flagged("p.b")]}),
                Some("relations") if q["bot"] == "p.a" => match now.load(Ordering::SeqCst) {
                    0 => json!({"error":"store_busy","detail":"read failed"}),
                    2 => json!({"relations":[crate::tests::related_at(16,
                        crate::asks::closed_relation("c1",16,"no longer needed"))]}),
                    _ => json!({"relations":[]}),
                },
                Some("relations") => json!({"relations":[]}),
                _ => crate::tests::history_read(&crate::tests::asked_history(false, false), q)
                    .unwrap_or_else(|| json!({"messages":[]})),
            }
        })
        .await;
        for (at, count) in [None, Some(1), Some(0)].into_iter().enumerate() {
            stage.store(at, Ordering::SeqCst);
            let own = scan(&client, "p.a").await;
            let mut batch = scan_all(&client, "p.*", |_| true).await.unwrap();
            let other = batch.take("p.b").unwrap();
            assert_eq!(other.asks.len(), 1);
            let shared = batch.take("p.a");
            assert_eq!(own.as_ref().map(|r| r.asks.len()), count);
            assert_eq!(shared.as_ref().map(|r| r.asks.len()), count);
        }
    }

    /// An ask still flagged open that its own relations settle, as an
    /// older Sonny's answer, which lowered nothing, left it, is open no
    /// longer, and its flag is lowered at that answer. One they cannot be
    /// read for keeps its bot unread.
    #[tokio::test]
    async fn a_flag_its_ask_s_own_relations_settle_is_lowered_as_it_is_read() {
        let related: Arc<Mutex<Vec<Value>>> = Arc::default();
        let heard = related.clone();
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("flagged") => {
                let flagged = |node: i64, call: &str| {
                    json!({"bot": "calc.lead", "node": node, "call_id": call,
                        "relation": {"by": {"from": {"turn": 1}}}})
                };
                json!({"flagged": [flagged(3, "c1"), flagged(5, "c2"), flagged(7, "c3")],
                    "next_after": null})
            }
            // `c1` answered, with no flag lowered; `c2` open; `c3` unread.
            Some("relations") => match asked["nodes"][0].as_i64() {
                Some(3) => json!({"relations": [
                    {"id": 40, "kind": crate::asks::ANSWERED, "node": 3, "call_id": "c1",
                        "at": 9, "body": {"words": "Yes"}},
                    {"id": 4, "kind": crate::asks::OPENED, "node": 3, "call_id": "c1", "at": 3}],
                    "next_before": null}),
                Some(5) => json!({"relations": [
                    {"id": 6, "kind": crate::asks::OPENED, "node": 5, "call_id": "c2", "at": 5}],
                    "next_before": null}),
                _ => json!({"error": "store_failed", "detail": "no"}),
            },
            Some("relate") => {
                heard.lock().unwrap().push(asked.clone());
                json!({"relation": {}})
            }
            _ => json!({}),
        })
        .await;
        let found = candidates(&client, "calc.lead", |_| true).await.unwrap();
        assert!(found.open.is_empty());
        assert!(found.unread.contains("calc.lead"));
        let related = related.lock().unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0]["lower"], crate::asks::FLAG);
        assert_eq!(related[0]["at"], 9);
        assert_eq!(related[0]["target"], json!({"node": 3, "call_id": "c1"}));
    }

    #[tokio::test]
    async fn a_question_open_by_its_relations_is_read_whole_however_far_back() {
        // The history, oldest first: each node's turn and item; and the
        // relations on it, as the daemon lists them.
        let history: Arc<Mutex<Vec<(i64, Value)>>> = Arc::default();
        let relations: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (kept, related) = (history.clone(), relations.clone());
        let client = crate::tests::daemon_answering(move |asked| {
            let history = kept.lock().unwrap();
            match asked["op"].as_str() {
                // Newest first, a page of two at a time.
                Some("relations") => {
                    let before = asked["before"].as_i64().unwrap_or(i64::MAX);
                    let mut listed: Vec<Value> = (related.lock().unwrap().iter())
                        .filter(|relation| relation["id"].as_i64().unwrap() < before)
                        .cloned()
                        .collect();
                    listed.sort_by_key(|relation| -relation["id"].as_i64().unwrap());
                    let next = (listed.len() > 2).then(|| listed[1]["id"].clone());
                    listed.truncate(2);
                    json!({"relations": listed, "next_before": next})
                }
                Some("messages") => json!({"messages": [], "next_after": null}),
                Some(_) => {
                    let nodes: Vec<(i64, i64, Value)> = (history.iter().enumerate())
                        .map(|(at, (turn, item))| (at as i64 + 1, *turn, item.clone()))
                        .collect();
                    crate::tests::history_read(&nodes, asked).unwrap_or_default()
                }
                None => json!({}),
            }
        })
        .await;
        let call = |call: &str, question: &str| {
            let arguments = json!({"question": question, "options": [{"label": "Yes"}]});
            json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": call,
                "arguments": arguments.to_string()})
        };
        let output = |call: &str, deadline: i64| {
            json!({"type": "function_call_output", "call_id": call,
                "output": json!({"deadline_s": deadline}).to_string()})
        };
        let said = |text: &str| {
            json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]})
        };
        // Written as the daemon writes each: an ask's at its call, by its
        // turn; an answer or a close on it, at a later node.
        let relate = |kind: &str, node: i64, call: &str, turn: i64, body: Value| {
            let mut relations = relations.lock().unwrap();
            let id = relations.len() as i64 + 1;
            relations.push(
                json!({"id": id, "kind": kind, "node": node, "call_id": call,
                "at": node, "body": body, "by": {"from": {"turn": turn}}}),
            );
        };
        let add = |turn: i64, item: Value| {
            let mut history = history.lock().unwrap();
            history.push((turn, item));
            history.len() as i64
        };
        // Asked first of all, a thousand entries back: open, with the
        // deadline its result says.
        let first = add(1, call("a1", "Ship it?"));
        add(1, output("a1", 1234));
        relate(crate::asks::OPENED, first, "a1", 1, Value::Null);
        for turn in 2..1000 {
            add(turn, said("working"));
        }
        // Ten asked and closed, each opened again after by a late write,
        // as a backfill run again may: closed whatever the order.
        for n in 0..10 {
            let turn = 1000 + n;
            let id = format!("old{n}");
            let at = add(turn, call(&id, "Old?"));
            add(turn, output(&id, 1));
            relate(crate::asks::OPENED, at, &id, turn, Value::Null);
            relate(
                crate::asks::CLOSED,
                at,
                &id,
                turn,
                json!({"outcome": "withdrawn", "note": "moot"}),
            );
            relate(crate::asks::OPENED, at, &id, turn, Value::Null);
        }
        // One the person answered, and one asked last, still open.
        let answered = add(2000, call("a2", "Tag it?"));
        add(2000, output("a2", 1));
        relate(crate::asks::OPENED, answered, "a2", 2000, Value::Null);
        relate(
            crate::asks::ANSWERED,
            answered,
            "a2",
            2001,
            json!({"words": "Yes"}),
        );
        let last = add(2002, call("a3", "Merge it?"));
        add(2002, said("meanwhile"));
        add(2002, output("a3", 99));
        relate(crate::asks::OPENED, last, "a3", 2002, Value::Null);
        let read = scan(&client, "p.lead").await.unwrap();
        let open: Vec<(&str, &str, Option<i64>, Option<i64>)> = (read.asks.iter())
            .map(|ask| {
                (
                    ask.id.as_str(),
                    ask.question.as_str(),
                    ask.node,
                    ask.deadline,
                )
            })
            .collect();
        let (one, three) = (crate::asks::id(1, "a1"), crate::asks::id(2002, "a3"));
        assert_eq!(
            open,
            [
                (one.as_str(), "Ship it?", Some(first), Some(1234)),
                (three.as_str(), "Merge it?", Some(last), Some(99)),
            ]
        );
        assert_eq!(read.in_line, Some(Vec::new()));
        // Closed by the agent: open no more.
        relate(
            crate::asks::CLOSED,
            first,
            "a1",
            2003,
            json!({"outcome": "answered", "option": 0, "note": "said yes"}),
        );
        let read = scan(&client, "p.lead").await.unwrap();
        assert_eq!(read.asks.len(), 1);
        assert_eq!(read.asks[0].id, three);
    }

    #[tokio::test]
    async fn a_fork_reads_a_script_step_question_at_the_result_it_holds() {
        // A fork's history: the script's call, a reply, and its result,
        // with the step that asked kept there. The fork holds the source's
        // turn 7 but not as its own, so a read by turn is refused; items
        // come back one at a time, as large ones do.
        let script = json!({"type": "function_call", "name": "script", "call_id": "s1",
            "arguments": "{}"});
        let said = json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "running"}]});
        let ended = json!({"type": "function_call_output", "call_id": "s1", "output": "done"});
        let history = [(1, 7, script), (2, 7, said), (3, 7, ended)];
        let arguments = json!({"question": "Ship it?", "options": [{"label": "Yes"}]});
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("relations") => json!({"relations": [
                {"id": 1, "kind": crate::asks::OPENED, "node": 1, "call_id": "s1/1", "at": 1,
                 "by": {"from": {"bot": "p.lead", "turn": 7}}}], "next_before": null}),
            Some("messages") => json!({"messages": [], "next_after": null}),
            Some("step_calls") if asked["node"] == 3 => json!({"steps": [
                {"id": 1, "call_id": "s1/1", "name": crate::asks::TOOL,
                 "arguments": arguments.to_string()}], "next_after": null}),
            Some("step_calls") => json!({"error": {"code": "turn_not_found", "message": ""}}),
            Some("history_items") => {
                let first = &asked["nodes"][0];
                let (node, _, item) = (history.iter()).find(|(node, ..)| first == node).unwrap();
                json!({"items": [{"node": node, "item": item, "stepped": ["s1"]}]})
            }
            _ => crate::tests::history_read(&history, asked).unwrap_or_default(),
        })
        .await;
        let read = scan(&client, "p.lead.fork").await.unwrap();
        let open: Vec<(&str, Option<i64>)> = (read.asks.iter())
            .map(|ask| (ask.question.as_str(), ask.node))
            .collect();
        assert_eq!(open, [("Ship it?", Some(3))]);
    }

    #[tokio::test]
    async fn a_question_and_its_result_are_read_however_far_after_and_before_the_next_turn() {
        let call = |call: &str| {
            let arguments = json!({"question": "Ship it?", "options": [{"label": "Yes"}]});
            json!({"type": "function_call", "name": crate::asks::TOOL, "call_id": call,
                "arguments": arguments.to_string()})
        };
        let output = |call: &str, deadline: i64| {
            json!({"type": "function_call_output", "call_id": call,
                "output": json!({"deadline_s": deadline}).to_string()})
        };
        let said = json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "working"}]});
        // One asked a hundred nodes before its result; one whose result
        // the next turn follows at once.
        let mut history = vec![(1, 1, call("a1"))];
        history.extend((2..=100).map(|node| (node, 1, said.clone())));
        history.extend([
            (101, 1, output("a1", 11)),
            (102, 2, call("a2")),
            (103, 2, output("a2", 22)),
            (104, 3, said.clone()),
            // A switch of family split one entry in two: its text, where
            // the relation is kept, then its call.
            (105, 4, said.clone()),
            (106, 4, call("a3")),
            (107, 4, output("a3", 33)),
        ]);
        let client = crate::tests::daemon_answering(move |asked| match asked["op"].as_str() {
            Some("relations") => json!({"relations": [
                {"id": 1, "kind": crate::asks::OPENED, "node": 1, "call_id": "a1", "at": 1,
                 "by": {"from": {"bot": "p.lead", "turn": 1}}},
                {"id": 2, "kind": crate::asks::OPENED, "node": 102, "call_id": "a2", "at": 102,
                 "by": {"from": {"bot": "p.lead", "turn": 2}}},
                {"id": 3, "kind": crate::asks::OPENED, "node": 105, "call_id": "a3", "at": 105,
                 "by": {"from": {"bot": "p.lead", "turn": 4}}}], "next_before": null}),
            Some("messages") => json!({"messages": [], "next_after": null}),
            // The oldest after the floor, listed newest first, as the
            // daemon lists them.
            Some("history_nodes") => {
                let floor = asked["min_node"].as_i64().unwrap();
                let limit = asked["limit"].as_u64().unwrap() as usize;
                let mut nodes: Vec<Value> = (history.iter())
                    .filter(|(node, ..)| *node >= floor)
                    .take(limit)
                    .map(|(node, turn, _)| json!({"node": node, "turn": turn}))
                    .collect();
                nodes.reverse();
                json!({"nodes": nodes, "next_from": null})
            }
            _ => crate::tests::history_read(&history, asked).unwrap_or_default(),
        })
        .await;
        let read = scan(&client, "p.lead").await.unwrap();
        let read: Vec<(Option<i64>, Option<i64>)> = (read.asks.iter())
            .map(|ask| (ask.node, ask.deadline))
            .collect();
        assert_eq!(
            read,
            [
                (Some(1), Some(11)),
                (Some(102), Some(22)),
                (Some(105), Some(33))
            ]
        );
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
    fn a_completed_call_does_not_keep_its_settled_question_waiting() {
        let mut needs = Needs::default();
        let bot = "p.fix";
        needs.event(&event(bot, 6, "tool_started", ask("q", "Ship it?")));
        needs.event(&event(bot, 6, "tool_completed", json!({"call_id":"q"})));
        needs.due();
        needs.asked(bot, vec![whole_at("Ship it?", 7, "q")]);
        needs.event(&answer_queued(bot, 40, 7, "q"));
        assert!(!needs.waits(bot));
        needs.event(&event(
            bot,
            6,
            "related",
            json!({"kind":"answer","node":7,"call_id":"q","body":{"words":"Yes"}}),
        ));
        assert!(!needs.waits(bot) && !needs.answering(bot));
        assert!(needs.due().is_empty());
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
        // A question put that is held says nothing new; one not held, as
        // a backfill puts one asked before relations were kept, is read.
        needs.event(&related(
            "p.fix",
            json!({"kind": "opened", "node": 5, "call_id": "c"}),
        ));
        assert!(needs.due().is_empty(), "held already");
        needs.event(&related(
            "p.fix",
            json!({"kind": "opened", "node": 2, "call_id": "old"}),
        ));
        assert_eq!(needs.due(), vec![("p.fix".to_owned(), None)]);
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
                ..Default::default()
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
