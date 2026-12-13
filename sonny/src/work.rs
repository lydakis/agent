//! On-demand inspection, shared by Projects, the sky and agent_work.
//! One subject, not a cached field on every row. This is evidence, never a
//! grant, an assignment, or a reason to change the subject's state.
use agent_client::Client;
use ratatui::text::Line;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

mod detail;
pub use detail::Detail;
#[cfg(test)]
pub(crate) mod tests;

pub const TOOL: &str = "agent_work";
const PAGE: usize = 32;
const UNAVAILABLE: &str = "Agent or evidence unavailable. Pick again.";
const STALE: &str = "Selection changed. Pick again.";

pub fn tool() -> Value {
    json!({"name":TOOL,"answered_by":crate::served::TAG,
        "description":"Read one agent's original title, recent plan step, waits, board sample and children, not authority. Null means unknown. For another page pass subject as expect and next as after.",
        "parameters":{"type":"object","properties":{
            "agent":{"type":"string","minLength":1,"maxLength":128},
            "expect":{"type":"object","properties":{"bot_id":{"type":"integer"},"identity":{"type":"string"},"store":{"type":"string"}}, "required":["bot_id","store","identity"],"additionalProperties":false},
            "after":{"type":"string","maxLength":128},"limit":{"type":"integer","minimum":1,"maximum":PAGE}
        },"required":["agent"],"additionalProperties":false}})
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Subject {
    bot_id: i64,
    store: String,
    identity: String,
}

#[derive(Serialize)]
struct Snapshot {
    agent: String,
    subject: Subject,
    cursor: i64,
    observed_ms: u64,
    head: Option<i64>,
    original_title: Option<String>,
    closed: bool,
    turn: Option<i64>,
    last: Option<Last>,
    wait: Option<Wait>,
    focus: Option<Focus>,
    board_sample: Vec<Holding>,
    board_coverage: &'static str,
    children: Option<Children>,
    next: Option<String>,
}

#[derive(Serialize)]
struct Last {
    turn: i64,
    status: String,
    finished_ms: Option<u64>,
}

#[derive(Serialize)]
struct Wait {
    turn: Option<i64>,
    call_id: Option<String>,
    kind: &'static str,
    handles: Vec<String>,
    partial: bool,
    any: Option<bool>,
    deadline_ms: Option<u64>,
}

#[derive(Serialize)]
struct Focus {
    turn: i64,
    node: i64,
    step: String,
}

#[derive(Serialize)]
struct Holding {
    // The installation-wide board doesn't record the store lineage.
    attribution: &'static str,
    board: String,
    thread: String,
    revision: usize,
    title: String,
}

#[derive(Serialize)]
struct Children {
    cursor: i64,
    partial: bool,
    limited: bool,
    #[serde(skip)]
    resume: Option<String>,
    rows: Vec<Child>,
}

#[derive(Serialize)]
struct Child {
    name: String,
    bot_id: i64,
    turn: Option<i64>,
    closed: bool,
    held: bool,
}

#[derive(Deserialize)]
struct Page {
    bots: Vec<crate::standing::Agent>,
    cursor: i64,
    next_after: Option<String>,
}

fn visible(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !crate::project::is_internal(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !crate::workflow::is_worker(name)
}

fn waiting(bot: &crate::standing::Agent) -> Option<Wait> {
    let on = &bot.waiting_on;
    let kind = match bot.status.as_deref() {
        _ if on["blocked"].is_object() => "blocked",
        Some("paced") if on["paused"] == true => "paused",
        Some("paced") if on["stopped"] == true => "parked",
        Some("paced") => "paced",
        Some("waiting") if on["approval"] == true => "approval",
        Some("waiting") if on["answer"].is_string() => "client",
        Some("waiting") if on["load"] == true => "load",
        Some("waiting") if on["handles"].is_array() => "handles",
        Some("waiting") => "unknown",
        _ => return None,
    };
    let mut handles = Vec::new();
    let mut partial = false;
    if kind == "handles"
        && let Some(all) = on["handles"].as_array()
    {
        for handle in all.iter().take(8) {
            if let Some(text) = handle.as_str().filter(|s| s.len() <= 150)
                && (crate::calls::handle_parts(text).is_some_and(|(bot, _)| visible(bot))
                    || text
                        .strip_prefix("proc:")
                        .is_some_and(|p| p.parse::<u64>().is_ok()))
            {
                handles.push(text.to_owned());
            }
        }
        partial = handles.len() != all.len();
    }
    Some(Wait {
        turn: bot.running_turn,
        call_id: on["call_id"]
            .as_str()
            .filter(|s| s.len() <= 256)
            .map(str::to_owned),
        kind,
        handles,
        partial,
        any: on["any"].as_bool(),
        deadline_ms: on["deadline_ms"].as_u64(),
    })
}

// Accept only the most recent plan call in the observed uninterrupted
// suffix and only with its actual successful output. Don't skip over a
// clear, an unresolved call, a different turn or a new request.
fn focus(turn: i64, head: i64, nodes: &Value, items: &Value) -> Option<Focus> {
    let nodes = nodes["nodes"].as_array()?;
    if nodes.first()?["node"] != head {
        return None;
    }
    let mut answers = std::collections::HashSet::new();
    for (node, entry) in nodes.iter().zip(items["items"].as_array()?) {
        if node["turn"] != turn
            || node["node"] != entry["node"]
            || !entry["item"].is_object()
            || entry["error"].is_string()
            || entry["stepped"].is_array()
        {
            return None;
        }
        for part in crate::responses(&entry["item"]).iter().rev() {
            match part["type"].as_str() {
                Some("function_call_output") => {
                    let call = part["call_id"].as_str()?;
                    if part["output"] == "Plan set." && part["failed"] != true {
                        answers.insert(call.to_owned());
                    } else {
                        answers.remove(call);
                    }
                }
                Some("function_call") if part["name"] == crate::plan::TOOL => {
                    if !answers.contains(part["call_id"].as_str()?) {
                        return None;
                    }
                    let args = serde_json::from_str(part["arguments"].as_str()?).ok()?;
                    let steps = crate::plan::steps(&args)?;
                    let mut doing = steps.iter().filter_map(|step| step.strip_prefix("[>] "));
                    let step = doing.next()?.trim();
                    if doing.next().is_some()
                        || step.is_empty()
                        || step.len() > 200
                        || step.chars().any(char::is_control)
                    {
                        return None;
                    }
                    return Some(Focus {
                        turn,
                        node: node["node"].as_i64()?,
                        step: step.into(),
                    });
                }
                Some("function_call") => {
                    answers.remove(part["call_id"].as_str()?);
                }
                _ if part["role"] == "user" => return None,
                _ => {}
            }
        }
    }
    None
}

async fn plan_at(client: &Client, bot: &crate::standing::Agent) -> Option<Focus> {
    let head = bot.head?;
    let turn = bot
        .running_turn
        .or_else(|| bot.last.as_ref().map(|last| last.turn))?;
    let page = client
        .request(
            "history_nodes",
            json!({"bot":bot.name,"from":head,"limit":12}),
        )
        .await
        .ok()?;
    let ids: Vec<i64> = page["nodes"]
        .as_array()?
        .iter()
        .take_while(|n| n["turn"] == turn)
        .map(|n| n["node"].as_i64())
        .collect::<Option<_>>()?;
    if ids.first() != Some(&head) {
        return None;
    }
    // The protocol may return almost a MiB, regardless of the number
    // of nodes. Skip a large sample and decode the items off the loop.
    let raw: Box<serde_json::value::RawValue> = client
        .request_as("history_items", json!({"bot":bot.name,"nodes":ids}))
        .await
        .ok()?;
    if raw.get().len() > 128 * 1024 {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        focus(turn, head, &page, &serde_json::from_str(raw.get()).ok()?)
    })
    .await
    .ok()?
}

fn holding(thread: &str, name: &str, id: i64, posts: &[Value]) -> Option<Holding> {
    let item = crate::board::standing(posts)?;
    if item["state"] != "taken" || item["holder"] != name || item["holder_id"] != id {
        return None;
    }
    let title = item["title"]
        .as_str()
        .or_else(|| posts.first()?["title"].as_str())?;
    let board = item["board"].as_str()?;
    if board.len() > 160
        || board.chars().any(char::is_control)
        || title.chars().any(char::is_control)
    {
        return None;
    }
    Some(Holding {
        attribution: "recorded name and id, store unknown",
        board: board.into(),
        thread: thread.into(),
        revision: posts.len(),
        title: crate::title::checked(title).ok()?,
    })
}

fn small(path: &Path, bytes: u64) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > bytes {
        return None;
    }
    let mut text = String::new();
    file.take(bytes + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 == meta.len()).then_some(text)
}

