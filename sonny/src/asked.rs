//! The questions a lead's agents asked lately, newest first, each with
//! where it stands, so an agent about to ask sees whether one of them
//! asked it already or the person settled it: the `ask` tool called with
//! no question ([`served`]), and `sonny ask list`. The agent reads and
//! decides; nothing here matches wording.
//!
//! The tree is the lead the calling agent's line leads to and every agent
//! made under it (`--all`: every agent). Which of them asked what this week,
//! and where each question stands, the store's ask relations say
//! ([`crate::needs::taken_since`]): one paged read back to the week's
//! start, whatever the number of agents. Which hold a question open now,
//! whatever its age, the flags that mark them open say, as the window
//! reads them ([`crate::needs::flagged`]). Only the questions listed are
//! read whole, each at its call. The tool lists every question of the
//! week, `sonny ask list` alone the newest [`LISTED`], and both with
//! `open` every one still open. One question read by its ID is read at
//! its own call, whatever its age: the ID names the turn, so the agent,
//! that asked it.
use crate::asks::{Ask, State};
use crate::needs::Taken;
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

/// How many questions one call lists.
const LISTED: usize = 20;
/// How far back "lately" goes.
const LATELY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// A question found, with the agent that asked it and where.
#[derive(Debug, Clone)]
pub struct Found {
    pub bot: String,
    /// The node that put it, which orders questions across agents.
    pub node: i64,
    pub written_ms: Option<i64>,
    pub ask: Ask,
    pub state: State,
}

/// What `sonny ask list` was asked.
#[derive(Debug, Default, PartialEq)]
struct Asking {
    all: bool,
    before: Option<i64>,
    json: bool,
    /// Only the questions still open, every one of them, whatever its age.
    open: bool,
}

