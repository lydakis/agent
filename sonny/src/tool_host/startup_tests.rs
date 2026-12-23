//! Only the socket stand-in and scratch markers: no live host or config.
use super::startup::{PAGE, creators};
use super::*;
use std::sync::Mutex;

/// The walks over the agents in use, first in a pass: none here.
fn in_use(asked: &Value) -> Option<Value> {
    (asked["op"] == "bots" && (asked["open"] == true || asked["turn_since_ms"].is_i64()))
        .then(|| json!({"bots": [], "next_after": null}))
}

fn page(asked: &Value) -> Value {
    assert_ne!(asked["open"], true);
    if asked["after"].is_null() {
        json!({"bots": [{"name":"a", "bot_id":1, "closed_ms":1}], "next_after":"a"})
    } else {
        assert_eq!(asked["after"], "a");
        json!({"bots": [{"name":"z", "bot_id":2}], "next_after":null})
    }
}

#[tokio::test]
async fn a_failed_consumer_retries_alone_and_a_finished_store_does_not_list_again() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("state.sonny-migrated");
    let files = agent_client::config::home_in(&dir).join("reactions");
    std::fs::create_dir_all(&files).unwrap();
    let file = files.join(format!("{}.json", crate::reactions::key(&dir, 1)));
    std::fs::write(file, r#"{"5":["👍"]}"#).unwrap();
    let client = crate::tests::daemon_answering(move |q| {
        let op = q["op"].as_str().unwrap();
        let mut log = seen.lock().unwrap();
        let retry = log.iter().any(|line: &String| line == "relate:a");
        log.push(format!("{op}:{}", q["bot"].as_str().unwrap_or("")));
        match op {
            "bots" => page(q),
            "history_nodes" => json!({"nodes":[], "next_from":null}),
            "relations" => json!({"relations":[], "next_before":null}),
            "flagged" => json!({"flagged":[], "next_after":null}),
            "relate" if !retry => json!({"error":"busy","detail":"again"}),
            _ => json!({}),
        }
    })
    .await;
    histories(&client, &record, Some(&dir), &dir).await;
    assert!(crate::upgrade::done(&record, crate::asks::RELATED));
    assert!(crate::upgrade::done(&record, crate::asks::FLAGGED));
    assert!(crate::upgrade::done(&record, crate::margin::BACKFILLED));
    assert!(!crate::upgrade::done(&record, crate::reactions::RELATED));
    {
        let log = requests.lock().unwrap();
        let pages: Vec<_> = log
            .iter()
            .enumerate()
            .filter(|(_, s)| *s == "bots:")
            .collect();
        assert_eq!(pages.len(), 2);
        assert!(log[..pages[1].0].iter().any(|s| s == "relate:a"));
        for name in ["a", "z"] {
            let node = format!("history_nodes:{name}");
            assert_eq!(log.iter().filter(|s| **s == node).count(), 2);
        }
    }
    let before = requests.lock().unwrap().len();
    histories(&client, &record, Some(&dir), &dir).await;
    assert!(crate::upgrade::done(&record, crate::reactions::RELATED));
    {
        let log = requests.lock().unwrap();
        let retry = &log[before..];
        assert_eq!(retry.iter().filter(|s| *s == "bots:").count(), 2);
        assert!(retry.iter().any(|s| s == "relate:a"));
        assert!(!retry.iter().any(|s| s.starts_with("history_nodes:")));
    }
    requests.lock().unwrap().clear();
    histories(&client, &record, Some(&dir), &dir).await;
    assert_eq!(requests.lock().unwrap().as_slice(), ["flagged:*"]);
}

