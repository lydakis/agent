//! Only the plan and board fields need a read. The subject, its state
//! and its children come from the window’s existing lists.
use super::{Holding, Key};
use agent_client::Client;
use serde_json::{Value, json};
use std::path::Path;
const FAILED: &str = "read failed";

#[derive(Default)]
pub(super) struct Fields {
    pub step: Option<String>,
    pub held: Vec<Holding>,
}

pub(super) async fn fields(
    client: &Client,
    store: &Path,
    name: &str,
    key: Key,
) -> Result<Fields, &'static str> {
    let step = plan_at(client, name, key).await?;
    let (store, bot) = (store.to_owned(), name.to_owned());
    let held = tokio::task::spawn_blocking(move || {
        if !crate::board::on() {
            return None;
        }
        let home = std::env::var_os("HOME")?;
        boards(&store, Path::new(&home), &bot, key.id?)
    })
    .await
    .map_err(|_| FAILED)?
    .unwrap_or_default();
    Ok(Fields { step, held })
}

// Accept only the most recent plan call in the observed uninterrupted
// suffix and only with its actual successful output. Don't skip over a
// clear, an unresolved call, a different turn or a new request.
fn focus(turn: i64, head: i64, nodes: &Value, items: &Value) -> Option<String> {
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
                    return Some(step.into());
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

async fn plan_at(client: &Client, bot: &str, key: Key) -> Result<Option<String>, &'static str> {
    let (Some(id), Some(turn)) = (key.id, key.turn) else {
        return Ok(None);
    };
    // Tool calls don't necessarily move a followed row. Resolve this
    // agent's latest head once, never use a cached one as "now". The
    // immutable suffix has to belong to the row's incarnation and turn.
    #[derive(serde::Deserialize)]
    struct Listed {
        bots: Vec<crate::standing::Agent>,
    }
    let listed: Listed = client
        .request_as("bots", json!({"names":[bot],"limit":1}))
        .await
        .map_err(|_| FAILED)?;
    let current = listed
        .bots
        .first()
        .filter(|r| r.name == bot && r.bot_id == Some(id))
        .ok_or("agent changed")?;
    if Key::of(current).turn != Some(turn) {
        return Ok(None);
    }
    let Some(head) = current.head else {
        return Ok(None);
    };
    let page = client
        .request("history_nodes", json!({"bot":bot, "from":head,"limit":12}))
        .await
        .map_err(|_| FAILED)?;
    let nodes = page["nodes"].as_array().ok_or(FAILED)?;
    let ids: Vec<i64> = nodes
        .iter()
        .take(12)
        .take_while(|n| n["turn"] == turn)
        .map(|n| n["node"].as_i64())
        .collect::<Option<_>>()
        .ok_or(FAILED)?;
    if ids.first() != Some(&head) {
        return Ok(None);
    }
    let raw: Box<serde_json::value::RawValue> = client
        .request_as("history_items", json!({"bot":bot,"nodes":ids}))
        .await
        .map_err(|_| FAILED)?;
    if raw.get().len() > 128 * 1024 {
        return Ok(None);
    }
    tokio::task::spawn_blocking(move || {
        focus(turn, head, &page, &serde_json::from_str(raw.get()).ok()?)
    })
    .await
    .map_err(|_| FAILED)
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
        board: board.into(),
        thread: thread.into(),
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

#[cfg(test)]
mod tests {
    use super::*;
    const NAME: &str = "shop.audit";
    fn plan(step: &str) -> Value {
        json!({"items":[
            {"node":71,"item":{"type":"function_call_output","call_id":"a","output":"Plan set."}},
            {"node":70,"item":{"type":"function_call","name":"plan","call_id":"a",
                   "arguments":json!({"steps":["[x] Setup",step]}).to_string()}},
            {"node":69,"item":{"role":"user","content":[{"text":"private"}]}}
        ]})
    }

    fn nodes() -> Value {
        json!({"nodes":[{"node":71,"turn":23},{"node":70,"turn":23},{"node":69,"turn":23}]})
    }

    #[test]
    fn evidence_never_borrows_a_different_turn_or_looks_past_a_gap() {
        let data = plan("[>] Compare revised results");
        let sample = |n: &Value, items: &Value| json!(focus(23, 71, n, items));
        assert_eq!(sample(&nodes(), &data), "Compare revised results");
        assert!(focus(24, 71, &nodes(), &data).is_none());
        assert!(focus(23, 72, &nodes(), &data).is_none());
        for bad in [
            json!(null),
            json!({"node":71,"error":"item_too_large"}),
            json!({"node":72,"item":{"type":"function_call_output","call_id":"a","output":"Plan set."}}),
            json!({"node":71,"item":{"type":"function_call_output","call_id":"a","output":"not set"}}),
        ] {
            let mut cut = data.clone();
            cut["items"][0] = bad;
            assert!(sample(&nodes(), &cut).is_null());
        }
        let mut cleared = data.clone();
        cleared["items"][1]["item"]["arguments"] = json!(r#"{"steps":[]}"#);
        assert!(sample(&nodes(), &cleared).is_null());
        let mut ambiguous = data.clone();
        ambiguous["items"][1]["item"]["arguments"] =
            json!(r#"{"steps":["[>] First","[>] Second"]}"#);
        assert!(sample(&nodes(), &ambiguous).is_null());
    }

    #[test]
    fn only_the_board_can_say_what_work_is_still_held() {
        let mut posts = vec![
            json!({"by":"shop.lead","title":"Audit the exports","board":"shop/check","do":"open"}),
            json!({"do":"take","by":NAME,"by_id":12}),
        ];
        let held = |posts: &[Value]| holding("exports", NAME, 12, posts);
        let item = held(&posts).unwrap();
        assert_eq!(item.thread, "exports");
        assert_eq!(item.title, "Audit the exports");
        for action in ["done", "pause", "drop", "open", "fail"] {
            posts.push(json!({"do":action}));
            assert!(held(&posts).is_none());
            posts.pop();
        }
        for id in [json!(null), json!(11)] {
            posts[1]["by_id"] = id;
            assert!(held(&posts).is_none());
        }
    }

    #[test]
    fn thread_hints_are_checked_locally_without_consuming_or_changing_anything() {
        use std::fs::{create_dir_all, read_to_string, write};
        let (_root, home) = crate::testing::fixture();
        let store = home.join("store");
        let dir = crate::lookout::subs::dir(&store);
        create_dir_all(&dir).unwrap();
        let thread = crate::commons::dir(&home).join("exports.jsonl");
        create_dir_all(thread.parent().unwrap()).unwrap();
        let path = dir.join(format!("{NAME}.json"));
        let subscription = crate::board::post_follow("exports", Some(12), crate::board::HOLDS);
        let hints = json!({"subscriptions":[subscription.to_json()]}).to_string();
        write(&path, &hints).unwrap();
        let open =
            json!({"by":"shop.lead","title":"Audit the exports","board":"shop/check","do":"open"});
        let take = json!({"do":"take","by":NAME,"by_id":12});
        let posts = format!("{open}\n{take}\n");
        write(&thread, &posts).unwrap();
        let sample = || boards(&store, &home, NAME, 12).unwrap();
        assert_eq!(sample().len(), 1);
        assert!(boards(&store, &home, NAME, 13).unwrap().is_empty());
        assert_eq!(read_to_string(&path).unwrap(), hints);
        assert_eq!(read_to_string(&thread).unwrap(), posts);
        write(&thread, format!("{posts}{{\"do\":\"done\"}}\n")).unwrap();
        assert!(sample().is_empty());
        write(&thread, format!("{posts}{}", " ".repeat(64 * 1024))).unwrap();
        assert!(sample().is_empty());
    }
    // Cost with both history replies delivered as well: three targeted
    // requests in all, regardless of how many children the window knows.
    #[tokio::test]
    async fn items_4_and_9_use_the_latest_head_only_for_the_selected_agent_and_turn() {
        use std::sync::{Arc, Mutex};
        let log = Arc::new(Mutex::new(Vec::new()));
        let asked = log.clone();
        let client = crate::tests::daemon_answering_as_asked(move |q| {
            let op = q["op"].as_str().unwrap_or_default();
            match op {
                "bots" | "history_nodes" | "history_items" => asked.lock().unwrap().push(q.clone()),
                _ => return json!({}),
            }
            match op {
                "bots" => json!({"bots":[{"name":NAME,"bot_id":12,"head":71,"running_turn":23}]}),
                "history_nodes" => nodes(),
                _ => plan("[>] Compare revised results"),
            }
        })
        .await;
        let key = Key {
            id: Some(12),
            head: Some(50),
            turn: Some(23),
            maker: Some(1),
        };
        let step = plan_at(&client, NAME, key).await.unwrap();
        assert_eq!(step.as_deref(), Some("Compare revised results"));
        {
            let reads = log.lock().unwrap();
            assert_eq!(reads.len(), 3);
            assert_eq!(reads[0]["op"], "bots");
            assert_eq!(reads[0]["names"], json!([NAME]));
            assert_eq!(reads[0]["limit"], 1);
            assert_eq!(reads[1]["op"], "history_nodes");
            assert_eq!(reads[1]["bot"], NAME);
            assert_eq!(reads[1]["limit"], 12);
            assert_eq!(reads[1]["from"], 71);
            assert_eq!(reads[2]["op"], "history_items");
            assert_eq!(reads[2]["bot"], NAME);
            assert_eq!(reads[2]["nodes"], json!([71, 70, 69]));
        }
        assert!(
            plan_at(
                &client,
                NAME,
                Key {
                    id: Some(13),
                    ..key
                }
            )
            .await
            .is_err()
        );
        assert!(
            plan_at(
                &client,
                NAME,
                Key {
                    turn: Some(24),
                    ..key
                }
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(log.lock().unwrap().len(), 5);
    }
}