fn parse(args: &[String]) -> Result<Asking, String> {
    let mut asking = Asking::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--all" => asking.all = true,
            "--json" => asking.json = true,
            "--open" => asking.open = true,
            "--before" => {
                let node = args.next().and_then(|n| n.parse::<i64>().ok());
                asking.before = Some(node.ok_or("--before takes the number a list ended at")?);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(asking)
}

const USAGE: &str = "usage: sonny ask list [--all] [--open] [--before NODE] [--json]";

/// `sonny ask list`, run from an agent's shell (or, outside one, for
/// every agent).
pub fn cli(args: &[String]) -> i32 {
    let asking = match parse(args) {
        Ok(asking) => asking,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return 2;
        }
    };
    let caller = std::env::var("AGENT_BOT").ok().filter(|b| !b.is_empty());
    let listed = crate::trigger::runtime()
        .and_then(|runtime| runtime.block_on(list(caller.as_deref(), &asking)));
    match listed {
        Ok((found, next)) if asking.json => {
            let asks: Vec<Value> = found.iter().map(to_json).collect();
            println!("{}", json!({"asks": asks, "next_before": next}));
            0
        }
        Ok((found, next)) => {
            print!("{}", text(&found, next, &asking));
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

async fn list(caller: Option<&str>, asking: &Asking) -> Result<(Vec<Found>, Option<i64>), String> {
    let daemon = crate::trigger::Daemon::current()?;
    let socket = daemon.socket()?;
    let client = crate::trigger::connect(&socket, &daemon).await?;
    let kept = match asking.open {
        true => Kept::OPEN,
        false => Kept::NEWEST,
    };
    match (caller, asking.all) {
        (Some(caller), false) => {
            let tree = tree(&client, caller).await?;
            newest(&client, |bot| tree.contains(bot), asking.before, kept).await
        }
        _ => newest(&client, |_| true, asking.before, kept).await,
    }
}

/// What a list keeps of the questions it reads.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    /// The most it lists, the newest, with where a next list starts; none
    /// lists every one, from one read of the week.
    most: Option<usize>,
    /// Only those still open.
    open: bool,
}

impl Kept {
    const NEWEST: Kept = Kept {
        most: Some(LISTED),
        open: false,
    };
    const EVERY: Kept = Kept {
        most: None,
        open: false,
    };
    const OPEN: Kept = Kept {
        most: None,
        open: true,
    };
}

/// The answer to an `ask` call with no question, from `caller`: the
/// questions its lead's agents asked this week, a line each, newest
/// first, as every tool that lists pages them ([`crate::served::paged`]),
/// or with `open` those still open, whatever their age; `read` one whole,
/// as `--json` gives it, whatever its age.
pub async fn served(client: &Client, caller: &str, arguments: &Value) -> Result<Value, String> {
    if let Some(id) = arguments["read"].as_str().map(str::trim) {
        let found = (read(client, caller, id).await?)
            .ok_or_else(|| format!("no question {id} by your lead's agents"))?;
        return Ok(to_json(&found));
    }
    let tree = tree(client, caller).await?;
    let kept = match arguments["open"] == true {
        true => Kept::OPEN,
        false => Kept::EVERY,
    };
    let (found, _) = newest(client, |bot| tree.contains(bot), None, kept).await?;
    let now = now_ms();
    let lines = found.iter().map(|found| line(found, now)).collect();
    let from = arguments["from"].as_u64().unwrap_or(0) as usize;
    let mut said = json!({});
    crate::served::paged(&mut said, "asks", lines, from, crate::served::PAGE_BYTES);
    Ok(said)
}

/// Question `id` when an agent of `caller`'s lead's tree asked it,
/// whatever its age: the ID names the turn that asked it, so its agent,
/// and it is read at its call alone.
async fn read(client: &Client, caller: &str, id: &str) -> Result<Option<Found>, String> {
    let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
    let Some(asker) = crate::asks::asker(client, id).await.map_err(failed)? else {
        return Ok(None);
    };
    let root = lead(client, caller).await?;
    let line = makers(client, &asker, |at| at["bot_id"] == root["bot_id"]).await?;
    if line.last().is_none_or(|at| at["bot_id"] != root["bot_id"]) {
        return Ok(None);
    }
    let put = crate::asks::put(client, &asker, id).await.map_err(failed)?;
    let Some((ask, state, node, written_ms)) = put else {
        return Ok(None);
    };
    Ok(Some(Found {
        bot: asker,
        node,
        written_ms,
        ask,
        state,
    }))
}

/// The most of where a question stands that its line says: `read` says
/// the rest.
const STANDS_CHARS: usize = 160;

/// A question's line in the tool's list: its ID, the agent that asked it,
/// how long ago, where it stands and the question.
fn line(found: &Found, now: i64) -> Value {
    let stands = crate::lookout::sources::cut(&stands(found), STANDS_CHARS);
    json!({"id": found.ask.id, "bot": found.bot, "asked": found.written_ms.map(|ms| ago(ms, now)),
        "stands": stands, "question": found.ask.question})
}

/// `bot`'s record and those of its makers, each the agent that made the
/// one before, up to the first `last` takes or the top of its line. A
/// maker is followed by the identity it made with, not another of its
/// name: the line ends at one the daemon gave that name since.
pub async fn makers(
    client: &Client,
    bot: &str,
    last: impl Fn(&Value) -> bool,
) -> Result<Vec<Value>, String> {
    let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
    let mut record = (client.request("inspect", json!({"bot": bot})).await).map_err(failed)?;
    record["name"] = json!(bot);
    let mut makers = vec![record];
    while makers.len() < 256
        && let Some(at) = makers.last()
        && !last(at)
        && let Some(maker) = at["created_by"].as_str().map(str::to_owned)
        && let Ok(mut made_it) = client
            .request(
                "inspect",
                json!({"bot": maker, "bot_id": at["created_by_id"]}),
            )
            .await
    {
        made_it["name"] = json!(maker);
        makers.push(made_it);
    }
    Ok(makers)
}

/// The lead `caller`'s line leads to, or the caller when none does: the
/// top of its tree.
pub(crate) async fn lead(client: &Client, caller: &str) -> Result<Value, String> {
    let lead = |at: &Value| crate::project::is_lead(at["name"].as_str().unwrap_or_default());
    let makers = makers(client, caller, lead).await?;
    let maker = |at: &Value| {
        (makers.iter())
            .find(|m| m["name"] == at["created_by"])
            .cloned()
    };
    Ok(crate::declared::lead_by(&makers[0], maker).unwrap_or_else(|| makers[0].clone()))
}

/// The agents of `caller`'s lead's tree: the lead its line leads to, or
/// the caller when none does, and every agent made under it.
async fn tree(client: &Client, caller: &str) -> Result<HashSet<String>, String> {
    let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
    let root = lead(client, caller).await?;
    let mut bots = vec![root];
    let mut at = 0;
    while at < bots.len() {
        let Some(maker) = bots[at]["bot_id"].as_i64() else {
            at += 1;
            continue;
        };
        let mut after = Value::Null;
        loop {
            let page = client
                .request(
                    "bots",
                    json!({"after": after, "limit": 256, "created_by_id": maker}),
                )
                .await
                .map_err(failed)?;
            bots.extend(page["bots"].as_array().cloned().unwrap_or_default());
            after = page["next_after"].clone();
            if after.is_null() {
                break;
            }
        }
        at += 1;
    }
    Ok((bots.iter())
        .filter_map(|bot| bot["name"].as_str().map(str::to_owned))
        .collect())
}

/// The questions the agents `wanted` keeps put this week before node
/// `before`, newest first, as `kept_as` keeps them (those open, whatever
/// their age), and where a next list starts when there may be more: from
/// the store's ask relations, or its open flags, each question read whole
/// at its call only when it is listed.
async fn newest(
    client: &Client,
    wanted: impl Fn(&str) -> bool,
    before: Option<i64>,
    kept_as: Kept,
) -> Result<(Vec<Found>, Option<i64>), String> {
    let (taken, since) = match kept_as.open {
        true => (open_now(client, &wanted).await?, i64::MIN),
        false => {
            let since = now_ms() - LATELY_MS;
            (week(client, &wanted, since).await?, since)
        }
    };
    let mut taken: Vec<Taken> = (taken.into_iter())
        .filter(|taken| before.is_none_or(|before| taken.node < before))
        .filter(|taken| !kept_as.open || taken.settled.is_none())
        .collect();
    taken.sort_by(|a, b| {
        (b.node.cmp(&a.node))
            .then(a.relation.cmp(&b.relation))
            .then(a.call.cmp(&b.call))
    });
    let mut kept: Vec<Found> = Vec::new();
    let mut rest = taken.as_slice();
    while !rest.is_empty() && kept_as.most.is_none_or(|most| kept.len() < most) {
        // A node's questions stay together, as the next list starts
        // before a node: an Anthropic message holds every call it made.
        let mut cut = (kept_as.most.map_or(rest.len(), |most| most - kept.len())).min(rest.len());
        while cut < rest.len() && rest[cut].node == rest[cut - 1].node {
            cut += 1;
        }
        kept.extend(whole(client, &rest[..cut], since).await?);
        rest = &rest[cut..];
    }
    // Open by its relations, a question may have an answer waiting in its
    // agent's line: every line is read once, when any is open.
    if kept.iter().any(|found| found.state == State::Open) {
        let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
        let lines = crate::asks::in_lines(client, "*").await.map_err(failed)?;
        for found in kept.iter_mut().filter(|found| found.state == State::Open) {
            let at = crate::asks::Ask {
                node: Some(found.node),
                ..found.ask.clone()
            };
            let mut waits = lines.iter().filter(|(bot, _)| *bot == found.bot);
            if let Some((_, answer)) = waits.find(|(_, answer)| answer.answers(&at)) {
                found.state = answer.state();
            }
        }
    }
    if kept_as.open {
        kept.retain(|found| found.state == State::Open);
    }
    let next = (!rest.is_empty())
        .then(|| kept.last().map(|found| found.node))
        .flatten();
    Ok((kept, next))
}

/// The questions the agents `wanted` keeps put since `since`, each where
/// its asker's relations say it stands.
async fn week(
    client: &Client,
    wanted: impl Fn(&str) -> bool,
    since: i64,
) -> Result<Vec<Taken>, String> {
    // Every question of the week has its `opened` relation written since;
    // one written since about an older question (the store's raising of
    // its flags, once) is left out by its call's own time ([`whole`]).
    let taken = crate::needs::taken_since(client, "*", since)
        .await
        .ok_or("ask_list_unread: the store's ask relations could not be read")?;
    // A question a fork shares with its source is its asker's, as answered
    // there (a fork may hold it open still): its oldest `opened` relation,
    // the asker's copy listed before its forks', though a fork may have one
    // of its own written since.
    let mut asked: HashMap<(i64, i64, String), Taken> = HashMap::new();
    for taken in taken.into_iter().filter(|taken| wanted(&taken.bot)) {
        match asked.entry((taken.node, taken.turn, taken.call.clone())) {
            Entry::Occupied(mut kept) if taken.relation < kept.get().relation => {
                kept.insert(taken);
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(new) => {
                new.insert(taken);
            }
        }
    }
    Ok(asked.into_values().collect())
}

/// The questions the agents `wanted` keeps hold open now, whatever their
/// age, by the flags that mark them open, as the window reads them
/// ([`crate::needs::flagged`]). A fork's copy of a question it shares with
/// its source stays flagged when the source settles it, so each is its
/// asker's alone, as the week's list keeps it; one copy's when the list
/// leaves its asker out.
async fn open_now(client: &Client, wanted: impl Fn(&str) -> bool) -> Result<Vec<Taken>, String> {
    let flagged = crate::needs::flagged(client, "*", &wanted)
        .await
        .ok_or("ask_list_unread: the store's open questions could not be read")?;
    let mut held: HashMap<(i64, i64, String), Vec<String>> = HashMap::new();
    for (bot, open) in flagged {
        for (node, call, turn) in open {
            held.entry((node, turn, call))
                .or_default()
                .push(bot.clone());
        }
    }
    let held: Vec<_> = held.into_iter().collect();
    let askers = crate::needs::together((held.iter()).map(|((_, turn, call), _)| async move {
        crate::asks::asker(client, &crate::asks::id(*turn, call)).await
    }))
    .await;
    let mut taken = Vec::new();
    for (((node, turn, call), bots), asker) in held.into_iter().zip(askers) {
        let asker = asker.map_err(|e| format!("ask_list_unread: {e}"))?;
        let bot = match asker.filter(|asker| wanted(asker)) {
            Some(asker) if bots.contains(&asker) => asker,
            Some(_) => continue,
            None => bots.into_iter().min().unwrap_or_default(),
        };
        taken.push(Taken {
            bot,
            relation: 0,
            node,
            call,
            turn,
            written_ms: None,
            settled: None,
        });
    }
    Ok(taken)
}

/// The questions `taken` put since `since`, each read whole at its call,
/// in their order, as old as its call's entry; none of an agent the daemon
/// no longer has (`bot_not_found`), as one deleted after the relations
/// were read.
async fn whole(client: &Client, taken: &[Taken], since: i64) -> Result<Vec<Found>, String> {
    let mut by_bot: HashMap<&str, Vec<&Taken>> = HashMap::new();
    for taken in taken {
        by_bot.entry(&taken.bot).or_default().push(taken);
    }
    let read = crate::needs::together(
        by_bot
            .into_iter()
            .map(|(bot, taken)| async move { (bot, questions(client, bot, &taken).await) }),
    )
    .await;
    let (mut asks, mut written) = (HashMap::new(), HashMap::new());
    for (bot, read) in read {
        let Some(read) = read else {
            match client.request("inspect", json!({"bot": bot})).await {
                Err(error) if error.code == "bot_not_found" => continue,
                _ => {
                    return Err(format!(
                        "ask_list_unread: {bot}'s questions could not be read"
                    ));
                }
            }
        };
        let (read, times) = read;
        asks.extend(read.into_iter().map(|ask| ((bot, ask.id.clone()), ask)));
        written.extend(times.into_iter().map(|(node, ms)| ((bot, node), ms)));
    }
    Ok((taken.iter())
        .filter_map(|taken| {
            let ask =
                asks.remove(&(taken.bot.as_str(), crate::asks::id(taken.turn, &taken.call)))?;
            let written_ms =
                (written.get(&(taken.bot.as_str(), taken.node)).copied()).or(taken.written_ms);
            Some(Found {
                bot: taken.bot.clone(),
                node: taken.node,
                written_ms,
                ask,
                state: taken.settled.clone().unwrap_or(State::Open),
            })
        })
        .filter(|found| found.written_ms.is_none_or(|ms| ms >= since))
        .collect())
}

/// The questions `taken`, all `bot`'s, put: a call the model made read at
/// its entry alone, as a list shows nothing its result says; a script's
/// step, or a call its entry does not hold, as the window reads it
/// ([`crate::needs::asks_at`]); with when each call's entry was written,
/// by node. None when a read failed.
async fn questions(
    client: &Client,
    bot: &str,
    taken: &[&Taken],
) -> Option<(Vec<Ask>, HashMap<i64, i64>)> {
    let mut nodes: Vec<i64> = taken.iter().map(|taken| taken.node).collect();
    nodes.dedup();
    let mut entries = HashMap::new();
    let mut rest = nodes.as_slice();
    while !rest.is_empty() {
        let asked = &rest[..rest.len().min(crate::HISTORY_NODES)];
        let read =
            (crate::history_items(client, json!({"bot": bot, "nodes": asked})).await).ok()?;
        // Fewer than asked when they are large; at least one.
        let read = read["items"].as_array().filter(|read| !read.is_empty())?;
        rest = &rest[read.len().min(rest.len())..];
        entries.extend(
            read.iter()
                .filter_map(|entry| Some((entry["node"].as_i64()?, entry.clone()))),
        );
    }
    let mut asks = Vec::new();
    let mut elsewhere = Vec::new();
    for taken in taken {
        let made = (entries
            .get(&taken.node)
            .map(|entry| crate::responses(&entry["item"])))
        .and_then(|items| {
            items.into_iter().find(|item| {
                item["type"] == "function_call"
                    && item["call_id"] == taken.call
                    && item["name"] == crate::asks::TOOL
            })
        });
        let ask = (made.as_ref())
            .and_then(|made| serde_json::from_str::<Value>(made["arguments"].as_str()?).ok())
            .and_then(|arguments| {
                crate::asks::call(&crate::asks::id(taken.turn, &taken.call), &arguments)
            });
        match ask {
            Some(ask) => asks.push(Ask {
                node: Some(taken.node),
                ..ask
            }),
            None => elsewhere.push((taken.node, taken.call.clone(), taken.turn)),
        }
    }
    if !elsewhere.is_empty() {
        asks.extend(crate::needs::asks_at(client, bot, elsewhere).await?);
    }
    let written = (entries.iter())
        .filter_map(|(node, entry)| Some((*node, entry["written_ms"].as_i64()?)))
        .collect();
    Some((asks, written))
}

/// Where `found`'s question stands, in words: what an agent weighs.
fn stands(found: &Found) -> String {
    let label = |option: usize| (found.ask.options.get(option)).map(|choice| choice.label.clone());
    match &found.state {
        State::Open => "open".into(),
        State::Answered(answer) => format!("answered: {answer}"),
        State::InLine(answer) => format!("answered, not read yet: {answer}"),
        State::Recorded { option, note } => {
            let going = option.and_then(label).map(|l| format!(", going with {l}"));
            format!(
                "answered in their words{}: {note}",
                going.unwrap_or_default()
            )
        }
        State::Withdrawn(note) => format!("withdrawn: {note}"),
    }
}

/// How long ago `ms` was, in its largest unit.
fn ago(ms: i64, now: i64) -> String {
    let minutes = (now - ms).max(0) / 60_000;
    match minutes {
        0 => "now".into(),
        m if m < 60 => format!("{m}m ago"),
        m if m < 48 * 60 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / (24 * 60)),
    }
}

fn now_ms() -> i64 {
    (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH))
        .map_or(0, |d| d.as_millis() as i64)
}

/// The list as an agent reads it: per question its agent, ID, age and
/// where it stands, then the question and its options.
fn text(found: &[Found], next: Option<i64>, asking: &Asking) -> String {
    if found.is_empty() && asking.open {
        return "No open questions.\n".into();
    }
    if found.is_empty() {
        return "No questions asked lately.\n".into();
    }
    let now = now_ms();
    let mut out = String::new();
    for found in found {
        let when = found.written_ms.map(|ms| format!("  {}", ago(ms, now)));
        out += &format!(
            "{}  {}{}  {}\n  {}\n",
            found.bot,
            found.ask.id,
            when.unwrap_or_default(),
            stands(found),
            found.ask.question
        );
        if !found.ask.options.is_empty() {
            let options: Vec<String> = (found.ask.options.iter().enumerate())
                .map(|(at, choice)| format!("{} {}", at + 1, choice.label))
                .collect();
            let recommended = found
                .ask
                .recommended
                .map(|r| format!(" (recommends {})", r + 1));
            out += &format!(
                "  {}{}\n",
                options.join(" · "),
                recommended.unwrap_or_default()
            );
        }
        // A yes covers that action, target and revision alone.
        if let Some(covers) = &found.ask.covers {
            out += &format!("  covers: {}\n", covers.line());
        }
    }
    if let Some(next) = next {
        let all = if asking.all { " --all" } else { "" };
        out += &format!("More: sonny ask list{all} --before {next}\n");
    }
    out
}

fn to_json(found: &Found) -> Value {
    let (state, detail) = match &found.state {
        State::Open => ("open", json!({})),
        State::Answered(answer) => ("answered", json!({"answer": answer})),
        State::InLine(answer) => ("answered", json!({"answer": answer, "unread": true})),
        State::Recorded { option, note } => (
            "answered",
            json!({"in_their_words": true, "option": option.map(|o| o + 1), "note": note}),
        ),
        State::Withdrawn(note) => ("withdrawn", json!({"note": note})),
    };
    let mut asked = json!({
        "bot": found.bot,
        "id": found.ask.id,
        "node": found.node,
        "written_ms": found.written_ms,
        "question": found.ask.question,
        "why": found.ask.why,
        "options": (found.ask.options.iter())
            .map(|choice| json!({"label": choice.label, "explanation": choice.explanation}))
            .collect::<Vec<_>>(),
        "recommended": found.ask.recommended.map(|r| r + 1),
        "covers": found.ask.covers.as_ref().map(|covers| json!({"action": covers.action,
            "target": covers.target, "revision": covers.revision})),
        "state": state,
    });
    if let (Some(asked), Some(detail)) = (asked.as_object_mut(), detail.as_object()) {
        asked.extend(detail.clone());
    }
    asked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asks::Choice;

    fn found(bot: &str, node: i64, state: State) -> Found {
        let choice = |label: &str| Choice {
            label: label.into(),
            explanation: String::new(),
        };
        Found {
            bot: bot.into(),
            node,
            written_ms: Some(now_ms() - 3 * 3_600_000),
            ask: Ask {
                id: format!("ask:{node}/c1"),
                question: "Bump the major version?".into(),
                options: vec![choice("Bump it"), choice("Keep 0.x")],
                recommended: Some(0),
                why: String::new(),
                unanswered: None,
                deadline: None,
                covers: None,
                task: None,
                node: None,
            },
            state,
        }
    }

    /// A helper's tree is its lead's: up through its makers by the ids
    /// they made it with, then every agent made under the lead.
    #[tokio::test]
    async fn a_helpers_tree_is_its_leads_whole() {
        let client = crate::tests::daemon_answering(|request| {
            let bot = |name: &str, id: i64, by: Option<(&str, i64)>| {
                json!({"bot_id": id, "name": name, "created_by": by.map(|(b, _)| b),
                    "created_by_id": by.map(|(_, i)| i)})
            };
            match (request["op"].as_str(), request["bot"].as_str()) {
                (Some("inspect"), Some("shop.check")) => bot("x", 3, Some(("shop.fix", 2))),
                (Some("inspect"), Some("shop.fix")) => bot("x", 2, Some(("shop.lead", 1))),
                (Some("inspect"), Some("shop.lead")) => bot("x", 1, None),
                (Some("bots"), _) => match request["created_by_id"].as_i64() {
                    Some(1) => json!({"bots": [bot("shop.fix", 2, Some(("shop.lead", 1))),
                        bot("shop.docs", 4, Some(("shop.lead", 1)))], "next_after": null}),
                    Some(2) => json!({"bots": [bot("shop.check", 3, Some(("shop.fix", 2)))],
                        "next_after": null}),
                    _ => json!({"bots": [], "next_after": null}),
                },
                _ => json!({}),
            }
        })
        .await;
        let mut names: Vec<String> = tree(&client, "shop.check")
            .await
            .unwrap()
            .into_iter()
            .collect();
        names.sort();
        assert_eq!(names, ["shop.check", "shop.docs", "shop.fix", "shop.lead"]);
    }

    #[test]
    fn a_list_says_who_asked_what_and_where_it_stands() {
        let listed = [
            found("calc.fix", 12, State::Open),
            found(
                "calc.lead",
                9,
                State::Recorded {
                    option: Some(1),
                    note: "they said keep it".into(),
                },
            ),
            found("calc.lead", 7, State::Withdrawn("no longer needed".into())),
        ];
        let text = text(&listed, Some(7), &Asking::default());
        assert!(text.starts_with("calc.fix  ask:12/c1  3h ago  open\n  Bump the major version?\n  1 Bump it · 2 Keep 0.x (recommends 1)\n"), "{text}");
        assert!(text.contains("calc.lead  ask:9/c1  3h ago  answered in their words, going with Keep 0.x: they said keep it\n"), "{text}");
        assert!(text.contains("withdrawn: no longer needed\n"), "{text}");
        assert!(
            text.ends_with("More: sonny ask list --before 7\n"),
            "{text}"
        );
        assert_eq!(text_of_none(), "No questions asked lately.\n");
        let asked = to_json(&listed[1]);
        assert_eq!(asked["state"], "answered");
        assert_eq!(asked["in_their_words"], true);
        assert_eq!(asked["option"], 2);
        assert_eq!(asked["recommended"], 1);
        // A list of every agent goes on as one; a yes says what it covers.
        assert!(
            super::text(
                &listed,
                Some(7),
                &Asking {
                    all: true,
                    ..Asking::default()
                }
            )
            .ends_with("More: sonny ask list --all --before 7\n")
        );
        let mut approving = found("calc.fix", 12, State::Answered("Bump it".into()));
        approving.ask.covers = Some(crate::asks::Covers {
            action: "merge".into(),
            target: "calc#4".into(),
            revision: Some("3f2a9c1".into()),
        });
        let shown = super::text(std::slice::from_ref(&approving), None, &Asking::default());
        assert!(
            shown.contains("  covers: merge · calc#4 · at 3f2a9c1\n"),
            "{shown}"
        );
        assert_eq!(
            to_json(&approving)["covers"],
            json!({"action": "merge", "target": "calc#4", "revision": "3f2a9c1"})
        );
    }

    /// An entry held, by node and turn.
    type Held = (i64, i64, Value);

    /// A stand-in daemon holding `histories`: per agent its record and its
    /// entries by node, newest first, each with its turn.
    async fn daemon_holding(histories: Vec<(Value, Vec<Held>)>) -> std::sync::Arc<Client> {
        daemon_relating(histories).await.0
    }

    /// The relations a stand-in daemon was asked to write, each as its
    /// `relate` request.
    type Relates = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    /// [`daemon_holding`], which writes the relations it is asked to on
    /// the entries they are about, and keeps each request.
    async fn daemon_relating(
        histories: Vec<(Value, Vec<Held>)>,
    ) -> (std::sync::Arc<Client>, Relates) {
        let relates = Relates::default();
        let kept = relates.clone();
        let relations = relations_of(&histories);
        let answer = move |request: &Value| {
            let held = (histories.iter()).find(|(bot, _)| bot["name"] == request["bot"]);
            // An agent whose history the daemon refuses with `refuses`, as
            // one deleted after the list was read answers.
            let reading = matches!(
                request["op"].as_str(),
                Some("history_nodes" | "history_items" | "inspect")
            );
            if let Some((bot, _)) = held.filter(|(bot, _)| reading && bot["refuses"].is_string()) {
                return json!({"error": bot["refuses"], "detail": request["bot"]});
            }
            match request["op"].as_str() {
                // One that holds another identity than asked is not found.
                Some("inspect") => match held {
                    Some((bot, _))
                        if request["bot_id"].is_null() || request["bot_id"] == bot["bot_id"] =>
                    {
                        bot.clone()
                    }
                    Some(_) => json!({"error": "bot_not_found", "detail": request["bot"]}),
                    None => json!({}),
                },
                // The agents one made, when asked for those.
                Some("bots") => {
                    let made = |bot: &Value| {
                        request["created_by_id"].is_null()
                            || bot["created_by_id"] == request["created_by_id"]
                    };
                    let bots: Vec<Value> = (histories.iter())
                        .map(|(bot, _)| bot.clone())
                        .filter(made)
                        .collect();
                    json!({"bots": bots, "next_after": null})
                }
                Some("history_nodes") => {
                    let least = request["min_node"].as_i64().unwrap_or(0);
                    let mut nodes: Vec<Value> =
                        (held.map(|(_, h)| h.as_slice()).unwrap_or_default())
                            .iter()
                            .filter(|(node, ..)| *node >= least)
                            .map(|(node, turn, entry)| {
                                json!({"node": node, "turn": turn,
                            "written_ms": entry["written_ms"].as_i64().unwrap_or_else(now_ms)})
                            })
                            .collect();
                    if request["oldest_first"] == true {
                        nodes.reverse();
                    }
                    json!({"nodes": nodes, "next_from": null})
                }
                // The message that opened turn `after` + 1, as its first
                // node holds it: of one agent, or of any (`*`).
                Some("messages") if request["waiting"] == true => {
                    let waiting: Vec<Value> = (histories.iter())
                        .filter(|(bot, _)| request["bot"] == "*" || bot["name"] == request["bot"])
                        .flat_map(|(bot, _)| bot["waiting"].as_array().cloned().unwrap_or_default())
                        .collect();
                    json!({"messages": waiting, "next_after": null})
                }
                Some("messages") => {
                    let turn = request["after"].as_i64().unwrap_or(0) + 1;
                    let opened = (histories.iter())
                        .filter(|(bot, _)| request["bot"] == "*" || bot["name"] == request["bot"])
                        .find_map(|(bot, held)| {
                            // A fork's history shares its source's to
                            // `upto`, whose messages are the source's.
                            let shared = bot["upto"].as_i64().unwrap_or(i64::MIN);
                            let first =
                                (held.iter()).filter(|(node, at, _)| *at == turn && *node > shared);
                            let node = first.map(|(node, ..)| *node).min()?;
                            Some(json!({"message": turn, "bot": bot["name"], "node": node}))
                        });
                    json!({"messages": opened.into_iter().collect::<Vec<_>>(), "next": null})
                }
                Some("relate") => {
                    kept.lock().unwrap().push(request.clone());
                    json!({"relation": {}})
                }
                // Every bot's ask relations, as Sonny wrote them, at once.
                Some("relations") if request["bot"] == "*" => {
                    json!({"relations": relations, "next_before": null})
                }
                // The steps a script ran, as its entry holds them.
                Some("step_calls") => {
                    let at = (held.map(|(_, h)| h.as_slice()).unwrap_or_default())
                        .iter()
                        .find(|(node, ..)| json!(node) == request["node"]);
                    let steps = at.map(|(.., entry)| entry["held_steps"].clone());
                    json!({"steps": steps.unwrap_or_default(), "next_after": null})
                }
                Some("history_items") => {
                    let wanted = request["nodes"].as_array().cloned().unwrap_or_default();
                    let entries = held.map(|(_, h)| h.as_slice()).unwrap_or_default();
                    let mut related = crate::tests::entry_relations(entries);
                    for relate in kept
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|r| r["bot"] == request["bot"])
                    {
                        let node = relate["target"]["node"].as_i64().unwrap_or_default();
                        (related.entry(node).or_default()).push(json!({"kind": relate["kind"],
                            "node": node, "call_id": relate["target"]["call_id"],
                            "at": relate["at"], "body": relate["body"]}));
                    }
                    let items: Vec<Value> = (entries.iter())
                        .filter(|(node, ..)| wanted.contains(&json!(node)))
                        .map(|(node, _, entry)| {
                            let mut entry = entry.clone();
                            entry["node"] = json!(node);
                            if let Some(relations) = related.remove(node) {
                                entry["relations"] = json!(relations);
                            }
                            entry
                        })
                        .collect();
                    json!({"items": items})
                }
                _ => json!({}),
            }
        };
        // What is flagged open, as the daemon's flags keep the relations.
        let client = crate::tests::daemon_answering(move |request| {
            crate::needs::flags_of_relations(request, &answer)
        })
        .await;
        (client, relates)
    }

    /// The ask relations Sonny wrote on `histories`, newest first, each
    /// named with its bot ([`crate::asks::Backfill`] reads them): a fork's
    /// (one with `source` and `upto`, the newest node it shares) its own
    /// past `upto`, and a copy of each of its source's to there, after
    /// the source's own. Each of a bot's `raised`, a node, call and turn,
    /// is an `opened` relation written now, as the store's raising of its
    /// flags wrote one on each question open then, a fork's included.
    fn relations_of(histories: &[(Value, Vec<Held>)]) -> Vec<Value> {
        let mut listed = Vec::new();
        for (bot, _) in histories {
            for raised in bot["raised"].as_array().into_iter().flatten() {
                let relation = json!({"id": 1_000_000 + listed.len() as i64, "kind": crate::asks::OPENED,
                    "node": raised[0], "call_id": raised[1], "at": raised[0], "written_ms": now_ms(),
                    "by": {"from": {"turn": raised[2]}}, "bot": bot["name"]});
                listed.push((relation, 0));
            }
        }
        for (bot, held) in histories {
            let upto = bot["upto"].as_i64().unwrap_or(i64::MIN);
            let written = |at: i64| {
                (held.iter().find(|(node, ..)| *node == at))
                    .and_then(|(.., entry)| entry["written_ms"].as_i64())
                    .unwrap_or_else(now_ms)
            };
            let mut backfill = crate::asks::Backfill::default();
            // Newest first, as Backfill reads them.
            let mut at_node: HashMap<i64, i64> = HashMap::new();
            for (node, turn, entry) in held.iter().filter(|(node, ..)| *node > upto) {
                let mut entry = entry.clone();
                entry["node"] = json!(node);
                let of = entry["stepped"][0].as_str().unwrap_or("").to_owned();
                let steps: Vec<Value> = (entry["held_steps"].as_array().into_iter().flatten())
                    .flat_map(|step| crate::needs::step_items(step, &of))
                    .collect();
                for found in backfill.entry(*turn, &entry, &steps) {
                    let older = at_node.entry(found.at).or_insert(16);
                    *older -= 1;
                    let relation = json!({"id": found.at * 16 + *older,
                        "kind": found.kind, "node": found.node, "call_id": found.call_id,
                        "at": found.at, "body": found.body, "written_ms": written(found.at),
                        "by": {"from": {"turn": turn}}, "bot": bot["name"]});
                    listed.push((relation, 0));
                    let forks =
                        (histories.iter()).filter(|(fork, _)| fork["source"] == bot["name"]);
                    for (fork, _) in
                        forks.filter(|(fork, _)| found.at <= fork["upto"].as_i64().unwrap())
                    {
                        let mut copy = listed.last().unwrap().0.clone();
                        copy["bot"] = fork["name"].clone();
                        listed.push((copy, 1));
                    }
                }
            }
        }
        listed.sort_by_key(|(relation, copy)| (std::cmp::Reverse(relation["id"].as_i64()), *copy));
        listed.into_iter().map(|(relation, _)| relation).collect()
    }

    fn arguments() -> Value {
        json!({"question": "Bump it?", "why": "w", "one_way": true,
            "options": [{"label": "Bump it", "explanation": "e"},
                        {"label": "Keep 0.x", "explanation": "e"}]})
    }

    /// An `ask` call and its result, at `node` and the node after, as an
    /// entry each, newest first.
    fn asking(node: i64, turn: i64, call: &str) -> Vec<Held> {
        vec![
            (
                node + 1,
                turn,
                json!({"item": {"type": "function_call_output", "call_id": call,
                "output": json!({"id": call}).to_string()}}),
            ),
            (
                node,
                turn,
                json!({"item": {"type": "function_call", "name": crate::asks::TOOL,
                "call_id": call, "arguments": arguments().to_string()}}),
            ),
        ]
    }

    /// Two questions one message put share its node: a list cut there
    /// keeps both, and the next starts past them.
    #[tokio::test]
    async fn a_list_keeps_a_nodes_questions_together() {
        let mut history = Vec::new();
        for n in (0..19).rev() {
            history.extend(asking(100 + 2 * n, 100 + n, "c"));
        }
        let both = json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "p", "name": crate::asks::TOOL, "input": arguments()},
            {"type": "tool_use", "id": "q", "name": crate::asks::TOOL, "input": arguments()}]});
        let results = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "p", "content": "{}"},
            {"type": "tool_result", "tool_use_id": "q", "content": "{}"}]});
        history.push((51, 50, json!({"item": results})));
        history.push((50, 50, json!({"item": both})));
        history.extend(asking(10, 10, "o"));
        let bot = json!({"name": "calc.lead", "bot_id": 1, "head": 137});
        let client = daemon_holding(vec![(bot.clone(), history)]).await;
        let (found, next) = newest(&client, |_| true, None, Kept::NEWEST).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!(ids.len(), 21);
        assert_eq!(&ids[19..], ["ask:50/p", "ask:50/q"]);
        assert_eq!(next, Some(50));
        let (found, next) = newest(&client, |_| true, next, Kept::NEWEST).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
    }

    /// A fork's copy of a question it shares with its source is the
    /// source's, as answered there after the fork, though the fork has an
    /// `opened` relation of its own on it, written since.
    #[tokio::test]
    async fn a_question_a_fork_shares_is_its_sources() {
        let shared = asking(1, 1, "s");
        let mut fork = Vec::new();
        for n in (0..19).rev() {
            fork.extend(asking(10 + 2 * n, 10 + n, "f"));
        }
        fork.extend(shared.clone());
        let mut source = vec![(5, 5, answering("ask:1/s", "2"))];
        source.extend(shared);
        let client = daemon_holding(vec![
            (
                json!({"name": "calc.side", "bot_id": 5, "head": 47, "source": "calc.lead",
                    "upto": 2, "raised": [[1, "s", 1]]}),
                fork,
            ),
            (json!({"name": "calc.lead", "bot_id": 1, "head": 5}), source),
        ])
        .await;
        let (found, _) = newest(&client, |_| true, None, Kept::NEWEST).await.unwrap();
        let last = found.last().unwrap();
        assert_eq!(found.len(), 20);
        assert_eq!(
            (last.bot.as_str(), last.ask.id.as_str()),
            ("calc.lead", "ask:1/s")
        );
        assert_eq!(last.state, State::Answered("Keep 0.x".into()));
        // Open in the fork, answered in its source: not open.
        let (open, _) = newest(&client, |_| true, None, Kept::OPEN).await.unwrap();
        assert_eq!(open.len(), 19);
        assert!(open.iter().all(|found| found.ask.id != "ask:1/s"));
        // Of the fork alone, it is the fork's, open there.
        let (open, _) = newest(&client, |bot| bot == "calc.side", None, Kept::OPEN)
            .await
            .unwrap();
        assert_eq!(open.len(), 20);
    }

    /// A question a script asked, as a step of its call, is listed.
    #[tokio::test]
    async fn a_question_a_script_asked_is_listed() {
        let step = json!({"call_id": "run/1.1", "name": crate::asks::TOOL,
            "arguments": arguments().to_string(), "output": "{}"});
        // Its steps are kept with the script's result.
        let script = json!({"item": {"type": "function_call", "name": "run", "call_id": "run",
            "arguments": "{}"}});
        let output = json!({"item": {"type": "function_call_output", "call_id": "run",
            "output": "done"}, "stepped": ["run"], "held_steps": [step]});
        let bot = json!({"name": "calc.fix", "bot_id": 3, "head": 21});
        let client = daemon_holding(vec![(
            bot.clone(),
            vec![(21, 20, output), (20, 20, script)],
        )])
        .await;
        let (found, _) = newest(&client, |_| true, None, Kept::OPEN).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!(ids, ["ask:20/run/1.1"]);
    }

    /// The person's answer to `ask`, picking `option`, as an entry.
    fn answering(ask: &str, option: &str) -> Value {
        let ask = crate::asks::call(ask, &arguments()).unwrap();
        json!({"from": null, "origin": null, "item": {"role": "user",
            "content": [{"type": "input_text", "text": crate::asks::answer(&ask, option)}]}})
    }

    /// A lead and its task: the task asked 22 questions lately, each
    /// answered; the lead one it withdrew and, before them all, one still
    /// open.
    async fn a_busy_tree() -> std::sync::Arc<Client> {
        let mut task = Vec::new();
        for n in (0..22).rev() {
            let (node, turn) = (200 + 3 * n, 200 + n);
            task.push((node + 2, turn, answering(&crate::asks::id(turn, "c"), "1")));
            task.extend(asking(node, turn, "c"));
        }
        let close = json!({"id": "ask:50/w", "outcome": "withdrawn", "note": "moot"});
        let mut lead = vec![
            (
                53,
                51,
                json!({"item": {"type": "function_call_output", "call_id": "k",
                    "output": "closed"}}),
            ),
            (
                52,
                51,
                json!({"item": {"type": "function_call", "name": crate::asks::CLOSE,
                    "call_id": "k", "arguments": close.to_string()}}),
            ),
        ];
        lead.extend(asking(50, 50, "w"));
        lead.extend(asking(10, 10, "o"));
        let fix = json!({"name": "calc.fix", "bot_id": 2, "head": 265,
            "created_by": "calc.lead", "created_by_id": 1});
        let lead_record = json!({"name": "calc.lead", "bot_id": 1, "head": 53});
        daemon_holding(vec![(lead_record, lead), (fix, task)]).await
    }

    /// Past the newest 20, an old question still open is listed by a list
    /// of the open ones, all at once; those answered or withdrawn are not.
    #[tokio::test]
    async fn open_lists_every_open_question_at_once() {
        let client = a_busy_tree().await;
        let (found, next) = newest(&client, |_| true, None, Kept::NEWEST).await.unwrap();
        assert_eq!((found.len(), next.is_some()), (20, true));
        assert!(found.iter().all(|found| found.ask.id != "ask:10/o"));
        let (found, next) = newest(&client, |_| true, None, Kept::OPEN).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
        let (found, next) = newest(&client, |_| true, None, Kept::EVERY).await.unwrap();
        assert_eq!((found.len(), next), (24, None));
        let withdrawn = found.iter().find(|f| f.ask.id == "ask:50/w").unwrap();
        assert_eq!(withdrawn.state, State::Withdrawn("moot".into()));
        assert_eq!(
            text(
                &[],
                None,
                &Asking {
                    open: true,
                    ..Asking::default()
                }
            ),
            "No open questions.\n"
        );
    }

    /// An agent deleted after the list was read (`bot_not_found`) asks
    /// nothing now: the list goes on without it. Any other refusal still
    /// fails the list, which cannot say it is whole.
    #[tokio::test]
    async fn a_list_skips_an_agent_the_daemon_no_longer_has() {
        let gone = |refuses: &str| {
            json!({"name": "calc.gone", "bot_id": 3, "head": 400, "created_by": "calc.lead",
                "created_by_id": 1, "refuses": refuses})
        };
        let lead = json!({"name": "calc.lead", "bot_id": 1, "head": 11});
        let histories = |refuses| {
            vec![
                (lead.clone(), asking(10, 10, "o")),
                (gone(refuses), asking(300, 300, "g")),
            ]
        };
        let client = daemon_holding(histories("bot_not_found")).await;
        let (found, next) = newest(&client, |_| true, None, Kept::EVERY).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
        // The tool's list of the lead's tree, too.
        let listed = served(&client, "calc.lead", &json!({})).await.unwrap();
        assert_eq!(listed["asks"].as_array().unwrap().len(), 1);
        let client = daemon_holding(histories("not_permitted")).await;
        let refused = newest(&client, |_| true, None, Kept::EVERY).await;
        assert_eq!(
            refused.unwrap_err(),
            "ask_list_unread: calc.gone's questions could not be read"
        );
    }

    /// The `ask` tool with no question lists the caller's lead's tree a
    /// line each, newest first, as every tool that lists pages; open keeps
    /// the open ones and read shows one whole.
    #[tokio::test]
    async fn the_ask_tool_with_no_question_lists_what_was_asked() {
        let client = a_busy_tree().await;
        let listed = served(&client, "calc.fix", &json!({})).await.unwrap();
        let asks = listed["asks"].as_array().unwrap();
        assert_eq!((asks.len(), &listed["next"]), (24, &Value::Null));
        assert_eq!(
            asks[0],
            json!({"id": "ask:221/c", "bot": "calc.fix", "asked": "now",
                "stands": "answered: Bump it", "question": "Bump it?"})
        );
        assert_eq!(asks[22]["stands"], "withdrawn: moot");
        let open = served(&client, "calc.lead", &json!({"open": true}))
            .await
            .unwrap();
        assert_eq!(open["asks"].as_array().unwrap().len(), 1);
        assert_eq!(open["asks"][0]["id"], "ask:10/o");
        assert_eq!(open["asks"][0]["stands"], "open");
        let read = served(&client, "calc.fix", &json!({"read": "ask:50/w"}))
            .await
            .unwrap();
        assert_eq!(
            (&read["state"], &read["note"]),
            (&json!("withdrawn"), &json!("moot"))
        );
        assert_eq!(read["options"][1]["label"], "Keep 0.x");
        let unknown = served(&client, "calc.fix", &json!({"read": "ask:9/z"})).await;
        assert!(unknown.unwrap_err().contains("ask:9/z"));
        // A page holds what fits, and says where the rest start.
        let paged = served(&client, "calc.fix", &json!({"from": 23}))
            .await
            .unwrap();
        assert_eq!(paged["asks"].as_array().unwrap().len(), 1);
        assert_eq!(paged["asks"][0]["id"], "ask:10/o");
    }

    /// Two leads, each with a task: `calc.fix` asked a question 40 days
    /// ago, still open, another it asked lately the person answered, and
    /// one today, open.
    async fn two_leads() -> (std::sync::Arc<Client>, Relates) {
        two_leads_waiting(json!([])).await
    }

    /// [`two_leads`], with `waiting` the messages in `calc.fix`'s line.
    async fn two_leads_waiting(waiting: Value) -> (std::sync::Arc<Client>, Relates) {
        let month = now_ms() - 40 * 24 * 3_600_000;
        let mut old = asking(10, 10, "old");
        for (.., entry) in &mut old {
            entry["written_ms"] = json!(month);
        }
        let mut task = asking(40, 40, "new");
        task.push((32, 31, answering("ask:30/q", "2")));
        task.extend(asking(30, 30, "q"));
        task.extend(old);
        let made_by = |lead: &str, id: i64| json!({"created_by": lead, "created_by_id": id});
        // Its old question's flag raised this week, by a relation of now.
        let mut fix = json!({"name": "calc.fix", "bot_id": 2, "head": 41, "waiting": waiting,
            "raised": [[10, "old", 10]]});
        let mut sell = json!({"name": "shop.sell", "bot_id": 4, "head": 61});
        fix.as_object_mut()
            .unwrap()
            .extend(made_by("calc.lead", 1).as_object().unwrap().clone());
        sell.as_object_mut()
            .unwrap()
            .extend(made_by("shop.lead", 3).as_object().unwrap().clone());
        daemon_relating(vec![
            (
                json!({"name": "calc.lead", "bot_id": 1, "head": 5}),
                Vec::new(),
            ),
            (fix, task),
            (
                json!({"name": "shop.lead", "bot_id": 3, "head": 7}),
                Vec::new(),
            ),
            (sell, asking(60, 60, "s")),
        ])
        .await
    }

    /// A question asked long ago is read by its ID, from anywhere in its
    /// lead's tree, though no list of the week holds it; another lead's
    /// tree does not reach it.
    #[tokio::test]
    async fn a_question_of_any_age_is_read_by_its_id() {
        let (client, _) = two_leads().await;
        let listed = served(&client, "calc.lead", &json!({})).await.unwrap();
        let ids: Vec<&Value> = (listed["asks"].as_array().unwrap().iter())
            .map(|ask| &ask["id"])
            .collect();
        assert_eq!(ids, [&json!("ask:40/new"), &json!("ask:30/q")]);
        // Still open, it is listed with the open ones, as the window
        // shows it; the answered one is not.
        let open = served(&client, "calc.lead", &json!({"open": true}))
            .await
            .unwrap();
        let ids: Vec<&Value> = (open["asks"].as_array().unwrap().iter())
            .map(|ask| &ask["id"])
            .collect();
        assert_eq!(ids, [&json!("ask:40/new"), &json!("ask:10/old")]);
        for caller in ["calc.lead", "calc.fix"] {
            let read = served(&client, caller, &json!({"read": "ask:10/old"}))
                .await
                .unwrap();
            assert_eq!(
                (&read["bot"], &read["state"], &read["node"]),
                (&json!("calc.fix"), &json!("open"), &json!(10))
            );
            assert!(read["written_ms"].as_i64().unwrap() < now_ms() - LATELY_MS);
        }
        let elsewhere = served(&client, "shop.lead", &json!({"read": "ask:10/old"})).await;
        assert_eq!(
            elsewhere.unwrap_err(),
            "no question ask:10/old by your lead's agents"
        );
    }

    /// A lead withdraws an old question an agent under it asked: the close
    /// is related on that agent's history, about the question's own call, at
    /// its newest entry, and its deadline goes. The person's answer stands; another lead, and an
    /// outcome other than withdrawn, are refused.
    #[tokio::test]
    async fn a_lead_withdraws_a_question_of_an_agent_under_it() {
        let (client, relates) = two_leads().await;
        let withdraw = |id: &str| json!({"id": id, "outcome": "withdrawn", "note": "moot"});
        let (_, refused) = crate::asks::close(&client, &withdraw("ask:10/old"), "shop.lead").await;
        assert!(
            refused
                .unwrap_err()
                .starts_with("ask_not_found: ask:10/old")
        );
        let answering = json!({"id": "ask:10/old", "outcome": "answered", "option": 1,
            "note": "they said so"});
        let (_, refused) = crate::asks::close(&client, &answering, "calc.lead").await;
        assert_eq!(
            refused.unwrap_err(),
            "invalid_arguments: calc.fix asked ask:10/old; you may only withdraw it"
        );
        assert!(relates.lock().unwrap().is_empty());
        // Its close is no relation of the lead's own call.
        let closing = json!({"id": "ask:10/old", "outcome": "withdrawn", "note": "moot"});
        let own = crate::asks::relation(&client, "calc.lead", crate::asks::CLOSE, &closing).await;
        assert_eq!(own, None);
        let (settled, closed) =
            crate::asks::close(&client, &withdraw("ask:10/old"), "calc.lead").await;
        let closed: Value = serde_json::from_str(&closed.unwrap()).unwrap();
        assert_eq!(
            (&closed["closed"], &closed["outcome"]),
            (&json!("ask:10/old"), &json!("withdrawn"))
        );
        assert!(
            closed["next"]
                .as_str()
                .unwrap()
                .ends_with("goes to calc.fix.")
        );
        assert_eq!(settled, Some(("calc.fix".into(), "ask:10/old".into())));
        let related = relates.lock().unwrap().clone();
        assert_eq!(related.len(), 1);
        assert_eq!(
            (&related[0]["bot"], &related[0]["at"], &related[0]["target"]),
            (
                &json!("calc.fix"),
                &json!(41),
                &json!({"node": 10, "call_id": "old"})
            )
        );
        let read = served(&client, "calc.lead", &json!({"read": "ask:10/old"}))
            .await
            .unwrap();
        assert_eq!(
            (&read["state"], &read["note"]),
            (&json!("withdrawn"), &json!("moot"))
        );
        let (_, again) = crate::asks::close(&client, &withdraw("ask:10/old"), "calc.lead").await;
        assert_eq!(again.unwrap_err(), "closed: ask:10/old is closed already");
        // The person answered this one: their answer stands.
        let (settled, answered) =
            crate::asks::close(&client, &withdraw("ask:30/q"), "calc.lead").await;
        assert!(
            answered
                .unwrap_err()
                .starts_with("answered: the person answered it")
        );
        assert_eq!(settled, Some(("calc.fix".into(), "ask:30/q".into())));
        assert_eq!(relates.lock().unwrap().len(), 1);
        // The agent's own close still relates on its own call.
        let own = crate::asks::relation(&client, "calc.fix", crate::asks::CLOSE, &closing).await;
        assert_eq!(
            own.unwrap()["target"],
            json!({"node": 10, "call_id": "old"})
        );
    }

    /// A question whose answer waits in its agent's line reads answered,
    /// not read yet, in the list and read whole, and an open list leaves
    /// it out.
    #[tokio::test]
    async fn a_question_whose_answer_waits_in_line_reads_answered_not_read_yet() {
        let answer = json!({"message": 50, "bot": "calc.fix", "status": "ready",
            "relates_to": {"kind": crate::asks::ANSWERED,
                "target": {"node": 40, "call_id": "new"}, "body": {"words": "go ahead"}}});
        let (client, _) = two_leads_waiting(json!([answer])).await;
        let listed = served(&client, "calc.lead", &json!({})).await.unwrap();
        let stands: Vec<&Value> = (listed["asks"].as_array().unwrap().iter())
            .map(|ask| &ask["stands"])
            .collect();
        assert_eq!(stands[0], &json!("answered, not read yet: go ahead"));
        let open = served(&client, "calc.lead", &json!({"open": true}))
            .await
            .unwrap();
        let ids: Vec<&Value> = (open["asks"].as_array().unwrap().iter())
            .map(|ask| &ask["id"])
            .collect();
        assert!(!ids.contains(&&json!("ask:40/new")), "{ids:?}");
        let read = served(&client, "calc.lead", &json!({"read": "ask:40/new"}))
            .await
            .unwrap();
        assert_eq!(read["unread"], true, "{read}");
        assert_eq!(read["answer"], "go ahead");
    }

    /// A lead's withdrawal of a question whose answer waits in the
    /// asker's line is refused, as the asker's own would be: the answer
    /// may yet be read, and nothing is related meanwhile.
    #[tokio::test]
    async fn a_lead_cannot_withdraw_a_question_whose_answer_waits_in_line() {
        let answer = json!({"message": 50, "bot": "calc.fix", "status": "queued",
            "relates_to": {"kind": crate::asks::ANSWERED,
                "target": {"node": 10, "call_id": "old"}, "body": {"words": "go ahead"}}});
        let (client, relates) = daemon_relating(vec![
            (
                json!({"name": "calc.lead", "bot_id": 1, "head": 5}),
                Vec::new(),
            ),
            (
                json!({"name": "calc.fix", "bot_id": 2, "head": 11, "created_by": "calc.lead",
                    "created_by_id": 1, "waiting": [answer]}),
                asking(10, 10, "old"),
            ),
        ])
        .await;
        let withdraw = json!({"id": "ask:10/old", "outcome": "withdrawn", "note": "moot"});
        let (settled, refused) = crate::asks::close(&client, &withdraw, "calc.lead").await;
        assert_eq!(
            refused.unwrap_err(),
            "answered: the person answered it themselves (\"go ahead\"), and their answer \
             waits in your line"
        );
        assert_eq!(settled, None);
        assert!(relates.lock().unwrap().is_empty());
    }

    /// A task whose maker was deleted, its name since taken by another
    /// lead, is no agent of that lead's: it neither reads nor withdraws
    /// the task's questions.
    #[tokio::test]
    async fn a_maker_s_name_taken_since_leads_nowhere() {
        let (client, relates) = daemon_relating(vec![
            (
                json!({"name": "calc.lead", "bot_id": 7, "head": 5}),
                Vec::new(),
            ),
            (
                json!({"name": "calc.fix", "bot_id": 2, "head": 11, "created_by": "calc.lead",
                    "created_by_id": 1}),
                asking(10, 10, "old"),
            ),
        ])
        .await;
        let read = served(&client, "calc.lead", &json!({"read": "ask:10/old"})).await;
        assert!(read.is_err(), "{read:?}");
        let withdraw = json!({"id": "ask:10/old", "outcome": "withdrawn", "note": "moot"});
        let (_, refused) = crate::asks::close(&client, &withdraw, "calc.lead").await;
        assert!(refused.unwrap_err().starts_with("ask_not_found"));
        assert!(relates.lock().unwrap().is_empty());
    }

    fn text_of_none() -> String {
        text(&[], None, &Asking::default())
    }

    #[test]
    fn list_takes_its_flags() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse(&[]), Ok(Asking::default()));
        assert_eq!(
            parse(&args(&["--all", "--before", "42", "--json"])),
            Ok(Asking {
                all: true,
                before: Some(42),
                json: true,
                open: false,
            })
        );
        assert_eq!(
            parse(&args(&["--open"])),
            Ok(Asking {
                open: true,
                ..Asking::default()
            })
        );
        assert!(parse(&args(&["--before"])).is_err());
        assert!(parse(&args(&["--soon"])).is_err());
    }
}