// Board work is not indexed by holder. Use only this incarnation's
// thread pointers as hints, then re-fold those actual records. Never
// enumerate the commons, advance a read mark or change subscriptions.
fn boards(store: &Path, home: &Path, name: &str, id: i64) -> Option<Vec<Holding>> {
    let path = crate::lookout::subs::dir(store).join(format!("{name}.json"));
    let subs: Value = serde_json::from_str(&small(&path, 64 * 1024)?).ok()?;
    let mut sample = Vec::new();
    for thread in subs["subscriptions"]
        .as_array()?
        .iter()
        .filter(|sub| sub["bot_id"] == id && sub["about"] == crate::board::HOLDS)
        .filter_map(|sub| sub["name"].as_str()?.strip_prefix("commons."))
        .filter(|name| crate::commons::valid_name(name).is_ok())
        .take(8)
    {
        let path = crate::commons::dir(home).join(format!("{thread}.jsonl"));
        let Some(text) = small(&path, 64 * 1024) else {
            continue;
        };
        if text.ends_with('\n')
            && let Ok(posts) = text
                .lines()
                .map(serde_json::from_str)
                .collect::<Result<Vec<Value>, _>>()
            && posts.iter().all(Value::is_object)
            && let Some(item) = holding(thread, name, id, &posts)
        {
            sample.push(item);
        }
    }
    Some(sample)
}