#[tokio::test]
async fn an_interrupted_listing_marks_no_consumer_and_does_not_convert_a_prefix() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("state.sonny-migrated");
    let changed = Arc::new(Mutex::new(false));
    let seen = changed.clone();
    let client = crate::tests::daemon_answering(move |q| match q["op"].as_str() {
        Some("bots") if q["after"].is_null() => {
            let mut p = page(q);
            p["bots"][0]["declared_digest"] = json!("d");
            p
        }
        Some("bots") => json!({"error":"unavailable","detail":"lost page"}),
        Some("inspect") => json!({"declared_digest":"d",
            "declared":[{"name":"memory","answered_by":crate::served::TAG}]}),
        Some("configure") => {
            *seen.lock().unwrap() = true;
            json!({})
        }
        Some("history_nodes") => json!({"nodes":[]}),
        Some("relations") => json!({"relations":[]}),
        _ => json!({}),
    })
    .await;
    histories(&client, &record, Some(&dir), &dir).await;
    assert!(crate::upgrade::lines(&record).is_empty());
    assert!(!crate::declared::move_onto(&client, &crate::declared::sets(), &record).await);
    assert!(!*changed.lock().unwrap());
}

#[tokio::test]
async fn a_late_closed_holder_still_denies_a_missing_tool_to_the_first_page() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("store.sonny-migrated");
    let configured = Arc::new(Mutex::new(Vec::new()));
    let seen = configured.clone();
    let client = crate::tests::daemon_answering(move |q| match q["op"].as_str() {
        Some("bots") => {
            let mut p = page(q);
            let row = &mut p["bots"][0];
            row["declared_digest"] = row["name"].clone();
            row["closed_ms"] = json!(3);
            p
        }
        Some("inspect") => {
            let name = if q["bot"] == "z" { "memory" } else { "follows" };
            json!({"declared_digest":q["bot"],
                "declared":[{"name":name,"answered_by":crate::served::TAG}]})
        }
        Some("configure") => {
            seen.lock().unwrap().push(q.clone());
            json!({})
        }
        _ => json!({}),
    })
    .await;
    assert!(crate::declared::move_onto(&client, &crate::declared::sets(), &record).await);
    let changes = configured.lock().unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["bot_id"], 1);
    assert_eq!(changes[0]["select"]["remove"], json!(["memory"]));
}

#[tokio::test]
async fn a_page_resolves_a_later_closed_creator_but_not_a_reused_name() {
    for id in [2, 9] {
        let client = crate::tests::daemon_answering(move |q| {
            assert_eq!(q["op"], "bots");
            assert_eq!(q["names"], json!(["z"]));
            assert_ne!(q["open"], true);
            json!({"bots":[{"name":"z","bot_id":id,"closed_ms":3}],"next_after":null})
        })
        .await;
        let bots = [json!({"name":"a","bot_id":1,"created_by":"z","created_by_id":2})];
        let live = creators(&client, &bots).await.unwrap();
        assert_eq!(live.contains(&2), id == 2);
    }
}

#[tokio::test]
async fn refresh_streams_each_page_and_retries_a_partial_pass() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let client = crate::tests::daemon_answering(move |q| {
        if let Some(none) = in_use(q) {
            return none;
        }
        let op = q["op"].as_str().unwrap();
        let mut log = seen.lock().unwrap();
        log.push(op.to_owned());
        if op == "bots" {
            if log.len() == 3 {
                return json!({"error":"interrupted","detail":"lost page"});
            }
            return page(q);
        }
        json!({"declared":[]})
    })
    .await;
    let config = crate::config_file::Config::default();
    let mut pending = Pending::default();
    let mut tally = Tally::default();
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    assert!(pending.rescan);
    assert!(tally.incomplete);
    assert_eq!(tally.read, 1);
    assert_eq!(log.lock().unwrap().as_slice(), ["bots", "inspect", "bots"]);
    let mut retry = Tally::default();
    refresh(&client, &config, None, None, None, &mut pending, &mut retry).await;
    assert!(!pending.rescan);
    assert!(!retry.incomplete);
    assert!(pending.busy.is_empty());
    assert_eq!(retry.read, 2);
}

