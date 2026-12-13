//! Problem reports: an agent that finds its task or its setup broken says
//! so with `report_problem`, and Sonny's tool host keeps the report as one
//! JSON line in a file beside the store (`STORE.problems`), which the
//! person reads later. A line holds when the report first and last came
//! (`first_ms`, `last_ms`), how many times (`count`), the agent, the turn
//! it last came from (`BOT/N`), the Sonny that kept it, the model that
//! turn ran on and the agent's words. The same words from the same agent
//! again count on their line rather than adding one. Nothing is removed.
//!
//! What the person has seen of them is kept beside it (`STORE.problems.seen`),
//! one line per report with when it last came as it was seen, so every
//! window agrees ([`crate::problems_view`] reads both). A report is new
//! until seen, and again once it comes after that.
use agent_client::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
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

/// One report as the file keeps it.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub struct Report {
    #[serde(default)]
    pub first_ms: i64,
    #[serde(default)]
    pub last_ms: i64,
    #[serde(default)]
    pub count: i64,
    pub agent: String,
    #[serde(default)]
    pub turn: String,
    #[serde(default)]
    pub sonny: String,
    #[serde(default)]
    pub model: Option<String>,
    pub problem: String,
}

/// When each report last came as it was seen, by its agent and words.
pub type Seen = HashMap<(String, String), i64>;

/// Whether `report` is new: never seen, or come again since.
pub fn is_new(report: &Report, seen: &Seen) -> bool {
    let key = (report.agent.clone(), report.problem.clone());
    seen.get(&key).is_none_or(|at| report.last_ms > *at)
}

/// The file beside the reports that keeps what was seen of them.
fn seen_file(file: &Path) -> PathBuf {
    let mut seen = file.as_os_str().to_owned();
    seen.push(".seen");
    PathBuf::from(seen)
}

/// The lines of `file`, none when there is none.
fn lines_of(file: &Path) -> Result<Vec<String>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    // The store can live in a workspace. Never copy another file through
    // a link into a newly published report or seen file.
    let input = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(file)
    {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    if !input.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err(format!("{}: not a regular file", file.display()));
    }
    let text = std::io::read_to_string(input).map_err(|e| e.to_string())?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn seen_in(file: &Path) -> Result<Seen, String> {
    let mut seen = Seen::new();
    for line in lines_of(&seen_file(file))? {
        let Ok(kept) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let (Some(agent), Some(problem), Some(at)) = (
            kept["agent"].as_str(),
            kept["problem"].as_str(),
            kept["last_ms"].as_i64(),
        ) {
            seen.insert((agent.to_owned(), problem.to_owned()), at);
        }
    }
    Ok(seen)
}

/// Every report beside `store`, with what was seen of them. A line that is
/// no report is passed over.
pub fn read(store: &Path) -> Result<(Vec<Report>, Seen), String> {
    let file = file(store);
    let reports = (lines_of(&file)?.iter())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    Ok((reports, seen_in(&file)?))
}

/// `reports` (each its agent, words and when it last came) kept as seen
/// beside `store`, under the lock the reports are kept under.
pub fn see(store: &Path, reports: &[(String, String, i64)]) -> Result<(), String> {
    let file = file(store);
    let _one = crate::pinned::lock(&file)?;
    let mut seen = seen_in(&file)?;
    for (agent, problem, at) in reports {
        let was = seen.entry((agent.clone(), problem.clone())).or_insert(*at);
        *was = (*was).max(*at);
    }
    let mut kept: Vec<_> = seen.into_iter().collect();
    kept.sort();
    let mut text = String::new();
    for ((agent, problem), at) in kept {
        text.push_str(&json!({"agent": agent, "problem": problem, "last_ms": at}).to_string());
        text.push('\n');
    }
    agent_client::files::replace_mode(&seen_file(&file), text.as_bytes(), 0o600)
}