async fn selected(
    client: &Client,
    name: &str,
) -> Result<(crate::standing::Agent, i64), &'static str> {
    let mut page: Page = client
        .request_as("bots", json!({"names":[name],"limit":1}))
        .await
        .map_err(|_| UNAVAILABLE)?;
    let bot = page
        .bots
        .pop()
        .filter(|b| b.name == name && b.expire_ms.is_none() && b.bot_id.is_some())
        .ok_or(UNAVAILABLE)?;
    Ok((bot, page.cursor))
}

async fn direct(
    client: &Client,
    name: &str,
    id: i64,
    after: Option<&str>,
    limit: u64,
) -> Option<(Children, Option<String>)> {
    let page: Page = client
        .request_as(
            "bots",
            json!({"created_by_id":id,"after":after,"limit":limit}),
        )
        .await
        .ok()?;
    let mut rows = Vec::new();
    for bot in page.bots {
        if bot.created_by_id != Some(id) || bot.maker() != name {
            return None;
        }
        if bot.expire_ms.is_some() || !visible(&bot.name) {
            continue;
        }
        rows.push(Child {
            name: bot.name,
            bot_id: bot.bot_id?,
            turn: bot.running_turn,
            held: bot.status.as_deref() == Some("held") || bot.waiting_on["blocked"].is_object(),
            closed: bot.closed,
        });
    }
    let partial = after.is_some() || page.next_after.is_some();
    // Keep the actual seek key in the local UI; a hidden endpoint must
    // not become a program's continuation. Never call that page final.
    let limited = page.next_after.is_some() && rows.is_empty();
    let next = page
        .next_after
        .as_ref()
        .and_then(|_| rows.last().map(|row| row.name.clone()));
    Some((
        Children {
            cursor: page.cursor,
            partial,
            limited,
            resume: page.next_after,
            rows,
        },
        next,
    ))
}

// The tool runs on the host, not as the agent's own client. Do not
// turn its wider reads into an escape from the caller's tool selection.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Access {
    Window,
    Agent { boards: bool },
}