#[test]
fn a_busy_fleet_does_not_turn_the_retry_list_into_a_second_snapshot() {
    let mut pending = Pending::default();
    for id in 1..=1_000 {
        pending.retry(&json!({"name":format!("b{id}"),"bot_id":id,"tools":["large"]}));
        if id == PAGE {
            assert_eq!(pending.busy.len(), PAGE);
            assert!(pending.busy.iter().all(|bot| bot.get("tools").is_none()));
        }
    }
    assert!(pending.rescan);
    assert!(pending.busy.is_empty());
}

#[tokio::test]
async fn a_short_creator_lookup_does_not_make_an_orphan() {
    let client = crate::tests::daemon_answering(|q| {
        assert_eq!(q["names"], json!(["a", "z"]));
        if q["after"].is_null() {
            page(q)
        } else {
            json!({"error":"lost_page","detail":"read again"})
        }
    })
    .await;
    let bots = [
        json!({"name":"child", "bot_id":3,"created_by":"a","created_by_id":1}),
        json!({"name":"other", "bot_id":4,"created_by":"z","created_by_id":2}),
    ];
    assert!(creators(&client, &bots).await.is_err());
}

#[tokio::test]
async fn a_failed_inspect_retries_only_that_incarnation() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let client = crate::tests::daemon_answering(move |q| {
        if let Some(none) = in_use(q) {
            return none;
        }
        seen.lock().unwrap().push(q.clone());
        if q["op"] == "bots" {
            return page(q);
        }
        if q["bot_id"] == 1 && seen.lock().unwrap().len() == 2 {
            return json!({"error":"busy","detail":"again"});
        }
        json!({"declared":[]})
    })
    .await;
    let config = crate::config_file::Config::default();
    let mut pending = Pending::default();
    let mut tally = Tally::default();
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    assert_eq!((tally.failed, tally.read), (1, 1));
    assert_eq!(pending.busy.len(), 1);
    assert!(!pending.rescan);
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[4]["op"], "inspect");
    assert_eq!(requests[4]["bot_id"], 1);
    assert!(pending.busy.is_empty());
}

#[tokio::test]
async fn an_unfinished_conversion_is_retried_not_certified_by_the_first_walk() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("store.sonny-migrated");
    let lists = Arc::new(Mutex::new(0));
    let seen = lists.clone();
    let client = crate::tests::daemon_answering(move |q| match q["op"].as_str() {
        Some("bots") => {
            let mut lists = seen.lock().unwrap();
            *lists += 1;
            if *lists == 4 {
                return json!({"error":"busy","detail":"second walk interrupted"});
            }
            let mut p = page(q);
            p["bots"][0]["declared_digest"] = json!("shared");
            p
        }
        Some("inspect") => json!({"declared_digest":"shared",
            "declared":[{"name":"memory","answered_by":crate::served::TAG}]}),
        _ => json!({}),
    })
    .await;
    let sets = crate::declared::sets();
    assert!(!crate::declared::move_onto(&client, &sets, &record).await);
    assert!(crate::declared::move_onto(&client, &sets, &record).await);
    assert_eq!(*lists.lock().unwrap(), 6);
}

#[tokio::test]
async fn an_unread_step_keeps_the_question_import_and_flags_pending_only() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("state.sonny-migrated");
    let client = crate::tests::daemon_answering(|q| match q["op"].as_str() {
        Some("bots") => page(q),
        Some("history_nodes") if q["oldest_first"] == true => json!({"nodes":[]}),
        Some("history_nodes") => json!({"nodes":[{"node":5,"turn":1}]}),
        Some("history_items") => json!({"items":[{"node":5,"stepped":["call"]}]}),
        Some("step_calls") => json!({"error":"interrupted"}),
        Some("relations") => json!({"relations":[]}),
        _ => json!({}),
    })
    .await;
    histories(&client, &record, None, &dir).await;
    assert_eq!(crate::upgrade::lines(&record), [crate::margin::BACKFILLED]);
}

