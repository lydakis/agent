//! Only the plan and board fields need a read. The subject, its state
//! and its children come from the window's existing lists.
use super::Holding;
use agent_client::Client;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Default)]
pub(super) struct Fields {
    pub step: Option<String>,
    pub held: Vec<Holding>,
}

/// One page of the agent's newest history as the daemon pages it, its
/// latest turn's items, and the work its own follows say it holds.
pub(super) async fn fields(client: &Client, store: &Path, bot: &str) -> Result<Fields, String> {
    let page = client
        .request("history_nodes", json!({"bot": bot}))
        .await
        .map_err(|e| e.to_string())?;
    let nodes = page["nodes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let turn = nodes.first().map(|node| &node["turn"]);
    let ids: Vec<i64> = (nodes.iter())
        .take_while(|node| Some(&node["turn"]) == turn)
        .filter_map(|node| node["node"].as_i64())
        .collect();
    let step = match ids.is_empty() {
        true => None,
        false => step(
            &client
                .request("history_items", json!({"bot": bot, "nodes": ids}))
                .await
                .map_err(|e| e.to_string())?,
        ),
    };
    let (store, bot) = (store.to_owned(), bot.to_owned());
    let held = tokio::task::spawn_blocking(move || {
        let home = std::env::var_os("HOME")?;
        crate::board::on().then(|| holds(&store, Path::new(&home), &bot))
    })
    .await
    .map_err(|e| e.to_string())?
    .unwrap_or_default();
    Ok(Fields { step, held })
}

/// The step in progress in the newest `plan` call of `items`, newest
/// first: none when that call cleared the plan or has none doing.
fn step(items: &Value) -> Option<String> {
    let call = (items["items"].as_array()?.iter())
        .flat_map(|entry| crate::responses(&entry["item"]).into_iter().rev())
        .find(|part| part["type"] == "function_call" && part["name"] == crate::plan::TOOL)?;
    let arguments = serde_json::from_str(call["arguments"].as_str()?).ok()?;
    (crate::plan::steps(&arguments)?.iter())
        .find_map(|step| Some(step.strip_prefix("[>] ")?.trim().to_owned()))
}

/// The work `bot` holds: each thread it follows as its holder, where the
/// thread's board still has it taken by `bot`.
fn holds(store: &Path, home: &Path, bot: &str) -> Vec<Holding> {
    (crate::lookout::subs::read(store, bot).into_iter())
        .filter(|sub| sub.about.as_deref() == Some(crate::board::HOLDS))
        .filter_map(|sub| {
            let thread = sub.name.strip_prefix("commons.")?;
            let path = crate::commons::dir(home).join(format!("{thread}.jsonl"));
            let summary = crate::commons::summary(thread, &path)?;
            let work = &summary["work"];
            (work["state"] == "taken" && work["holder"] == bot).then(|| Holding {
                board: work["board"].as_str().unwrap_or_default().to_owned(),
                thread: thread.to_owned(),
                title: crate::board::title_of(&summary).to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const NAME: &str = "shop.audit";

    fn plan(steps: Value) -> Value {
        json!({"items":[
            {"node":71,"item":{"type":"function_call_output","call_id":"b","output":"done"}},
            {"node":70,"item":{"type":"function_call","name":"plan","call_id":"a",
                   "arguments":json!({"steps":steps}).to_string()}},
            {"node":69,"item":{"type":"function_call","name":"plan","call_id":"z",
                   "arguments":json!({"steps":["[>] Older"]}).to_string()}},
        ]})
    }

    #[test]
    fn item_4_the_newest_plan_call_names_the_step_in_progress() {
        let doing = plan(json!([
            "[x] Setup",
            "[>] Compare revised results",
            "[ ] Ship"
        ]));
        assert_eq!(step(&doing).as_deref(), Some("Compare revised results"));
        assert_eq!(step(&plan(json!([]))), None);
        assert_eq!(step(&plan(json!(["[x] Setup", "[ ] Ship"]))), None);
        assert_eq!(step(&json!({"items":[]})), None);
    }

    #[test]
    fn item_4_holds_is_the_work_the_board_still_has_taken_by_the_agent() {
        use std::fs::{create_dir_all, write};
        let (_root, home) = crate::testing::fixture();
        let store = home.join("store");
        create_dir_all(crate::lookout::subs::dir(&store)).unwrap();
        let commons = crate::commons::dir(&home);
        create_dir_all(&commons).unwrap();
        let follows = (["exports", "invoices"].iter())
            .map(|thread| {
                crate::board::post_follow(thread, Some(12), crate::board::HOLDS).to_json()
            })
            .chain([crate::board::post_follow("rates", Some(12), crate::board::POSTED).to_json()])
            .collect::<Vec<_>>();
        write(
            crate::lookout::subs::dir(&store).join(format!("{NAME}.json")),
            json!({"subscriptions": follows}).to_string(),
        )
        .unwrap();
        let thread = |title: &str, by: &str| {
            let open = json!({"by":"shop.lead","title":title,"board":"shop/check","do":"open"});
            format!("{open}\n{}\n", json!({"do":"take","by":by,"by_id":12}))
        };
        write(
            commons.join("exports.jsonl"),
            thread("Audit the exports", NAME),
        )
        .unwrap();
        write(
            commons.join("invoices.jsonl"),
            thread("Audit invoices", "shop.other"),
        )
        .unwrap();
        write(commons.join("rates.jsonl"), thread("Audit rates", NAME)).unwrap();
        let held = holds(&store, &home, NAME);
        assert_eq!(held.len(), 1);
        assert_eq!(
            (
                held[0].thread.as_str(),
                held[0].title.as_str(),
                held[0].board.as_str()
            ),
            ("exports", "Audit the exports", "shop/check")
        );
        let done = format!(
            "{}{}\n",
            thread("Audit the exports", NAME),
            json!({"do":"done","by":NAME})
        );
        write(commons.join("exports.jsonl"), done).unwrap();
        assert!(holds(&store, &home, NAME).is_empty());
    }

    #[tokio::test]
    async fn items_4_and_9_two_reads_of_the_agents_newest_turn_only() {
        use std::sync::{Arc, Mutex};
        let log = Arc::new(Mutex::new(Vec::new()));
        let asked = log.clone();
        let client = crate::tests::daemon_answering_as_asked(move |q| {
            asked.lock().unwrap().push(q.clone());
            match q["op"].as_str().unwrap_or_default() {
                "history_nodes" => json!({"nodes":[{"node":71,"turn":23},{"node":70,"turn":23},
                    {"node":69,"turn":22}],"next_from":68}),
                "history_items" => plan(json!(["[>] Compare revised results"])),
                _ => json!({}),
            }
        })
        .await;
        let read = fields(&client, Path::new("/nonexistent"), NAME)
            .await
            .unwrap();
        assert_eq!(read.step.as_deref(), Some("Compare revised results"));
        let reads = log.lock().unwrap();
        let reads: Vec<_> = (reads.iter())
            .filter(|q| q["op"] == "history_nodes" || q["op"] == "history_items")
            .collect();
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0]["bot"], NAME);
        assert!(reads[0]["from"].is_null() && reads[0]["limit"].is_null());
        assert_eq!(reads[1]["nodes"], json!([71, 70]));
    }
}
