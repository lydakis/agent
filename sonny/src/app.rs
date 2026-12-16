//! The native workspace stays connected to the host daemon over stdio.
mod actions;
mod stream;
mod widgets;
use agent_client::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;

use crate::{asks, commons, margin, needs, project};

#[derive(Deserialize, Clone)]
struct Target {
    store: String,
    name: String,
    id: i64,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    /// Every project's leads; with `bots`, after reading only those again.
    Leads {
        bots: Option<Vec<String>>,
    },
    Watch {
        target: Option<Target>,
    },
    Start {
        target: Target,
        name: String,
        brief: Option<String>,
    },
    Decide {
        target: Target,
        turn: i64,
        call: String,
        token: i64,
        decision: String,
    },
    Post {
        store: String,
        thread: String,
        title: Option<String>,
        text: String,
    },
    Tool {
        target: Target,
        node: i64,
    },
    Pin {
        target: Target,
    },
    Unpin {
        store: String,
        name: String,
    },
    Commons {
        thread: Option<String>,
        offset: Option<usize>,
    },
    Details {
        target: Target,
    },
    Answer {
        target: Target,
        ask: String,
        text: String,
    },
    Tasks {
        target: Target,
    },
    Read {
        target: Target,
        from: Option<i64>,
        since: Option<i64>,
    },
    Send {
        target: Target,
        text: String,
        key: String,
    },
    Wait {
        target: Target,
        handle: String,
    },
}

pub fn run(args: &[String]) -> Result<(), String> {
    if args == ["hosts"] {
        return stream::hosts();
    }
    if !args.is_empty() {
        return Err("usage: sonny app [hosts]".into());
    }
    let (_, socket) = crate::daemon_paths(None, None)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(stream::serve(&socket))
}

/// Whether the daemon is paused: as the connection opened, then as its
/// `paused` and `resumed` events say.
static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn summary(row: &Value) -> Option<Value> {
    let name = row["name"].as_str()?;
    let lead = project::is_lead_record(row);
    let owner = if lead {
        name
    } else {
        if project::is_lead(name) || crate::side_copy(row).is_some() {
            return None;
        }
        row["created_by"].as_str()?
    };
    Some(
        // A task's own name carries its project when a task made it.
        json!({"name": name, "id": row["bot_id"].as_i64()?,
        "project": project::lead_project(owner).or_else(|| project::namespace(name))?,
        "lead": lead, "model": row["model"], "running": row["running_turn"].is_number(), "closed": !row["closed_ms"].is_null(),
        "status": row["last"]["status"], "profile":row["profile"],"folder":row["workspace"],
        "parent":row["created_by_id"], "owner":row["created_by"]}),
    )
}

fn pinned(row: &Value, target: &Target) -> Result<Value, String> {
    summary(row)
        .filter(|r| r["name"] == target.name && r["id"] == target.id)
        .ok_or_else(|| "This agent is gone or changed. Choose it again in Projects.".into())
}

async fn lookup(client: &Client, target: &Target) -> Result<Value, String> {
    if client.store() != Some(&target.store) {
        return Err("Different store. Reopen Projects.".into());
    }
    let rows = client
        .request("bots", json!({"names":[target.name]}))
        .await
        .map_err(|e| e.to_string())?;
    pinned(&rows["bots"][0], target)
}

