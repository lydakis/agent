//! The questions a lead's agents asked lately, newest first, each with
//! where it stands, so an agent about to ask sees whether one of them
//! asked it already or the person settled it: the `ask` tool called with
//! no question ([`served`]), and `sonny ask list`. The agent reads and
//! decides; nothing here matches wording.
//!
//! The tree is the lead the calling agent's line leads to and every agent
//! made under it (`--all`: every agent). Of those, only the agents the
//! daemon's audit trail says called `ask` this week are read: no other
//! history holds a question of the week that is theirs. Each history is
//! read no further back than a week. The tool, and `--open`, read the week once and list
//! every question it holds, or every one still open; `sonny ask list`
//! alone lists the newest [`LISTED`], and as node IDs grow along every
//! history, an agent whose newest node is older than the last question
//! kept holds none newer and is not read, and each history is read only
//! down to that question. One question read by its ID is read at its own
//! call, whatever its age: the ID names the turn, so the agent, that
//! asked it.
use crate::asks::{Ask, Asked, State};
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::HashSet;

/// How many questions one call lists.
const LISTED: usize = 20;
/// The most nodes one history page reads, as the daemon allows.
const PAGE: usize = 400;
/// How far back "lately" goes: a history is read no further, so a long
/// one that asked little costs its last week, not its whole life.
const LATELY_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// A question found, with the agent that asked it and where.
#[derive(Debug, Clone)]
pub struct Found {
    pub bot: String,
    /// Which agent was made first, when a fork's history shares the node.
    pub bot_id: i64,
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
    /// Only the questions still open, every one of them.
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
    let bots = match (caller, asking.all) {
        (Some(caller), false) => tree(&client, caller).await?,
        _ => every(&client).await?,
    };
    let kept = match asking.open {
        true => Kept::OPEN,
        false => Kept::NEWEST,
    };
    newest(&client, bots, asking.before, kept).await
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
/// `open` keeping those still open; `read` one whole, as `--json` gives
/// it, whatever its age.
pub async fn served(client: &Client, caller: &str, arguments: &Value) -> Result<Value, String> {
    if let Some(id) = arguments["read"].as_str().map(str::trim) {
        let found = (read(client, caller, id).await?)
            .ok_or_else(|| format!("no question {id} by your lead's agents"))?;
        return Ok(to_json(&found));
    }
    let bots = tree(client, caller).await?;
    let kept = match arguments["open"] == true {
        true => Kept::OPEN,
        false => Kept::EVERY,
    };
    let (found, _) = newest(client, bots, None, kept).await?;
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
        bot_id: line[0]["bot_id"].as_i64().unwrap_or(i64::MAX),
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
    let mut record = (client
        .request("inspect", json!({"bot": bot, "lean": true}))
        .await)
        .map_err(failed)?;
    record["name"] = json!(bot);
    let mut makers = vec![record];
    while makers.len() < 256
        && let Some(at) = makers.last()
        && !last(at)
        && let Some(maker) = at["created_by"].as_str().map(str::to_owned)
        && let Ok(mut made_it) = client
            .request(
                "inspect",
                json!({"bot": maker, "bot_id": at["created_by_id"], "lean": true}),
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
async fn lead(client: &Client, caller: &str) -> Result<Value, String> {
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
async fn tree(client: &Client, caller: &str) -> Result<Vec<Value>, String> {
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
    Ok(bots)
}

/// Every agent, page by page.
async fn every(client: &Client) -> Result<Vec<Value>, String> {
    let mut bots = Vec::new();
    let mut after = Value::Null;
    loop {
        let page = client
            .request("bots", json!({"after": after, "limit": 256}))
            .await
            .map_err(|e| format!("ask_list_unread: {e}"))?;
        bots.extend(page["bots"].as_array().cloned().unwrap_or_default());
        after = page["next_after"].clone();
        if after.is_null() {
            return Ok(bots);
        }
    }
}

/// The questions `bots` put before node `before`, newest first, as `kept`
/// keeps them, and where a next list starts when there may be more.
async fn newest(
    client: &Client,
    mut bots: Vec<Value>,
    before: Option<i64>,
    kept_as: Kept,
) -> Result<(Vec<Found>, Option<i64>), String> {
    // Only those that asked, newest history first, so the reading can
    // stop at the first agent with nothing newer than what it keeps.
    let askers = askers(client).await?;
    bots.retain(|bot| {
        bot["head"].is_i64()
            && bot["bot_id"]
                .as_i64()
                .is_some_and(|id| askers.contains(&id))
    });
    bots.sort_by_key(|bot| std::cmp::Reverse(bot["head"].as_i64()));
    let mut kept: Vec<Found> = Vec::new();
    let mut more = false;
    for bot in &bots {
        let floor = floor(&kept, kept_as);
        if floor.is_some_and(|floor| bot["head"].as_i64() < Some(floor)) {
            more = true;
            break;
        }
        let name = bot["name"].as_str().unwrap_or_default();
        // One deleted since the list was read asks nothing now.
        let Some((found, past)) = asked(client, name, floor, before, kept_as).await? else {
            continue;
        };
        more |= past;
        for mut found in found {
            found.bot_id = bot["bot_id"].as_i64().unwrap_or(i64::MAX);
            keep(&mut kept, found);
        }
        more |= trim(&mut kept, kept_as);
    }
    // Open by its history, a question may have an answer waiting in its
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
    // Only once each shared question is its first agent's, as answered
    // there: a fork may hold it open still.
    if kept_as.open {
        kept.retain(|found| found.state == State::Open);
    }
    let next = more.then(|| kept.last().map(|found| found.node)).flatten();
    Ok((kept, next))
}

/// The most rows one read of the audit trail returns.
const AUDIT_PAGE: usize = 500;

/// The agents that called `ask` this week, by bot ID, as their rows in
/// the audit trail say: every call has one, a script's steps too, and
/// the trail outlives a prune. A call that asked nothing, a list among
/// them, has one as well, so its agent is read and holds none.
async fn askers(client: &Client) -> Result<HashSet<i64>, String> {
    let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
    let since = now_ms() - LATELY_MS;
    let mut askers = HashSet::new();
    let mut before = Value::Null;
    loop {
        let page = client
            .request(
                "audit",
                json!({"tool": crate::asks::TOOL, "since_ms": since, "before": before,
                    "limit": AUDIT_PAGE}),
            )
            .await
            .map_err(failed)?;
        let rows = page["rows"].as_array().into_iter().flatten();
        askers.extend(rows.filter_map(|row| row["bot_id"].as_i64()));
        before = page["next_before"].clone();
        if before.is_null() {
            return Ok(askers);
        }
    }
}

/// `kept` newest first and cut to the most `kept_as` lists, and whether
/// any were cut. A node's questions stay together, one more or less, as
/// the next list starts before a node: an Anthropic message holds every
/// call it made.
fn trim(kept: &mut Vec<Found>, kept_as: Kept) -> bool {
    kept.sort_by_key(|found| std::cmp::Reverse(found.node));
    let Some(most) = kept_as.most else {
        return false;
    };
    let Some(edge) = kept.get(most - 1).map(|found| found.node) else {
        return false;
    };
    let whole = most + (kept[most..].iter()).take_while(|f| f.node == edge).count();
    let cut = whole < kept.len();
    kept.truncate(whole);
    cut
}

/// Keeps `found` in `kept`, once: a fork, a side chat among them, shares
/// its source's history up to where it forked, so the same question at
/// the same node is the one agent's that was made first, who asked it.
fn keep(kept: &mut Vec<Found>, found: Found) {
    let same = (kept.iter_mut()).find(|at| at.node == found.node && at.ask.id == found.ask.id);
    match same {
        Some(at) if found.bot_id < at.bot_id => *at = found,
        Some(_) => {}
        None => kept.push(found),
    }
}

/// The node of the oldest question kept once the list is full: nothing
/// older makes it. A list of every one is never full.
fn floor(kept: &[Found], kept_as: Kept) -> Option<i64> {
    (kept_as.most.is_some_and(|most| kept.len() >= most))
        .then(|| kept.last().map(|found| found.node))
        .flatten()
}

/// The questions `bot` put from node `floor` on and before node `before`,
/// newest first, about the most `kept` lists and a node's whole, and
/// whether it holds more; none when the daemon no longer has `bot`
/// (`bot_not_found`), as when it was deleted after the list was read. The floor's own node is read
/// too: a fork read first may keep a question it shares with its source,
/// which [`keep`] gives the source.
async fn asked(
    client: &Client,
    bot: &str,
    floor: Option<i64>,
    before: Option<i64>,
    kept: Kept,
) -> Result<Option<(Vec<Found>, bool)>, String> {
    let failed = |e: agent_client::Error| format!("ask_list_unread: {e}");
    let since = now_ms() - LATELY_MS;
    let mut reading = Asked::default();
    let mut found = Vec::new();
    let mut from = Value::Null;
    loop {
        let page = match client
            .request(
                "history_nodes",
                json!({"bot": bot, "from": from, "limit": PAGE, "min_node": floor}),
            )
            .await
        {
            Ok(page) => page,
            Err(error) if error.code == "bot_not_found" => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        let nodes = page["nodes"].as_array().cloned().unwrap_or_default();
        // Newest first: the nodes written lately, up to the first before.
        let ids: Vec<i64> = (nodes.iter())
            .take_while(|n| n["written_ms"].as_i64().is_some_and(|ms| ms >= since))
            .filter_map(|n| n["node"].as_i64())
            .collect();
        let older = ids.len() < nodes.len();
        let mut next = 0;
        while next < ids.len() {
            let chunk = &ids[next..(next + 100).min(ids.len())];
            let read = match crate::history_items(client, json!({"bot": bot, "nodes": chunk})).await
            {
                Ok(read) => read,
                Err(error) if error.code == "bot_not_found" => return Ok(None),
                Err(error) => return Err(failed(error)),
            };
            // Fewer than asked when they are large; at least one.
            let items = read["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return Ok(Some((found, false)));
            }
            next += items.len();
            // Each entry, then the steps its calls' scripts ran before it,
            // newest first, each an entry of its own at its node.
            let mut entries = Vec::with_capacity(items.len());
            for entry in items {
                let steps = crate::needs::steps_before(client, bot, &entry).await;
                let node = entry["node"].clone();
                entries.push(entry);
                let steps = steps.into_iter().rev();
                entries.extend(steps.map(|item| json!({"node": node, "item": item})));
            }
            for entry in &entries {
                let Some(node) = entry["node"].as_i64() else {
                    continue;
                };
                let listed = nodes.iter().find(|n| n["node"] == node);
                let Some(turn) = listed.and_then(|n| n["turn"].as_i64()) else {
                    continue;
                };
                let asks = reading.entry(turn, entry);
                if before.is_some_and(|before| node >= before) || asks.is_empty() {
                    continue;
                }
                // A node's questions stay together, a script's at its
                // call's node too, as the next list starts before a node.
                if kept.most.is_some_and(|most| found.len() >= most)
                    && found.last().is_some_and(|last| last.node != node)
                {
                    return Ok(Some((found, true)));
                }
                for (ask, state) in asks {
                    found.push(Found {
                        bot: bot.to_owned(),
                        bot_id: i64::MAX,
                        node,
                        written_ms: listed.and_then(|n| n["written_ms"].as_i64()),
                        ask,
                        state,
                    });
                }
            }
        }
        from = page["next_from"].clone();
        if from.is_null() || older {
            return Ok(Some((found, false)));
        }
    }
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
        return "No open questions asked lately.\n".into();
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
            bot_id: node,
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
        let mut names: Vec<String> = (tree(&client, "shop.check").await.unwrap().iter())
            .filter_map(|bot| bot["name"].as_str().map(str::to_owned))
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
        let client = crate::tests::daemon_answering(move |request| {
            let held = (histories.iter()).find(|(bot, _)| bot["name"] == request["bot"]);
            // An agent whose history the daemon refuses with `refuses`, as
            // one deleted after the list was read answers.
            let reading = matches!(
                request["op"].as_str(),
                Some("history_nodes" | "history_items")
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
                            let first = (held.iter()).filter(|(_, at, _)| *at == turn);
                            let node = first.map(|(node, ..)| *node).min()?;
                            Some(json!({"message": turn, "bot": bot["name"], "node": node}))
                        });
                    json!({"messages": opened.into_iter().collect::<Vec<_>>(), "next": null})
                }
                Some("relate") => {
                    kept.lock().unwrap().push(request.clone());
                    json!({"relation": {}})
                }
                // The agents with a row for an `ask` call of the week: each
                // whose history makes one, itself or in a script's step,
                // but one whose questions were copied from its source.
                Some("audit") => {
                    let week = (now_ms() - LATELY_MS - request["since_ms"].as_i64().unwrap_or(0))
                        .abs()
                        < 60_000;
                    let lately = |entry: &Value| {
                        entry["written_ms"]
                            .as_i64()
                            .is_none_or(|ms| ms >= now_ms() - LATELY_MS)
                    };
                    let asked = |(bot, held): &(Value, Vec<Held>)| {
                        bot["copied"] != true
                            && (held.iter()).any(|(.., entry)| {
                                lately(entry) && entry.to_string().contains(r#""name":"ask""#)
                            })
                    };
                    let rows: Vec<Value> = (histories.iter())
                        .filter(|held| request["tool"] == crate::asks::TOOL && week && asked(held))
                        .map(|(bot, _)| json!({"bot_id": bot["bot_id"], "tool": "ask"}))
                        .collect();
                    json!({"rows": rows, "next_before": null})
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
        })
        .await;
        (client, relates)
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
        let (found, next) = newest(&client, vec![bot.clone()], None, Kept::NEWEST)
            .await
            .unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!(ids.len(), 21);
        assert_eq!(&ids[19..], ["ask:50/p", "ask:50/q"]);
        assert_eq!(next, Some(50));
        let (found, next) = newest(&client, vec![bot], next, Kept::NEWEST)
            .await
            .unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
    }

    /// A fork read first, its list full down to a question it shares with
    /// its source, still gives that question to the source, as answered
    /// there after the fork.
    #[tokio::test]
    async fn a_fork_read_first_leaves_its_sources_question_to_the_source() {
        let shared = asking(1, 1, "s");
        let mut fork = Vec::new();
        for n in (0..19).rev() {
            fork.extend(asking(10 + 2 * n, 10 + n, "f"));
        }
        fork.extend(shared.clone());
        let ask = crate::asks::call("ask:1/s", &arguments()).unwrap();
        let answer = json!({"from": null, "origin": null, "item": {"role": "user",
            "content": [{"type": "input_text", "text": crate::asks::answer(&ask, "2")}]}});
        let mut source = vec![(5, 5, answer)];
        source.extend(shared);
        let bots = vec![
            json!({"name": "calc.side", "bot_id": 5, "head": 47}),
            json!({"name": "calc.lead", "bot_id": 1, "head": 5}),
        ];
        let client = daemon_holding(vec![(bots[0].clone(), fork), (bots[1].clone(), source)]).await;
        let (found, _) = newest(&client, bots.clone(), None, Kept::NEWEST)
            .await
            .unwrap();
        let last = found.last().unwrap();
        assert_eq!(found.len(), 20);
        // Open in the fork, answered in its source: not open.
        let (open, _) = newest(&client, bots, None, Kept::OPEN).await.unwrap();
        assert_eq!(open.len(), 19);
        assert!(open.iter().all(|found| found.ask.id != "ask:1/s"));
        assert_eq!(
            (last.bot.as_str(), last.ask.id.as_str()),
            ("calc.lead", "ask:1/s")
        );
        assert_eq!(last.state, State::Answered("Keep 0.x".into()));
    }

    /// Only the agents the audit trail says asked are read: an agent whose
    /// history holds a question copied from its source, which it never
    /// asked, lists none.
    #[tokio::test]
    async fn only_the_agents_the_audit_trail_names_are_read() {
        let bots = vec![
            json!({"name": "calc.lead", "bot_id": 1, "head": 11}),
            json!({"name": "calc.side", "bot_id": 2, "head": 31, "copied": true}),
        ];
        let histories = vec![
            (bots[0].clone(), asking(10, 10, "a")),
            (bots[1].clone(), asking(30, 30, "c")),
        ];
        let client = daemon_holding(histories).await;
        for kept in [Kept::NEWEST, Kept::EVERY, Kept::OPEN] {
            let (found, next) = newest(&client, bots.clone(), None, kept).await.unwrap();
            let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
            assert_eq!((ids, next), (vec!["ask:10/a"], None), "{kept:?}");
        }
    }

    /// A question a script asked, as a step of its call, is listed: the
    /// step has its row in the audit trail, and its history keeps it.
    #[tokio::test]
    async fn a_question_a_script_asked_is_listed() {
        let step = json!({"call_id": "run/1.1", "name": crate::asks::TOOL,
            "arguments": arguments().to_string(), "output": "{}"});
        let script = json!({"item": {"type": "function_call", "name": "run", "call_id": "run",
            "arguments": "{}"}, "stepped": ["run"], "held_steps": [step]});
        let output = json!({"item": {"type": "function_call_output", "call_id": "run",
            "output": "done"}});
        let bot = json!({"name": "calc.fix", "bot_id": 3, "head": 21});
        let client = daemon_holding(vec![(
            bot.clone(),
            vec![(21, 20, output), (20, 20, script)],
        )])
        .await;
        let (found, _) = newest(&client, vec![bot], None, Kept::OPEN).await.unwrap();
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
    async fn a_busy_tree() -> (std::sync::Arc<Client>, Vec<Value>) {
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
        let bots = vec![
            json!({"name": "calc.lead", "bot_id": 1, "head": 53}),
            json!({"name": "calc.fix", "bot_id": 2, "head": 265, "created_by": "calc.lead",
                "created_by_id": 1}),
        ];
        let histories = vec![(bots[0].clone(), lead), (bots[1].clone(), task)];
        (daemon_holding(histories).await, bots)
    }

    /// Past the newest 20, an old question still open is listed by a list
    /// of the open ones, all at once; those answered or withdrawn are not.
    #[tokio::test]
    async fn open_lists_every_open_question_of_the_week_at_once() {
        let (client, bots) = a_busy_tree().await;
        let (found, next) = newest(&client, bots.clone(), None, Kept::NEWEST)
            .await
            .unwrap();
        assert_eq!((found.len(), next.is_some()), (20, true));
        assert!(found.iter().all(|found| found.ask.id != "ask:10/o"));
        let (found, next) = newest(&client, bots.clone(), None, Kept::OPEN)
            .await
            .unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
        let (found, next) = newest(&client, bots, None, Kept::EVERY).await.unwrap();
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
            "No open questions asked lately.\n"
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
        let bots = every(&client).await.unwrap();
        let (found, next) = newest(&client, bots, None, Kept::EVERY).await.unwrap();
        let ids: Vec<&str> = found.iter().map(|f| f.ask.id.as_str()).collect();
        assert_eq!((ids, next), (vec!["ask:10/o"], None));
        // The tool's list of the lead's tree, too.
        let listed = served(&client, "calc.lead", &json!({})).await.unwrap();
        assert_eq!(listed["asks"].as_array().unwrap().len(), 1);
        let client = daemon_holding(histories("not_permitted")).await;
        let bots = every(&client).await.unwrap();
        let refused = newest(&client, bots, None, Kept::EVERY).await;
        assert!(
            refused
                .unwrap_err()
                .starts_with("ask_list_unread: not_permitted")
        );
    }

    /// The `ask` tool with no question lists the caller's lead's tree a
    /// line each, newest first, as every tool that lists pages; open keeps
    /// the open ones and read shows one whole.
    #[tokio::test]
    async fn the_ask_tool_with_no_question_lists_what_was_asked() {
        let (client, _) = a_busy_tree().await;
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
        let mut fix = json!({"name": "calc.fix", "bot_id": 2, "head": 41, "waiting": waiting});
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
    fn a_full_list_reads_nothing_older_than_its_last() {
        let kept: Vec<Found> = (0..LISTED as i64)
            .map(|n| found("a", 100 - n, State::Open))
            .collect();
        assert_eq!(floor(&kept, Kept::NEWEST), Some(100 - LISTED as i64 + 1));
        assert_eq!(floor(&kept[1..], Kept::NEWEST), None);
        // A list of every one, or every open one, reads the whole week.
        assert_eq!(floor(&kept, Kept::EVERY), None);
        assert_eq!(floor(&kept, Kept::OPEN), None);
    }

    #[test]
    fn a_question_a_fork_shares_is_its_first_agents() {
        let mut kept = Vec::new();
        let mut copy = found("calc.side", 9, State::Open);
        copy.bot_id = 7;
        keep(&mut kept, copy);
        let mut source = found("calc.lead", 9, State::Answered("yes".into()));
        source.bot_id = 1;
        keep(&mut kept, source);
        let mut later = found("calc.other", 9, State::Open);
        later.bot_id = 8;
        keep(&mut kept, later);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].bot, "calc.lead");
        assert_eq!(kept[0].state, State::Answered("yes".into()));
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