#[tokio::test]
async fn reconnect_after_a_converted_prefix_uses_the_original_holdings() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("store.sonny-migrated");
    let setup = |reconnect: bool, saved: PathBuf, changes: Arc<Mutex<Vec<Value>>>| async move {
        crate::tests::daemon_answering(move |q| match q["op"].as_str() {
            Some("bots")
                if !reconnect && q["after"] == "a" && !changes.lock().unwrap().is_empty() =>
            {
                json!({"error":"interrupted"})
            }
            Some("bots") => {
                let mut p = page(q);
                let row = &mut p["bots"][0];
                row["declared_digest"] = if reconnect && row["name"] == "a" {
                    json!("converted")
                } else {
                    json!("old")
                };
                p
            }
            Some("inspect") => {
                let mut tools = vec![json!({"name":"memory","answered_by":crate::served::TAG})];
                let digest = if reconnect && q["bot"] == "a" {
                    tools.push(json!({"name":"follows","answered_by":crate::served::TAG}));
                    "converted"
                } else {
                    "old"
                };
                json!({"declared_digest":digest,"declared":tools})
            }
            Some("configure") => {
                let held = crate::upgrade::held_tools(&saved).unwrap().unwrap();
                assert!(held.contains("memory"));
                assert!(!held.contains("follows"));
                changes.lock().unwrap().push(q.clone());
                json!({})
            }
            _ => json!({}),
        })
        .await
    };
    let sets = crate::declared::sets();
    let changes = Arc::new(Mutex::new(Vec::new()));
    let client = setup(false, record.clone(), changes.clone()).await;
    assert!(!crate::declared::move_onto(&client, &sets, &record).await);
    assert!(!crate::upgrade::done(&record, crate::declared::ONTO_SETS));
    assert_eq!(changes.lock().unwrap().len(), 1);
    drop(client);
    crate::upgrade::add(&record, &[crate::asks::RELATED.to_owned()]);
    let client = setup(true, record.clone(), changes.clone()).await;
    assert!(crate::declared::move_onto(&client, &sets, &record).await);
    let last = changes.lock().unwrap().last().unwrap().clone();
    assert_eq!(last["bot"], "z");
    assert!(last["select"].is_null(), "follows was new for both");
    assert!(crate::upgrade::done(&record, crate::declared::ONTO_SETS));
    assert!(crate::upgrade::done(&record, crate::asks::RELATED));
    assert!(crate::upgrade::held_tools(&record).unwrap().is_none());
}

#[tokio::test]
async fn a_damaged_preflight_never_grants_tools_or_resets_the_record() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    std::fs::create_dir_all(&dir).unwrap();
    let record = dir.join("store.sonny-migrated");
    for bad in [
        "tool-sets:[",
        "tool-sets:[]\ntool-sets:[]",
        r#"tool-sets:["not a name"]"#,
    ] {
        std::fs::write(&record, bad).unwrap();
        let client =
            crate::tests::daemon_answering(|_| panic!("damaged migration must stop")).await;
        assert!(!crate::declared::move_onto(&client, &[], &record).await);
        assert_eq!(std::fs::read_to_string(&record).unwrap(), bad);
    }
}

#[tokio::test]
async fn a_failed_flag_pass_after_import_is_retried_without_reading_the_histories_again() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("store.sonny-migrated");
    crate::upgrade::add(&record, &[crate::asks::FLAGGED.to_owned()]);
    let client = crate::tests::daemon_answering(|q| match q["op"].as_str() {
        Some("bots") => json!({"bots":[],"next_after":null}),
        Some("flagged") => json!({"flagged":[]}),
        Some("relations") => json!({"error":"interrupted"}),
        _ => unreachable!(),
    })
    .await;
    histories(&client, &record, None, &dir).await;
    assert!(crate::upgrade::done(&record, crate::asks::RELATED));
    assert!(!crate::upgrade::done(&record, crate::asks::FLAGGED));
    let again = crate::tests::daemon_answering(|q| match q["op"].as_str() {
        Some("flagged") => json!({"flagged":[]}),
        Some("relations") => json!({"relations":[]}),
        _ => unreachable!(),
    })
    .await;
    histories(&again, &record, None, &dir).await;
    assert!(crate::upgrade::done(&record, crate::asks::FLAGGED));
}