async fn handle(client: &Client, request: Request) -> Result<Value, String> {
    let store = client.store().ok_or("Missing store identity")?;
    match request {
        Request::Start {
            target,
            name,
            brief,
        } => actions::start(client, &target, name, brief).await,
        Request::Decide {
            target,
            turn,
            call,
            token,
            decision,
        } => actions::decide(client, &target, turn, &call, token, &decision).await,
        Request::Post {
            store: expected,
            thread,
            title,
            text,
        } => {
            if expected != store {
                return Err("Different store. Reopen Commons.".into());
            }
            actions::post(thread, title, text)?;
            Ok(json!({"store":store,"accepted":true}))
        }
        Request::Tool { target, node } => {
            lookup(client, &target).await?;
            let items = client
                .request("history_items", json!({"bot":target.name,"nodes":[node]}))
                .await
                .map_err(|e| e.to_string())?;
            let calls: Vec<_> = crate::responses(&items["items"][0]["item"])
                .into_iter()
                .filter(|i| {
                    matches!(
                        i["type"].as_str(),
                        Some("function_call" | "function_call_output")
                    )
                })
                .collect();
            if calls.is_empty() {
                return Err("Tool history unavailable".into());
            }
            lookup(client, &target).await?;
            Ok(
                json!({"store":store,"tool":serde_json::to_string_pretty(&calls).map_err(|e|e.to_string())?}),
            )
        }
        Request::Watch { .. } => unreachable!("handled by stream"),
        Request::Leads { bots } => {
            let agents = projects(client, bots).await?;
            let mut response = pins(client).await?;
            response["agents"] = Value::Array(agents);
            Ok(response)
        }
        Request::Pin { target } => {
            lookup(client, &target).await?;
            crate::pinned::change(&pins_file()?, crate::pinned::Change::Pin(target.name))?;
            pins(client).await
        }
        Request::Unpin {
            store: expected,
            name,
        } => {
            if store != expected {
                return Err("Different store. Reopen Projects.".into());
            }
            crate::pinned::change(&pins_file()?, crate::pinned::Change::Unpin(name))?;
            pins(client).await
        }
        Request::Tasks { target } => {
            if lookup(client, &target).await?["lead"] != true {
                return Err("Choose a lead".into());
            }
            // The whole project, so tasks its tasks made count under the
            // lead as the terminal counts them.
            let pattern = format!(
                "{}.*",
                project::lead_project(&target.name).ok_or("Not a lead")?
            );
            let (mut listed, mut after) = (Vec::new(), Value::Null);
            loop {
                let mut page = client
                    .request("bots", json!({"name":pattern,"limit":256,"after":after}))
                    .await
                    .map_err(|e| e.to_string())?;
                listed.extend(
                    page["bots"]
                        .as_array_mut()
                        .map(std::mem::take)
                        .unwrap_or_default(),
                );
                after = page["next_after"].take();
                if after.is_null() {
                    break;
                }
            }
            let makers: std::collections::HashMap<_, _> = (listed.iter())
                .filter_map(|r| Some((r["name"].as_str()?, r["created_by"].as_str().unwrap_or(""))))
                .collect();
            let mut rows: Vec<_> = (listed.iter())
                .filter(|r| {
                    let name = r["name"].as_str().unwrap_or_default();
                    !makers[name].is_empty() && crate::lead_of(name, &makers) == target.name
                })
                .filter_map(summary)
                .collect();
            if !rows.is_empty() {
                let names: std::collections::HashSet<_> =
                    rows.iter().filter_map(|r| r["name"].as_str()).collect();
                if let Some(mut batch) =
                    needs::scan_all(client, &pattern, |bot| names.contains(bot)).await
                {
                    for row in &mut rows {
                        if let Some(read) = batch.take(row["name"].as_str().unwrap_or_default()) {
                            row["questions"] = json!(
                                read.open(row["closed"] == true, row["running"] == true)
                                    .len()
                            );
                        }
                    }
                }
            }
            Ok(json!({"store":store,"agents":rows,"after":null}))
        }
        Request::Commons { thread, offset } => {
            let dir = commons::dir(&std::path::PathBuf::from(
                std::env::var_os("HOME").ok_or("Missing HOME")?,
            ));
            let from = offset.unwrap_or_default();
            let mut page = if let Some(name) = thread {
                commons::thread_page(&dir, &name, from)?
            } else {
                let list = commons::list(
                    &dir,
                    from,
                    commons::LIST_BYTES,
                    &mut Default::default(),
                    &[],
                    None,
                    None,
                )?;
                json!({"threads":list["threads"],"next":list["next"]})
            };
            page["store"] = json!(store);
            Ok(page)
        }
        Request::Details { target } => details(client, &target).await,
        Request::Answer { target, ask, text } => {
            lookup(client, &target).await?;
            if text.trim().is_empty() {
                return Err("Empty answer".into());
            }
            let Some((question, asks::State::Open, node, _)) =
                asks::put(client, &target.name, &ask)
                    .await
                    .map_err(|e| e.to_string())?
            else {
                return Err("Question is no longer open".into());
            };
            let submit = json!({"bot":target.name,"bot_id":target.id,"delivery":"steer","prompt":asks::answer(&question,&text)});
            let receipt = crate::answer_once(client, &question.id, Some(node), submit).await?;
            Ok(json!({"store":store,"accepted":true,"handle":receipt["handle"]}))
        }
        Request::Send { target, text, key } => {
            lookup(client, &target).await?;
            if text.trim().is_empty() || key.is_empty() {
                return Err("Missing message or request ID".into());
            }
            let receipt = client
                .request(
                    "submit",
                    json!({"bot":target.name,"bot_id":target.id,
                "prompt":text,"request_id":format!("app-{key}"),"delivery":"steer"}),
                )
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({"store":store,"accepted":true,"handle":receipt["handle"]}))
        }
        Request::Wait { target, handle } => {
            lookup(client, &target).await?;
            let waited = client
                .request("wait", json!({"handles":[handle],"timeout_ms":15000}))
                .await
                .map_err(|e| e.to_string())?;
            let outcome = &waited["results"][&handle];
            let pending = outcome["pending"] == true;
            if !pending && !outcome["status"].is_string() {
                return Err("No result for this submission".into());
            }
            Ok(json!({"store":store,"pending":pending,"status":outcome["status"]}))
        }
        Request::Read {
            target,
            from,
            since,
        } => {
            lookup(client, &target).await?;
            let page = client
                .request(
                    "history_nodes",
                    json!({"bot":target.name,"from":from,"limit":48}),
                )
                .await
                .map_err(|e| e.to_string())?;
            let nodes: Vec<_> = page["nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|n| n["node"].as_i64())
                .rev()
                .collect();
            // Send only the suffix following the client's known head. A
            // changed branch or a gap larger than a page needs a new page.
            let cut = since
                .filter(|_| from.is_none())
                .and_then(|known| nodes.iter().position(|n| *n == known));
            let mut messages = Vec::new();
            let mut left = &nodes[cut.map_or(0, |i| i + 1)..];
            while !left.is_empty() {
                let read = client
                    .request("history_items", json!({"bot":target.name,"nodes":left}))
                    .await
                    .map_err(|e| e.to_string())?;
                let items = read["items"]
                    .as_array()
                    .filter(|a| !a.is_empty() && a.len() <= left.len())
                    .ok_or("Incomplete history")?;
                left = &left[items.len()..];
                for entry in items {
                    messages.extend(lines(entry));
                }
            }
            // History reads name a bot, so discard the page if it was replaced.
            let row = lookup(client, &target).await?;
            Ok(
                json!({"store":store,"messages":messages,"head":nodes.last(),"delta":cut.is_some(),"from":page["next_from"],"agent":row}),
            )
        }
    }
}