/// Keep the report `call` makes in the reports beside `store`, and tell
/// every window of the store it came.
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
    let (file, store) = (file(store), store.to_owned());
    let now = crate::home::now_ms() as i64;
    tokio::task::spawn_blocking(move || {
        let fresh = keep(&file, report, now)?;
        crate::elsewhere::report(&store, &bot, fresh);
        Ok(())
    })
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
/// Whether it is the first new one: none was new before it.
fn keep(file: &Path, mut report: Value, now_ms: i64) -> Result<bool, String> {
    let _one = crate::pinned::lock(file)?;
    let mut lines = lines_of(file)?;
    let seen = seen_in(file)?;
    let mut fresh = true;
    let mut earlier = None;
    for (at, line) in lines.iter().enumerate() {
        let Ok(kept) = serde_json::from_str::<Report>(line) else {
            continue;
        };
        if fresh && is_new(&kept, &seen) {
            fresh = false;
        }
        if earlier.is_none() && report["agent"] == kept.agent && report["problem"] == kept.problem {
            earlier = Some((at, kept.first_ms, kept.count));
        }
        if !fresh && earlier.is_some() {
            break;
        }
    }
    report["last_ms"] = json!(now_ms);
    match earlier {
        Some((at, first_ms, count)) => {
            report["first_ms"] = json!(first_ms);
            report["count"] = json!(count.max(1).saturating_add(1));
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
    agent_client::files::replace_mode(file, text.as_bytes(), 0o600)?;
    Ok(fresh)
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

    #[test]
    fn reports_and_read_marks_require_their_lock() {
        let dir = std::env::temp_dir().join(crate::unique("problems-lock"));
        let store = dir.join("state.sqlite");
        let file = file(&store);
        std::fs::create_dir_all(dir.join("state.sqlite.problems.lock")).unwrap();
        assert!(keep(&file, json!({"agent": "shop.fix", "problem": "No disk"}), 1).is_err());
        assert!(see(&store, &[("shop.fix".into(), "No disk".into(), 1)]).is_err());
        assert!(!file.exists());
        assert!(!seen_file(&file).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The status row's notice comes with the first new report only: none
    /// again while any is new, and again once every one was seen; a repeat
    /// of one seen is new again, and its repeat while new tells nothing.
    #[test]
    fn a_report_is_the_first_new_only_when_none_was_new_before_it() {
        let dir = std::env::temp_dir().join(crate::unique("problems"));
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("state.sqlite");
        let file = file(&store);
        let report = |agent: &str| json!({"agent": agent, "problem": "No disk"});
        assert_eq!(keep(&file, report("shop.fix"), 1), Ok(true));
        assert_eq!(keep(&file, report("shop.web"), 2), Ok(false));
        assert_eq!(keep(&file, report("shop.fix"), 3), Ok(false));
        let (reports, seen) = super::read(&store).unwrap();
        assert!(reports.iter().all(|report| is_new(report, &seen)));
        let all: Vec<_> = (reports.iter())
            .map(|r| (r.agent.clone(), r.problem.clone(), r.last_ms))
            .collect();
        see(&store, &all).unwrap();
        let (reports, seen) = super::read(&store).unwrap();
        assert!(!reports.iter().any(|report| is_new(report, &seen)));
        // Seen, then come again: new again, and the first new.
        assert_eq!(keep(&file, report("shop.web"), 4), Ok(true));
        let (reports, seen) = super::read(&store).unwrap();
        let new: Vec<&str> = (reports.iter())
            .filter(|report| is_new(report, &seen))
            .map(|report| report.agent.as_str())
            .collect();
        assert_eq!(new, ["shop.web"]);
        assert_eq!(keep(&file, report("shop.web"), 5), Ok(false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_only_sidecar_open_requires_a_regular_file_at_its_own_name() {
        let dir = std::env::temp_dir().join(crate::unique("problems-input"));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain");
        let alias = dir.join("alias");
        assert!(lines_of(&plain).unwrap().is_empty());
        std::fs::write(&plain, "one\ntwo").unwrap();
        assert_eq!(lines_of(&plain).unwrap(), ["one", "two"]);
        std::os::unix::fs::symlink(&plain, &alias).unwrap();
        assert!(lines_of(&alias).is_err());
        assert!(lines_of(&dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_and_repeated_reports_replace_the_file_and_keep_prior_readers_intact() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(crate::unique("problems-replace"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("state.sqlite.problems");
        std::fs::write(&file, "half a li").unwrap();
        for (now, words) in [(10, "one"), (20, "two"), (30, "one")] {
            let before = std::fs::read_to_string(&file).unwrap();
            let reader = std::fs::File::open(&file).unwrap();
            let report = json!({"agent": "shop.a", "problem": words});
            assert_eq!(keep(&file, report, now), Ok(now == 10));
            assert_eq!(std::io::read_to_string(reader).unwrap(), before);
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let rows = read(&file);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], "half a li");
        assert_eq!(rows[1]["first_ms"], 10);
        assert_eq!(rows[1]["last_ms"], 30);
        assert_eq!(rows[1]["count"], 2);
        assert_eq!(rows[2]["problem"], "two");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