#[tokio::test]
async fn startup_writers_preserve_each_others_steps_and_fail_on_unreadable_state() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let dir = scratch.path().join("state");
    let record = dir.join("store.sonny-migrated");
    let names = [String::from("memory")].into();
    let (asks, sets) = tokio::join!(
        crate::upgrade::record_steps(&record, vec![crate::asks::RELATED.to_owned()]),
        crate::upgrade::remember_tools(&record, &names),
    );
    asks.unwrap();
    sets.unwrap();
    assert!(crate::upgrade::done(&record, crate::asks::RELATED));
    assert_eq!(crate::upgrade::held_tools(&record).unwrap(), Some(names));
    std::fs::write(&record, [0xff]).unwrap();
    assert!(
        crate::upgrade::record_steps(&record, vec![crate::asks::FLAGGED.to_owned()])
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&record).unwrap(), [0xff]);
}

#[tokio::test]
async fn a_busy_agent_retries_by_identity_and_a_pending_non_sonny_list_is_left_alone() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let client = crate::tests::daemon_answering(move |q| {
        if let Some(none) = in_use(q) {
            return none;
        }
        let mut log = seen.lock().unwrap();
        log.push(q.clone());
        match q["op"].as_str() {
            Some("bots") => page(q),
            Some("inspect") => {
                let mut bot = json!({"declared":[{"name":"memory","answered_by":crate::served::TAG}],
                    "settings":{}, "fallback":"provider/old"});
                if q["bot"] == "z" {
                    bot["configure_pending"] = json!({"declare":[]});
                }
                bot
            }
            Some("configure") => {
                assert_eq!(q["bot_id"], 1);
                if log.iter().filter(|r| r["op"] == "configure").count() == 1 {
                    json!({"error":"bot_busy"})
                } else {
                    json!({"changed":true})
                }
            }
            _ => unreachable!(),
        }
    }).await;
    let config = crate::config_file::Config::default();
    let mut pending = Pending::default();
    let mut tally = Tally::default();
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    assert_eq!(pending.busy.len(), 1);
    assert_eq!(pending.busy[0]["bot_id"], 1);
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    assert!(pending.busy.is_empty());
    assert_eq!((tally.busy, tally.configured, tally.read), (1, 1, 3));
    let log = requests.lock().unwrap();
    assert_eq!(log.iter().filter(|q| q["op"] == "bots").count(), 2);
}

#[tokio::test]
async fn a_pass_brings_the_agents_in_use_first_and_each_once() {
    let configured = Arc::new(Mutex::new(Vec::new()));
    let seen = configured.clone();
    let row = |name: &str, id: i64| json!({"name": name, "bot_id": id});
    let client = crate::tests::daemon_answering(move |q| match q["op"].as_str() {
        Some("bots") if q["open"] == true => {
            json!({"bots": [row("m", 2), row("z", 4)], "next_after": null})
        }
        Some("bots") if q["turn_since_ms"].is_i64() => {
            let week = crate::projects::IDLE_AFTER_MS as i64;
            let since = crate::fuzzy::now_ms() - q["turn_since_ms"].as_i64().unwrap();
            assert!((week..week + 60_000).contains(&since));
            json!({"bots": [row("r", 3), row("z", 4)], "next_after": null})
        }
        Some("bots") => {
            let rows = [row("a", 1), row("m", 2), row("r", 3), row("z", 4)];
            json!({"bots": rows, "next_after": null})
        }
        Some("inspect") => json!({"settings": {},
            "declared": [{"name": "memory", "answered_by": crate::served::TAG}]}),
        Some("configure") => {
            seen.lock()
                .unwrap()
                .push(q["bot"].as_str().unwrap().to_owned());
            // One at work takes it at its turn's end, before its next.
            if q["bot"] == "m" {
                json!({"changed": true, "configure_pending": q["settings"].clone()})
            } else {
                json!({"changed": true})
            }
        }
        _ => unreachable!(),
    })
    .await;
    let config = crate::config_file::Config::default();
    let mut pending = Pending::default();
    let mut tally = Tally::default();
    refresh(&client, &config, None, None, None, &mut pending, &mut tally).await;
    assert_eq!(configured.lock().unwrap().as_slice(), ["m", "z", "r", "a"]);
    assert_eq!((tally.bots, tally.read, tally.configured), (4, 4, 4));
    assert!(pending.busy.is_empty() && !pending.rescan);
}