fn pins_file() -> Result<std::path::PathBuf, String> {
    Ok(crate::pinned::file(
        crate::STORE.get().ok_or("Missing store path")?,
    ))
}

async fn pins(client: &Client) -> Result<Value, String> {
    let names = crate::pinned::read_names(&pins_file()?).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    if !names.is_empty() {
        for bot in crate::standing::rows(client, &names)
            .await
            .map_err(|e| e.to_string())?
        {
            if let Some(row) = summary(&json!(bot)) {
                rows.push(row);
            }
        }
    }
    Ok(json!({"store":client.store(),"pins":names,"pinnedAgents":rows}))
}

/// The host's agents as `leads` last read them, each with its open
/// questions, so a change reads again only the agents it names.
struct Fleet {
    agents: Vec<crate::standing::Agent>,
    questions: std::collections::HashMap<String, usize>,
}

static FLEET: tokio::sync::Mutex<Option<Fleet>> = tokio::sync::Mutex::const_new(None);

/// Every project's leads, with what their agents are doing: the whole
/// host read once, then only the agents `changed` names, as the terminal's
/// standing reader keeps its fleet.
async fn projects(client: &Client, changed: Option<Vec<String>>) -> Result<Vec<Value>, String> {
    let mut fleet = FLEET.lock().await;
    match (fleet.as_mut(), changed) {
        (Some(fleet), Some(names)) => fleet.refresh(client, names).await?,
        _ => *fleet = Some(Fleet::read(client).await?),
    }
    fleet.as_ref().ok_or("Missing fleet")?.leads()
}

