//! Problem reports: an agent that finds its task or its setup broken says
//! so with `report_problem`, and Sonny's tool host keeps the report as one
//! JSON line in a file beside the store (`STORE.problems`), which the
//! person reads later. A line holds when the report first and last came
//! (`first_ms`, `last_ms`), how many times (`count`), the agent, the turn
//! it last came from (`BOT/N`), the Sonny that kept it, the model that
//! turn ran on and the agent's words. The same words from the same agent
//! again count on their line rather than adding one. Nothing is removed.
use agent_client::Client;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const TOOL: &str = "report_problem";

/// What every report is answered with.
const RECORDED: &str = "Recorded. Nobody will answer during this run.";

/// The tool as Sonny declares it on every agent.
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Report that your task or its setup looks broken: a tool failing without \
            an error, a sign-in refused, a file you were promised that isn't there. Name what is \
            broken; never include secrets or file contents.",
        "parameters": {
            "type": "object",
            "properties": {
                "problem": {"type": "string", "minLength": 1, "description": "What is broken."}
            },
            "required": ["problem"],
            "additionalProperties": false
        },
        "answered_by": crate::served::TAG
    })
}

/// The file beside `store` (as the daemon's store is found, canonical)
/// that keeps the reports.
pub fn file(store: &Path) -> PathBuf {
    let store = agent_client::socket::canonical_store(store).unwrap_or_else(|_| store.to_owned());
    let mut file = store.into_os_string();
    file.push(".problems");
    PathBuf::from(file)
}

/// Keep the report `call` makes in the reports beside `store`.
pub async fn answer(
    client: &Client,
    store: &Path,
    call: &Value,
) -> Result<String, (&'static str, String)> {
    let bot = call["bot"].as_str().unwrap_or_default().to_owned();
    let turn = call["turn"].as_i64().unwrap_or(0);
    // A turn's message is its number: the turn listed first after the one
    // before it is this one.
    let model = (client.request("turns", json!({"bot": bot, "after": turn - 1, "limit": 1})))
        .await
        .ok()
        .and_then(|page| {
            let turns = page["turns"].as_array()?;
            let this = turns.iter().find(|listed| listed["message"] == turn)?;
            this["model"].as_str().map(str::to_owned)
        });
    let report = json!({
        "agent": bot,
        "turn": format!("{bot}/{turn}"),
        "sonny": env!("CARGO_PKG_VERSION"),
        "model": model,
        "problem": call["arguments"]["problem"].as_str().unwrap_or_default().trim(),
    });
    let file = file(store);
    let now = crate::home::now_ms() as i64;
    tokio::task::spawn_blocking(move || keep(&file, report, now))
        .await
        .map_err(|e| e.to_string())
        .and_then(|kept| kept)
        .map_err(|e| ("report_unwritten", e))?;
    Ok(RECORDED.to_owned())
}

/// `report` kept in `file` at `now_ms`: on the line of the same agent's
/// same words, counted again, or on a new line after the rest. Every other
/// line stays as it was, one that is no report too. Every host's reports
/// reach the file one at a time, read to replace, under the lock beside it.
fn keep(file: &Path, mut report: Value, now_ms: i64) -> Result<(), String> {
    let _one = crate::pinned::lock(file);
    let mut lines: Vec<String> = match std::fs::read_to_string(file) {
        Ok(text) => text.lines().map(str::to_owned).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.to_string()),
    };
    let earlier = (lines.iter().enumerate()).find_map(|(at, line)| {
        let kept: Value = serde_json::from_str(line).ok()?;
        let same = kept["agent"] == report["agent"] && kept["problem"] == report["problem"];
        same.then_some((at, kept))
    });
    report["last_ms"] = json!(now_ms);
    match earlier {
        Some((at, kept)) => {
            report["first_ms"] = kept["first_ms"].clone();
            report["count"] = json!(kept["count"].as_i64().unwrap_or(1) + 1);
            lines[at] = report.to_string();
        }
        None => {
            report["first_ms"] = json!(now_ms);
            report["count"] = json!(1);
            lines.push(report.to_string());
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    agent_client::files::replace_mode(file, text.as_bytes(), 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &Path) -> Vec<Value> {
        (std::fs::read_to_string(file).unwrap().lines())
            .map(|line| serde_json::from_str(line).unwrap_or(json!(line)))
            .collect()
    }

    #[tokio::test]
    async fn a_report_is_kept_with_its_turn_model_and_sonny_and_answered_the_same_every_time() {
        let dir = std::env::temp_dir().join(crate::unique("problems"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let client = crate::tests::daemon_answering(|asked| match asked["op"].as_str() {
            Some("turns") if asked["bot"] == "shop.fix" && asked["after"] == 41 => {
                json!({"turns": [{"message": 42, "model": "bedrock/claude"}]})
            }
            _ => json!({"error": {"code": "unexpected"}}),
        })
        .await;
        let call = |bot: &str, turn: i64, problem: &str| {
            json!({"bot": bot, "turn": turn, "call_id": "c1", "name": TOOL,
                "arguments": {"problem": problem}})
        };
        for (bot, turn, problem) in [
            ("shop.fix", 42, " The gh sign-in is refused. "),
            ("shop.fix", 43, "The gh sign-in is refused."),
            ("shop.web", 7, "The gh sign-in is refused."),
        ] {
            let said = answer(&client, &store, &call(bot, turn, problem)).await;
            assert_eq!(said, Ok(RECORDED.to_owned()));
        }
        let [fix, web] = &read(&file(&store))[..] else {
            panic!("two lines");
        };
        // The same agent's same words count on their line, which tells the
        // last turn they came from; with no model the daemon could tell.
        assert_eq!(fix["agent"], "shop.fix");
        assert_eq!(fix["problem"], "The gh sign-in is refused.");
        assert_eq!(fix["count"], 2);
        assert_eq!(fix["turn"], "shop.fix/43");
        assert_eq!(fix["model"], Value::Null);
        assert_eq!(fix["sonny"], env!("CARGO_PKG_VERSION"));
        assert!(fix["first_ms"].as_i64().unwrap() <= fix["last_ms"].as_i64().unwrap());
        // Another agent's are its own.
        assert_eq!(
            (web["agent"].clone(), web["count"].clone()),
            (json!("shop.web"), json!(1))
        );
        // The first report's turn ran on the model the daemon lists.
        std::fs::remove_file(file(&store)).unwrap();
        answer(&client, &store, &call("shop.fix", 42, "x"))
            .await
            .unwrap();
        assert_eq!(read(&file(&store))[0]["model"], "bedrock/claude");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reports_kept_at_once_lose_no_line_and_a_line_that_is_no_report_stays() {
        let dir = std::env::temp_dir().join(crate::unique("problems"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.sqlite.problems");
        std::fs::write(&file, "half a li\n").unwrap();
        let writers: Vec<_> = (0..16)
            .map(|n| {
                let file = file.clone();
                std::thread::spawn(move || {
                    for words in ["a", "b"] {
                        let report = json!({"agent": format!("shop.t{n}"), "problem": words});
                        keep(&file, report, 1).unwrap();
                    }
                    keep(&file, json!({"agent": "shop.all", "problem": "c"}), 2).unwrap();
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let lines = read(&file);
        assert_eq!(lines[0], "half a li");
        assert_eq!(lines.len(), 1 + 16 * 2 + 1);
        let all = lines
            .iter()
            .find(|line| line["agent"] == "shop.all")
            .unwrap();
        assert_eq!(all["count"], 16);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