#[tokio::test]
async fn a_pass_giving_what_the_last_one_did_looks_only_at_those_run_since_and_orphans() {
    let scratch = agent_client::test_home::Scratch::new().unwrap();
    let file = scratch.path().join("state.sonny-configured");
    let inspected = Arc::new(Mutex::new(Vec::new()));
    let seen = inspected.clone();
    let client = crate::tests::daemon_answering(move |q| match q["op"].as_str() {
        Some("bots") if q["open"] == true => {
            json!({"bots": [{"name": "open", "bot_id": 1}], "next_after": null})
        }
        Some("bots") if q["turn_since_ms"] == 77 => {
            json!({"bots": [{"name": "ran", "bot_id": 2}], "next_after": null})
        }
        // The makers of the last page's agents: one gone.
        Some("bots") if q["names"].is_array() => {
            assert_eq!(q["names"], json!(["gone", "open"]));
            json!({"bots": [{"name": "open", "bot_id": 1}], "next_after": null})
        }
        Some("bots") => json!({"bots": [
            {"name": "done", "bot_id": 3},
            {"name": "made", "bot_id": 4, "created_by": "open", "created_by_id": 1},
            {"name": "open", "bot_id": 1},
            {"name": "orphan", "bot_id": 5, "created_by": "gone", "created_by_id": 9},
            {"name": "ran", "bot_id": 2},
        ], "next_after": null}),
        Some("inspect") => {
            let name = q["bot"].as_str().unwrap().to_owned();
            seen.lock().unwrap().push(name);
            json!({"declared": []})
        }
        _ => unreachable!(),
    })
    .await;
    let mut config = crate::config_file::Config::default();
    let begins =
        |config: &crate::config_file::Config| Passed::begins(&client, config, Some(&[]), None);
    let mut last = begins(&config);
    assert_eq!(last.since(&file), None);
    last.at = 77;
    last.keep(&file);
    let since = begins(&config).since(&file);
    assert_eq!(since, Some(77));
    let (mut pending, mut tally) = (Pending::default(), Tally::default());
    refresh(
        &client,
        &config,
        None,
        None,
        since,
        &mut pending,
        &mut tally,
    )
    .await;
    assert_eq!(
        inspected.lock().unwrap().as_slice(),
        ["open", "ran", "orphan"]
    );
    assert!(!tally.incomplete && tally.failed == 0);
    // Anything it gives changed: every agent, until a pass ends again, as
    // one that stops part way leaves some on each.
    config.hold_ms = Some(5);
    assert_eq!(begins(&config).since(&file), None);
    config.hold_ms = None;
    assert_eq!(begins(&config).since(&file), None);
    // A pass with no price sheet read gave all but its thresholds: the last
    // one is no longer what the agents have.
    last.keep(&file);
    assert_eq!(begins(&config).since(&file), Some(77));
    let unpriced = Passed::begins(&client, &config, None, None);
    assert_eq!(unpriced.since(&file), None);
    assert_eq!(begins(&config).since(&file), None);
}