impl Fleet {
    // Reuse the TUI's live listing, ownership, folder labels and ask ledger.
    // Do not write the TUI's cached Projects page from this reader.
    async fn read(client: &Client) -> Result<Self, String> {
        let agents = crate::standing::list_live(client, crate::EVERY_PROJECT)
            .await
            .map_err(|e| e.to_string())?;
        let names: std::collections::HashSet<_> = agents.iter().map(|a| a.name.as_str()).collect();
        let mut asks =
            needs::scan_all(client, crate::EVERY_PROJECT, |name| names.contains(name)).await;
        let questions = (agents.iter())
            .filter_map(|bot| {
                let read = asks.as_mut()?.take(&bot.name)?;
                let open = read.open(bot.closed, bot.running_turn.is_some()).len();
                Some((bot.name.clone(), open))
            })
            .collect();
        Ok(Fleet { agents, questions })
    }

    async fn refresh(&mut self, client: &Client, names: Vec<String>) -> Result<(), String> {
        let rows = crate::standing::rows(client, &names)
            .await
            .map_err(|e| e.to_string())?;
        let since = crate::now_ms().saturating_sub(crate::projects::IDLE_AFTER_MS);
        // Kept as the live listing keeps it: open, a lead, or at work lately.
        let live = |bot: &crate::standing::Agent| {
            let recent = (bot.last.as_ref()).and_then(|l| l.finished_ms.or(l.started_ms));
            !bot.closed
                || bot.running_turn.is_some()
                || project::is_lead(&bot.name)
                || recent.is_some_and(|ms| ms >= since)
        };
        let gone: std::collections::HashSet<_> = names.iter().collect();
        let questions = &mut self.questions;
        self.agents.retain(|a| {
            let kept = !gone.contains(&a.name) && live(a);
            if !kept {
                questions.remove(&a.name);
            }
            kept
        });
        for name in &names {
            questions.remove(name);
        }
        for bot in rows {
            if !live(&bot) {
                continue;
            }
            // Its own asks only: the ledger's flags for this one agent.
            let read = needs::scan_all(client, &bot.name, |_| true)
                .await
                .and_then(|mut asks| asks.take(&bot.name));
            if let Some(read) = read {
                let open = read.open(bot.closed, bot.running_turn.is_some()).len();
                self.questions.insert(bot.name.clone(), open);
            }
            self.agents.push(bot);
        }
        Ok(())
    }

    fn leads(&self) -> Result<Vec<Value>, String> {
        use std::collections::HashMap;
        let makers: HashMap<_, _> = (self.agents.iter())
            .map(|a| (a.name.as_str(), a.maker()))
            .collect();
        let mut counts = HashMap::<String, (usize, usize, usize, u64)>::new();
        let mut agents = Vec::new();
        let mut labels = project::LeadLabels::default();
        let titles = crate::title::Noted::read(crate::STORE.get().ok_or("Missing store path")?);
        let now = crate::now_ms();
        let mut listed: Vec<_> = self.agents.iter().collect();
        listed.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for bot in listed {
            if bot.expire_ms.is_some() || project::is_internal(&bot.name) {
                continue;
            }
            let run = bot.running_turn.is_some();
            let count = counts
                .entry(crate::lead_of(&bot.name, &makers))
                .or_default();
            count.0 += self.questions.get(&bot.name).copied().unwrap_or_default();
            count.1 += usize::from(run);
            count.2 += usize::from(
                !bot.closed && !run && bot.last.as_ref().is_some_and(|l| l.status == "failed"),
            );
            count.3 = count.3.max(if run {
                now
            } else {
                bot.last
                    .as_ref()
                    .and_then(|l| l.finished_ms.or(l.started_ms))
                    .unwrap_or(0)
            });
            if !project::is_lead(&bot.name) || !bot.maker().is_empty() {
                continue;
            }
            let Some(mut row) = summary(&json!(bot)) else {
                continue;
            };
            let (title, role) = labels.folder(bot.workspace.as_deref().unwrap_or_default());
            row["titleText"] = json!(if bot.name.ends_with(".lead") {
                title.clone()
            } else {
                titles.of(&bot.name, bot.bot_id)
            });
            if bot.profile.is_none() {
                row["profile"] = json!(role.special());
            }
            agents.push(row);
        }
        for row in &mut agents {
            if let Some(&(asking, running, failed, last)) =
                counts.get(row["name"].as_str().unwrap_or_default())
            {
                row["questions"] = json!(asking);
                row["working"] = json!(running);
                row["failed"] = json!(failed);
                row["idle"] = json!(now.saturating_sub(last) >= crate::projects::IDLE_AFTER_MS);
            }
        }
        Ok(agents)
    }
}