fn access(record: &Value) -> Option<Access> {
    let allowed = record["allowed"].as_array();
    let native = allowed.or_else(|| record["tools"].as_array())?;
    if !["history", "list_agents"]
        .iter()
        .all(|name| native.iter().any(|v| v == *name))
    {
        return None;
    }
    let declared = |name: &str| {
        if allowed.is_some_and(|names| !names.iter().any(|v| v == name)) {
            return false;
        }
        let select = &record["select"];
        if let Some(only) = select.as_array() {
            return only.iter().any(|v| v == name);
        }
        select.is_null()
            || select["remove"]
                .as_array()
                .is_some_and(|removed| !removed.iter().any(|v| v == name))
    };
    if !declared(TOOL) {
        return None;
    }
    let standard = record["sets"]
        .as_array()
        .is_some_and(|sets| sets.iter().any(|s| s == crate::declared::AGENT));
    Some(Access::Agent {
        boards: standard && declared(crate::served::COMMONS),
    })
}

async fn read(
    client: &Client,
    store: &Path,
    query: &Value,
    access: Access,
) -> Result<Snapshot, &'static str> {
    let name = query["agent"]
        .as_str()
        .filter(|name| visible(name))
        .ok_or(UNAVAILABLE)?;
    let limit = match query.get("limit") {
        None => 12,
        Some(n) => n
            .as_u64()
            .filter(|n| (1..=PAGE as u64).contains(n))
            .ok_or("Invalid page size.")?,
    };
    let after = query["after"].as_str();
    if after
        .is_some_and(|a| (access != Access::Window && !visible(a)) || !query["expect"].is_object())
    {
        return Err(STALE);
    }
    let (bot, _) = selected(client, name).await?;
    let id = bot.bot_id.ok_or(UNAVAILABLE)?;
    let subject = Subject {
        bot_id: id,
        store: client.store().ok_or(UNAVAILABLE)?.to_owned(),
        identity: client.identity().ok_or(UNAVAILABLE)?.to_owned(),
    };
    if let Some(expected) = query.get("expect")
        && expected != &json!(subject)
    {
        return Err(STALE);
    }
    let agent = name.to_owned();
    let dir = store.to_path_buf();
    let files = tokio::task::spawn_blocking(move || {
        let original = small(&crate::title::folder(&dir).join(&agent), 256).and_then(|s| {
            let (owner, label) = s.split_once('\n')?;
            if owner.parse::<i64>().ok()? != id
                || !s.ends_with('\n')
                || label.trim().chars().any(char::is_control)
            {
                return None;
            }
            crate::title::checked(label).ok()
        });
        let work = match access {
            Access::Agent { boards: false } => None,
            _ if !crate::board::on() => None,
            _ => {
                std::env::var_os("HOME").and_then(|home| boards(&dir, Path::new(&home), &agent, id))
            }
        };
        (original, work)
    });
    let (children, plan, files) = tokio::join!(
        direct(client, name, id, after, limit),
        plan_at(client, &bot),
        files
    );
    let (original_title, board_sample) = files.unwrap_or_default();
    let (children, next) = match children {
        Some((page, next)) => (Some(page), next),
        None => (None, None),
    };
    let (now, cursor) = selected(client, name).await?;
    if now.bot_id != Some(id) {
        return Err(STALE);
    }
    let matches =
        bot.head == now.head && bot.running_turn == now.running_turn && bot.last == now.last;
    let wait = waiting(&now);
    let last = now.last.map(|last| Last {
        turn: last.turn,
        status: last.status,
        finished_ms: last.finished_ms,
    });
    Ok(Snapshot {
        agent: name.into(),
        subject,
        cursor,
        observed_ms: crate::now_ms(),
        head: now.head,
        original_title,
        closed: now.closed,
        turn: now.running_turn,
        last,
        wait,
        focus: plan.filter(|_| matches),
        board_coverage: if board_sample.is_some() {
            "partial"
        } else {
            "unknown"
        },
        board_sample: board_sample.unwrap_or_default(),
        children,
        next,
    })
}

pub async fn answer(
    client: &Client,
    store: &Path,
    query: &Value,
    record: &Value,
) -> Result<String, (&'static str, String)> {
    let policy = access(record).ok_or((
        "work_unavailable",
        "Inspection is unavailable here.".to_owned(),
    ))?;
    let view = tokio::time::timeout(Duration::from_secs(3), read(client, store, query, policy))
        .await
        .map_err(|_| ("work_unavailable", "Inspection timed out.".to_owned()))?
        .map_err(|why| ("work_unavailable", why.to_owned()))?;
    serde_json::to_string(&view).map_err(|_| ("work_unavailable", UNAVAILABLE.into()))
}