async fn details(client: &Client, target: &Target) -> Result<Value, String> {
    let agent = lookup(client, target).await?;
    let bot = &target.name;
    let record = client
        .request("inspect", json!({"bot":bot}))
        .await
        .map_err(|e| e.to_string())?;
    let context = crate::context::Parts::from_record(&record, &[]);
    let open = needs::scan(client, bot)
        .await
        .ok_or("Could not read questions")?
        .open(agent["closed"] == true, agent["running"] == true);
    let approvals: Vec<_> = actions::approvals(client, bot)
        .await?
        .iter()
        .map(actions::card)
        .collect();
    let (widgets, ready) = widgets::render(client, &agent).await?;
    lookup(client, target).await?;
    let questions: Vec<_> = open.iter().map(question).collect();
    Ok(
        json!({"store":target.store,"details":{"questions":questions,"approvals":approvals,
        "notes":widgets,"ready":ready,"paused":PAUSED.load(std::sync::atomic::Ordering::Relaxed),"used":record["context_tokens"],
        "window":record["context_window"],"instructions":context.instructions,"tools":context.declared.0+context.built_in}}),
    )
}

fn question(ask: &asks::Ask) -> Value {
    let mut body = Vec::new();
    let mut options = Vec::new();
    for part in asks::says(ask, crate::now_ms() as i64 / 1000) {
        match part {
            asks::Said::Question(_) => {}
            asks::Said::Why(text) => body.push(text.to_owned()),
            asks::Said::Covers(text) => body.push(text.to_string()),
            asks::Said::Meanwhile(words) => {
                body.push(words.into_iter().map(|(text, _)| text).collect())
            }
            asks::Said::Choice {
                label,
                explanation,
                recommended,
                ..
            } => options
                .push(json!({"label":label,"explanation":explanation,"recommended":recommended})),
        }
    }
    json!({"id":ask.id,"title":ask.question,"body":body.join("\n"),"options":options})
}

fn lines(entry: &Value) -> Vec<Value> {
    if let Some(node) = entry["node"].as_i64()
        && entry["error"] == "item_too_large"
    {
        return vec![json!({"role":"notice","text":crate::oversized_history_notice(node)})];
    }
    crate::responses(&entry["item"])
        .iter()
        .filter_map(|item| {
            if matches!(
                item["type"].as_str(),
                Some("function_call" | "function_call_output")
            ) {
                let mut line =
                    json!({"role":"tool","text":item["name"].as_str().unwrap_or("Tool result")});
                if let Some(node) = entry["node"].as_i64() {
                    line["node"] = json!(node);
                }
                return Some(line);
            }
            let role = item["role"].as_str()?;
            if !matches!(role, "assistant" | "user") {
                return None;
            }
            let text = crate::text(item);
            (!text.is_empty()).then(|| json!({"role":role,"text":text}))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_task_is_pinned_across_name_reuse() {
        let row = json!({"name":"demo.review","bot_id":7,"created_by":"demo.lead"});
        let mut target = Target {
            name: "demo.review".into(),
            id: 7,
            store: "example".into(),
        };
        let task = pinned(&row, &target).unwrap();
        assert_eq!(task["project"], "demo");
        assert_eq!(task["lead"], false);
        target.id = 8;
        assert!(pinned(&row, &target).is_err());
        assert!(
            summary(&json!({"name":"demo.lead","created_by":"other.lead","bot_id":1})).is_none()
        );
        let deeper = json!({"name":"demo.deeper","created_by":"demo.review","bot_id":9});
        assert_eq!(summary(&deeper).unwrap()["project"], "demo");
    }
    #[test]
    fn transcript_keeps_notices_and_omits_tool_payloads() {
        assert_eq!(
            lines(&json!({"node":3,"error":"item_too_large"}))[0]["role"],
            "notice"
        );
        let entry = json!({"item":{"role":"assistant","content":[{"type":"text","text":"Done"},{"type":"tool_use","name":"read","id":"x","input":{"file":"private"}}]}});
        assert_eq!(
            lines(&entry),
            vec![
                json!({"role":"assistant","text":"Done"}),
                json!({"role":"tool","text":"read"})
            ]
        );
    }
}
