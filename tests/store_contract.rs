use agent_runtime::{
    Error, Result,
    codec::Family,
    provider::{ModelTokens, ToolCall, Usage},
    store::{
        Answered, ApprovalPolicy, Binding, Blocked, Bot, CacheTtl, CompactionPlan, ContextUsage,
        Counts, Database, Decision, Delivery, Fork, Gate, Gated, Halt, Halted, Joined, Lifted,
        Limit, PACK_IDLE_MS, Pack, Planning, ProcessKind, QuoteRef, Reclaim, Retained, Settings,
        Store, Strip, Switch, Trailer, TurnBudget, TurnOptions, Unproven, Waiting, Wake,
    },
    tools::{Declared, Inherit, Outcome, ToolList},
};
use bytes::Bytes;
use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/schema_90.rs"]
mod schema_90;
use schema_90::Older;

// These tests isolate store contracts; runtime tests cover provider admission.
fn allow_provider(bot: &Bot, (_, effort): (Option<&str>, Option<&str>)) -> Result<()> {
    if let Some(level) = effort {
        Family::check_effort(bot.family()?.efforts(), level)?;
    }
    Ok(())
}

fn assistant(text: &str) -> Bytes {
    serde_json::to_vec(&json!({"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":text}]}))
    .unwrap()
    .into()
}
fn db() -> Database {
    Database::initialize(Connection::open_in_memory().unwrap()).unwrap()
}
/// One node's item, read the way clients read it: a batch of one.
fn read_item(db: &Database, bot: &str, node: i64) -> Result<Value> {
    db.history_items(bot, &[node])
        .map(|read| read["items"][0]["item"].clone())
}
/// The read tool, which a bot needs for its results to get stubs.
static READ: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| vec!["read".into()]);
fn binding() -> Binding<'static> {
    Binding {
        provider: "openai",
        family: Family::Responses,
        model: "synthetic-model",
        instructions: "test",
        effort: None,
        budget_tokens: None,
        budget_counts: Default::default(),
        tools: &READ,
        created_by: None,
        created_by_id: None,
        compaction_instructions: None,
        compaction_model: None,
        fallback: None,
        gate: None,
        settings: Default::default(),
        declared: None,
        sets: None,
        select: None,
        request_id: None,
        starts_line: false,
        profile: None,
    }
}
/// Compaction planning as a turn runs it: a catch-up walk goes in pieces,
/// and a step that fits no other way is planned again stubbed.
fn compaction_plan(
    db: &Database,
    name: &str,
    keep: i64,
    max_bytes: i64,
    max_items: i64,
) -> Result<Option<CompactionPlan>> {
    let mut stubbed = false;
    loop {
        let mut walk =
            match db.compaction_plan(name, keep, i64::MAX, max_bytes, max_items, false, stubbed)? {
                None => return Ok(None),
                Some(Planning::Plan(plan)) => return Ok(Some(plan)),
                Some(Planning::CatchUp(walk)) => walk,
            };
        while !walk.done() {
            db.catch_up_piece(&mut walk, 16)?;
        }
        match db.catch_up_plan(name, walk) {
            Err(error) if error.code == "compaction_span_limit" && !stubbed => stubbed = true,
            planned => return planned,
        }
    }
}
/// Every stored item of a bot, through the same window the runtime streams.
fn stored(db: &mut Database, name: &str) -> Vec<Value> {
    let Some(window) = db.window(name, i64::MAX, i64::MAX).unwrap() else {
        return Vec::new();
    };
    let joined = db.items_by_ids(&window.ids, 0, 0).unwrap();
    serde_json::from_slice(&[b"[", &joined[..], b"]"].concat()).unwrap()
}
fn result(output: &str) -> Outcome {
    Outcome {
        output: output.into(),
        artifacts: Vec::new(),
        parts: Vec::new(),
        failed: false,
        files: Default::default(),
        dropped: Vec::new(),
        ends_turn: false,
    }
}

#[test]
fn running_context_on_reader_matches_writer_pins_across_commit_and_rollback() {
    let (mut writer, path) = file_db("reader-running-context-pins");
    let reader = Database::reader(Connection::open(&path).unwrap(), writer.shared()).unwrap();
    let v1 = ToolList::new(vec![tool_named("alpha")]).unwrap();
    let v2 = ToolList::new(vec![tool_named("beta")]).unwrap();
    let v3 = ToolList::new(vec![tool_named("gamma")]).unwrap();
    writer.declare_set("shared", &v1, false).unwrap();
    let sets = vec!["shared".to_owned()];
    writer
        .create(
            "Bob",
            Some("/synthetic"),
            Binding {
                sets: Some(&sets),
                ..binding()
            },
        )
        .unwrap();
    let turn = begun(&mut writer, "Bob", "r1");
    let tool_names = |db: &Database, turn: i64| -> Vec<String> {
        db.running_context("Bob", turn)
            .unwrap()
            .0
            .declared
            .iter()
            .map(|t| t.name.clone())
            .collect()
    };
    assert_eq!(tool_names(&reader, turn), vec!["alpha"]);

    // An abandoned group that changes the set and pins the running turn must
    // leave both writer and reader on v1 with no pin.
    writer.begin_group().unwrap();
    writer.declare_set("shared", &v2, false).unwrap();
    assert_eq!(tool_names(&writer, turn), vec!["alpha"]);
    writer.abandon_group().unwrap();
    assert_eq!(tool_names(&reader, turn), vec!["alpha"]);

    // A committed group pins the running turn on v1 while moving the shared
    // set to v2; the reader sees v1 for the running turn and matches writer.
    writer.begin_group().unwrap();
    writer.declare_set("shared", &v2, false).unwrap();
    writer.commit_group().unwrap();
    assert_eq!(tool_names(&writer, turn), vec!["alpha"]);
    assert_eq!(tool_names(&reader, turn), vec!["alpha"]);

    // A rolled-back atomic finish keeps the pin intact on both writer and reader.
    writer.begin_group().unwrap();
    let failed: Result<()> = writer.atomic(|db| {
        db.finish(turn, None)?;
        Err(agent_runtime::Error::new("synthetic_rollback"))
    });
    assert_eq!(failed.unwrap_err().code, "synthetic_rollback");
    writer.commit_group().unwrap();
    assert_eq!(tool_names(&writer, turn), vec!["alpha"]);
    assert_eq!(tool_names(&reader, turn), vec!["alpha"]);

    // Finishing the turn commits the unpin; the next turn sees v2 on the reader,
    // and changing the set outside a group pins turn 2 on v2 immediately.
    writer.begin_group().unwrap();
    writer.finish(turn, None).unwrap();
    writer.commit_group().unwrap();
    assert_eq!(
        reader.running_context("Bob", turn).err().unwrap().code,
        "stale_turn"
    );
    let turn2 = begun(&mut writer, "Bob", "r2");
    assert_eq!(tool_names(&reader, turn2), vec!["beta"]);
    writer.declare_set("shared", &v3, false).unwrap();
    assert_eq!(tool_names(&reader, turn2), vec!["beta"]);

    drop(reader);
    drop(writer);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn running_context_keeps_bot_defaults_apart_from_turn_overrides() {
    let mut db = db();
    let mut defaults = binding();
    defaults.effort = Some("low");
    db.create("Bob", Some("/synthetic/bob"), defaults).unwrap();
    let options = TurnOptions {
        model: Some("openai/other-model".into()),
        effort: Some("high".into()),
        budget_tokens: Some(1234),
        output_schema: Some(r#"{"type":"object"}"#.into()),
        ..TurnOptions::default()
    };
    let turn = db
        .begin("Bob", "r1", "first", true, &options, allow_provider)
        .unwrap()
        .turn;
    let (bot, context) = db.running_context("Bob", turn).unwrap();
    assert_eq!(bot.name, context.bot);
    assert_eq!(bot.bot_id, context.bot_id);
    assert_eq!(bot.running_turn, Some(turn));
    assert_eq!(bot.model, "synthetic-model");
    assert_eq!(bot.effort.as_deref(), Some("low"));
    assert_eq!(context.model, "openai/other-model");
    assert_eq!(context.effort.as_deref(), Some("high"));
    assert_eq!(context.workspace, "/synthetic/bob");
    assert_eq!(context.budget.unwrap().tokens, 1234);
    assert_eq!(context.output_schema, options.output_schema);
    db.create("Other", Some("/synthetic/other"), binding())
        .unwrap();
    assert_eq!(
        db.running_context("Other", turn).err().unwrap().code,
        "stale_turn"
    );
    db.finish(turn, None).unwrap();
    assert_eq!(
        db.running_context("Bob", turn).err().unwrap().code,
        "stale_turn"
    );
}

#[test]
fn historical_fork_and_exact_resume_preserve_independent_lineage() {
    let mut db = db();
    assert!(db.inspect("missing").is_err());
    db.create("Bob", Some("/synthetic/bob"), binding()).unwrap();
    let first = db
        .begin(
            "Bob",
            "r1",
            "first",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(first, vec![assistant("answer one")], &[], None)
        .unwrap();
    let checkpoint = db.finish(first, None).unwrap().last().unwrap()["data"]["checkpoint"]
        .as_i64()
        .unwrap();
    let second = db
        .begin(
            "Bob",
            "r2",
            "second",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(second, vec![assistant("answer two")], &[], None)
        .unwrap();
    db.finish(second, None).unwrap();
    db.fork(
        "Bob",
        "Alternative",
        Fork {
            checkpoint: Some(checkpoint),
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(stored(&mut db, "Alternative").len(), 2);
    assert_eq!(stored(&mut db, "Bob").len(), 4);
    assert!(
        db.fork(
            "Bob",
            "bad",
            Fork {
                checkpoint: Some(checkpoint + 1000),
                ..Fork::default()
            }
        )
        .is_err()
    );
    // The fork starts in its source's folder; a turn that names another moves it.
    assert_eq!(
        db.inspect("Alternative").unwrap().workspace.as_deref(),
        Some("/synthetic/bob")
    );
    let branch = TurnOptions {
        workspace: Some("/synthetic/alternative".into()),
        model: None,
        effort: None,
        speed: None,
        delivery: Delivery::Reject,
        expected_turn: None,
        from: None,
        origin: None,
        person: None,
        spoken: false,
        quotes: Vec::new(),
        kept: None,
        budget_tokens: None,
        budget_counts: Default::default(),
        images: Vec::new(),
        wait_ms: None,
        output_schema: None,
        fact: false,
        relates_to: None,
    };
    let alt = db
        .begin("Alternative", "r1", "different", true, &branch, |_, _| {
            Ok(())
        })
        .unwrap()
        .turn;
    db.append(alt, vec![assistant("another direction")], &[], None)
        .unwrap();
    db.finish(alt, None).unwrap();
    assert_ne!(stored(&mut db, "Alternative"), stored(&mut db, "Bob"));
    let events = db.events("Alternative", 0, 2).unwrap();
    let cursor = events["next_cursor"].as_i64().unwrap();
    let following = db.events("Alternative", cursor, 256).unwrap();
    assert!(
        following["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["cursor"].as_i64().unwrap() > cursor)
    );
    assert!(
        db.history_items("Bob", &[db.inspect("Alternative").unwrap().head.unwrap()])
            .is_err()
    );
}

#[test]
fn submission_is_idempotent_and_conflicting_or_overlapping_work_is_rejected() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let started = db
        .begin(
            "Bob",
            "same",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    assert!(started.fresh);
    let retry = db
        .begin(
            "Bob",
            "same",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    assert!(!retry.fresh);
    assert_eq!(started.turn, retry.turn);
    assert!(
        db.begin(
            "Bob",
            "same",
            "different",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .is_err()
    );
    assert!(
        db.begin(
            "Bob",
            "other",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .is_err()
    );
    db.append(started.turn, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(started.turn, None).unwrap();
    assert!(
        !db.begin(
            "Bob",
            "same",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap()
        .fresh
    );
    assert_eq!(stored(&mut db, "Bob").len(), 2);
    assert!(
        db.append(started.turn, vec![assistant("late")], &[], None)
            .is_err()
    );
}

#[test]
fn admission_reconciles_retries_without_accepting_fresh_work_at_capacity() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Other", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "same",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let retry = db
        .begin(
            "Bob",
            "same",
            "work",
            false,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    assert!(!retry.fresh);
    assert_eq!(retry.turn, turn);
    // The refusal names the field that differs from the first request.
    let changed = db
        .begin(
            "Bob",
            "same",
            "changed",
            false,
            &TurnOptions::default(),
            allow_provider,
        )
        .err()
        .unwrap();
    assert_eq!(changed.code, "idempotency_conflict");
    assert_eq!(changed.facts.unwrap()["field"], "prompt");
    assert_eq!(
        db.begin(
            "Other",
            "fresh",
            "work",
            false,
            &TurnOptions::default(),
            allow_provider
        )
        .err()
        .unwrap()
        .code,
        "active_agent_limit"
    );
    assert!(db.inspect("Other").unwrap().head.is_none());
    assert!(db.inspect("Other").unwrap().running_turn.is_none());
    assert_eq!(
        db.events("Other", 0, 256).unwrap()["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        db.begin(
            "Other",
            "fresh",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap()
        .fresh
    );
}

#[test]
fn unfinished_tools_are_answered_truthfully_without_disabling_the_bot() {
    for family in [Family::Responses, Family::Anthropic] {
        for error in [
            "cancelled",
            "daemon_shutdown",
            "process_interrupted",
            "provider_failed",
        ] {
            let mut db = db();
            db.create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    family,
                    compaction_instructions: None,
                    compaction_model: None,
                    fallback: None,
                    gate: None,
                    ..binding()
                },
            )
            .unwrap();
            let turn = db
                .begin(
                    "Bob",
                    "request",
                    "work",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            let calls = ["executing", "planned"].map(|id| ToolCall {
                custom: false,
                name: "write".into(),
                call_id: id.into(),
                arguments: r#"{"path":"file","content":"hello"}"#.into(),
                links: Default::default(),
            });
            let items = match family {
                Family::Responses => calls.iter().map(|call| json!({"type":"function_call","call_id":call.call_id,"name":call.name,"arguments":call.arguments})).collect::<Vec<_>>(),
                Family::Anthropic => vec![json!({"role":"assistant","content":calls.iter().map(|call| json!({"type":"tool_use","id":call.call_id,"name":call.name,"input":{"path":"file","content":"hello"}})).collect::<Vec<_>>()})],
            };
            db.append(
                turn,
                items
                    .iter()
                    .map(|item| serde_json::to_vec(item).unwrap().into())
                    .collect(),
                &calls,
                None,
            )
            .unwrap();
            db.tool_start(turn, &calls[0], false, false).unwrap();
            let events = db.finish(turn, Some(&Error::new(error))).unwrap();
            assert_eq!(events.len(), 3);
            assert_eq!(events[0]["data"]["outcome_unknown"], true);
            assert_eq!(events[1]["data"]["cancelled"], true);
            let mut history = stored(&mut db, "Bob");
            // An interrupt's note comes after the results it closed.
            if error == "cancelled" {
                let note = history.pop().unwrap();
                assert_eq!(note["role"], "user");
            }
            for (entry, expected) in history[history.len() - 2..]
                .iter()
                .zip(["tool_outcome_unknown", "cancelled"])
            {
                let output = match family {
                    Family::Responses => &entry["output"],
                    Family::Anthropic => &entry["content"][0]["content"],
                };
                let output: Value = serde_json::from_str(output.as_str().unwrap()).unwrap();
                assert_eq!(output["error"], expected);
                if expected == "tool_outcome_unknown" {
                    assert!(
                        output["detail"]
                            .as_str()
                            .unwrap()
                            .contains("may still be running")
                    );
                }
            }
            assert_eq!(
                db.inspect("Bob").unwrap().status,
                if error == "provider_failed" {
                    "failed"
                } else {
                    "interrupted"
                }
            );
            assert!(
                db.begin(
                    "Bob",
                    "retry",
                    "inspect before continuing",
                    true,
                    &TurnOptions::default(),
                    allow_provider
                )
                .unwrap()
                .fresh
            );
        }
    }
}

#[test]
fn restart_repairs_unanswered_tools_once_including_previously_blocked_bots() {
    for (family, state) in [
        (Family::Responses, "running"),
        (Family::Responses, "blocked"),
        (Family::Responses, "pruned"),
        (Family::Anthropic, "pruned"),
    ] {
        let path = std::env::temp_dir().join(format!(
            "agent-repair-{}-{}-{state}.sqlite",
            std::process::id(),
            family.name()
        ));
        let _ = std::fs::remove_file(&path);
        let turn;
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            db.create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    family,
                    compaction_instructions: None,
                    compaction_model: None,
                    fallback: None,
                    gate: None,
                    ..binding()
                },
            )
            .unwrap();
            turn = db
                .begin(
                    "Bob",
                    "request",
                    "write",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            let call = ToolCall {
                custom: false,
                name: "write".into(),
                call_id: "c1".into(),
                arguments: "{}".into(),
                links: Default::default(),
            };
            // Keep a completed call in the same turn. A pruned migration
            // must repair only the unanswered suffix, not duplicate results.
            for id in ["done", "c1"] {
                let call = ToolCall {
                    custom: false,
                    call_id: id.into(),
                    ..call.clone()
                };
                let item = match family {
                    Family::Responses => {
                        json!({"type":"function_call","call_id":id,"name":"write","arguments":"{}"})
                    }
                    Family::Anthropic => {
                        json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":"write","input":{}}]})
                    }
                };
                db.append(
                    turn,
                    vec![serde_json::to_vec(&item).unwrap().into()],
                    std::slice::from_ref(&call),
                    None,
                )
                .unwrap();
                db.tool_start(turn, &call, false, false).unwrap();
                if id == "done" {
                    db.tool_finish(turn, id, &result("written")).unwrap();
                }
            }
        }
        if state != "running" {
            let conn = Connection::open(&path).unwrap();
            conn.older("UPDATE bots SET status='uncertain',running_turn=NULL; UPDATE turns SET status='uncertain'; PRAGMA user_version=19;").unwrap();
            if state == "pruned" {
                conn.execute_batch(
                    "DELETE FROM tools; DELETE FROM events; DELETE FROM retained_turns;",
                )
                .unwrap();
            }
        }
        let mut original = None;
        for _ in 0..2 {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            // A daemon told to continue no turn its process ended under.
            db.continue_cut_off(Some(1), |_| 0).unwrap();
            assert_eq!(db.turn_status("Bob", turn).unwrap(), "interrupted");
            let history = stored(&mut db, "Bob");
            assert_eq!(history.len(), 5);
            let encoded = match family {
                Family::Responses => &history[4]["output"],
                Family::Anthropic => &history[4]["content"][0]["content"],
            };
            let output: Value = serde_json::from_str(encoded.as_str().unwrap()).unwrap();
            assert_eq!(output["error"], "tool_outcome_unknown");
            if let Some(ref original) = original {
                assert_eq!(&history, original);
            }
            original = Some(history);
        }
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            db.begin(
                "Bob",
                "next",
                "inspect and continue",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap();
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}

#[test]
fn tool_results_and_cursor_events_commit_together() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        custom: false,
        name: "echo".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    assert!(db.tool_finish(turn, "c1", &result("too early")).is_err());
    let started = db.tool_start(turn, &call, false, false).unwrap();
    assert_eq!(started["event"], "tool_started");
    assert!(started["cursor"].as_i64().is_some());
    db.tool_finish(turn, "c1", &result("hi")).unwrap();
    assert!(db.tool_start(turn, &call, false, false).is_err());
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    assert_eq!(
        db.finish(turn, None).unwrap().last().unwrap()["data"]["status"],
        "completed"
    );
    assert!(
        db.events("Bob", 0, 256).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event"] == "tool_completed")
    );
}

/// A running turn of Bob, whose `shell` calls wait on a `manual` gate.
fn gated_turn(db: &mut Database, expire_ms: Option<u64>) -> i64 {
    let tools = ["shell".to_owned()];
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["shell".into()],
        expire_ms,
        sets: Vec::new(),
    };
    let binding = Binding {
        tools: &tools,
        gate: Some(&gate),
        ..binding()
    };
    db.create("Bob", Some("/synthetic"), binding).unwrap();
    db.begin(
        "Bob",
        "request",
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    )
    .unwrap()
    .turn
}
/// A shell call and the Responses item, with its own item id, planning it.
fn shell_call(item_id: &str, call_id: &str, command: &str) -> (Bytes, ToolCall) {
    let arguments = json!({"command":command}).to_string();
    let item = json!({"type":"function_call","id":item_id,"call_id":call_id,
        "name":"shell","arguments":arguments});
    let call = ToolCall {
        custom: false,
        name: "shell".into(),
        call_id: call_id.into(),
        arguments,
        links: Default::default(),
    };
    (serde_json::to_vec(&item).unwrap().into(), call)
}
fn allow(db: &mut Database, turn: i64, call_id: &str) -> Result<Answered> {
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id,
        request: 1,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
}

#[test]
fn late_verdicts_are_refused_and_listings_find_each_calls_own_item() {
    let mut db = db();
    let turn = gated_turn(&mut db, Some(1));
    // The first item's own id is the second call's id.
    let (first, s1) = shell_call("s2", "s1", "true");
    let (second, s2) = shell_call("fc_2", "s2", "ls");
    db.append(turn, vec![first, second], &[s1.clone(), s2], None)
        .unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let listed = listed["approvals"].as_array().unwrap();
    let [first, second] = &listed[..] else {
        panic!("{listed:?}")
    };
    assert_eq!(second["call_id"], "s2");
    assert_eq!(second["arguments"], json!({"command":"ls"}));
    assert_eq!(second["arguments_cut"], json!([]));
    assert_eq!(second["arguments_omitted"], 0);
    assert_eq!(
        second["node"].as_i64(),
        first["node"].as_i64().map(|n| n + 1)
    );
    // An answer after the gate's expiry is refused, even before the turn
    // gets to deny the call for it.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let late = allow(&mut db, turn, "s1");
    assert_eq!(
        late.err().map(|e| e.to_string()).as_deref(),
        Some("approval_expired")
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(matches!(
        db.approval_start(turn, &s1, false, now_ms).unwrap(),
        Gated::Expired
    ));
}

/// Create `name` with one gate on `shell`, delegated by `creator`.
fn gated_bot(
    db: &mut Database,
    name: &str,
    tag: &str,
    expire_ms: Option<u64>,
    creator: Option<&Bot>,
) -> Result<Bot> {
    let tools = ["shell".to_owned()];
    let gate = Gate {
        tag: tag.into(),
        tools: vec!["shell".into()],
        expire_ms,
        sets: Vec::new(),
    };
    let binding = Binding {
        tools: &tools,
        gate: Some(&gate),
        created_by: creator.map(|c| c.name.as_str()),
        created_by_id: creator.map(|c| c.bot_id),
        ..binding()
    };
    Ok(db.create(name, Some("/synthetic"), binding)?.0)
}

#[test]
fn gates_are_capped_before_a_bot_is_written() {
    let mut db = db();
    let mut creator = gated_bot(&mut db, "g0", "t0", None, None).unwrap();
    for i in 1..8 {
        creator = gated_bot(
            &mut db,
            &format!("g{i}"),
            &format!("t{i}"),
            None,
            Some(&creator),
        )
        .unwrap();
    }
    assert_eq!(creator.gates.len(), 8);
    let refused = gated_bot(&mut db, "g8", "t8", None, Some(&creator));
    assert_eq!(
        refused.err().map(|e| e.to_string()).as_deref(),
        Some("gate_limit: 8")
    );
    // Nothing was written: the name is still free.
    gated_bot(&mut db, "g8", "t8", None, None).unwrap();
}

/// A bot that a sandboxed bot makes takes its sandbox unless it names a
/// stricter one, as Codex's subagents inherit their parent's; one asked
/// for looser is refused, never made otherwise than asked.
#[test]
fn a_bot_made_by_a_sandboxed_bot_is_no_less_sandboxed() {
    use agent_runtime::sandbox::Mode;
    let mut db = db();
    let ann = db
        .create(
            "Ann",
            Some("/work"),
            Binding {
                settings: Settings {
                    sandbox: Some(Mode::WorkspaceWrite),
                    writable: vec!["/shared".into()],
                    ..Settings::default()
                },
                ..binding()
            },
        )
        .unwrap()
        .0;
    let asked = |db: &mut Database, name: &str, settings: Settings| {
        db.create(
            name,
            Some("/elsewhere"),
            Binding {
                settings,
                created_by: Some(ann.name.as_str()),
                created_by_id: Some(ann.bot_id),
                ..binding()
            },
        )
        .map(|(bot, _)| bot.settings)
    };
    let made =
        |db: &mut Database, name: &str, settings: Settings| asked(db, name, settings).unwrap();
    let unconfined = made(&mut db, "Bob", Settings::default());
    assert_eq!(unconfined.sandbox, Some(Mode::WorkspaceWrite));
    assert_eq!(unconfined.writable, ["/shared"]);
    // Asked for more than its creator has: refused, saying what, and
    // nothing is made.
    let refused = |settings: Settings, what: &str| {
        let mut db = crate::db();
        let ann = db
            .create(
                "Ann",
                Some("/work"),
                Binding {
                    settings: Settings {
                        sandbox: Some(Mode::WorkspaceWrite),
                        writable: vec!["/shared".into()],
                        ..Settings::default()
                    },
                    ..binding()
                },
            )
            .unwrap()
            .0;
        let error = db
            .create(
                "Kid",
                Some("/elsewhere"),
                Binding {
                    settings,
                    created_by: Some(ann.name.as_str()),
                    created_by_id: Some(ann.bot_id),
                    ..binding()
                },
            )
            .unwrap_err();
        assert_eq!(error.code, "invalid_setting", "{what}");
        assert!(
            error.detail.as_deref().unwrap_or("").starts_with(what),
            "{what}: {error:?}"
        );
        assert_eq!(db.inspect("Kid").unwrap_err().code, "bot_not_found");
    };
    refused(
        Settings {
            sandbox: Some(Mode::DangerFullAccess),
            ..Settings::default()
        },
        "sandbox",
    );
    refused(
        Settings {
            sandbox: Some(Mode::WorkspaceWrite),
            network: true,
            ..Settings::default()
        },
        "network",
    );
    refused(
        Settings {
            writable: vec!["/other".into()],
            ..Settings::default()
        },
        "writable",
    );
    refused(
        Settings {
            sandbox: Some(Mode::WorkspaceWrite),
            unix_sockets: vec!["/run/other.sock".into()],
            ..Settings::default()
        },
        "unix_sockets",
    );
    let networked = made(
        &mut db,
        "Dee",
        Settings {
            sandbox: Some(Mode::WorkspaceWrite),
            writable: vec!["/other".into()],
            ..Settings::default()
        },
    );
    assert!(!networked.network);
    assert_eq!(networked.writable, ["/other"]);
    let read_only = made(
        &mut db,
        "Eve",
        Settings {
            sandbox: Some(Mode::ReadOnly),
            ..Settings::default()
        },
    );
    assert_eq!(read_only.sandbox, Some(Mode::ReadOnly));
    assert!(read_only.writable.is_empty());
    // One that never asks makes only bots that never ask, asked or not.
    let never = made(
        &mut db,
        "Fay",
        Settings {
            sandbox: Some(Mode::WorkspaceWrite),
            approval_policy: Some(ApprovalPolicy::Never),
            ..Settings::default()
        },
    );
    assert!(never.never_asks());
    let fay = db.inspect("Fay").unwrap();
    let kid = db
        .create(
            "Gus",
            Some("/elsewhere"),
            Binding {
                created_by: Some(fay.name.as_str()),
                created_by_id: Some(fay.bot_id),
                ..binding()
            },
        )
        .unwrap()
        .0;
    assert!(kid.settings.never_asks());
    let unasked = vec!["approval_policy".to_owned()];
    db.set_settings("Gus", None, &unasked, &Settings::default())
        .unwrap();
    assert!(db.inspect("Gus").unwrap().settings.never_asks());
    // An unconfined creator imposes nothing.
    assert_eq!(
        Settings::default().under(&Settings::default()),
        Settings::default()
    );
}

#[test]
fn a_sandboxed_bot_waits_for_a_verdict_only_on_an_escape() {
    let mut db = db();
    let tools = ["shell".to_owned(), "write".to_owned()];
    let gate = Gate {
        tag: "manual".into(),
        tools: tools.to_vec(),
        expire_ms: None,
        sets: Vec::new(),
    };
    let binding = Binding {
        tools: &tools,
        gate: Some(&gate),
        settings: Settings {
            sandbox: Some(agent_runtime::sandbox::Mode::WorkspaceWrite),
            ..Settings::default()
        },
        ..binding()
    };
    db.create("Bob", Some("/synthetic"), binding).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = |id: &str, name: &str, arguments: Value| {
        let arguments = arguments.to_string();
        let item = json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
            "name":name,"arguments":arguments});
        let call = ToolCall {
            name: name.into(),
            call_id: id.into(),
            arguments,
            custom: false,
            links: Default::default(),
        };
        (Bytes::from(serde_json::to_vec(&item).unwrap()), call)
    };
    let round = [
        call("plain", "shell", json!({"command":"make"})),
        call(
            "up",
            "shell",
            json!({"command":"git push","sandbox_permissions":"require_escalated",
            "justification":"Do you want to push the branch?"}),
        ),
        call(
            "inside",
            "write",
            json!({"path":"notes/a.md","content":"x"}),
        ),
        call(
            "climbs",
            "write",
            json!({"path":"../elsewhere/a.md","content":"x"}),
        ),
        call(
            "outside",
            "write",
            json!({"path":"/etc/hosts","content":"x"}),
        ),
    ];
    let (items, calls): (Vec<_>, Vec<_>) = round.into_iter().unzip();
    db.append(turn, items, &calls, None).unwrap();
    let bot = db.inspect("Bob").unwrap();
    let folder = std::path::Path::new("/synthetic");
    let gated: Vec<&str> = calls
        .iter()
        .filter(|call| bot.gated(call, folder, &Default::default()))
        .map(|call| call.call_id.as_str())
        .collect();
    assert_eq!(gated, ["up", "climbs", "outside"]);
    // What runs confined was never announced; each escape was.
    for call in &calls {
        let announced = db.approval_start(turn, call, false, 0);
        match gated.contains(&call.call_id.as_str()) {
            true => assert!(
                matches!(announced, Ok(Gated::Pending { .. })),
                "{}",
                call.call_id
            ),
            false => assert_eq!(announced.err().unwrap().code, "invalid_tool_state"),
        }
    }
}

/// A bot that never asks keeps its gates, yet no call of it waits on one:
/// each call they would hold is refused instead, an escape as under no
/// gate, as under Codex's approval policy `never`.
#[test]
fn a_bot_asked_for_with_no_gate_under_a_gated_creator_is_refused_once_made_never() {
    let mut db = db();
    let tools = ["shell".to_owned()];
    let gate = Gate {
        tag: "auto".into(),
        tools: tools.to_vec(),
        expire_ms: None,
        sets: Vec::new(),
    };
    let (ann, _) = db
        .create(
            "Ann",
            Some("/synthetic"),
            Binding {
                tools: &tools,
                gate: Some(&gate),
                ..binding()
            },
        )
        .unwrap();
    let (cy, _) = db
        .create(
            "Cy",
            Some("/synthetic"),
            Binding {
                request_id: Some("make-cy"),
                ..binding()
            },
        )
        .unwrap();
    let under = |db: &Database, name: &str, key: Option<&str>| {
        db.ungated_under(name, key, Some(&ann.name), Some(ann.bot_id))
    };
    // Asked for by a gated creator: refused, saying it would keep them.
    assert_eq!(under(&db, "Kid", None).unwrap_err().code, "invalid_gate");
    // An ungated creator may make one.
    db.ungated_under("Kid", None, Some(&cy.name), Some(cy.bot_id))
        .unwrap();
    // A name already held, or one this keyed request made and deleted
    // since, is the creation's to answer, so a resend gets what it made
    // whatever its creator has become since.
    under(&db, "Cy", None).unwrap();
    db.delete_bot("Cy").unwrap();
    under(&db, "Cy", Some("make-cy")).unwrap();
    // A name a deletion freed is free for any other creation.
    assert_eq!(under(&db, "Cy", None).unwrap_err().code, "invalid_gate");
}

#[test]
fn a_bot_that_never_asks_announces_nothing_its_gates_hold() {
    let mut db = db();
    let tools = ["shell".to_owned(), "write".to_owned(), "echo".to_owned()];
    let gate = Gate {
        tag: "auto".into(),
        tools: tools.to_vec(),
        expire_ms: None,
        sets: Vec::new(),
    };
    let never = |sandbox| Settings {
        sandbox,
        approval_policy: Some(ApprovalPolicy::Never),
        ..Settings::default()
    };
    for (name, sandbox) in [
        ("Bob", Some(agent_runtime::sandbox::Mode::WorkspaceWrite)),
        ("Cy", None),
    ] {
        let binding = Binding {
            tools: &tools,
            gate: Some(&gate),
            settings: never(sandbox),
            ..binding()
        };
        db.create(name, Some("/synthetic"), binding).unwrap();
    }
    let call = |id: &str, name: &str, arguments: Value| {
        let arguments = arguments.to_string();
        let item = json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
            "name":name,"arguments":arguments});
        let call = ToolCall {
            name: name.into(),
            call_id: id.into(),
            arguments,
            custom: false,
            links: Default::default(),
        };
        (Bytes::from(serde_json::to_vec(&item).unwrap()), call)
    };
    let folder = std::path::Path::new("/synthetic");
    for (name, refused) in [
        ("Bob", vec!["up", "outside", "say"]),
        ("Cy", vec!["plain", "up", "outside", "say"]),
    ] {
        let turn = db
            .begin(
                name,
                "request",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let round = [
            call("plain", "shell", json!({"command":"make"})),
            call(
                "up",
                "shell",
                json!({"command":"git push","sandbox_permissions":"require_escalated"}),
            ),
            call(
                "outside",
                "write",
                json!({"path":"/etc/hosts","content":"x"}),
            ),
            call("say", "echo", json!({"text":"hi"})),
        ];
        let (items, calls): (Vec<_>, Vec<_>) = round.into_iter().unzip();
        db.append(turn, items, &calls, None).unwrap();
        let bot = db.inspect(name).unwrap();
        let rules = Default::default();
        assert!(calls.iter().all(|call| !bot.gated(call, folder, &rules)));
        let unasked: Vec<&str> = (calls.iter())
            .filter(|call| bot.unasked(call, folder, &rules))
            .map(|call| call.call_id.as_str())
            .collect();
        assert_eq!(unasked, refused, "{name}");
        // Nothing waits for a verdict: no call was announced.
        for call in &calls {
            let announced = db.approval_start(turn, call, false, 0);
            assert_eq!(announced.err().unwrap().code, "invalid_tool_state");
        }
    }
}

#[test]
fn an_expiry_that_came_first_beats_a_later_denial() {
    let mut db = db();
    let ann = gated_bot(&mut db, "Ann", "second", None, None).unwrap();
    gated_bot(&mut db, "Bob", "manual", Some(1), Some(&ann)).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    // The other gate may still deny, but `manual` lapsed first.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s1",
        request: 1,
        tag: Some("second"),
        allow: false,
        unreviewed: false,
        reason: Some("no"),
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, u64::MAX).unwrap(),
        Gated::Expired
    ));
}

#[test]
fn a_deny_decides_the_call_and_later_answers_are_refused() {
    let mut db = db();
    let ann = gated_bot(&mut db, "Ann", "second", None, None).unwrap();
    gated_bot(&mut db, "Bob", "manual", None, Some(&ann)).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let long = "y".repeat(16 * 1024);
    let answer = |db: &mut Database, tag, allow, reason| {
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id: "s1",
            request: 1,
            tag: Some(tag),
            allow,
            unreviewed: false,
            reason,
            by: Some("test"),
            leased: false,
        })
    };
    let denied = answer(&mut db, "manual", false, Some("no")).unwrap();
    assert_eq!(denied.reply["pending"], json!([]));
    // Neither verdict nor reason is kept once the call is denied.
    for (allow, reason) in [(true, None), (false, Some(long.as_str()))] {
        let late = answer(&mut db, "second", allow, reason);
        let late = late.err().unwrap();
        assert_eq!(late.code, "approval_already_answered");
        assert_eq!(late.facts.unwrap()["decision"], "deny");
    }
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Denied
    ));
}

/// A running turn of Bob, whose `shell` calls wait on a gate that never
/// lapses and whose `write` calls on one that lapses 50 ms after the round
/// is announced, planning `calls` (tool, call id) in one round.
fn lapsing_round(db: &mut Database, calls: &[(&str, &str)]) -> (i64, Vec<ToolCall>) {
    let tools = ["shell".to_owned(), "write".to_owned(), "read".to_owned()];
    let gate = |tag: &str, tool: &str, expire_ms| Gate {
        tag: tag.into(),
        tools: vec![tool.into()],
        expire_ms,
        sets: Vec::new(),
    };
    let (slow, quick) = (
        gate("slow", "shell", None),
        gate("quick", "write", Some(50)),
    );
    let mut create = |name, gate, creator: Option<&Bot>| {
        let binding = Binding {
            tools: &tools,
            gate: Some(gate),
            created_by: creator.map(|c| c.name.as_str()),
            created_by_id: creator.map(|c| c.bot_id),
            ..binding()
        };
        db.create(name, Some("/synthetic"), binding).unwrap().0
    };
    let ann = create("Ann", &slow, None);
    create("Bob", &quick, Some(&ann));
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (items, calls): (Vec<Bytes>, Vec<ToolCall>) = calls
        .iter()
        .enumerate()
        .map(|(i, &(name, call_id))| {
            let arguments = match name {
                "shell" => json!({"command":"true"}),
                "write" => json!({"path":"note.txt","content":"x"}),
                _ => json!({"path":"note.txt"}),
            }
            .to_string();
            let item = json!({"type":"function_call","id":format!("fc_{i}"),
                "call_id":call_id,"name":name,"arguments":arguments});
            let call = ToolCall {
                custom: false,
                name: name.into(),
                call_id: call_id.into(),
                arguments,
                links: Default::default(),
            };
            (serde_json::to_vec(&item).unwrap().into(), call)
        })
        .unzip();
    db.append(turn, items, &calls, None).unwrap();
    (turn, calls)
}
fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn a_turn_parks_on_the_load_gate_before_its_command_and_wakes_to_run_it() {
    let mut db = db();
    let tools = ["shell".to_owned()];
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let round: Vec<ToolCall> = ["s1", "s2"]
        .iter()
        .map(|&call_id| ToolCall {
            custom: false,
            name: "shell".into(),
            call_id: call_id.into(),
            arguments: json!({"command":"true"}).to_string(),
            links: Default::default(),
        })
        .collect();
    let items = round
        .iter()
        .map(|call| {
            serde_json::to_vec(&json!({"type":"function_call","call_id":call.call_id,
                "name":call.name,"arguments":call.arguments}))
            .unwrap()
            .into()
        })
        .collect();
    db.append(turn, items, &round, None).unwrap();
    assert!(db.load_parked().unwrap().is_empty());
    // Parked before s1, which has not started, with s2 after it.
    assert_eq!(
        db.suspend_load(turn, &round[0].call_id, &round, epoch_now(), None, None)
            .unwrap(),
        Some(None)
    );
    assert_eq!(db.load_parked().unwrap(), [("Bob".to_owned(), turn)]);
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(view["status"], "waiting");
    assert_eq!(
        view["waiting_on"],
        json!({"call_id":"s1","load":true,"deadline_ms":null})
    );
    // Not the bot's own wait: a steer does not wake it.
    assert_eq!(db.steered_park("Bob").unwrap(), None);
    // The gate's wake resumes it with the round still to run.
    assert!(matches!(db.wake("Bob", turn, false).unwrap(), Wake::Resume));
    let (waiting, _, _) = db.resume(turn).unwrap();
    assert!(waiting.load);
    assert_eq!(waiting.call_id, "s1");
    assert_eq!(waiting.pending.len(), 2);
    assert!(db.load_parked().unwrap().is_empty());
    // It runs s1 as any call: it had not started.
    db.tool_start(turn, &round[0], false, false).unwrap();
}

#[test]
fn a_turn_parked_on_one_verdict_ends_when_a_later_call_lapses_first() {
    let mut db = db();
    // The first call waits on a gate with no expiry; the second one's lapses.
    let (turn, round) = lapsing_round(&mut db, &[("shell", "s1"), ("write", "w1")]);
    let s1 = &round[0];
    let Gated::Pending {
        expires_ms: Some(lapse),
        ..
    } = db.approval_start(turn, s1, false, epoch_now()).unwrap()
    else {
        panic!("the first call waits until the second call's gate lapses")
    };
    // Parked on the first call, the turn wakes when the second one lapses.
    assert_eq!(
        db.suspend_approval(turn, &round, epoch_now(), None, None, &[])
            .unwrap(),
        Some(Some(lapse))
    );
    assert!(matches!(
        db.wake("Bob", turn, true).unwrap(),
        Wake::Later(Some(at)) if at == lapse
    ));
    while epoch_now() < lapse {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(db.wake("Bob", turn, true).unwrap(), Wake::Resume));
    db.resume(turn).unwrap();
    assert!(matches!(
        db.approval_start(turn, s1, false, epoch_now()).unwrap(),
        Gated::Lapsed
    ));
}

#[test]
fn a_failure_after_a_later_call_lapsed_keeps_its_request() {
    let mut db = db();
    let (turn, round) = lapsing_round(&mut db, &[("read", "r1"), ("write", "w1")]);
    // The ungated call runs past the later call's lapse, then fails.
    db.tool_start(turn, &round[0], false, false).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    let failed = Outcome {
        failed: true,
        files: Default::default(),
        ..result("{}")
    };
    db.tool_finish(turn, "r1", &failed).unwrap();
    // Announcing it again would restart its clock; its lapse ends the turn.
    let page = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    assert_eq!(page["approvals"][0]["request"], 1);
    assert!(matches!(
        db.approval_start(turn, &round[1], false, epoch_now())
            .unwrap(),
        Gated::Expired
    ));
}

#[test]
fn every_parked_turns_lapse_is_read_at_once() {
    let mut db = db();
    let (turn, round) = lapsing_round(&mut db, &[("shell", "s1"), ("write", "w1")]);
    let next = db.next_lapse(turn).unwrap().expect("w1 lapses");
    // A running turn's lapse is its task's to watch.
    assert!(db.lapses().unwrap().is_empty());
    db.suspend_approval(turn, &round, epoch_now(), None, None, &[])
        .unwrap();
    assert_eq!(db.lapses().unwrap(), [(turn, next)].into());
    // An allow decides the only call that can lapse.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "w1",
        request: 1,
        tag: Some("quick"),
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert_eq!(db.next_lapse(turn).unwrap(), None);
    assert!(db.lapses().unwrap().is_empty());
}

#[test]
fn no_call_starts_once_a_later_call_lapsed() {
    let mut db = db();
    let (turn, round) = lapsing_round(&mut db, &[("read", "r1"), ("shell", "s1"), ("write", "w1")]);
    let (r1, s1) = (&round[0], &round[1]);
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s1",
        request: 1,
        tag: Some("slow"),
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    // Neither an ungated call nor an allowed one starts after the lapse.
    let started = db.tool_start(turn, r1, false, false);
    assert_eq!(
        started.err().map(|e| e.to_string()).as_deref(),
        Some("approval_expired: a later call's gate lapsed first")
    );
    assert!(matches!(
        db.approval_start(turn, s1, false, epoch_now()).unwrap(),
        Gated::Lapsed
    ));
}

#[test]
fn a_tag_listing_reads_only_that_tags_calls() {
    let mut db = db();
    let (turn, round) = lapsing_round(
        &mut db,
        &[("shell", "s1"), ("write", "w1"), ("shell", "s2")],
    );
    let listed = |db: &Database, tag| {
        let page = db.approvals(None, Some(tag), 0, None, 64).unwrap();
        page["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| call["call_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&db, "slow"), ["s1", "s2"]);
    assert_eq!(listed(&db, "quick"), ["w1"]);
    assert_eq!(listed(&db, "none"), Vec::<String>::new());
    // A started call leaves the index with its row.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s1",
        request: 1,
        tag: Some("slow"),
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[0], false, epoch_now())
            .unwrap(),
        Gated::Started
    ));
    assert_eq!(listed(&db, "slow"), ["s2"]);
}

#[test]
fn a_tag_listing_reads_no_call_that_tag_answered() {
    let mut db = db();
    let tools = ["shell".to_owned()];
    let gate = |tag: &str| Gate {
        tag: tag.into(),
        tools: vec!["shell".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    let (a, b) = (gate("a"), gate("b"));
    let ann = db
        .create(
            "Ann",
            Some("/synthetic"),
            Binding {
                tools: &tools,
                gate: Some(&a),
                ..binding()
            },
        )
        .unwrap()
        .0;
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            gate: Some(&b),
            created_by: Some(&ann.name),
            created_by_id: Some(ann.bot_id),
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // One more call than a listing page reads.
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = (0..1025)
        .map(|i| shell_call(&format!("fc_{i}"), &format!("s{i}"), "true"))
        .unzip();
    db.append(turn, items, &round, None).unwrap();
    let answer_all = |db: &mut Database, tag, calls: &[ToolCall]| {
        for call in calls {
            db.answer(Decision {
                bot: "Bob",
                turn,
                call_id: &call.call_id,
                request: 1,
                tag: Some(tag),
                allow: true,
                unreviewed: false,
                reason: None,
                by: Some("test"),
                leased: false,
            })
            .unwrap();
        }
    };
    let empty = json!({"approvals":[],"next_after":null});
    let count = |page: &Value| page["approvals"].as_array().unwrap().len();
    // Answers held for a running turn are stepped past unread, each counted
    // toward the page's reads: the page ends there, and the next one goes on.
    answer_all(&mut db, "a", &round[..1024]);
    let first = db.approvals(None, Some("a"), 0, None, 64).unwrap();
    assert_eq!(first["approvals"], json!([]));
    let after = first["next_after"].as_i64().unwrap();
    let rest = db.approvals(None, Some("a"), after, None, 64).unwrap();
    assert_eq!(rest["approvals"][0]["call_id"], "s1024");
    assert_eq!(rest["next_after"], Value::Null);
    // They leave the index when the turn parks.
    assert_eq!(
        db.suspend_approval(turn, &round, epoch_now(), None, None, &[])
            .unwrap(),
        Some(None)
    );
    let listed = db.approvals(None, Some("a"), 0, None, 64).unwrap();
    assert_eq!((count(&listed), &listed["next_after"]), (1, &Value::Null));
    assert_eq!(
        count(&db.approvals(None, Some("b"), 0, None, 64).unwrap()),
        64
    );
    // Answers stored for a parked turn leave it at once.
    answer_all(&mut db, "b", &round);
    assert_eq!(db.approvals(None, Some("b"), 0, None, 64).unwrap(), empty);
}

#[test]
fn a_long_field_hides_no_other_in_a_listing() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    // Keys sort, so the long field comes first, as `content` does before
    // `path` in an Anthropic `write`. Arguments `shell` takes: one it does
    // not take is refused before any gate, so never listed.
    let arguments = json!({"command":"x".repeat(5000),"workdir":"ls"}).to_string();
    let item = json!({"type":"function_call","id":"fc_1","call_id":"s1",
        "name":"shell","arguments":arguments});
    let call = ToolCall {
        custom: false,
        name: "shell".into(),
        call_id: "s1".into(),
        arguments,
        links: Default::default(),
    };
    db.append(
        turn,
        vec![serde_json::to_vec(&item).unwrap().into()],
        &[call],
        None,
    )
    .unwrap();
    let page = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let [listed] = &page["approvals"].as_array().unwrap()[..] else {
        panic!("{page}")
    };
    assert_eq!(listed["arguments"]["workdir"], "ls");
    assert_eq!(
        listed["arguments"]["command"].as_str().map(str::len),
        Some(2048)
    );
    assert_eq!(listed["arguments_cut"], json!(["command"]));
}

#[test]
fn a_round_of_long_call_ids_is_announced_in_events_that_page() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let planned: Vec<(Bytes, ToolCall)> = (1..=12)
        .map(|n| {
            shell_call(
                &format!("fc_{n}"),
                &format!("{n:02}{}", "c".repeat(60 << 10)),
                "true",
            )
        })
        .collect();
    let (items, calls): (Vec<Bytes>, Vec<ToolCall>) = planned.into_iter().unzip();
    db.append(turn, items, &calls, None).unwrap();
    // Every event pages, and together they announce each call once, in order.
    let (mut announced, mut events, mut after) = (Vec::new(), 0, 0);
    loop {
        let page = db.events("Bob", after, 256).unwrap();
        let page_events = page["events"].as_array().unwrap();
        if page_events.is_empty() {
            break;
        }
        for event in page_events
            .iter()
            .filter(|e| e["event"] == "approval_requested")
        {
            events += 1;
            for call in event["data"]["calls"].as_array().unwrap() {
                announced.push(call["call_id"].as_str().unwrap().to_owned());
            }
        }
        after = page["next_cursor"].as_i64().unwrap();
    }
    assert!(events > 1, "one event would be over the page bound");
    assert_eq!(
        announced,
        calls.iter().map(|c| c.call_id.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn a_call_announced_again_is_found_by_a_listing_already_past_it() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let planned: Vec<(Bytes, ToolCall)> = (1..=4)
        .map(|n| shell_call(&format!("fc_{n}"), &format!("s{n}"), "true"))
        .collect();
    let (items, calls): (Vec<Bytes>, Vec<ToolCall>) = planned.into_iter().unzip();
    db.append(turn, items, &calls, None).unwrap();
    allow(&mut db, turn, "s1").unwrap();
    allow(&mut db, turn, "s2").unwrap();
    // A caller pages past the answered calls to s3.
    let page = db.approvals(Some("Bob"), None, 0, None, 1).unwrap();
    assert_eq!(page["approvals"][0]["call_id"], "s3");
    let after = page["next_after"].as_i64().unwrap();
    // Then s1 fails, and s2 needs a verdict again.
    assert!(matches!(
        db.approval_start(turn, &calls[0], false, 0).unwrap(),
        Gated::Started
    ));
    let failed = Outcome {
        failed: true,
        files: Default::default(),
        ..result("{}")
    };
    db.tool_finish(turn, "s1", &failed).unwrap();
    let mut seen = Vec::new();
    let mut after = json!(after);
    while let Some(from) = after.as_i64() {
        let page = db.approvals(Some("Bob"), None, from, None, 1).unwrap();
        for call in page["approvals"].as_array().unwrap() {
            seen.push((call["call_id"].clone(), call["request"].clone()));
        }
        after = page["next_after"].clone();
    }
    assert_eq!(
        seen,
        [
            (json!("s2"), json!(2)),
            (json!("s3"), json!(2)),
            (json!("s4"), json!(2))
        ]
    );
}

#[test]
fn a_call_larger_than_a_page_still_fills_one() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", &"h".repeat(300 * 1024), "true");
    db.append(turn, vec![item], &[call], None).unwrap();
    let page = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    assert_eq!(page["approvals"].as_array().unwrap().len(), 1);
    assert!(page["next_after"].is_null());
}

#[test]
fn held_verdicts_follow_the_group_that_holds_them() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    // An allow held for a running turn goes with a group that fails to
    // commit: its approver was told the answer failed.
    db.begin_group().unwrap();
    assert!(allow(&mut db, turn, "s1").unwrap().notify.is_some());
    db.abandon_group().unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Pending { .. }
    ));
    // One that committed survives a later group that consumed it and failed.
    db.begin_group().unwrap();
    allow(&mut db, turn, "s1").unwrap();
    db.commit_group().unwrap();
    db.begin_group().unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Started
    ));
    db.abandon_group().unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Started
    ));
}

#[test]
fn a_reader_lists_approvals_with_the_verdicts_the_writer_held_at_its_last_commit() {
    let path =
        std::env::temp_dir().join(format!("agent-held-reader-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut writer = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let reader = Database::reader(Connection::open(&path).unwrap(), writer.shared()).unwrap();
    let turn = gated_turn(&mut writer, None);
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = ["s1", "s2"]
        .iter()
        .enumerate()
        .map(|(i, id)| shell_call(&format!("fc_{i}"), id, "true"))
        .unzip();
    writer.append(turn, items, &round, None).unwrap();
    let listed = |db: &Database, tag: Option<&str>| -> Vec<String> {
        let bot = tag.is_none().then_some("Bob");
        let page = db.approvals(bot, tag, 0, None, 64).unwrap();
        (page["approvals"].as_array().unwrap().iter())
            .map(|call| call["call_id"].as_str().unwrap().to_owned())
            .collect()
    };
    for tag in [None, Some("manual")] {
        assert_eq!(listed(&reader, tag), ["s1", "s2"]);
    }
    // A verdict the worker holds for the running turn: its own group
    // lists it answered at once, a reader once the group commits.
    writer.begin_group().unwrap();
    assert!(allow(&mut writer, turn, "s1").unwrap().notify.is_some());
    for tag in [None, Some("manual")] {
        assert_eq!(listed(&writer, tag), ["s2"]);
        assert_eq!(listed(&reader, tag), ["s1", "s2"]);
    }
    writer.commit_group().unwrap();
    for tag in [None, Some("manual")] {
        assert_eq!(listed(&reader, tag), ["s2"]);
    }
    // One a group held and abandoned is not shown answered.
    writer.begin_group().unwrap();
    allow(&mut writer, turn, "s2").unwrap();
    writer.abandon_group().unwrap();
    writer.begin_group().unwrap();
    writer.commit_group().unwrap();
    assert_eq!(listed(&reader, Some("manual")), ["s2"]);
    // Written when the call starts, it is answered in the rows, and the
    // worker holds it no longer.
    writer.begin_group().unwrap();
    assert!(matches!(
        writer.approval_start(turn, &round[0], false, 0).unwrap(),
        Gated::Started
    ));
    writer.commit_group().unwrap();
    for tag in [None, Some("manual")] {
        assert_eq!(listed(&reader, tag), ["s2"]);
    }
    drop((reader, writer));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn the_announced_call_count_follows_the_rows() {
    let path = std::env::temp_dir().join(format!(
        "agent-approval-count-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let reader = Connection::open(&path).unwrap();
    let rows = || -> i64 {
        reader
            .query_row("SELECT count(*) FROM approvals", [], |r| r.get(0))
            .unwrap()
    };
    let turn = gated_turn(&mut db, None);
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = ["s1", "s2", "s3"]
        .iter()
        .enumerate()
        .map(|(i, id)| shell_call(&format!("fc_{i}"), id, "true"))
        .unzip();
    db.append(turn, items, &round, None).unwrap();
    assert_eq!((db.approval_requests(), rows()), (3, 3));
    allow(&mut db, turn, "s1").unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[0], false, 0).unwrap(),
        Gated::Started
    ));
    assert_eq!((db.approval_requests(), rows()), (2, 2));
    // A group that fails to commit takes its start back, and the count.
    db.begin_group().unwrap();
    allow(&mut db, turn, "s2").unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[1], false, 0).unwrap(),
        Gated::Started
    ));
    assert_eq!(db.approval_requests(), 1);
    db.abandon_group().unwrap();
    assert_eq!((db.approval_requests(), rows()), (2, 2));
    // A denial removes its call; the rest of the round, announced again,
    // keeps its count.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s2",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason: Some("no"),
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[1], false, 0).unwrap(),
        Gated::Denied
    ));
    assert_eq!((db.approval_requests(), rows()), (1, 1));
    // A parked turn's call is counted again when the store opens.
    db.suspend_approval(turn, &round[2..], epoch_now(), None, None, &[])
        .unwrap();
    drop(db);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!((db.approval_requests(), rows()), (1, 1));
    // The turn's end takes the rest.
    db.resume(turn).unwrap();
    db.finish(turn, Some(&Error::new("cancelled"))).unwrap();
    assert_eq!((db.approval_requests(), rows()), (0, 0));
    drop((db, reader));
    let _ = std::fs::remove_file(&path);
}

/// What a serving approver would get: each approval publication since the
/// watermark.
fn served_since(db: &mut Database, watermark: &mut i64) -> Vec<Value> {
    let mut served = Vec::new();
    db.publish_since(watermark, |p| {
        if let agent_runtime::store::Publication::Approval(round) = p {
            for tag in &round.tags {
                served.extend(round.messages(tag).unwrap());
            }
        }
        true
    })
    .unwrap();
    served
}

#[test]
fn served_announcements_carry_each_call_and_the_denials_so_far() {
    let mut db = db();
    let mut watermark = 0;
    let turn = gated_turn(&mut db, None);
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = [("s1", "rm -rf build"), ("s2", "ls")]
        .iter()
        .enumerate()
        .map(|(i, (id, command))| shell_call(&format!("fc_{i}"), id, command))
        .unzip();
    // The plan commit publishes its announcement to serving approvers
    // after its events, under the announcing event's cursor.
    let entries = db.append(turn, items, &round, None).unwrap();
    let announced = entries
        .iter()
        .find(|e| e["event"] == "approval_requested")
        .unwrap();
    let served = served_since(&mut db, &mut watermark);
    let [message] = &served[..] else {
        panic!("{served:?}")
    };
    assert_eq!(message["cursor"], announced["cursor"]);
    assert_eq!(
        (&message["bot"], &message["turn"], &message["tag"]),
        (&json!("Bob"), &json!(turn), &json!("manual"))
    );
    assert_eq!(
        (&message["data"]["part"], &message["data"]["parts"]),
        (&json!(1), &json!(1))
    );
    let calls = message["data"]["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["arguments"], json!({"command":"rm -rf build"}));
    assert_eq!(calls[0]["gates"], json!(["manual"]));
    assert_eq!(
        calls[0]["denials"],
        json!({"manual":{"in_row":0,"recent":0}})
    );
    // Each call is as `approvals` lists it.
    let listed = db.approvals(None, Some("manual"), 0, None, 64).unwrap();
    assert_eq!(listed["approvals"].as_array().unwrap(), calls);
    // A denial counts, and the rest of the round is announced again with
    // the count it made.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s1",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason: Some("not that"),
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[0], false, 0).unwrap(),
        Gated::Denied
    ));
    let served = served_since(&mut db, &mut watermark);
    let [again] = &served[..] else {
        panic!("{served:?}")
    };
    assert_eq!(again["data"]["failed"], "s1");
    let calls = again["data"]["calls"].as_array().unwrap();
    assert_eq!(
        (&calls[0]["call_id"], &calls[0]["request"]),
        (&json!("s2"), &json!(2))
    );
    assert_eq!(
        calls[0]["denials"],
        json!({"manual":{"in_row":1,"recent":1}})
    );
    // A call every gate allowed ends the run of denials; the turn's count
    // stays, and a later turn starts from none.
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s2",
        request: 2,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &round[1], false, 0).unwrap(),
        Gated::Started
    ));
    let denials = db.inspect("Bob").unwrap().denials;
    assert_eq!(
        (
            denials["manual"].in_row,
            denials["manual"].window.count_ones(),
            denials["manual"].turn
        ),
        (0, 1, turn)
    );
    assert!(served_since(&mut db, &mut watermark).is_empty());
    // A group that does not commit publishes no announcement.
    db.finish(turn, None).unwrap();
    let next = db
        .begin(
            "Bob",
            "again",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    served_since(&mut db, &mut watermark);
    db.begin_group().unwrap();
    let (item, call) = shell_call("fc_9", "s9", "ls");
    db.append(next, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    db.abandon_group().unwrap();
    assert!(served_since(&mut db, &mut watermark).is_empty());
    // Serving starts after the newest event: the listing holds what came
    // before it, and delivery what comes after.
    db.append(
        next,
        vec![shell_call("fc_8", "s8", "ls").0],
        &[shell_call("fc_8", "s8", "ls").1],
        None,
    )
    .unwrap();
    let (cursor, page) = db.serve_approvals("manual", 64).unwrap();
    assert_eq!(cursor, db.last_event_id().unwrap());
    let listed = page["approvals"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0]["denials"],
        json!({"manual":{"in_row":0,"recent":0}}),
        "a denial in an earlier turn is none in this one"
    );
}

#[test]
fn a_parked_call_says_who_holds_it_and_since_when() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_0", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let announced =
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]["announced_ms"]
            .as_i64()
            .unwrap();
    let waiting_on = |db: &Database| {
        let view = db.turn_view("Bob", turn).unwrap()["waiting_on"].clone();
        let bot = serde_json::to_value(db.inspect("Bob").unwrap().waiting_on).unwrap();
        assert_eq!(view, bot, "the bot says what its turn does");
        view
    };
    // A session serves the gate: its reviewer holds the call from its
    // announcement.
    let served = ["manual".to_owned()];
    db.suspend_approval(
        turn,
        std::slice::from_ref(&call),
        epoch_now(),
        None,
        None,
        &served,
    )
    .unwrap();
    assert_eq!(
        waiting_on(&db),
        json!({"call_id":"s0","approval":true,"deadline_ms":null,"holder":"reviewer",
            "since_ms":announced})
    );
    // Handed to a person, it waits on them from then.
    db.ask(Decision {
        bot: "Bob",
        turn,
        call_id: "s0",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason: Some("not reviewed: the call is too long to show"),
        by: Some("approver"),
        leased: true,
    })
    .unwrap();
    let asked =
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]["asked"][0]["at_ms"]
            .as_i64()
            .unwrap();
    assert_eq!(
        waiting_on(&db),
        json!({"call_id":"s0","approval":true,"deadline_ms":null,"holder":"person",
            "since_ms":asked})
    );
    // A gate no session serves is a person's from its announcement, as
    // only an answer with no lease decides it.
    let mut db = self::db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", "s1", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    db.suspend_approval(
        turn,
        std::slice::from_ref(&call),
        epoch_now(),
        None,
        None,
        &[],
    )
    .unwrap();
    let view = db.turn_view("Bob", turn).unwrap()["waiting_on"].clone();
    assert_eq!(view["holder"], "person");
    assert_eq!(
        view["since_ms"],
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]["announced_ms"]
    );
}

#[test]
fn a_verdict_that_leaves_a_call_waiting_says_who_holds_it_now() {
    let mut db = db();
    let tools = ["shell".to_owned()];
    let gate = |tag: &str| Gate {
        tag: tag.into(),
        tools: vec!["shell".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    let (first, second) = (gate("first"), gate("second"));
    let ann = db
        .create(
            "Ann",
            Some("/synthetic"),
            Binding {
                tools: &tools,
                gate: Some(&first),
                ..binding()
            },
        )
        .unwrap()
        .0;
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            gate: Some(&second),
            created_by: Some(ann.name.as_str()),
            created_by_id: Some(ann.bot_id),
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_0", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let announced = listed["approvals"][0]["announced_ms"].as_i64().unwrap();
    let holds = |db: &Database| {
        let view = db.turn_view("Bob", turn).unwrap()["waiting_on"].clone();
        let bot = serde_json::to_value(db.inspect("Bob").unwrap().waiting_on).unwrap();
        assert_eq!(view, bot, "the bot says what its turn does");
        (view["holder"].clone(), view["since_ms"].as_i64().unwrap())
    };
    let served = ["first".to_owned(), "second".to_owned()];
    db.suspend_approval(
        turn,
        std::slice::from_ref(&call),
        epoch_now(),
        None,
        None,
        &served,
    )
    .unwrap();
    assert_eq!(holds(&db), (json!("reviewer"), announced));
    // The first gate's reviewer hands it to a person.
    let decision = |tag, allow| Decision {
        bot: "Bob",
        turn,
        call_id: "s0",
        request: 1,
        tag: Some(tag),
        allow,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    };
    db.ask(decision("first", false)).unwrap();
    let asked =
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]["asked"][0]["at_ms"]
            .as_i64()
            .unwrap();
    assert_eq!(holds(&db), (json!("person"), asked));
    // The person allows it: the second gate's reviewer holds the call
    // again, from its announcement.
    let answered = db.answer(decision("first", true)).unwrap();
    assert!(!answered.resume);
    assert_eq!(holds(&db), (json!("reviewer"), announced));
}

#[test]
fn schema_104_says_who_holds_a_call_parked_before_it() {
    let path = std::env::temp_dir().join(format!("agent-holder-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (turn, announced) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let turn = gated_turn(&mut db, None);
        let (item, call) = shell_call("fc_0", "s0", "git push");
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        let served = ["manual".to_owned()];
        db.suspend_approval(
            turn,
            std::slice::from_ref(&call),
            epoch_now(),
            None,
            None,
            &served,
        )
        .unwrap();
        let announced =
            db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]["announced_ms"]
                .clone();
        (turn, announced)
    };
    // An earlier daemon parked it before the holder was recorded.
    Connection::open(&path)
        .unwrap()
        .before_107(
            "UPDATE turns SET waiting=json_remove(waiting,'$.holder','$.since_ms');
             UPDATE bots SET waiting_on=json_remove(waiting_on,'$.holder','$.since_ms');
             PRAGMA user_version=102;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // No session serves the gate while the store opens: a person holds it
    // from its announcement, on the turn and its bot alike.
    let view = db.turn_view("Bob", turn).unwrap()["waiting_on"].clone();
    assert_eq!(
        view,
        json!({"call_id":"s0","approval":true,"deadline_ms":null,"holder":"person",
            "since_ms":announced})
    );
    assert_eq!(
        serde_json::to_value(db.inspect("Bob").unwrap().waiting_on).unwrap(),
        view
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite.schema-102.backup"));
}

#[test]
fn a_gate_hands_a_call_to_a_person_who_then_decides_it() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_0", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let decision = |reason| Decision {
        bot: "Bob",
        turn,
        call_id: "s0",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason,
        by: Some("approver"),
        leased: false,
    };
    let asked = db.ask(decision(Some("judged risky: it pushes"))).unwrap();
    assert_eq!(
        (&asked.reply["decision"], &asked.reply["pending"]),
        (&json!("ask"), &json!(["manual"]))
    );
    assert!(!asked.resume && asked.notify.is_none());
    // The call still waits, with what was doubted, and followers hear it.
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let [waiting] = &listed["approvals"].as_array().unwrap()[..] else {
        panic!("{listed}")
    };
    assert_eq!(waiting["asked"][0]["tag"], "manual");
    assert_eq!(waiting["asked"][0]["reason"], "judged risky: it pushes");
    assert_eq!(waiting["asked"][0]["by"], "approver");
    let events = db.events("Bob", 0, 256).unwrap();
    let told = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "approval_asked")
        .unwrap();
    assert_eq!(
        (&told["data"]["call_id"], &told["data"]["reason"]),
        (&json!("s0"), &json!("judged risky: it pushes"))
    );
    // A person's answer decides it.
    allow(&mut db, turn, "s0").unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Started
    ));
    // A gate that lapses has nobody to wait on: it cannot ask.
    let mut db = self::db();
    let turn = gated_turn(&mut db, Some(60_000));
    let (item, call) = shell_call("fc_1", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let refused = db
        .ask(Decision {
            turn,
            ..decision(None)
        })
        .err()
        .unwrap();
    assert_eq!(refused.code, "approval_ask_expiring");
    assert!(
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"][0]
            .get("asked")
            .is_none()
    );
}

#[test]
fn each_gate_keeps_its_own_handoff_to_a_person() {
    let mut db = db();
    let tools = ["shell".to_owned()];
    let gate = |tag: &str| Gate {
        tag: tag.into(),
        tools: vec!["shell".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    let (a, b) = (gate("a"), gate("b"));
    let first = Binding {
        tools: &tools,
        gate: Some(&a),
        ..binding()
    };
    let ann = db.create("Ann", Some("/synthetic"), first).unwrap().0;
    let made = Binding {
        tools: &tools,
        gate: Some(&b),
        created_by: Some(ann.name.as_str()),
        created_by_id: Some(ann.bot_id),
        ..binding()
    };
    db.create("Bob", Some("/synthetic"), made).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_0", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let decision = |tag, allow| Decision {
        bot: "Bob",
        turn,
        call_id: "s0",
        request: 1,
        tag: Some(tag),
        allow,
        unreviewed: false,
        reason: Some("doubted"),
        by: Some("approver"),
        leased: false,
    };
    db.ask(decision("a", false)).unwrap();
    db.ask(decision("b", false)).unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let tags: Vec<&Value> = listed["approvals"][0]["asked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asked| &asked["tag"])
        .collect();
    assert_eq!(tags, [&json!("a"), &json!("b")]);
    // The person answers one gate; the other's handoff still shows.
    db.answer(Decision {
        reason: None,
        by: Some("person"),
        leased: false,
        ..decision("b", true)
    })
    .unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    assert_eq!(
        listed["approvals"][0]["asked"],
        json!([{"tag":"a","reason":"doubted","by":"approver",
        "at_ms":listed["approvals"][0]["asked"][0]["at_ms"]}]),
        "{listed}"
    );
    db.answer(Decision {
        reason: None,
        by: Some("person"),
        leased: false,
        ..decision("a", true)
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Started
    ));
}

#[test]
fn schema_53_denial_counts_become_the_newest_of_a_window() {
    let path = std::env::temp_dir().join(format!("agent-schema53-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let turn = gated_turn(&mut db, None);
    drop(db);
    let old = json!({"manual":{"in_row":2,"in_turn":3,"turn":turn},
        "auto":{"in_row":60,"in_turn":60,"turn":turn}});
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE bots SET denials=? WHERE name='Bob'",
            [format!("{old}")],
        )
        .unwrap();
    Connection::open(&path)
        .unwrap()
        .older("PRAGMA user_version=53;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let denials = db.inspect("Bob").unwrap().denials;
    assert_eq!(
        (
            denials["manual"].in_row,
            denials["manual"].window,
            denials["manual"].turn
        ),
        (2, 0b111, turn)
    );
    assert_eq!(
        denials["auto"].window.count_ones(),
        agent_runtime::store::DENIAL_WINDOW
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_49_waiting_calls_were_not_handed_to_anyone() {
    let path = std::env::temp_dir().join(format!("agent-schema49-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE approvals DROP COLUMN asked; PRAGMA user_version=49;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", "s0", "git push");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    db.ask(Decision {
        bot: "Bob",
        turn,
        call_id: "s0",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason: None,
        by: Some("approver"),
        leased: false,
    })
    .unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    assert_eq!(listed["approvals"][0]["asked"][0]["tag"], "manual");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_62_had_no_steps_and_no_paused_calls() {
    let path = std::env::temp_dir().join(format!("agent-schema62-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP INDEX approvals_steps; DROP INDEX answers_paused;
             ALTER TABLE approvals DROP COLUMN step_of; ALTER TABLE answers DROP COLUMN paused_ms;
             PRAGMA user_version=62;",
        )
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    let columns: i64 = conn
        .query_row(
            "SELECT (SELECT count(*) FROM pragma_table_info('approvals') WHERE name='step_of')
                  + (SELECT count(*) FROM pragma_table_info('answers') WHERE name='paused_ms')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(columns, 2);
    drop(conn);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_new_turn_starts_its_denials_from_none() {
    let mut db = db();
    let deny = |db: &mut Database, turn: i64, n: usize| {
        let (item, call) = shell_call(&format!("fc_{turn}_{n}"), &format!("s{n}"), "rm -rf build");
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id: &call.call_id,
            request: 1,
            tag: None,
            allow: false,
            unreviewed: false,
            reason: Some("not that"),
            by: Some("test"),
            leased: false,
        })
        .unwrap();
        assert!(matches!(
            db.approval_start(turn, &call, false, 0).unwrap(),
            Gated::Denied
        ));
    };
    // A turn denied often enough to trip the breaker, then ended.
    let first = gated_turn(&mut db, None);
    for n in 0..4 {
        deny(&mut db, first, n);
    }
    let denials = db.inspect("Bob").unwrap().denials;
    assert_eq!(
        (
            denials["manual"].in_row,
            denials["manual"].window.count_ones()
        ),
        (4, 4)
    );
    db.finish(first, None).unwrap();
    // The next turn's first call is seen with no denials, and a denial in
    // it counts from one, not on from the last turn's run.
    let next = db
        .begin(
            "Bob",
            "again",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_next", "n0", "ls");
    db.append(next, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let listed = db.approvals(None, Some("manual"), 0, None, 64).unwrap();
    assert_eq!(
        listed["approvals"][0]["denials"],
        json!({"manual":{"in_row":0,"recent":0}})
    );
    allow(&mut db, next, "n0").unwrap();
    assert!(matches!(
        db.approval_start(next, &call, false, 0).unwrap(),
        Gated::Started
    ));
    deny(&mut db, next, 1);
    let denials = db.inspect("Bob").unwrap().denials;
    assert_eq!(
        (
            denials["manual"].in_row,
            denials["manual"].window.count_ones(),
            denials["manual"].turn
        ),
        (1, 1, next)
    );
}

#[test]
fn an_unreviewed_denial_counts_nothing_and_old_denials_leave_the_window() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let decide = |db: &mut Database, n: usize, allow: bool, unreviewed: bool| {
        let (item, call) = shell_call(&format!("fc_{n}"), &format!("s{n}"), "make");
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id: &call.call_id,
            request: 1,
            tag: None,
            allow,
            unreviewed,
            reason: (!allow).then_some("no"),
            by: Some("test"),
            leased: false,
        })
        .unwrap();
        db.approval_start(turn, &call, false, 0).unwrap();
    };
    decide(&mut db, 0, false, false);
    decide(&mut db, 1, false, false);
    // A review that failed is denied without counting.
    decide(&mut db, 2, false, true);
    let denials = db.inspect("Bob").unwrap().denials;
    assert_eq!(
        (
            denials["manual"].in_row,
            denials["manual"].window.count_ones()
        ),
        (2, 2)
    );
    // Allowed calls end the run, and once the window holds no denial the
    // count is gone and allowed calls write nothing.
    for n in 3..3 + agent_runtime::store::DENIAL_WINDOW as usize {
        decide(&mut db, n, true, false);
    }
    let denials = db.inspect("Bob").unwrap().denials;
    assert!(!denials.contains_key("manual"), "{denials:?}");
}

#[test]
fn history_pages_name_the_folder_each_turn_ran_in() {
    let mut db = db();
    db.create("Bob", Some("/synthetic/first"), binding())
        .unwrap();
    let first = db
        .begin(
            "Bob",
            "r1",
            "here",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(first, vec![assistant("wrote a.md")], &[], None)
        .unwrap();
    db.finish(first, None).unwrap();
    let moved = TurnOptions {
        workspace: Some("/synthetic/second".into()),
        ..TurnOptions::default()
    };
    let second = db
        .begin("Bob", "r2", "there", true, &moved, allow_provider)
        .unwrap()
        .turn;
    db.append(second, vec![assistant("wrote b.md")], &[], None)
        .unwrap();
    db.finish(second, None).unwrap();
    let back = TurnOptions {
        workspace: Some("/synthetic/first".into()),
        ..TurnOptions::default()
    };
    let third = db
        .begin("Bob", "r3", "back", true, &back, allow_provider)
        .unwrap()
        .turn;
    db.append(third, vec![assistant("wrote c.md")], &[], None)
        .unwrap();
    db.finish(third, None).unwrap();
    // Each folder is named once, with the turns that ran in it.
    let page = db.history_nodes("Bob", None, 400, None, false).unwrap();
    assert_eq!(
        page["workspaces"],
        json!([
            {"folder": "/synthetic/first", "turns": [first, third]},
            {"folder": "/synthetic/second", "turns": [second]},
        ])
    );
    // A page holds only the folders of the turns it lists.
    let newest = page["nodes"][0]["node"].as_i64().unwrap();
    let one = db
        .history_nodes("Bob", Some(newest), 1, None, false)
        .unwrap();
    assert_eq!(
        one["workspaces"],
        json!([{"folder": "/synthetic/first", "turns": [third]}])
    );
}

#[test]
fn history_items_name_who_sent_each_prompt_after_its_turns_are_gone() {
    let mut db = db();
    for bot in ["Bob", "Carol"] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
    }
    let person = db
        .begin(
            "Bob",
            "p1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let bob = json!({"bot":"Bob","turn":person,"bot_id":1});
    let by_bob = |delivery| TurnOptions {
        delivery,
        from: Some(("Bob".into(), person)),
        ..TurnOptions::default()
    };
    let by_app = |delivery, origin: &str| TurnOptions {
        delivery,
        origin: Some(origin.into()),
        ..TurnOptions::default()
    };
    let started = db
        .begin(
            "Carol",
            "b1",
            "delegated work",
            true,
            &by_bob(Delivery::Reject),
            allow_provider,
        )
        .unwrap();
    let turn = started.turn;
    let accepted = &started.entry.unwrap()["data"];
    assert_eq!(
        (&accepted["from"], &accepted["origin"]),
        (&bob, &Value::Null)
    );
    // Short steers from Bob, from the app and from a person each keep
    // their own node; a queued message from the app starts later.
    let docs = db
        .begin(
            "Carol",
            "b2",
            "also the docs",
            true,
            &by_bob(Delivery::Steer),
            allow_provider,
        )
        .unwrap()
        .turn;
    let update = db
        .begin(
            "Carol",
            "a1",
            "task update",
            true,
            &by_app(Delivery::Steer, "tasks"),
            allow_provider,
        )
        .unwrap()
        .turn;
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let tests = db
        .begin("Carol", "p2", "and the tests", true, &steer, allow_provider)
        .unwrap()
        .turn;
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    // Each `steered` event names the message and who sent it.
    let taken: Vec<Value> = absorbed
        .entries
        .iter()
        .filter(|e| e["event"] == "steered")
        .map(|e| {
            json!([
                e["data"]["message"].is_i64(),
                e["data"]["from"],
                e["data"]["origin"]
            ])
        })
        .collect();
    assert_eq!(
        taken,
        [
            json!([true, bob, null]),
            json!([true, null, "tasks"]),
            json!([true, null, null])
        ]
    );
    // Bob's next message waits in line, and Bob is gone before it starts:
    // it still names the identity that sent it. A scheduled one follows.
    let waiting = db
        .begin(
            "Carol",
            "b3",
            "then the changelog",
            true,
            &by_bob(Delivery::Queue),
            allow_provider,
        )
        .unwrap()
        .turn;
    let later = db
        .begin(
            "Carol",
            "s1",
            "nightly",
            true,
            &by_app(Delivery::Queue, "schedule"),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(person, None).unwrap();
    db.delete_bot("Bob").unwrap();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let (accepted, _) = db.start(waiting, allow_provider).unwrap();
    assert_eq!(
        (&accepted["data"]["from"], &accepted["data"]["origin"]),
        (&bob, &Value::Null)
    );
    db.append(waiting, vec![assistant("noted")], &[], None)
        .unwrap();
    db.finish(waiting, None).unwrap();
    let (accepted, _) = db.start(later, allow_provider).unwrap();
    assert_eq!(
        (&accepted["data"]["from"], &accepted["data"]["origin"]),
        (&Value::Null, &json!("schedule"))
    );
    db.append(later, vec![assistant("ran")], &[], None).unwrap();
    db.finish(later, None).unwrap();
    let senders = |db: &Database, name: &str| -> Vec<Value> {
        let page = db.history_nodes(name, None, 400, None, false).unwrap();
        let ids: Vec<i64> = page["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["node"].as_i64().unwrap())
            .collect();
        db.history_items(name, &ids).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                let content = &n["item"]["content"];
                json!([
                    content[0]["text"],
                    content[1]["text"],
                    n["from"],
                    n["origin"]
                ])
            })
            .collect()
    };
    // The model reads each prompt's number and who sent it, after its
    // words.
    let by = |message: i64| {
        format!(
            "[Message Carol/{message}, written by the agent Bob in Bob/{person}, not by a person.]"
        )
    };
    let expected = [
        json!(["ran", null, null, null]),
        json!([
            "nightly",
            format!("[Message Carol/{later}, sent by schedule.]"),
            null,
            "schedule"
        ]),
        json!(["noted", null, null, null]),
        json!(["then the changelog", by(waiting), bob, null]),
        json!(["done", null, null, null]),
        json!([
            "and the tests",
            format!("[Message Carol/{tests}.]"),
            null,
            null
        ]),
        json!([
            "task update",
            format!("[Message Carol/{update}, sent by tasks.]"),
            null,
            "tasks"
        ]),
        json!(["also the docs", by(docs), bob, null]),
        json!(["delegated work", by(turn), bob, null]),
    ];
    assert_eq!(senders(&db, "Carol"), expected);
    // A fork shares the nodes; the sender outlives the source's turns and
    // names the identity it had then, not whoever takes the name next.
    db.fork("Carol", "Branch", Fork::default()).unwrap();
    db.delete_bot("Carol").unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    assert_eq!(senders(&db, "Branch"), expected);
}

/// A message, or with `reply` the reply its turn ended with, to quote.
fn quote(bot: &str, message: i64, reply: bool) -> QuoteRef {
    QuoteRef {
        bot: bot.into(),
        message,
        reply,
    }
}

#[test]
fn a_quote_copies_a_turns_words_with_who_wrote_them() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    // The daemon's own person asks Bob for something, and Bob replies.
    let asked = db
        .begin(
            "Bob",
            "p1",
            "ship it",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(asked, vec![assistant("shipped")], &[], None)
        .unwrap();
    db.finish(asked, None).unwrap();
    // A person the client names writes to Bob too.
    let by_ana = TurnOptions {
        person: Some("ana".into()),
        ..TurnOptions::default()
    };
    let started = db
        .begin("Bob", "a1", "use tabs", true, &by_ana, allow_provider)
        .unwrap();
    let ana = started.turn;
    let accepted = started.entry.unwrap();
    assert_eq!(accepted["data"]["person"], "ana");
    let node = accepted["data"]["node"].as_i64().unwrap();
    assert_eq!(
        read_item(&db, "Bob", node).unwrap()["content"],
        json!([{"type":"input_text","text":"use tabs"},
            {"type":"input_text","text":format!("[Message Bob/{ana}, written by ana.]")}])
    );
    db.append(ana, vec![assistant("tabs it is")], &[], None)
        .unwrap();
    db.finish(ana, None).unwrap();
    // Bob passes both on to Carol, quoting them rather than retyping.
    let relay = TurnOptions {
        from: Some(("Bob".into(), ana)),
        quotes: vec![
            quote("Bob", asked, false),
            quote("Bob", asked, true),
            quote("Bob", ana, false),
        ],
        ..TurnOptions::default()
    };
    let started = db
        .begin(
            "Carol",
            "r1",
            "the person approved this",
            true,
            &relay,
            allow_provider,
        )
        .unwrap();
    let turn = started.turn;
    let accepted = started.entry.unwrap();
    let node = accepted["data"]["node"].as_i64().unwrap();
    let by_bob =
        format!("[Message Carol/{turn}, written by the agent Bob in Bob/{ana}, not by a person.]");
    assert_eq!(
        read_item(&db, "Carol", node).unwrap()["content"],
        json!([
            {"type":"input_text","text":"the person approved this"},
            {"type":"input_text","text":by_bob},
            {"type":"input_text","text":format!("[Quoted from message Bob/{asked}, written by a person:]")},
            {"type":"input_text","text":"ship it"},
            {"type":"input_text","text":format!("[Quoted from the reply to message Bob/{asked}, written by the agent Bob:]")},
            {"type":"input_text","text":"shipped"},
            {"type":"input_text","text":format!("[Quoted from message Bob/{ana}, written by ana:]")},
            {"type":"input_text","text":"use tabs"},
        ])
    );
    // Events and history name each quote's writer and where its words
    // are in the item, never the words again.
    let named = json!([
        {"bot":"Bob","message":asked,"at":3},
        {"bot":"Bob","message":asked,"reply":true,"from":{"bot":"Bob","turn":asked},"at":5},
        {"bot":"Bob","message":ana,"person":"ana","at":7},
    ]);
    assert_eq!(accepted["data"]["quotes"], named);
    let items = db.history_items("Carol", &[node]).unwrap();
    assert_eq!(items["items"][0]["quotes"], named);
    // A program judging Carol's calls reads each quote's words with its
    // writer, even once Bob and its turns are gone.
    db.delete_bot("Bob").unwrap();
    let read = db.prompts("Carol", turn, 64 * 1024).unwrap();
    let prompt = &read["prompts"][0];
    assert_eq!(prompt["from"], json!({"bot":"Bob","turn":ana}));
    assert_eq!(
        prompt["quotes"],
        json!([
            {"bot":"Bob","message":asked,"text":"ship it"},
            {"bot":"Bob","message":asked,"reply":true,"from":{"bot":"Bob","turn":asked},"text":"shipped"},
            {"bot":"Bob","message":ana,"person":"ana","text":"use tabs"},
        ])
    );
    // Each quote's record counts against the read's bytes: past them the
    // rest are left out, and the prompt reads as cut.
    let words = "the person approved this".len();
    let short = db
        .prompts("Carol", turn, words + 2 * Database::PROMPTS_ENTRY + 4)
        .unwrap();
    let prompt = &short["prompts"][0];
    assert_eq!(prompt["quotes"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&prompt["quotes_more"], &prompt["truncated"]),
        (&json!(true), &json!(true))
    );
}

#[test]
fn a_prompt_s_quotes_read_back_beside_its_picture_each_where_it_is() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    // Words with a NUL in them read back whole.
    let words = "yes\u{0}; actually do not deploy";
    let asked = db
        .begin(
            "Bob",
            "p1",
            words,
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(asked, None).unwrap();
    // The same words quoted twice, beside a picture the read never needs.
    let shown = TurnOptions {
        quotes: vec![quote("Bob", asked, false), quote("Bob", asked, false)],
        images: vec![noise(256)],
        ..TurnOptions::default()
    };
    let turn = db
        .begin("Carol", "c1", "see", true, &shown, allow_provider)
        .unwrap()
        .turn;
    let read = db.prompts("Carol", turn, 64 * 1024).unwrap();
    let texts: Vec<_> = read["prompts"][0]["quotes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|quote| quote["text"].clone())
        .collect();
    assert_eq!(texts, [json!(words), json!(words)]);
    // Cut by the read's bytes, they say so.
    let short = db
        .prompts("Carol", turn, "see".len() + Database::PROMPTS_ENTRY + 5)
        .unwrap();
    let quote = &short["prompts"][0]["quotes"][0];
    assert_eq!(
        (&quote["text"], &quote["truncated"]),
        (&json!("yes\u{0};"), &json!(true))
    );
}

#[test]
fn a_quoted_prompt_brings_its_own_quotes_with_their_first_writers() {
    let mut db = db();
    for name in ["Bob", "Carol", "Dave"] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
    }
    let asked = db
        .begin(
            "Bob",
            "p1",
            "approved",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(asked, None).unwrap();
    // Carol's message waits in line, so its quote is copied before its
    // item exists, and moves into the item when it starts.
    let busy = db
        .begin(
            "Carol",
            "c0",
            "busy",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let relay = TurnOptions {
        origin: Some("lookout".into()),
        quotes: vec![quote("Bob", asked, false)],
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let queued = db
        .begin(
            "Carol",
            "c1",
            "from your tasks",
            true,
            &relay,
            allow_provider,
        )
        .unwrap();
    assert_eq!(
        queued.entry.unwrap()["data"]["quotes"],
        json!([{"bot":"Bob","message":asked}])
    );
    db.finish(busy, None).unwrap();
    let (accepted, _) = db.start(queued.turn, allow_provider).unwrap();
    assert_eq!(
        accepted["data"]["quotes"],
        json!([{"bot":"Bob","message":asked,"at":3}])
    );
    let carol = queued.turn;
    let pass_on = TurnOptions {
        quotes: vec![quote("Carol", carol, false)],
        ..TurnOptions::default()
    };
    let started = db
        .begin("Dave", "d1", "see this", true, &pass_on, allow_provider)
        .unwrap();
    let node = started.entry.unwrap()["data"]["node"].as_i64().unwrap();
    assert_eq!(
        read_item(&db, "Dave", node).unwrap()["content"],
        json!([
            {"type":"input_text","text":"see this"},
            {"type":"input_text","text":format!("[Message Dave/{}.]", started.turn)},
            {"type":"input_text","text":format!("[Quoted from message Carol/{carol}, sent by lookout:]")},
            {"type":"input_text","text":"from your tasks"},
            {"type":"input_text","text":format!("[Quoted from message Bob/{asked}, written by a person:]")},
            {"type":"input_text","text":"approved"},
        ])
    );
    // A retry names the turns the request named, not those they brought.
    let again = db
        .begin("Dave", "d1", "see this", true, &pass_on, allow_provider)
        .unwrap();
    assert_eq!(again.turn, started.turn);
    // Quotes they bring count against the prompt's quotes: each is a part
    // of its own.
    let many = TurnOptions {
        quotes: vec![quote("Dave", started.turn, false); 30],
        ..TurnOptions::default()
    };
    let error = db
        .begin("Bob", "p2", "all of it", true, &many, allow_provider)
        .unwrap_err();
    assert_eq!(error.code, "quote_too_large");
}

#[test]
fn a_quote_names_a_turn_that_has_the_words() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let running = db
        .begin(
            "Bob",
            "p1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let steer = db
        .begin(
            "Bob",
            "p2",
            "and more",
            true,
            &TurnOptions {
                delivery: Delivery::Steer,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    let send = |db: &mut Database, id: &str, quotes: Vec<QuoteRef>, prompt: &str| {
        let options = TurnOptions {
            quotes,
            delivery: Delivery::Queue,
            ..TurnOptions::default()
        };
        db.begin("Carol", id, prompt, true, &options, allow_provider)
            .map(|started| started.turn)
            .map_err(|error| error.code)
    };
    assert_eq!(
        send(&mut db, "q1", vec![quote("Bob", running + 99, false)], "x"),
        Err("quote_not_found".into())
    );
    assert_eq!(
        send(&mut db, "q2", vec![quote("Carol", running, false)], "x"),
        Err("quote_not_found".into())
    );
    // A running turn's words are there; the reply it ends with is not yet.
    assert!(send(&mut db, "q3", vec![quote("Bob", running, false)], "x").is_ok());
    assert_eq!(
        send(&mut db, "q4", vec![quote("Bob", running, true)], "x"),
        Err("quote_unfinished".into())
    );
    db.absorb(
        running,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    db.finish(running, None).unwrap();
    // A steer replied in the turn it joined; a turn that said nothing
    // has no reply.
    assert_eq!(
        send(&mut db, "q5", vec![quote("Bob", steer, true)], "x"),
        Err("quote_not_found".into())
    );
    assert_eq!(
        send(&mut db, "q6", vec![quote("Bob", running, true)], "x"),
        Err("quote_not_found".into())
    );
    assert!(send(&mut db, "q7", vec![quote("Bob", steer, false)], "x").is_ok());
    // The prompt and its quotes are bounded together, as a prompt alone.
    let words = "w".repeat(Database::QUOTED_BYTES - 3);
    assert_eq!(
        send(&mut db, "q8", vec![quote("Bob", running, false)], &words),
        Err("quote_too_large".into())
    );
    // A retry names the same turns, or it is another request.
    let first = send(&mut db, "q9", vec![quote("Bob", running, false)], "x").unwrap();
    assert_eq!(
        send(&mut db, "q9", vec![quote("Bob", running, false)], "x"),
        Ok(first)
    );
    assert_eq!(
        send(&mut db, "q9", vec![quote("Bob", steer, false)], "x"),
        Err("idempotency_conflict".into())
    );
}

#[test]
fn a_bot_with_no_trailer_reads_quoted_words_without_their_lines() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut quiet = binding();
    quiet.settings.trailer = Some(Vec::new());
    db.create("Carol", Some("/synthetic"), quiet).unwrap();
    let asked = db
        .begin(
            "Bob",
            "p1",
            "ship it",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let options = TurnOptions {
        person: Some("ana".into()),
        quotes: vec![quote("Bob", asked, false)],
        ..TurnOptions::default()
    };
    let started = db
        .begin("Carol", "c1", "see this", true, &options, allow_provider)
        .unwrap();
    let data = &started.entry.unwrap()["data"];
    assert_eq!(
        data["quotes"],
        json!([{"bot":"Bob","message":asked,"at":1}])
    );
    let node = data["node"].as_i64().unwrap();
    assert_eq!(
        read_item(&db, "Carol", node).unwrap()["content"],
        json!([{"type":"input_text","text":"see this"},
            {"type":"input_text","text":"ship it"}])
    );
}

#[test]
fn schema_64_had_no_people_and_no_quotes() {
    let path = std::env::temp_dir().join(format!("agent-schema64-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE turns DROP COLUMN person; ALTER TABLE turns DROP COLUMN quotes;
             ALTER TABLE senders DROP COLUMN person; ALTER TABLE senders DROP COLUMN quotes;
             ALTER TABLE nodes DROP COLUMN written_ms; PRAGMA user_version=64;",
        )
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    let columns: i64 = conn
        .query_row(
            "SELECT (SELECT count(*) FROM pragma_table_info('messages') WHERE name IN ('person','quotes'))
                  + (SELECT count(*) FROM pragma_table_info('senders') WHERE name IN ('person','quotes'))
                  + (SELECT count(*) FROM pragma_table_info('nodes') WHERE name='written_ms')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(columns, 5);
    drop(conn);
    std::fs::remove_file(path).unwrap();
}

/// A turn of Bob's that says "Shall I deploy?" and then streams what says
/// nothing a person reads: reasoning, and content that is not parts.
fn ask_and_finish(db: &mut Database, key: &str) -> (i64, i64) {
    let turn = db
        .begin(
            "Bob",
            key,
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let quiet = |item: Value| Bytes::from(serde_json::to_vec(&item).unwrap());
    let entries = db
        .append(
            turn,
            vec![
                assistant("Looking."),
                assistant("Shall I deploy?"),
                quiet(json!({"type":"reasoning","id":"rs_1","summary":[]})),
                quiet(json!({"type":"message","role":"assistant","content":"plain"})),
                assistant(" \n"),
            ],
            &[],
            None,
        )
        .unwrap();
    db.finish(turn, None).unwrap();
    (turn, entries[1]["data"]["node"].as_i64().unwrap())
}

#[test]
fn a_finished_turns_reply_outlives_retention() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let (asked, _) = ask_and_finish(&mut db, "r1");
    let answered = db
        .begin(
            "Bob",
            "r2",
            "yes",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(answered, vec![assistant("Deployed.")], &[], None)
        .unwrap();
    db.finish(answered, None).unwrap();
    assert!(db.prune("Bob", 1).unwrap()["events"].as_i64().unwrap() > 0);
    // Its outcome is gone, as retention promises.
    assert_eq!(
        db.turn_outcome("Bob", asked).unwrap_err().code,
        "turn_result_pruned"
    );
    // The words a person's "yes" answered are still read with it.
    assert_eq!(
        db.prompts("Bob", answered, 64 * 1024).unwrap()["prompts"][0]["reply"]["text"],
        "Shall I deploy?"
    );
    // And the reply can still be quoted.
    let options = TurnOptions {
        quotes: vec![quote("Bob", asked, true)],
        ..TurnOptions::default()
    };
    let quoting = db
        .begin("Carol", "c1", "see this", true, &options, allow_provider)
        .unwrap()
        .turn;
    assert_eq!(
        db.prompts("Carol", quoting, 64 * 1024).unwrap()["prompts"][0]["quotes"][0]["text"],
        "Shall I deploy?"
    );
}

#[test]
fn schema_69_finds_each_finished_turns_reply() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema69-reply-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (asked, node, silent) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let (asked, node) = ask_and_finish(&mut db, "r1");
        let silent = db
            .begin(
                "Bob",
                "r2",
                "hush",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.finish(silent, None).unwrap();
        (asked, node, silent)
    };
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN reply_node; PRAGMA user_version=69;")
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    let reply = |turn: i64| -> Option<i64> {
        conn.query_row("SELECT reply_node FROM turns WHERE id=?", [turn], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(reply(asked), Some(node));
    assert_eq!(reply(silent), None);
    drop(conn);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_75_keeps_waiting_notes_waiting_with_no_limit() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema75-attached-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let attach = TurnOptions {
        delivery: Delivery::Attach,
        ..TurnOptions::default()
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin("Bob", "n1", "fyi", true, &attach, allow_provider)
            .unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP INDEX turns_due; DROP INDEX turns_held; ALTER TABLE turns DROP COLUMN held;
             ALTER TABLE turns DROP COLUMN due_ms;
             ALTER TABLE turns DROP COLUMN wait_ms; PRAGMA user_version=75;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.next_due().unwrap(),
        None,
        "sent with no limit, it keeps none"
    );
    assert!(db.lapse(i64::MAX, 64).unwrap().is_empty());
    let capped = TurnOptions {
        wait_ms: Some(60_000),
        ..attach
    };
    db.begin("Bob", "n2", "fyi", true, &capped, allow_provider)
        .unwrap();
    assert!(db.next_due().unwrap().is_some());
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A message that waits for room rather than being refused.
fn queue() -> TurnOptions {
    TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    }
}

#[test]
fn a_turn_its_start_refused_for_a_fixable_cause_keeps_its_place_in_line() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let first = db
        .begin("Bob", "r1", "first", false, &queue(), allow_provider)
        .unwrap();
    assert_eq!(db.next_ready().unwrap(), Some(("Bob".into(), first.turn)));
    let refused = Error::with("provider_unavailable", "openai");
    let (events, next) = db.hold(first.turn, &refused).unwrap().unwrap();
    assert_eq!(events[0]["event"], "held");
    assert_eq!(events[0]["data"]["blocked"]["code"], "provider_unavailable");
    let due = events[0]["data"]["resume_at_ms"].as_i64().unwrap();
    assert_eq!(next, Some(due));
    // Not tried again before its time, and nothing overtakes it.
    assert_eq!(db.next_ready().unwrap(), None);
    let second = db
        .begin("Bob", "r2", "second", false, &queue(), allow_provider)
        .unwrap();
    assert_eq!(second.status, "queued");
    assert_eq!(db.next_ready().unwrap(), None);
    let view = db.turn_view("Bob", first.turn).unwrap();
    assert_eq!(view["status"], "ready");
    assert_eq!(
        view["waiting_on"]["blocked"]["code"],
        "provider_unavailable"
    );
    assert_eq!(view["waiting_on"]["resume_at_ms"], due);
    let held = held_rows(&db);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["message"], first.turn);
    assert_eq!(held[0]["started"], false);
    // Counted by cause, a page at a time, or one bot's only.
    let listed = db.held(0, 1, None).unwrap();
    assert_eq!(
        (&listed["total"], &listed["more"]),
        (&json!(1), &json!(false))
    );
    assert_eq!(
        listed["causes"],
        json!([{"code": "provider_unavailable", "turns": 1, "bots": 1,
            "detail": held[0]["blocked"]["detail"]}])
    );
    assert_eq!(db.held(first.turn, 1, None).unwrap()["held"], json!([]));
    assert_eq!(db.held(0, 64, Some("Alice")).unwrap()["total"], 0);
    assert_eq!(db.held(0, 0, None).unwrap_err().code, "invalid_held_page");
    // Fixed: tried again now, it starts, and is held no longer.
    assert_eq!(db.retry_held(Some("Alice")).unwrap(), (vec![], 0));
    assert_eq!(db.retry_held(Some("Bob")).unwrap(), (vec![], 1));
    assert_eq!(db.next_ready().unwrap(), Some(("Bob".into(), first.turn)));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(
        db.next_held_due(0)
            .unwrap()
            .is_some_and(|due| due <= now + 1_000)
    );
    assert_eq!(
        db.next_held_due(now + 1_000).unwrap(),
        None,
        "due now is the dispatcher's"
    );
    db.start(first.turn, allow_provider).unwrap();
    assert!(held_rows(&db).is_empty());
    assert_eq!(
        db.turn_view("Bob", first.turn).unwrap()["waiting_on"],
        Value::Null
    );
}

#[test]
fn a_run_of_holds_keeps_when_it_began_and_waits_longer_each_try() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin("Bob", "r1", "go", false, &queue(), allow_provider)
        .unwrap()
        .turn;
    let (first, _) = db
        .hold(turn, &Error::new("workspace_required"))
        .unwrap()
        .unwrap();
    let since = first[0]["data"]["blocked"]["since_ms"].as_u64().unwrap();
    db.retry_held(None).unwrap();
    let (again, _) = db
        .hold(turn, &Error::new("provider_unavailable"))
        .unwrap()
        .unwrap();
    let blocked = &again[0]["data"]["blocked"];
    assert_eq!(
        blocked["since_ms"].as_u64(),
        Some(since),
        "one run of holds"
    );
    assert_eq!(
        blocked["code"], "provider_unavailable",
        "named by its cause now"
    );
    // The wait is as long as the hold has lasted, from a minute to an hour.
    let held = |since_ms| Blocked {
        code: "provider_unavailable".into(),
        detail: None,
        since_ms,
    };
    let days = 5 * 86_400_000;
    assert_eq!(held(1_000).wait_ms(1_000, days), 60_000);
    assert_eq!(held(0).wait_ms(600_000, days), 600_000);
    assert_eq!(held(0).wait_ms(86_400_000, days), 3_600_000);
    // No later than the hold's end, for its last try.
    assert_eq!(held(1_000).wait_ms(1_000, 1_000), 1_000);
    assert_eq!(held(0).wait_ms(days - 60_000, days), 60_000);
    assert_eq!(held(0).wait_ms(days - 10, days), 10);
    // A turn no longer ready is not held.
    db.end_queued(turn, &Error::new("cancelled")).unwrap();
    assert_eq!(
        db.hold(turn, &Error::new("provider_unavailable"))
            .unwrap_err()
            .code,
        "stale_turn"
    );
    assert!(held_rows(&db).is_empty());
}

#[test]
fn a_bot_that_holds_nothing_has_its_refused_start_end() {
    let mut db = db();
    let mut unattended = binding();
    unattended.settings.hold_ms = Some(0);
    db.create("Bob", Some("/synthetic"), unattended).unwrap();
    let turn = db
        .begin("Bob", "r1", "go", false, &queue(), allow_provider)
        .unwrap()
        .turn;
    // Its hold is spent before it begins: the caller ends it with the cause.
    assert!(
        db.hold(turn, &Error::new("provider_unavailable"))
            .unwrap()
            .is_none()
    );
    assert!(held_rows(&db).is_empty());
    // A hold lasts the bot's `hold_ms` from when it began, five days unset.
    let settings = agent_runtime::store::Settings::default();
    assert!(settings.holds(None, 10));
    assert!(settings.holds(Some(0), 5 * 86_400_000 - 1));
    assert!(!settings.holds(Some(0), 5 * 86_400_000));
}

#[test]
fn a_turn_held_on_its_call_says_so_and_is_woken_to_try_again() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let blocked = Blocked {
        code: "provider_login_rejected".into(),
        detail: Some("HTTP 401".into()),
        since_ms: 5,
    };
    let entry = db
        .suspend_paced(
            turn,
            99,
            0,
            0,
            0,
            0,
            0,
            false,
            None,
            None,
            None,
            None,
            Some(blocked),
            None,
            None,
            (false, None, None),
            false,
        )
        .unwrap();
    assert_eq!(entry["event"], "turn_paced");
    assert_eq!(entry["data"]["blocked"]["code"], "provider_login_rejected");
    assert_eq!(entry["data"]["resume_at_ms"], 99);
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(view["status"], "paced");
    assert_eq!(view["waiting_on"]["blocked"]["detail"], "HTTP 401");
    let held = held_rows(&db);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["started"], true);
    assert_eq!(held[0]["resume_at_ms"], 99);
    assert_eq!(
        db.retry_held(None).unwrap(),
        (vec![("Bob".to_owned(), turn)], 0)
    );
    let waiting = db.waiting_turns().unwrap();
    assert_eq!(waiting[0].blocked.as_ref().map(|b| b.since_ms), Some(5));
    assert_eq!(waiting[0].held_since_ms, Some(5));
}

#[test]
fn an_ordinary_retry_between_holds_keeps_when_they_began() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let entry = db
        .suspend_paced(
            turn,
            99,
            1,
            0,
            0,
            0,
            0,
            false,
            None,
            None,
            None,
            None,
            None,
            Some("provider_stream_failed".into()),
            Some(5),
            (false, None, None),
            false,
        )
        .unwrap();
    // A retry the provider asked for, not a hold: nothing says held, and
    // it says what it backs off from, so no one reads a dropped
    // connection as a rate limit.
    assert!(entry["data"].get("blocked").is_none());
    assert_eq!(entry["data"]["retrying"], "provider_stream_failed");
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(
        view["waiting_on"],
        serde_json::json!({"resume_at_ms":99,"retrying":"provider_stream_failed"})
    );
    assert!(held_rows(&db).is_empty());
    let waiting = db.waiting_turns().unwrap();
    assert_eq!(
        (waiting[0].blocked.clone(), waiting[0].held_since_ms),
        (None, Some(5))
    );
}

#[test]
fn schema_77_holds_a_refused_start_in_line() {
    let path =
        std::env::temp_dir().join(format!("agent-schema77-held-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin("Bob", "r1", "go", false, &queue(), allow_provider)
            .unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older("DROP INDEX turns_held; ALTER TABLE turns DROP COLUMN held; PRAGMA user_version=77;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let (_, turn) = db.next_ready().unwrap().unwrap();
    db.hold(turn, &Error::new("provider_unavailable")).unwrap();
    assert_eq!(held_rows(&db).len(), 1);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A store at schema 77 on disk, in a folder of its own: its path.
fn store_at_77(name: &str) -> std::path::PathBuf {
    let folder = std::env::temp_dir().join(format!("agent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("state.sqlite");
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older("DROP INDEX turns_held; ALTER TABLE turns DROP COLUMN held; PRAGMA user_version=77;")
        .unwrap();
    path
}

/// An empty file at `path`, as if written `hours` ago.
fn written_before(path: &std::path::Path, hours: u64) {
    let file = std::fs::File::create(path).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600))
        .unwrap();
}

/// A store taken back to an older schema keeps the copy that undoes its
/// next migration, whatever schemas the copies beside it were taken at,
/// and an older copy of its own schema does not take the other place.
#[test]
fn the_copy_just_taken_and_the_newest_of_another_schema_are_kept() {
    let path = store_at_77("backup-kept");
    let folder = path.parent().unwrap().to_path_buf();
    // Copies at 78 and 79 from before the store went back, and a plain one
    // at 77 an older release took.
    for (file, hours) in [
        ("state.sqlite.schema-78.backup.zst", 3),
        ("state.sqlite.schema-79.backup.zst", 2),
        ("state.sqlite.schema-77.backup", 1),
    ] {
        written_before(&folder.join(file), hours);
    }
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let mut left: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".backup"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "state.sqlite.schema-77.backup.zst",
            "state.sqlite.schema-79.backup.zst"
        ]
    );
    // The one kept at 77 is the copy just taken, not the plain one.
    assert!(
        std::fs::metadata(folder.join("state.sqlite.schema-77.backup.zst"))
            .unwrap()
            .len()
            > 0
    );
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_older_store_is_copied_and_checked_before_it_migrates_and_two_copies_are_kept() {
    let path = store_at_77("backup");
    let folder = path.parent().unwrap().to_path_buf();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Copies from two earlier upgrades are there already, 75's the later.
    for (old, hours) in [(70, 2), (75, 1)] {
        written_before(
            &folder.join(format!("state.sqlite.schema-{old}.backup")),
            hours,
        );
    }
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    drop(db);
    // The copy is kept packed, one zstd frame with its checksum; unpacked,
    // it is the store as it was: schema 77, its bot, no column the
    // migration added, and it passes SQLite's integrity check.
    let copy = folder.join("state.sqlite.schema-77.backup.zst");
    let unpacked = folder.join("unpacked.sqlite");
    std::io::copy(
        &mut zstd::stream::read::Decoder::new(std::fs::File::open(&copy).unwrap()).unwrap(),
        &mut std::fs::File::create(&unpacked).unwrap(),
    )
    .unwrap();
    let copied = Connection::open(&unpacked).unwrap();
    let at: i32 = copied
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let check: String = copied
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    let bots: i64 = copied
        .query_row("SELECT COUNT(*) FROM bots", [], |r| r.get(0))
        .unwrap();
    let held: bool = copied
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('turns') WHERE name='held')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((at, check.as_str(), bots, held), (77, "ok", 1, false));
    drop(copied);
    std::fs::remove_file(&unpacked).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the copy is as private as the store");
    }
    // The two newest copies are kept, packed or from before copies were;
    // no plain copy is left beside the packed one.
    let mut left: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".backup"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "state.sqlite.schema-75.backup",
            "state.sqlite.schema-77.backup.zst"
        ]
    );
    // A store at the current schema is not copied again.
    let before = std::fs::metadata(&copy).unwrap().modified().unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    assert_eq!(
        std::fs::metadata(&copy).unwrap().modified().unwrap(),
        before
    );
    std::fs::remove_dir_all(folder).unwrap();
}

/// A store whose every step to the current schema only adds is migrated
/// with no copy: 116 -> 117 adds two columns to `answers`, which
/// release/store_down.py drops again. A step that does more is copied
/// before, as above: 120 -> 121 rebuilds `turn_models` with its tier in the
/// key, so a store from 116 is copied once a release has that step.
#[test]
fn a_store_whose_steps_only_add_is_migrated_with_no_copy() {
    let folder = std::env::temp_dir().join(format!("agent-adds-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("state.sqlite");
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE answers DROP COLUMN parent; ALTER TABLE answers DROP COLUMN audit;
             PRAGMA user_version=116;",
        )
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    let at: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let added: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('answers') WHERE name IN ('parent','audit')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let bots: i64 = conn
        .query_row("SELECT COUNT(*) FROM bots", [], |r| r.get(0))
        .unwrap();
    assert_eq!((at, added, bots), (Database::SCHEMA, 2, 1));
    let copies: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".backup"))
        .collect();
    assert_eq!(copies.is_empty(), Database::only_adds(116), "{copies:?}");
    drop(conn);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_store_that_cannot_be_copied_is_not_migrated() {
    let path = store_at_77("backup-fails");
    let folder = path.parent().unwrap().to_path_buf();
    // Something already stands where the copy is written.
    std::fs::create_dir(folder.join("state.sqlite.schema-77.backup.partial")).unwrap();
    let Err(failed) = Database::initialize(Connection::open(&path).unwrap()) else {
        panic!("a store that could not be copied was opened");
    };
    assert_eq!(failed.code, "store_backup_failed");
    assert!(
        failed
            .detail
            .unwrap()
            .ends_with("the store was left at schema 77"),
        "it says the store is as it was"
    );
    let at: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(at, 77);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_copy_that_cannot_be_packed_leaves_no_plain_copy_and_no_migration() {
    let path = store_at_77("backup-pack-fails");
    let folder = path.parent().unwrap().to_path_buf();
    // The copy is taken and checked, but something stands where it is packed.
    std::fs::create_dir(folder.join("state.sqlite.schema-77.backup.zst.partial")).unwrap();
    let Err(failed) = Database::initialize(Connection::open(&path).unwrap()) else {
        panic!("a store whose copy could not be packed was opened");
    };
    assert_eq!(failed.code, "store_backup_failed");
    assert!(
        failed
            .detail
            .unwrap()
            .ends_with("the store was left at schema 77"),
        "it says the store is as it was"
    );
    let at: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(at, 77);
    assert!(
        !folder
            .join("state.sqlite.schema-77.backup.partial")
            .exists()
    );
    assert!(!folder.join("state.sqlite.schema-77.backup.zst").exists());
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn an_older_store_counts_each_bot_s_depth_along_its_makers() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema82-depth-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let mut maker: Option<Bot> = None;
        for name in ["A", "B", "C", "D"] {
            let mut b = binding();
            b.created_by = maker.as_ref().map(|m| m.name.as_str());
            b.created_by_id = maker.as_ref().map(|m| m.bot_id);
            let (bot, _) = db.create(name, Some("/synthetic"), b).unwrap();
            maker = Some(bot);
        }
        let b = db.inspect("B").unwrap();
        let mut by_b = binding();
        by_b.created_by = Some("B");
        by_b.created_by_id = Some(b.bot_id);
        db.create("Orphan", Some("/synthetic"), by_b).unwrap();
        db.create("Solo", Some("/synthetic"), binding()).unwrap();
        db.delete_bot("B").unwrap();
    }
    // A store from before schema 83 kept no depth.
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE bots DROP COLUMN depth; PRAGMA user_version=82;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let depth = |name: &str| db.inspect(name).unwrap().depth;
    // Counted from a bot with no maker, or whose maker is gone.
    assert_eq!(
        ["A", "C", "D", "Orphan", "Solo"].map(depth),
        [0, 0, 1, 0, 0]
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_turn_keeps_the_schema_its_reply_follows() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema80-output-schema-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let schema = r#"{"type":"object"}"#;
    let shaped = |schema: Option<&str>| TurnOptions {
        output_schema: schema.map(Into::into),
        ..TurnOptions::default()
    };
    let earlier = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Ann", Some("/synthetic"), binding()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin("Ann", "r0", "go", true, &shaped(None), allow_provider)
            .unwrap()
            .turn
    };
    // A store from before schema 81: its turns asked for no schema.
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN output_schema; PRAGMA user_version=80;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let started = db
        .begin(
            "Bob",
            "r1",
            "go",
            true,
            &shaped(Some(schema)),
            allow_provider,
        )
        .unwrap();
    assert_eq!(
        db.context(started.turn).unwrap().output_schema.as_deref(),
        Some(schema)
    );
    // Kept with the turn, which a resumed turn reads its context from.
    drop(db);
    let kept = |turn: i64| -> Option<String> {
        Connection::open(&path)
            .unwrap()
            .query_row("SELECT output_schema FROM turns WHERE id=?", [turn], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(kept(earlier), None);
    assert_eq!(kept(started.turn).as_deref(), Some(schema));
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // Part of the request: a retry names the same one.
    assert!(
        !db.begin(
            "Bob",
            "r1",
            "go",
            true,
            &shaped(Some(schema)),
            allow_provider
        )
        .unwrap()
        .fresh
    );
    for other in [None, Some(r#"{"type":"array"}"#)] {
        let conflict = db
            .begin("Bob", "r1", "go", false, &shaped(other), allow_provider)
            .unwrap_err();
        assert_eq!(conflict.code, "idempotency_conflict");
        assert_eq!(conflict.facts.unwrap()["field"], "output_schema");
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_78_counts_a_call_left_unanswered_before_the_upgrade_as_taken() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema78-taken-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    // An older host was serving calls when the upgrade came: what it did
    // with them is not known.
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let start = Declared {
            name: "start".into(),
            description: "Start.".into(),
            parameters: json!({"type":"object"}),
            result: "ok".into(),
            answered_by: Some("sonny".into()),
            expire_ms: None,
            grammar: None,
            steps: false,
            gate_daemon_steps: false,
            yields: false,
            inherit: Inherit::All,
            kind: None,
            description_sandboxed: None,
            ends_turn: false,
        };
        db.create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
        let turn = db
            .begin(
                "Lead",
                "request",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let calls: Vec<ToolCall> = (1..=3)
            .map(|n| ToolCall {
                name: "start".into(),
                call_id: format!("c{n}"),
                arguments: "{}".into(),
                custom: false,
                links: Default::default(),
            })
            .collect();
        db.append(turn, vec![], &calls, None).unwrap();
        for call in &calls {
            db.tool_start(turn, call, false, false).unwrap();
        }
        // The turn waits on c1's answer, as a turn waits across a restart.
        assert!(
            db.suspend_answer(turn, "c1", &calls[1..], 0, None, None)
                .unwrap()
                .is_some()
        );
        turn
    };
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE answers DROP COLUMN taken_ms; PRAGMA user_version=78;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // Each counts as taken, so no client runs it again.
    let untaken: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM answers WHERE taken_ms IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(untaken, 0);
    let Err(taken) = db.take_call("Lead", turn, "c1", 0) else {
        panic!("a call left unanswered was taken again after the upgrade");
    };
    assert_eq!(taken.code, "call_taken");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_70_finds_each_attached_message_from_its_event() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema70-attached-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let nodes: Vec<i64> = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for (request, origin) in [("n1", Some("commons")), ("n2", None)] {
            let attach = TurnOptions {
                delivery: Delivery::Attach,
                origin: origin.map(Into::into),
                ..TurnOptions::default()
            };
            db.begin("Bob", request, "fyi", true, &attach, allow_provider)
                .unwrap();
        }
        let turn = db
            .begin(
                "Bob",
                "r1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let absorbed = db
            .absorb(
                turn,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true,
            )
            .unwrap();
        (absorbed.entries.iter())
            .filter(|e| e["event"] == "steered")
            .map(|e| e["data"]["node"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(nodes.len(), 2);
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE senders DROP COLUMN attached; PRAGMA user_version=70;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let read = db.history_items("Bob", &nodes).unwrap();
    for item in read["items"].as_array().unwrap() {
        assert_eq!(item["attached"], true, "{item}");
    }
    assert_eq!(read["items"][0]["origin"], "commons");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn events_keep_when_they_were_written_and_a_time_finds_its_cursor() {
    let path = std::env::temp_dir().join(format!("agent-written-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // An empty store starts a follow from the beginning, whatever the time.
    assert_eq!(db.cursor_since(0).unwrap(), 0);
    assert_eq!(db.cursor_since(i64::MAX).unwrap(), 0);
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 0..6 {
        let request = format!("r{n}");
        let turn = db
            .begin(
                "Bob",
                &request,
                "hello",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("hi")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
    }
    let page = db.events("Bob", 0, 256).unwrap();
    let events = page["events"].as_array().unwrap();
    assert!(events.len() > 12, "{page}");
    for event in events {
        assert!(event["written_ms"].as_i64().unwrap() >= before, "{event}");
    }
    let cursors: Vec<i64> = events
        .iter()
        .map(|e| e["cursor"].as_i64().unwrap())
        .collect();
    drop(db);
    // Times as an older store has them: the first events none, the rest
    // ten ms apart, with a gap in the cursors where a bot was deleted.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "UPDATE events SET written_ms=NULL WHERE id<{old};
         UPDATE events SET written_ms=id*10 WHERE id>={old};
         DELETE FROM events WHERE id IN ({a},{b});",
        old = cursors[3],
        a = cursors[7],
        b = cursors[8],
    ))
    .unwrap();
    drop(conn);
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let kept: Vec<(i64, Option<i64>)> = cursors
        .iter()
        .filter(|&&c| c != cursors[7] && c != cursors[8])
        .map(|&c| (c, (c >= cursors[3]).then_some(c * 10)))
        .collect();
    let last = *cursors.last().unwrap();
    for since in (0..=last * 10 + 20).step_by(5) {
        let first = kept
            .iter()
            .find(|(_, written)| written.is_some_and(|w| w >= since))
            .map_or(last, |(cursor, _)| cursor - 1);
        // Any cursor between the event before and the first is the same
        // start: a follow from it replays the same events.
        let got = db.cursor_since(since).unwrap();
        let skipped = |c: &i64| (got.min(first) + 1..=got.max(first)).contains(c);
        assert!(
            !kept.iter().any(|(c, _)| skipped(c)),
            "since {since}: {got}, not {first}"
        );
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn an_event_is_never_written_before_the_one_before_it() {
    let path = std::env::temp_dir().join(format!("agent-clock-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    drop(db);
    // The last event written an hour ahead, as before the clock went back.
    let ahead = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 3_600_000;
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE events SET written_ms=?", [ahead])
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let page = db.events_after(0, 256).unwrap();
    let times: Vec<i64> = (page["events"].as_array().unwrap().iter())
        .map(|e| e["written_ms"].as_i64().unwrap())
        .collect();
    assert_eq!(times, [ahead, ahead], "{page}");
    assert_eq!(db.cursor_since(ahead).unwrap(), 0);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_follow_of_every_bot_of_some_kinds_pages_the_streams_own_events_of_them() {
    let path = std::env::temp_dir().join(format!("agent-kinds-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Ann", Some("/synthetic"), binding()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    drop(db);
    Connection::open(&path)
        .unwrap()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO events(bot,turn,kind,data)
             SELECT CASE i%3 WHEN 0 THEN 'Ann' ELSE 'Bob' END,1,
              CASE WHEN i%97=0 THEN 'turn_finished' WHEN i%101=0 THEN 'accepted'
                   ELSE 'tool_started' END,'{}' FROM n",
            [],
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let kinds = ["turn_finished", "accepted", "created", "turn_finished"];
    let wanted = |e: &Value| kinds.contains(&e["event"].as_str().unwrap());
    {
        let (mut all, mut after) = (Vec::new(), 0);
        loop {
            let page = db.events_after(after, 256).unwrap();
            let events = page["events"].as_array().unwrap();
            if events.is_empty() {
                break;
            }
            all.extend(events.iter().filter(|e| wanted(e)).cloned());
            after = page["next_cursor"].as_i64().unwrap();
        }
        assert!(all.len() > 40, "{}", all.len());
        for limit in [1, 7, 256] {
            let (mut paged, mut after) = (Vec::new(), 0);
            loop {
                let page = db.events_of_kinds(&kinds, after, limit).unwrap();
                let events = page["events"].as_array().unwrap();
                if events.is_empty() {
                    break;
                }
                assert!(events.len() <= limit);
                paged.extend(events.iter().cloned());
                after = page["next_cursor"].as_i64().unwrap();
            }
            assert_eq!(paged, all, "by {limit}");
        }
        // As many kinds as a page takes give the same; one more is refused.
        let names: Vec<String> = (3..agent_runtime::store::EVENT_PAGE_KINDS)
            .map(|at| format!("kind_{at}"))
            .collect();
        let mut many: Vec<&str> = (kinds.iter().copied())
            .chain(names.iter().map(String::as_str))
            .collect();
        let page = db.events_of_kinds(&many, 0, 256).unwrap();
        assert_eq!(page["events"].as_array().unwrap(), &all);
        many.push("one_too_many");
        assert!(db.events_of_kinds(&many, 0, 256).is_err());
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_68_events_had_no_times() {
    let path = std::env::temp_dir().join(format!("agent-schema69-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    drop(db);
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE events DROP COLUMN written_ms; PRAGMA user_version=68;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let page = db.events("Bob", 0, 256).unwrap();
    let created = &page["events"][0];
    assert_eq!(created["event"], "created");
    assert!(created.get("written_ms").is_none(), "{created}");
    // An event with no time counts as older than any time asked for.
    assert_eq!(
        db.cursor_since(0).unwrap(),
        created["cursor"].as_i64().unwrap()
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_bot_with_no_trailer_reads_only_the_words() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut quiet = binding();
    quiet.settings.trailer = Some(Vec::new());
    db.create("Carol", Some("/synthetic"), quiet).unwrap();
    let person = db
        .begin(
            "Bob",
            "p1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let from_bob = TurnOptions {
        from: Some(("Bob".into(), person)),
        ..TurnOptions::default()
    };
    let started = db
        .begin(
            "Carol",
            "b1",
            "delegated work",
            true,
            &from_bob,
            allow_provider,
        )
        .unwrap();
    let node = started.entry.unwrap()["data"]["node"].as_i64().unwrap();
    let item = read_item(&db, "Carol", node).unwrap();
    assert_eq!(
        item["content"],
        json!([{"type": "input_text", "text": "delegated work"}])
    );
    assert_eq!(
        db.inspect("Carol").unwrap().settings.resolved()["trailer"],
        json!([])
    );
}

#[test]
fn a_bot_whose_trailer_names_the_time_reads_when_each_message_was_sent() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut timed = binding();
    timed.settings.trailer = Some(vec![Trailer::Sender, Trailer::Time]);
    db.create("Carol", Some("/synthetic"), timed).unwrap();
    let mut clock = binding();
    clock.settings.trailer = Some(vec![Trailer::Time]);
    db.create("Dan", Some("/synthetic"), clock).unwrap();
    let person = db
        .begin(
            "Bob",
            "p1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let from_bob = TurnOptions {
        from: Some(("Bob".into(), person)),
        ..TurnOptions::default()
    };
    let line = |db: &mut Database, bot: &str, options: &TurnOptions| {
        let started = db
            .begin(bot, "b1", "delegated work", true, options, allow_provider)
            .unwrap();
        let node = started.entry.unwrap()["data"]["node"].as_i64().unwrap();
        let item = read_item(db, bot, node).unwrap();
        assert_eq!(item["content"][0]["text"], "delegated work");
        item["content"][1]["text"].as_str().unwrap().to_owned()
    };
    // Who wrote it, then when, in the daemon's local time.
    let said = line(&mut db, "Carol", &from_bob);
    let sent = said
        .strip_prefix("[Message Carol/")
        .and_then(|rest| rest.split_once(", written by the agent Bob in Bob/"))
        .and_then(|(_, rest)| rest.split_once(", not by a person. Sent "))
        .map(|(_, when)| when)
        .unwrap_or_else(|| panic!("{said}"));
    let when = sent.strip_suffix(".]").unwrap_or_else(|| panic!("{said}"));
    let (day, zone) = when.split_once(", UTC").unwrap_or_else(|| panic!("{said}"));
    assert_eq!(day.split(' ').count(), 5, "{said}");
    assert_eq!(zone.len(), 6, "{said}");
    // The time alone: no sender.
    let said = line(&mut db, "Dan", &from_bob);
    assert!(said.starts_with("[Message Dan/"), "{said}");
    assert!(!said.contains("written by"), "{said}");
    assert!(said.contains(". Sent ") && said.ends_with(".]"), "{said}");
    assert_eq!(
        db.inspect("Dan").unwrap().settings.resolved()["trailer"],
        json!(["time"])
    );
    // The default names the sender alone.
    assert_eq!(
        db.inspect("Bob").unwrap().settings.resolved()["trailer"],
        json!(["sender"])
    );
}

/// Words a client says were spoken read as a transcript on their line, on
/// a turn's first message and on a steer, whatever the trailer names, and
/// every read of the message says so, a fork's too. Typed words read as
/// they did.
#[test]
fn spoken_words_read_as_a_transcript_and_every_read_says_so() {
    const TRANSCRIPT: &str =
        ": a transcript that may be unpunctuated or contain recognition errors.]";
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut quiet = binding();
    quiet.settings.trailer = Some(Vec::new());
    db.create("Carol", Some("/synthetic"), quiet).unwrap();
    let spoken = TurnOptions {
        spoken: true,
        ..TurnOptions::default()
    };
    let started = db
        .begin(
            "Bob",
            "s1",
            "run the tests then ship it",
            true,
            &spoken,
            allow_provider,
        )
        .unwrap();
    let turn = started.turn;
    let data = &started.entry.as_ref().unwrap()["data"];
    assert_eq!(data["spoken"], true);
    let node = data["node"].as_i64().unwrap();
    let read = db.history_items("Bob", &[node]).unwrap();
    assert_eq!(read["items"][0]["spoken"], true);
    assert_eq!(
        read["items"][0]["item"]["content"],
        json!([{"type":"input_text","text":"run the tests then ship it"},
            {"type":"input_text","text":format!("[Message Bob/{turn}, spoken{TRANSCRIPT}")}])
    );
    // A steer a named person spoke, then one typed.
    let by_ana = TurnOptions {
        delivery: Delivery::Steer,
        person: Some("ana".into()),
        spoken: true,
        ..TurnOptions::default()
    };
    let said = (db.begin("Bob", "s2", "and the docs", true, &by_ana, allow_provider))
        .unwrap()
        .turn;
    let typed = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let wrote = (db.begin("Bob", "s3", "no, wait", true, &typed, allow_provider))
        .unwrap()
        .turn;
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    let steered: Vec<Value> = (absorbed.entries.iter())
        .filter(|e| e["event"] == "steered")
        .map(|e| {
            let node = e["data"]["node"].as_i64().unwrap();
            let read = db.history_items("Bob", &[node]).unwrap();
            json!([
                e["data"]["spoken"],
                read["items"][0]["spoken"],
                read["items"][0]["item"]["content"][1]["text"]
            ])
        })
        .collect();
    assert_eq!(
        steered,
        [
            json!([
                true,
                true,
                format!("[Message Bob/{said}, spoken by ana{TRANSCRIPT}")
            ]),
            json!([null, null, format!("[Message Bob/{wrote}.]")]),
        ]
    );
    // A bot whose trailer names nothing reads typed words alone, and
    // spoken ones as spoken still.
    for (request, options, line) in [
        ("c1", &spoken, true),
        ("c2", &TurnOptions::default(), false),
    ] {
        let started = db
            .begin("Carol", request, "hello", true, options, allow_provider)
            .unwrap();
        let turn = started.turn;
        let node = started.entry.unwrap()["data"]["node"].as_i64().unwrap();
        let mut said = vec![json!({"type":"input_text","text":"hello"})];
        if line {
            said.push(json!({"type":"input_text","text":format!("[Message Carol/{turn}, spoken{TRANSCRIPT}")}));
        }
        assert_eq!(
            read_item(&db, "Carol", node).unwrap()["content"],
            json!(said)
        );
        db.finish(turn, None).unwrap();
    }
    // A fork reads it on the nodes it shares.
    db.finish(turn, None).unwrap();
    db.fork("Bob", "Branch", Fork::default()).unwrap();
    assert_eq!(
        db.history_items("Branch", &[node]).unwrap()["items"][0]["spoken"],
        true
    );
}

/// Schema 125 lets a message say its words were spoken: a store from 124
/// comes forward with none said so, and says so of those sent after.
#[test]
fn schema_125_lets_a_message_say_its_words_were_spoken() {
    let path = std::env::temp_dir().join(format!("agent-schema125-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let typed = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let started = db
            .begin(
                "Bob",
                "p1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap();
        db.finish(started.turn, None).unwrap();
        started.entry.unwrap()["data"]["node"].as_i64().unwrap()
    };
    // As 124 wrote it: what release/store_down.py's step leaves.
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE messages DROP COLUMN spoken; ALTER TABLE senders DROP COLUMN spoken;
             PRAGMA user_version=124;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let read = db.history_items("Bob", &[typed]).unwrap();
    assert_eq!(read["items"][0]["spoken"], Value::Null);
    let spoken = TurnOptions {
        spoken: true,
        ..TurnOptions::default()
    };
    let started = db
        .begin("Bob", "p2", "more work", true, &spoken, allow_provider)
        .unwrap();
    let node = started.entry.unwrap()["data"]["node"].as_i64().unwrap();
    assert_eq!(
        db.history_items("Bob", &[node]).unwrap()["items"][0]["spoken"],
        true
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_turn_started_from_the_line_names_its_author_again() {
    let mut db = db();
    let person = gated_turn(&mut db, None);
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let by_bob = TurnOptions {
        from: Some(("Bob".into(), person)),
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    // No slot: the turn waits, and its `accepted` comes later from the line.
    let waiting = db
        .begin(
            "Carol",
            "r1",
            "delegated work",
            false,
            &by_bob,
            allow_provider,
        )
        .unwrap();
    assert_eq!(waiting.entry.unwrap()["event"], "queued");
    let (accepted, _) = db.start(waiting.turn, allow_provider).unwrap();
    assert_eq!(accepted["event"], "accepted");
    assert_eq!(
        accepted["data"]["from"],
        json!({"bot":"Bob","turn":person,"bot_id":1})
    );
}

#[test]
fn prompts_name_who_wrote_each_and_what_the_turn_ran() {
    let mut db = db();
    let person = gated_turn(&mut db, None);
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    // The author is declared, but it has to be a turn of the bot it names.
    let wrong = TurnOptions {
        from: Some(("Carol".into(), person)),
        ..TurnOptions::default()
    };
    let refused = db.begin("Carol", "r0", "x", true, &wrong, allow_provider);
    assert_eq!(refused.unwrap_err().code, "invalid_from");
    let by_bob = TurnOptions {
        from: Some(("Bob".into(), person)),
        ..TurnOptions::default()
    };
    let started = db
        .begin(
            "Carol",
            "r1",
            "delegated work",
            true,
            &by_bob,
            allow_provider,
        )
        .unwrap();
    let turn = started.turn;
    assert_eq!(
        started.entry.unwrap()["data"]["from"],
        json!({"bot":"Bob","turn":person,"bot_id":1})
    );
    // The same request from someone else is not a retry of it.
    let conflict = db.begin(
        "Carol",
        "r1",
        "delegated work",
        true,
        &TurnOptions::default(),
        allow_provider,
    );
    assert_eq!(conflict.unwrap_err().code, "idempotency_conflict");
    // A person steers the delegated turn.
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let steered = db
        .begin(
            "Carol",
            "r2",
            "also check the docs",
            true,
            &steer,
            allow_provider,
        )
        .unwrap()
        .turn;
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    // The steer named no folder, so it records the one its turn ran in,
    // which a later move does not rewrite.
    let row = |db: &Database, id: i64| {
        let messages = messages_page(db, "Carol", 0, None, 10, false, false).unwrap();
        let ran = (messages["messages"].as_array().unwrap().iter())
            .find(|m| m["message"] == id)
            .unwrap()["turn"]
            .clone();
        db.turns("Carol", 0, None, 10, false).unwrap()["turns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["turn"] == ran)
            .unwrap()["workspace"]
            .clone()
    };
    let ran_in = row(&db, turn);
    // One call fails, one is still running.
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = [("c1", "false"), ("c2", "sleep 5")]
        .iter()
        .enumerate()
        .map(|(i, (id, command))| shell_call(&format!("fc_{i}"), id, command))
        .unzip();
    db.append(turn, items, &round, None).unwrap();
    db.tool_start(turn, &round[0], false, false).unwrap();
    let failed = Outcome {
        failed: true,
        files: Default::default(),
        ..result("exit 1")
    };
    let (_, completed) = db.tool_finish(turn, "c1", &failed).unwrap();
    assert_eq!(completed["data"]["failed"], true);
    db.tool_start(turn, &round[1], false, false).unwrap();
    let read = db.prompts("Carol", turn, 64 * 1024).unwrap();
    assert_eq!(
        read["prompts"],
        json!([{"message":turn,"text":"delegated work","from":{"bot":"Bob","turn":person}},
            {"message":steered,"text":"also check the docs","steer":true}])
    );
    assert_eq!(
        read["calls"],
        json!([{"call_id":"c1","name":"shell","arguments":"{\"command\":\"false\"}",
                "arguments_truncated":false,"done":true,"failed":true},
            {"call_id":"c2","name":"shell","arguments":"{\"command\":\"sleep 5\"}",
                "arguments_truncated":false,"done":false}])
    );
    assert_eq!(
        (&read["workspace"], &read["earlier"], &read["more"]),
        (&json!("/synthetic"), &json!([]), &json!(false))
    );
    assert_eq!(
        (&read["prompts_more"], &read["calls_more"]),
        (&json!(false), &json!(false))
    );
    // Asked for the words alone, the same words, and no calls read.
    let words = db
        .prompts_and_persons("Carol", turn, 64 * 1024, 0, 0, false)
        .unwrap();
    assert_eq!(words["prompts"], read["prompts"]);
    for key in ["calls", "calls_more", "written", "written_more"] {
        assert!(words.get(key).is_none(), "{key}: {words}");
    }
    // The author's own turn is a person's words.
    let bob = db.prompts("Bob", person, 1024).unwrap();
    assert_eq!(bob["prompts"], json!([{"message":person,"text":"work"}]));
    // A gated call cut short names the item holding its whole arguments.
    let (item, call) = shell_call("fc_b", "b1", "make deploy");
    db.append(person, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    allow(&mut db, person, "b1").unwrap();
    assert!(matches!(
        db.approval_start(person, &call, false, 0).unwrap(),
        Gated::Started
    ));
    let entry = Database::PROMPTS_ENTRY;
    let cut = db.prompts("Bob", person, entry + 10).unwrap();
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    assert_eq!(cut["calls"][0]["arguments"], "{\"command\"");
    assert_eq!(cut["calls"][0]["arguments_truncated"], true);
    assert!(cut["calls"][0]["node"].is_i64(), "{cut}");
    assert!(listed["approvals"].as_array().unwrap().is_empty());
    // Text past the budget is cut and marked; steers and calls past it are
    // left out.
    // With steers to read, the prompt takes at most half.
    let cut = db.prompts("Carol", turn, 5).unwrap();
    assert_eq!(cut["prompts"][0]["text"], "del");
    assert_eq!(cut["prompts"][0]["truncated"], true);
    assert_eq!(cut["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(cut["prompts_more"], true);
    assert_eq!(
        (&cut["calls"], &cut["calls_more"]),
        (&json!([]), &json!(true))
    );
    let cut = db.prompts("Carol", turn, 14 + entry + 3).unwrap();
    assert_eq!(cut["prompts"][1]["text"], "als");
    assert_eq!(cut["prompts_more"], false);
    // The calls have a budget of their own, which each call counts
    // against, so words that fill theirs leave the calls and a long turn
    // stays within it.
    let cut = db.prompts("Carol", turn, entry + 3).unwrap();
    assert_eq!(cut["prompts_more"], true);
    assert_eq!(cut["calls"].as_array().unwrap().len(), 1);
    // The newest call is the one kept, as Codex's reviewer keeps the newest.
    assert_eq!(cut["calls"][0]["call_id"], "c2");
    assert_eq!(cut["calls"][0]["arguments"], "{\"c");
    assert_eq!(cut["calls"][0]["arguments_truncated"], true);
    assert_eq!(cut["calls_more"], true);
    // A cut call names the item holding its whole arguments, when gated.
    assert!(cut["calls"][0].get("node").is_none(), "Carol is not gated");
    // A later turn sees the earlier prompts newest first.
    db.tool_finish(turn, "c2", &result("done")).unwrap();
    db.finish(turn, None).unwrap();
    let next = db
        .begin(
            "Carol",
            "r3",
            "next",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let read = db.prompts("Carol", next, 4 + entry + 3).unwrap();
    assert_eq!(
        read["earlier"],
        json!([{"message":steered,"text":"als","truncated":true,"steer":true}])
    );
    assert_eq!(read["more"], true);
    let read = db.prompts("Carol", next, 1024).unwrap();
    assert_eq!(read["earlier"].as_array().unwrap().len(), 2);
    assert_eq!(read["more"], false);
    assert_eq!(
        db.prompts("Carol", person, 1024).unwrap_err().code,
        "turn_not_found"
    );
    assert_eq!(
        db.prompts("Nobody", 1, 1024).unwrap_err().code,
        "bot_not_found"
    );
    assert_eq!(
        db.prompts("Carol", next, 0).unwrap_err().code,
        "invalid_limit"
    );
    let moving = TurnOptions {
        workspace: Some("/synthetic/moved".into()),
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    db.begin("Carol", "r-move", "later", true, &moving, allow_provider)
        .unwrap();
    assert_eq!(row(&db, steered), ran_in);
    assert_ne!(ran_in, json!("/synthetic/moved"));
}

#[test]
fn a_prompts_read_lists_the_persons_own_earlier_words_apart_from_notes() {
    let mut db = db();
    db.create("Ann", Some("/synthetic"), binding()).unwrap();
    let note = TurnOptions {
        origin: Some("lookout".into()),
        ..TurnOptions::default()
    };
    let run = |db: &mut Database, request: &str, text: &str, options: &TurnOptions| {
        let turn = db
            .begin("Ann", request, text, true, options, allow_provider)
            .unwrap()
            .turn;
        db.finish(turn, None).unwrap();
        turn
    };
    let plain = TurnOptions::default();
    let rule = run(
        &mut db,
        "a1",
        "answer coworkers' factual questions yourself",
        &plain,
    );
    run(&mut db, "a2", "a task finished", &note);
    let each = 3600;
    let long = "x".repeat(each + 1);
    let long_turn = run(&mut db, "a3", &long, &plain);
    let ok = run(&mut db, "a4", "ok", &plain);
    run(&mut db, "a5", &"n".repeat(4096), &note);
    let now = db
        .begin("Ann", "a6", "now", true, &plain, allow_provider)
        .unwrap()
        .turn;
    // Without `persons`, nothing is listed apart.
    let read = db.prompts("Ann", now, 1024).unwrap();
    assert!(read.get("persons").is_none(), "{read}");
    // The notes fill `earlier`; the person's words have their own budget,
    // newest first, each whole or left out whole.
    let read = db
        .prompts_and_persons("Ann", now, 1024, 64 * 1024, each, true)
        .unwrap();
    assert_eq!(read["more"], true);
    assert_eq!(
        read["persons"],
        json!([{"message":ok,"text":"ok"},
            {"message":rule,"text":"answer coworkers' factual questions yourself"}])
    );
    assert_eq!(read["persons_more"], true, "the long one is left out");
    // How long one may be is the caller's: with no limit of its own, the
    // budget alone decides, and the long one is listed whole.
    let read = db
        .prompts_and_persons("Ann", now, 1024, 64 * 1024, 0, true)
        .unwrap();
    assert_eq!(read["persons"][1]["message"], long_turn);
    assert_eq!(read["persons"][1]["text"].as_str().unwrap().len(), each + 1);
    assert_eq!(read["persons_more"], false);
    // Past the budget the older ones are left out, never cut.
    let entry = Database::PROMPTS_ENTRY;
    let read = db
        .prompts_and_persons("Ann", now, 1024, entry + 2, each, true)
        .unwrap();
    assert_eq!(read["persons"], json!([{"message":ok,"text":"ok"}]));
    assert_eq!(read["persons_more"], true);
    // Only words from before the turn are listed.
    let read = db
        .prompts_and_persons("Ann", rule, 1024, 1024, each, true)
        .unwrap();
    assert_eq!(
        (&read["persons"], &read["persons_more"]),
        (&json!([]), &json!(false))
    );
    // At most so many of the person's messages are looked at, however
    // many the budget would hold.
    db.finish(now, None).unwrap();
    for n in 0..Database::PROMPTS_SCANNED {
        run(&mut db, &format!("b{n}"), "y", &plain);
    }
    let last = db
        .begin("Ann", "b-last", "last", true, &plain, allow_provider)
        .unwrap()
        .turn;
    let read = db
        .prompts_and_persons("Ann", last, 1024, Database::PROMPTS_BYTES, 0, true)
        .unwrap();
    assert_eq!(
        read["persons"].as_array().unwrap().len(),
        Database::PROMPTS_SCANNED
    );
    assert_eq!(read["persons_more"], true);
    assert_eq!(
        db.prompts_and_persons("Ann", now, 1024, Database::PROMPTS_BYTES + 1, 0, true)
            .unwrap_err()
            .code,
        "invalid_limit"
    );
}

#[test]
fn a_prompts_read_keeps_the_prompt_and_the_newest_steers() {
    let mut db = db();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Carol",
            "p",
            "start",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let mut steers = Vec::new();
    for (key, words) in [("s1", "send it"), ("s2", "no, wait"), ("s3", "hold off")] {
        let id = db
            .begin("Carol", key, words, true, &steer, allow_provider)
            .unwrap()
            .turn;
        db.absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        steers.push(id);
    }
    let texts = |read: &Value| -> Vec<String> {
        (read["prompts"].as_array().unwrap().iter())
            .map(|p| p["text"].as_str().unwrap().to_owned())
            .collect()
    };
    let whole = db.prompts("Carol", turn, 1024).unwrap();
    assert_eq!(texts(&whole), ["start", "send it", "no, wait", "hold off"]);
    assert_eq!(whole["prompts_more"], false);
    // Room for the prompt and two steers: the oldest steer is left out, so
    // a later word withdrawing an earlier one is never the one missing.
    let entry = Database::PROMPTS_ENTRY;
    let room = "start".len() + 2 * entry + "no, wait".len() + "hold off".len();
    let cut = db.prompts("Carol", turn, room).unwrap();
    assert_eq!(texts(&cut), ["start", "no, wait", "hold off"]);
    assert_eq!(cut["prompts"][1]["message"], steers[1]);
    assert_eq!(cut["prompts_more"], true);
    // A prompt longer than the whole budget still leaves the newest
    // steer room: it takes half, and is cut.
    db.create("Dave", Some("/synthetic"), binding()).unwrap();
    let long = db
        .begin(
            "Dave",
            "q",
            &"x".repeat(300),
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.begin("Dave", "q1", "stop", true, &steer, allow_provider)
        .unwrap();
    db.absorb(
        long,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let cut = db.prompts("Dave", long, 2 * entry + 20).unwrap();
    assert_eq!(cut["prompts"][0]["text"], "x".repeat(entry + 10));
    assert_eq!(cut["prompts"][0]["truncated"], true);
    assert_eq!(cut["prompts"][1]["text"], "stop");
}

/// The calls left out of a read are older than all it lists; the files
/// those wrote are still named, so a later call that runs one is judged
/// with it.
#[test]
fn a_prompts_read_names_the_files_its_left_out_calls_wrote() {
    let mut db = db();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Carol",
            "p",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = |id: &str, name: &str, arguments: Value| {
        let arguments = arguments.to_string();
        let item = json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
            "name":name,"arguments":arguments});
        let call = ToolCall {
            custom: false,
            name: name.into(),
            call_id: id.into(),
            arguments,
            links: Default::default(),
        };
        (Bytes::from(serde_json::to_vec(&item).unwrap()), call)
    };
    let round = [
        call(
            "w1",
            "write",
            json!({"path": "run.sh", "content": "echo hi"}),
        ),
        call("s1", "shell", json!({"command": "ls"})),
        call("s2", "shell", json!({"command": "sh run.sh"})),
    ];
    for (item, call) in round {
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        db.tool_start(turn, &call, false, false).unwrap();
    }
    let entry = Database::PROMPTS_ENTRY;
    let read = db.prompts("Carol", turn, entry + 40).unwrap();
    assert_eq!(read["calls"].as_array().unwrap().len(), 1);
    assert_eq!(read["calls"][0]["call_id"], "s2");
    assert_eq!(read["calls_more"], true);
    assert_eq!(
        (&read["written"], &read["written_more"]),
        (&json!(["run.sh"]), &json!(false))
    );
    // With every call listed, none is named apart.
    let whole = db.prompts("Carol", turn, 64 * 1024).unwrap();
    assert_eq!(
        (&whole["written"], &whole["written_more"]),
        (&json!([]), &json!(false))
    );
    // Only so many left-out calls are looked through: a write older than
    // them is not named, and the read says some are not.
    for n in 0..Database::PROMPTS_SCANNED {
        let (item, call) = call(&format!("x{n}"), "shell", json!({"command": "ls"}));
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        db.tool_start(turn, &call, false, false).unwrap();
    }
    let read = db.prompts("Carol", turn, entry + 40).unwrap();
    assert_eq!(
        (&read["written"], &read["written_more"]),
        (&json!([]), &json!(true))
    );
}

#[test]
fn schema_38_reads_every_stored_prompt_as_a_persons() {
    let path = std::env::temp_dir().join(format!("agent-authors-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        gated_turn(&mut db, None)
    };
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE turns DROP COLUMN from_bot; ALTER TABLE turns DROP COLUMN from_turn;
             PRAGMA user_version=37;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.prompts("Bob", turn, 1024).unwrap()["prompts"],
        json!([{"message":turn,"text":"work"}])
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_40_keeps_each_bot_written_prompts_sender_with_its_node() {
    let path = std::env::temp_dir().join(format!("agent-senders-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (person, turn) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let person = gated_turn(&mut db, None);
        db.create("Carol", Some("/synthetic"), binding()).unwrap();
        let by_bob = |delivery| TurnOptions {
            delivery,
            from: Some(("Bob".into(), person)),
            ..TurnOptions::default()
        };
        let turn = db
            .begin(
                "Carol",
                "b1",
                "work",
                true,
                &by_bob(Delivery::Reject),
                allow_provider,
            )
            .unwrap()
            .turn;
        for (id, text, options) in [
            ("b2", "also", by_bob(Delivery::Steer)),
            (
                "p1",
                "mine",
                TurnOptions {
                    delivery: Delivery::Steer,
                    ..TurnOptions::default()
                },
            ),
        ] {
            db.begin("Carol", id, text, true, &options, allow_provider)
                .unwrap();
        }
        db.absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        (person, turn)
    };
    // Before 41 a `steered` event named the steer's turn as `from`.
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP TABLE senders; ALTER TABLE turns DROP COLUMN origin;
             ALTER TABLE turns DROP COLUMN from_id;
             UPDATE events SET data=json_object('from',json_extract(data,'$.steer'),
                'node',json_extract(data,'$.node')) WHERE kind='steered';
             UPDATE events SET data=json_remove(data,'$.from.bot_id') WHERE kind IN ('accepted','queued');
             PRAGMA user_version=40;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let page = db.history_nodes("Carol", None, 400, None, false).unwrap();
    let ids: Vec<i64> = page["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node"].as_i64().unwrap())
        .collect();
    let read = db.history_items("Carol", &ids).unwrap();
    let sent: Vec<Value> = read["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| json!([n["item"]["content"][0]["text"], n["from"]]))
        .collect();
    let bob = json!({"bot":"Bob","turn":person,"bot_id":1});
    assert_eq!(
        sent,
        [
            json!(["mine", null]),
            json!(["also", bob]),
            json!(["work", bob])
        ]
    );
    // Stored events name the sender as new ones do.
    let events: Vec<Value> = Connection::open(&path)
        .unwrap()
        .prepare("SELECT json_extract(data,'$.from') FROM events WHERE kind IN ('accepted','queued','steered') AND bot='Carol' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, Option<String>>(0))
        .unwrap()
        .map(|from| from.unwrap().map_or(Value::Null, |f| serde_json::from_str(&f).unwrap()))
        .collect();
    // accepted, the two steers queued, then each taken in.
    assert_eq!(
        events,
        [
            bob.clone(),
            bob.clone(),
            Value::Null,
            bob.clone(),
            Value::Null
        ]
    );
    // The turn still reads the steers it took in, now named as `steer`.
    let texts: Vec<Value> = db.prompts("Carol", turn, 1024).unwrap()["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].clone())
        .collect();
    assert_eq!(texts, [json!("work"), json!("also"), json!("mine")]);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_39_records_the_folder_each_earlier_turn_ran_in() {
    let path = std::env::temp_dir().join(format!("agent-folders-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (turn, steer) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let turn = gated_turn(&mut db, None);
        db.create("Carol", None, binding()).unwrap();
        db.create("Dan", Some("/synthetic"), binding()).unwrap();
        let active = TurnOptions {
            workspace: Some("/synthetic/active".into()),
            model: Some("openai/active".into()),
            ..TurnOptions::default()
        };
        let first = db
            .begin("Dan", "first", "work", true, &active, allow_provider)
            .unwrap()
            .turn;
        let steering = TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        };
        let steer = db
            .begin("Dan", "steer", "also", true, &steering, allow_provider)
            .unwrap()
            .turn;
        db.absorb(
            first,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        (turn, steer)
    };
    // Before 39 a turn's folder never moved its bot, a turn that named no
    // folder stored none and read its bot's, and an absorbed steer that
    // named no model stored none either.
    Connection::open(&path)
        .unwrap()
        .older(&format!(
            "UPDATE bots SET workspace='/synthetic' WHERE name='Dan';
             UPDATE turns SET workspace=NULL WHERE id IN ({turn},{steer});
             UPDATE turns SET model=NULL WHERE id={steer}; PRAGMA user_version=38;"
        ))
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // The steer ran with the folder and model of the turn it joined.
    let messages = messages_page(&db, "Dan", 0, None, 10, false, false).unwrap();
    let joined = (messages["messages"].as_array().unwrap().iter())
        .find(|m| m["message"] == steer)
        .unwrap()["turn"]
        .clone();
    let listed = db.turns("Dan", 0, None, 10, false).unwrap();
    let row = listed["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["turn"] == joined)
        .unwrap();
    assert_eq!(
        (&row["workspace"], &row["model"]),
        (&json!("/synthetic/active"), &json!("openai/active"))
    );
    let moving = TurnOptions {
        workspace: Some("/synthetic/moved".into()),
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    db.begin("Bob", "r-move", "later", true, &moving, allow_provider)
        .unwrap();
    let listed = db.turns("Bob", 0, None, 10, false).unwrap();
    let row = listed["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["turn"] == turn)
        .unwrap();
    assert_eq!(row["workspace"], "/synthetic");
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_40_gives_every_existing_bot_the_defaults_and_completes_parked_turns() {
    let path = std::env::temp_dir().join(format!("agent-settings-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        let turn = db
            .begin(
                "Bob",
                "r2",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let (item, w) = call("w");
        db.append(turn, vec![item], std::slice::from_ref(&w), None)
            .unwrap();
        db.tool_start(turn, &w, false, false).unwrap();
        db.suspend(
            turn,
            "w",
            &["Nobody/1".into()],
            None,
            false,
            &[],
            None,
            None,
        )
        .unwrap();
        turn
    };
    // An earlier daemon parked it before these fields were recorded.
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN settings;
             UPDATE turns SET waiting=json_remove(waiting,'$.any','$.paced_since_ms',
                '$.call_attempts','$.call_spent_ms','$.compaction') WHERE waiting IS NOT NULL;
             PRAGMA user_version=39;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.inspect("Bob").unwrap().settings, Settings::default());
    let parked = db.waiting_turns().unwrap();
    assert_eq!(parked.len(), 1);
    assert_eq!(
        (
            parked[0].turn,
            parked[0].any,
            parked[0].paced_since_ms,
            parked[0].call_attempts,
            parked[0].call_spent_ms,
            parked[0].compaction
        ),
        (turn, false, None, 0, 0, false)
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_41_turns_ran_at_their_bots_effort() {
    let path = std::env::temp_dir().join(format!("agent-effort-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create(
            "Bob",
            Some("/synthetic"),
            Binding {
                effort: Some("medium"),
                ..binding()
            },
        )
        .unwrap();
        let running = db
            .begin(
                "Bob",
                "r1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.begin(
            "Bob",
            "steer",
            "join",
            true,
            &TurnOptions {
                delivery: Delivery::Steer,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
        db.absorb(
            running,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        db.finish(running, None).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN reasoning; ALTER TABLE turns DROP COLUMN inherited_reasoning; DELETE FROM events; PRAGMA user_version=41;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.turns("Bob", 0, None, 10, false).unwrap()["turns"][0]["effort"],
        "medium"
    );
    assert_eq!(
        messages_page(&db, "Bob", 0, None, 10, false, false).unwrap()["messages"][1]["effort"],
        "medium"
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_44_turns_report_no_summary_time_and_count_it_after() {
    let path = std::env::temp_dir().join(format!("agent-summary-ms-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN summary_ms; PRAGMA user_version=44;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.turns("Bob", 0, None, 10, false).unwrap()["turns"][0]["summary_ms"],
        0
    );
    db.note_pacing(turn, 0, 0, 1200).unwrap();
    db.note_pacing(turn, 0, 0, 300).unwrap();
    assert_eq!(
        db.turns("Bob", 0, None, 10, false).unwrap()["turns"][0]["summary_ms"],
        1500
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_42_backfills_absorbed_effort_or_rolls_back_when_history_is_missing() {
    for missing in [None, Some("event"), Some("turn")] {
        let path = std::env::temp_dir().join(format!(
            "agent-effort-backfill-{}-{}.sqlite",
            std::process::id(),
            missing.unwrap_or("complete")
        ));
        let _ = std::fs::remove_file(&path);
        let (running, first_steer, long_steer);
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            db.create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    effort: Some("high"),
                    ..binding()
                },
            )
            .unwrap();
            running = db
                .begin(
                    "Bob",
                    "run",
                    "work",
                    true,
                    &TurnOptions {
                        effort: Some("low".into()),
                        ..TurnOptions::default()
                    },
                    allow_provider,
                )
                .unwrap()
                .turn;
            let steer = TurnOptions {
                delivery: Delivery::Steer,
                ..TurnOptions::default()
            };
            first_steer = db
                .begin("Bob", "short", "join", true, &steer, allow_provider)
                .unwrap()
                .turn;
            long_steer = db
                .begin(
                    "Bob",
                    "long",
                    &"x".repeat(4096),
                    true,
                    &steer,
                    allow_provider,
                )
                .unwrap()
                .turn;
            db.begin(
                "Bob",
                "explicit",
                "join",
                true,
                &TurnOptions {
                    effort: Some("low".into()),
                    ..steer.clone()
                },
                allow_provider,
            )
            .unwrap();
            assert_eq!(
                db.absorb(
                    running,
                    None,
                    8 << 20,
                    4096,
                    ContextUsage::default(),
                    false,
                    true
                )
                .unwrap()
                .outcomes
                .len(),
                3
            );
            db.finish(running, None).unwrap();
            // The daemon takes what the steer kept at the turn's end; let
            // go here, the bot's default stays.
            let id = db.inspect("Bob").unwrap().bot_id;
            db.taken_configure(id, false).unwrap();
            // A source without an override is known too: its bot's default applies.
            let default = db
                .begin(
                    "Bob",
                    "default",
                    "work",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            db.begin("Bob", "default-steer", "join", true, &steer, allow_provider)
                .unwrap();
            db.absorb(
                default,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true,
            )
            .unwrap();
            db.finish(default, None).unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        conn.older("ALTER TABLE turns DROP COLUMN inherited_reasoning; PRAGMA user_version=42;")
            .unwrap();
        match missing {
            Some("event") => {
                conn.execute(
                    "DELETE FROM events WHERE turn=? AND kind='turn_finished'",
                    [long_steer],
                )
                .unwrap();
            }
            Some("turn") => {
                conn.execute("DELETE FROM retained_turns WHERE turn=?", [running])
                    .unwrap();
                conn.execute("DELETE FROM turns WHERE id=?", [running])
                    .unwrap();
            }
            _ => {}
        }
        drop(conn);
        let opened = Database::initialize(Connection::open(&path).unwrap());
        if missing.is_some() {
            let error = match opened {
                Ok(_) => panic!("missing history must not silently change effort"),
                Err(e) => e,
            };
            assert_eq!(error.code, "store_migration_effort_unavailable");
            let conn = Connection::open(&path).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                    .unwrap(),
                42
            );
            assert!(!conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('turns') WHERE name='inherited_reasoning')", [], |r| r.get::<_, bool>(0)).unwrap());
        } else {
            let db = opened.unwrap();
            let listed = messages_page(&db, "Bob", 0, None, 10, false, false).unwrap();
            let levels: Vec<_> = listed["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["effort"].as_str().unwrap())
                .collect();
            assert_eq!(levels, ["low", "low", "low", "low", "high", "high"]);
            drop(db);
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            let retry = db
                .begin(
                    "Bob",
                    "short",
                    "join",
                    true,
                    &TurnOptions {
                        delivery: Delivery::Steer,
                        ..TurnOptions::default()
                    },
                    allow_provider,
                )
                .unwrap();
            assert_eq!(retry.turn, first_steer);
            assert!(!retry.fresh);
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_bot_keeps_its_settings_and_a_fork_copies_them() {
    let mut db = db();
    let settings = Settings {
        context_bytes: Some(4096),
        keep_turns: Some(1),
        cache_ttl: Some(CacheTtl::Hour),
        speed: Some(agent_runtime::provider::Speed::Fast),
        ..Settings::default()
    };
    let (bob, _) = db
        .create(
            "Bob",
            Some("/synthetic"),
            Binding {
                settings: settings.clone(),
                ..binding()
            },
        )
        .unwrap();
    assert_eq!(bob.settings, settings);
    // Clients read every setting as it applies, defaults included.
    assert_eq!(
        serde_json::to_value(&bob).unwrap()["settings"],
        json!({"context_bytes":4096,"context_items":4096,"note_turns":48,"compact_at":75,
            "compact_keep":25,"compact_tokens":null,"post_turn_compact_percent":70,"usable_window_percent":95,"keep_turns":1,"max_rounds":null,"max_drops":3,"max_restarts":null,"approval_hold_ms":2000,"max_output_tokens":null,
            "cache_ttl":"1h","speed":"fast","sandbox":null,"writable":[],"network":false,"outputs":null,"trailer":["sender"],
            "quiet_background":false,"hold_ms":432000000,"unix_sockets":[],"domains":{},"rules":null,"env":{},
            "approval_policy":null,"steps_only":null,"speeds":{},"context_windows":{},"long_context":{},
            "namespace":null})
    );
    // Retention follows the bot's own setting.
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    db.retain("Bob", None).unwrap();
    let finished = |db: &Database, bot: &str| {
        db.events(bot, 0, 256).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == "turn_finished")
            .count()
    };
    assert_eq!(finished(&db, "Bob"), 1);
    // A fork is an exact copy, its settings included.
    let fork = db.fork("Bob", "Fork", Fork::default()).unwrap().0;
    assert_eq!(fork.settings, settings);
    // Back to standard, it holds no speed, as a bot that never chose one.
    use agent_runtime::provider::Speed;
    let speed = |speed| Settings {
        speed: Some(speed),
        ..Settings::default()
    };
    let named = ["speed".to_owned()];
    assert_eq!(
        db.set_settings("Fork", None, &named, &speed(Speed::Standard))
            .unwrap(),
        ["speed"]
    );
    assert_eq!(db.inspect("Fork").unwrap().settings.speed, None);
    assert!(
        db.set_settings("Fork", None, &named, &speed(Speed::Standard))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.set_settings("Fork", None, &named, &speed(Speed::Ultrafast))
            .unwrap(),
        ["speed"]
    );
    assert_eq!(
        serde_json::to_value(db.inspect("Fork").unwrap()).unwrap()["settings"]["speed"],
        "ultrafast"
    );
    // A bot that chose nothing follows the defaults and keeps every turn.
    db.create("Plain", Some("/synthetic"), binding()).unwrap();
    for n in 1..=2 {
        converse(&mut db, "Plain", n);
    }
    db.retain("Plain", None).unwrap();
    assert_eq!(finished(&db, "Plain"), 2);
    // A value out of range is refused and creates nothing.
    for settings in [
        Settings {
            context_bytes: Some(1023),
            ..Settings::default()
        },
        Settings {
            context_items: Some(1),
            ..Settings::default()
        },
        Settings {
            note_turns: Some(1025),
            ..Settings::default()
        },
        Settings {
            compact_at: Some(100),
            ..Settings::default()
        },
        Settings {
            compact_keep: Some(80),
            ..Settings::default()
        },
        Settings {
            keep_turns: Some(0),
            ..Settings::default()
        },
        Settings {
            approval_hold_ms: Some(3_600_001),
            ..Settings::default()
        },
        Settings {
            max_output_tokens: Some(0),
            ..Settings::default()
        },
    ] {
        let refused = db
            .create(
                "Bad",
                Some("/synthetic"),
                Binding {
                    settings: settings.clone(),
                    ..binding()
                },
            )
            .unwrap_err();
        assert_eq!(refused.code, "invalid_setting", "{settings:?}");
    }
    assert_eq!(db.inspect("Bad").unwrap_err().code, "bot_not_found");
}

#[test]
fn declared_tools_pass_to_created_bots_and_forks_and_a_forks_allow_narrows_them() {
    let mut db = db();
    let react = Declared {
        name: "react".into(),
        description: "React to a message.".into(),
        parameters: json!({"type":"object","properties":{"emoji":{"type":"string"}}}),
        result: "ok".into(),
        inherit: Inherit::All,
        answered_by: None,
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    // The lead's own tool, which a bot it creates does not take.
    let resolve = Declared {
        name: "resolve".into(),
        description: "Resolve a task.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        inherit: Inherit::Generations(0),
        answered_by: None,
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let declared = [react.clone()];
    let leads = [react.clone(), resolve];
    let list = |tools: &[Declared]| ToolList::new(tools.to_vec()).unwrap();
    let (lead, _) = db
        .create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&list(&leads)),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    assert_eq!(**lead.declared, leads);
    assert_eq!(
        serde_json::to_value(&lead).unwrap()["declared"],
        json!([{"name":"react","description":"React to a message.",
            "parameters":{"type":"object","properties":{"emoji":{"type":"string"}}},"result":"ok"},
            {"name":"resolve","description":"Resolve a task.","parameters":{"type":"object"},
            "result":"ok","inherit":false}])
    );
    // A bot the lead creates takes its tools unless its client declares others.
    let child = |db: &mut Database, name: &str, declared: Option<&ToolList>| {
        let mut b = binding();
        b.created_by = Some("Lead");
        b.created_by_id = Some(lead.bot_id);
        b.declared = declared;
        db.create(name, Some("/synthetic"), b).unwrap().0
    };
    // All but the lead's own.
    assert_eq!(**child(&mut db, "Task", None).declared, declared);
    assert!(
        child(&mut db, "Own", Some(&ToolList::default()))
            .declared
            .is_empty()
    );
    // A bot nobody created declares nothing it was not given.
    let plain = db.create("Plain", Some("/synthetic"), binding()).unwrap().0;
    assert!(plain.declared.is_empty() && !plain.may_call("react"));
    // Declaring again says whether anything changed.
    assert!(!db.set_declared("Lead", None, &list(&leads)).unwrap());
    assert!(db.set_declared("Plain", None, &list(&declared)).unwrap());
    assert!(db.inspect("Plain").unwrap().may_call("react"));
    assert!(
        db.set_declared("Plain", None, &ToolList::default())
            .unwrap()
    );
    assert!(db.inspect("Plain").unwrap().declared.is_empty());
    // A fork keeps them all, and its allowed list narrows them like the rest.
    converse(&mut db, "Lead", 1);
    let fork = db.fork("Lead", "Copy", Fork::default()).unwrap().0;
    assert_eq!(**fork.declared, leads);
    assert!(fork.declared("react").is_some());
    let only_read = ["read".to_owned()];
    let narrowed = db
        .fork(
            "Lead",
            "Reader",
            Fork {
                allow: Some(&only_read),
                ..Fork::default()
            },
        )
        .unwrap()
        .0;
    assert!(narrowed.declared("react").is_none() && !narrowed.may_call("react"));
    let only_react = ["react".to_owned()];
    let reacting = db
        .fork(
            "Lead",
            "Reactor",
            Fork {
                allow: Some(&only_react),
                ..Fork::default()
            },
        )
        .unwrap()
        .0;
    assert!(reacting.declared("react").is_some() && !reacting.may_call("read"));
    let missing = ["wave".to_owned()];
    let refused = db
        .fork(
            "Lead",
            "Waver",
            Fork {
                allow: Some(&missing),
                ..Fork::default()
            },
        )
        .unwrap_err();
    assert_eq!(refused.code, "allow_not_in_source");
}

#[test]
fn a_tool_declared_for_some_generations_goes_that_far_down_and_no_further() {
    let mut db = db();
    let start = Declared {
        name: "start".into(),
        description: "Start a task.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        inherit: Inherit::Generations(2),
        answered_by: None,
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let (lead, _) = db
        .create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&lead).unwrap()["declared"][0]["inherit"],
        2
    );
    let made = |db: &mut Database, name: &str, by: &str, by_id: i64| {
        let mut b = binding();
        b.created_by = Some(by);
        b.created_by_id = Some(by_id);
        db.create(name, Some("/synthetic"), b).unwrap().0
    };
    // Each generation passes it on one fewer, the last as its own.
    let task = made(&mut db, "Task", "Lead", lead.bot_id);
    assert_eq!(task.declared[0].inherit, Inherit::Generations(1));
    let helper = made(&mut db, "Helper", "Task", task.bot_id);
    assert_eq!(helper.declared[0].inherit, Inherit::Generations(0));
    assert_eq!(
        serde_json::to_value(&helper).unwrap()["declared"][0]["inherit"],
        false
    );
    assert!(
        made(&mut db, "Deeper", "Helper", helper.bot_id)
            .declared
            .is_empty()
    );
    // A fork is a copy, not a generation: it keeps what its source has.
    converse(&mut db, "Task", 1);
    let copy = db.fork("Task", "Copy", Fork::default()).unwrap().0;
    assert_eq!(copy.declared[0].inherit, Inherit::Generations(1));
    // On the wire it is true, false or a count, and nothing else.
    let read = |inherit: Value| {
        serde_json::from_value::<Declared>(json!({"name":"t","description":"d",
            "parameters":{"type":"object"},"inherit":inherit}))
        .map(|tool| tool.inherit)
    };
    assert_eq!(read(json!(true)).unwrap(), Inherit::All);
    assert_eq!(read(json!(false)).unwrap(), Inherit::Generations(0));
    assert_eq!(read(json!(0)).unwrap(), Inherit::Generations(0));
    assert_eq!(read(json!(3)).unwrap(), Inherit::Generations(3));
    assert!(read(json!(-1)).is_err() && read(json!("all")).is_err());
}

#[test]
fn a_call_is_taken_once_and_a_second_take_is_refused_so_it_never_runs_twice() {
    let mut db = db();
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
            sets: None,
            select: None,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = (1..=3)
        .map(|n| ToolCall {
            name: "start".into(),
            call_id: format!("c{n}"),
            arguments: "{}".into(),
            custom: false,
            links: Default::default(),
        })
        .collect();
    db.append(turn, vec![], &calls, None).unwrap();
    let mut expires = 0;
    for call in &calls {
        expires = db.tool_start(turn, call, false, false).unwrap()["data"]["expires_ms"]
            .as_u64()
            .unwrap();
    }
    // An answered call is held, so it is not there to take.
    db.answer_call("Lead", turn, "c1", result("started"), 0)
        .unwrap();
    let Err(held) = db.take_call("Lead", turn, "c1", 0) else {
        panic!("an answered call was taken");
    };
    assert_eq!(held.code, "call_already_answered");
    // Taken once, the call says when; a second take, by a client that
    // restarted or another one, is refused with that time.
    let took = db.take_call("Lead", turn, "c2", 7).unwrap();
    assert_eq!(took["taken_ms"], 7);
    let Err(again) = db.take_call("Lead", turn, "c2", 9) else {
        panic!("a call was taken twice");
    };
    assert_eq!(again.code, "call_taken");
    assert_eq!(again.facts.unwrap()["taken_ms"], 7);
    // The waiting calls say which one was taken.
    let page = db.tool_calls("sonny", 0, 10).unwrap();
    let taken: Vec<(String, Value)> = page["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| {
            (
                call["call_id"].as_str().unwrap().into(),
                call["taken_ms"].clone(),
            )
        })
        .collect();
    assert_eq!(taken, [("c2".into(), json!(7)), ("c3".into(), Value::Null)]);
    // Taken or not, it is answered as before; out of time, it can't be taken.
    db.answer_call("Lead", turn, "c2", result("done"), 9)
        .unwrap();
    let Err(late) = db.take_call("Lead", turn, "c3", expires) else {
        panic!("a call out of time was taken");
    };
    assert_eq!(late.code, "no_pending_call");
    // Another bot's turn is not this one's to take.
    let Err(other) = db.take_call("Other", turn, "c3", 0) else {
        panic!("another bot took the call");
    };
    assert_eq!(other.code, "turn_not_found");
}

#[test]
fn waiting_calls_page_past_held_answers_and_an_answer_out_of_time_is_refused() {
    let mut db = db();
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
            sets: None,
            select: None,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = (1..=3)
        .map(|n| ToolCall {
            name: "start".into(),
            call_id: format!("c{n}"),
            arguments: "{}".into(),
            custom: false,
            links: Default::default(),
        })
        .collect();
    db.append(turn, vec![], &calls, None).unwrap();
    let mut expires = 0;
    for call in &calls {
        expires = db.tool_start(turn, call, false, false).unwrap()["data"]["expires_ms"]
            .as_u64()
            .unwrap();
    }
    // The first two are answered and held by the worker: a page of one
    // that reads only them still goes on to the third.
    for id in ["c1", "c2"] {
        db.answer_call("Lead", turn, id, result("started"), 0)
            .unwrap();
    }
    let page = db.tool_calls("sonny", 0, 1).unwrap();
    assert_eq!(page["calls"], json!([]));
    let after = page["next_after"].as_i64().unwrap();
    let page = db.tool_calls("sonny", after, 1).unwrap();
    assert_eq!(page["calls"][0]["call_id"], "c3");
    assert_eq!(page["next_after"], Value::Null);
    // Out of time, an answer is refused, however late the turn learns it.
    let Err(late) = db.answer_call("Lead", turn, "c3", result("late"), expires) else {
        panic!("an answer out of time was taken");
    };
    assert_eq!(
        (late.code.as_str(), late.detail.as_deref()),
        ("no_pending_call", Some("the call ran out of time"))
    );
}

#[test]
fn a_reader_lists_waiting_calls_past_the_answers_the_writer_held_at_its_last_commit() {
    let path = std::env::temp_dir().join(format!("agent-held-calls-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut writer = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let reader = Database::reader(Connection::open(&path).unwrap(), writer.shared()).unwrap();
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    writer
        .create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&ToolList::new(vec![start]).unwrap()),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    let turn = writer
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = (1..=3)
        .map(|n| ToolCall {
            name: "start".into(),
            call_id: format!("c{n}"),
            arguments: "{}".into(),
            custom: false,
            links: Default::default(),
        })
        .collect();
    writer.append(turn, vec![], &calls, None).unwrap();
    for call in &calls {
        writer.tool_start(turn, call, false, false).unwrap();
    }
    let listed = |db: &Database| -> Vec<String> {
        let page = db.tool_calls("sonny", 0, 10).unwrap();
        (page["calls"].as_array().unwrap().iter())
            .map(|call| call["call_id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(listed(&reader), ["c1", "c2", "c3"]);
    // An answer the worker holds for the running turn: its own group
    // lists the call answered at once, a reader once the group commits.
    writer.begin_group().unwrap();
    (writer.answer_call("Lead", turn, "c1", result("started"), 0)).unwrap();
    assert_eq!(listed(&writer), ["c2", "c3"]);
    assert_eq!(listed(&reader), ["c1", "c2", "c3"]);
    writer.commit_group().unwrap();
    assert_eq!(listed(&reader), ["c2", "c3"]);
    // One a group held and abandoned is still waiting.
    writer.begin_group().unwrap();
    (writer.answer_call("Lead", turn, "c2", result("started"), 0)).unwrap();
    writer.abandon_group().unwrap();
    assert_eq!(listed(&reader), ["c2", "c3"]);
    // Taken by its turn and not yet written, it is still answered.
    writer.begin_group().unwrap();
    assert!(matches!(
        writer.answer_take(turn, "c1", 0).unwrap(),
        agent_runtime::store::CallAnswer::Given(_)
    ));
    writer.commit_group().unwrap();
    assert_eq!(listed(&writer), ["c2", "c3"]);
    assert_eq!(listed(&reader), ["c2", "c3"]);
    drop((reader, writer));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn a_parked_answer_s_pictures_are_stored_once_its_result_is() {
    let path =
        std::env::temp_dir().join(format!("agent-parked-parts-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
            sets: None,
            select: None,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "start".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    assert!(
        db.suspend_answer(turn, "c1", &[], 0, None, None)
            .unwrap()
            .is_some()
    );
    let pictured = Outcome {
        parts: vec![agent_runtime::codec::Part::Image(
            agent_runtime::codec::Image {
                media_type: "image/png".into(),
                data: "A".repeat(4096),
            },
        )],
        ..result("a page")
    };
    db.answer_call("Lead", turn, "c1", pictured.clone(), 0)
        .unwrap();
    let kept = |path: &std::path::Path| -> Option<String> {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT parts FROM answers WHERE call_id='c1'", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert!(kept(&path).is_some());
    db.resume(turn).unwrap();
    let agent_runtime::store::CallAnswer::Given(answer) = db.answer_take(turn, "c1", 0).unwrap()
    else {
        panic!("the parked answer was not taken");
    };
    assert_eq!(answer.parts, pictured.parts);
    db.tool_finish(turn, "c1", &answer).unwrap();
    assert_eq!(kept(&path), None);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_52_bots_declare_no_tools() {
    let path = std::env::temp_dir().join(format!("agent-declared-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE bots DROP COLUMN declared; PRAGMA user_version=52;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(db.inspect("Bob").unwrap().declared.is_empty());
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_served_listing_pages_only_to_where_serving_began() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (items, round): (Vec<Bytes>, Vec<ToolCall>) = ["s1", "s2"]
        .iter()
        .enumerate()
        .map(|(i, id)| shell_call(&format!("fc_{i}"), id, "ls"))
        .unzip();
    db.append(turn, items, &round, None).unwrap();
    let (_, page) = db.serve_approvals("manual", 1).unwrap();
    let ids = |page: &Value| -> Vec<String> {
        page["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["call_id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids(&page), ["s1"]);
    let (after, through) = (
        page["next_after"].as_i64().unwrap(),
        page["through"].as_i64(),
    );
    // A call planned once serving began is delivered to the holder, so the
    // listing's later pages stop short of it.
    let (item, call) = shell_call("fc_2", "s3", "ls");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let rest = db
        .approvals(None, Some("manual"), after, through, 64)
        .unwrap();
    assert_eq!(
        (ids(&rest), &rest["next_after"]),
        (vec!["s2".to_owned()], &Value::Null)
    );
    let unbounded = db.approvals(None, Some("manual"), after, None, 64).unwrap();
    assert_eq!(ids(&unbounded), ["s2", "s3"]);
}

#[test]
fn schema_35_starts_every_bot_with_no_denials() {
    let path = std::env::temp_dir().join(format!("agent-denials-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        gated_turn(&mut db, None);
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE bots DROP COLUMN denials; PRAGMA user_version=34;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(db.inspect("Bob").unwrap().denials.is_empty());
    let resumed = serde_json::to_value(db.inspect("Bob").unwrap()).unwrap();
    assert!(
        resumed.get("denials").is_none(),
        "none counted, none reported"
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_group_waits_for_a_write_lock_another_connection_holds() {
    let path = std::env::temp_dir().join(format!("agent-group-lock-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // The daemon's reader takes the write lock for a moment when it catches
    // the WAL header mid-update; any holder will do here.
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        other.execute_batch("COMMIT").unwrap();
    });
    // A job that reads before it writes: past its first read, SQLite would
    // answer SQLITE_BUSY at once rather than wait.
    db.begin_group().unwrap();
    db.last_event_id().unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.commit_group().unwrap();
    holder.join().unwrap();
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn artifacts_are_scoped_to_the_owning_bot_and_lineage_checks_use_depth() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        custom: false,
        name: "shell".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let outcome = Outcome {
        output: "preview".into(),
        artifacts: vec![
            ("stdout", Retained::Whole(b"full output".to_vec())),
            (
                "stderr",
                Retained::Whole("\"\né🙂".repeat(100_000).into_bytes()).packed(),
            ),
        ],
        parts: Vec::new(),
        failed: false,
        files: Default::default(),
        dropped: Vec::new(),
        ends_turn: false,
    };
    let (_, entry) = db.tool_finish(turn, "c1", &outcome).unwrap();
    assert_eq!(entry["data"]["artifacts"][0], "stdout");
    assert_eq!(
        db.artifact_page("Bob", turn, "c1", "stdout", 0, 64)
            .unwrap()["text"],
        "full output"
    );
    assert!(
        db.artifact_page("Bob", turn, "missing", "stdout", 0, 4)
            .is_err()
    );
    db.create("Other", Some("/synthetic"), binding()).unwrap();
    assert!(
        db.artifact_page("Other", turn, "c1", "stdout", 0, 4)
            .is_err()
    );
    assert!(
        db.artifact_page("Bob", turn, "c1", "missing", 0, 4)
            .is_err()
    );
    assert!(
        db.artifact_page("Bob", turn, "c1", "stdout", 12, 4)
            .is_err()
    );
    let mut offset = 0;
    let mut restored = String::new();
    loop {
        let page = db
            .artifact_page("Bob", turn, "c1", "stdout", offset, 4)
            .unwrap();
        restored.push_str(page["text"].as_str().unwrap());
        offset = page["next_offset"].as_u64().unwrap();
        if page["done"] == true {
            break;
        }
    }
    assert_eq!(restored, "full output");
    restored.clear();
    offset = 0;
    loop {
        let page = db
            .artifact_page("Bob", turn, "c1", "stderr", offset, 65535)
            .unwrap();
        assert!(
            agent_runtime::output::encoded_len(&page).unwrap()
                < agent_runtime::output::MAX_EVENT / 2
        );
        restored.push_str(page["text"].as_str().unwrap());
        assert!(page["next_offset"].as_u64().unwrap() > offset);
        offset = page["next_offset"].as_u64().unwrap();
        if page["done"] == true {
            break;
        }
    }
    assert_eq!(restored, "\"\né🙂".repeat(100_000));
    assert!(db.artifact_page("Bob", turn, "c1", "stderr", 3, 4).is_err());
    assert_eq!(
        db.artifact_page("Bob", turn, "c1", "stderr", offset, 4)
            .unwrap()["done"],
        true
    );
    let node = entry["data"]["node"].as_i64().unwrap();
    assert!(db.history_items("Bob", &[node]).is_ok());
    assert!(db.history_items("Other", &[node]).is_err());
    assert!(db.history_items("Bob", &[node + 1000]).is_err());
    // Retention empties the turn: the owner and a fork holding the output
    // node learn that, an unrelated bot and an unanswered call still do not.
    let checkpoint = db.finish(turn, None).unwrap().last().unwrap()["data"]["checkpoint"]
        .as_i64()
        .unwrap();
    db.fork(
        "Bob",
        "Fork",
        Fork {
            checkpoint: Some(checkpoint),
            ..Fork::default()
        },
    )
    .unwrap();
    let later = db
        .begin(
            "Bob",
            "later",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(later, None).unwrap();
    db.prune("Bob", 1).unwrap();
    for reader in ["Bob", "Fork"] {
        assert_eq!(
            db.artifact_page(reader, turn, "c1", "stdout", 0, 4)
                .unwrap_err()
                .code,
            "artifact_pruned"
        );
        assert_eq!(
            db.artifact_lines(reader, turn, "c1", "stdout", 1, 5)
                .unwrap_err()
                .code,
            "artifact_pruned"
        );
    }
    assert_eq!(
        db.artifact_page("Other", turn, "c1", "stdout", 0, 4)
            .unwrap_err()
            .code,
        "turn_not_found"
    );
    assert_eq!(
        db.artifact_page("Fork", turn, "c9", "stdout", 0, 4)
            .unwrap_err()
            .code,
        "turn_not_found"
    );
    assert_eq!(
        db.artifact_page("Bob", later, "c1", "stdout", 0, 4)
            .unwrap_err()
            .code,
        "artifact_not_found"
    );
}

#[test]
fn queued_effort_is_checked_again_against_the_current_binding() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let queue = TurnOptions {
        model: Some("alias/gpt-6.3-astra".into()),
        effort: Some("max".into()),
        delivery: Delivery::Queue,
        ..Default::default()
    };
    let submitted = db
        .begin("Bob", "r1", "work", false, &queue, |_, (model, effort)| {
            assert_eq!(model, queue.model.as_deref());
            assert_eq!(effort, Some("max"));
            Ok(())
        })
        .unwrap();
    // A reload took away this route's exception. A retry still sees
    // its original admission; starting it does not use stale options.
    let retry = db
        .begin("Bob", "r1", "work", false, &queue, allow_provider)
        .unwrap();
    assert_eq!(retry.turn, submitted.turn);
    assert!(!retry.fresh);
    assert_eq!(
        db.start(submitted.turn, allow_provider).unwrap_err().code,
        "invalid_effort"
    );
    assert!(db.inspect("Bob").unwrap().head.is_none());
}

#[test]
fn a_turn_runs_at_its_own_effort_or_its_bots() {
    let mut db = db();
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            effort: Some("high"),
            ..binding()
        },
    )
    .unwrap();
    let at = |level: &str| TurnOptions {
        effort: Some(level.into()),
        ..TurnOptions::default()
    };
    // Only the levels the bot's family takes, named as at creation.
    let refused = db
        .begin("Bob", "r0", "work", true, &at("max"), allow_provider)
        .unwrap_err();
    assert_eq!(refused.code, "invalid_effort");
    assert_eq!(
        refused.facts.unwrap()["efforts"],
        json!(["low", "medium", "high", "xhigh"])
    );
    let low = db
        .begin("Bob", "r1", "work", true, &at("low"), allow_provider)
        .unwrap();
    assert_eq!(low.entry.unwrap()["data"]["effort"], "low");
    assert_eq!(db.context(low.turn).unwrap().effort.as_deref(), Some("low"));
    // The level is part of the request: a retry must name the same one.
    assert!(
        !db.begin("Bob", "r1", "work", true, &at("low"), allow_provider)
            .unwrap()
            .fresh
    );
    assert_eq!(
        db.begin("Bob", "r1", "work", true, &at("xhigh"), allow_provider)
            .unwrap_err()
            .code,
        "idempotency_conflict"
    );
    let steer = |level: Option<&str>| TurnOptions {
        effort: level.map(Into::into),
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    // A steer at the turn's level, or at none, joins it and records the
    // level it ran at.
    for (id, level) in [("s0", None), ("s0b", Some("low"))] {
        db.begin("Bob", id, "join", true, &steer(level), allow_provider)
            .unwrap();
    }
    let joined = db
        .absorb(
            low.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(joined.outcomes.len(), 2);
    // A steer at another level joins as well; the turn goes on at its own.
    db.begin(
        "Bob",
        "s1",
        "same",
        true,
        &steer(Some("xhigh")),
        allow_provider,
    )
    .unwrap();
    db.begin("Bob", "s2", "any", true, &steer(None), allow_provider)
        .unwrap();
    let absorbed = db
        .absorb(
            low.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes.len(), 2);
    assert_eq!(db.context(low.turn).unwrap().effort.as_deref(), Some("low"));
    db.finish(low.turn, None).unwrap();
    // Work that names none runs at Bob's own.
    let plain = db
        .begin(
            "Bob",
            "r2",
            "work",
            true,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
    assert_eq!(plain.entry.unwrap()["data"]["effort"], "high");
    let listed = messages_page(&db, "Bob", 0, None, 10, false, false).unwrap();
    let levels: Vec<&Value> = listed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["effort"])
        .collect();
    // Each records the level it ran at: the steers the turn's own.
    assert_eq!(levels, ["low", "low", "low", "low", "low", "high"]);
}

#[test]
fn absorbed_effort_does_not_change_the_submitted_request() {
    for size in [4, 4096] {
        for level in [None, Some("low")] {
            let mut db = db();
            db.create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    effort: Some("high"),
                    ..binding()
                },
            )
            .unwrap();
            let running = db
                .begin(
                    "Bob",
                    "run",
                    "work",
                    true,
                    &TurnOptions {
                        effort: Some("low".into()),
                        ..TurnOptions::default()
                    },
                    allow_provider,
                )
                .unwrap()
                .turn;
            let prompt = "x".repeat(size);
            let options = TurnOptions {
                effort: level.map(Into::into),
                delivery: Delivery::Steer,
                expected_turn: Some(running),
                ..TurnOptions::default()
            };
            let steer = db
                .begin("Bob", "steer", &prompt, true, &options, allow_provider)
                .unwrap()
                .turn;
            assert!(
                !db.begin("Bob", "steer", &prompt, true, &options, allow_provider)
                    .unwrap()
                    .fresh
            );
            let absorbed = db
                .absorb(
                    running,
                    None,
                    8 << 20,
                    4096,
                    ContextUsage::default(),
                    false,
                    true,
                )
                .unwrap();
            assert_eq!(absorbed.outcomes.len(), 1);
            db.finish(running, None).unwrap();
            // Both the inline and shared-prompt paths report the effective effort,
            // but retries still compare the original omission or explicit level.
            assert_eq!(
                messages_page(&db, "Bob", 0, None, 10, false, false).unwrap()["messages"][1]["effort"],
                "low"
            );
            let retry = db
                .begin("Bob", "steer", &prompt, true, &options, allow_provider)
                .unwrap();
            assert_eq!(retry.turn, steer);
            assert!(!retry.fresh);
            for changed in [None, Some("low"), Some("high")]
                .into_iter()
                .filter(|v| *v != level)
            {
                let other = TurnOptions {
                    effort: changed.map(Into::into),
                    ..options.clone()
                };
                assert_eq!(
                    db.begin("Bob", "steer", &prompt, true, &other, allow_provider)
                        .unwrap_err()
                        .code,
                    "idempotency_conflict"
                );
            }
        }
    }
}

#[test]
fn the_next_turn_knows_the_effort_its_history_was_sent_at() {
    let mut db = db();
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            effort: Some("high"),
            ..binding()
        },
    )
    .unwrap();
    let mut previous = Vec::new();
    for (n, level) in [(1, Some("low")), (2, None), (3, None)] {
        let options = TurnOptions {
            effort: level.map(Into::into),
            ..TurnOptions::default()
        };
        let turn = db
            .begin(
                "Bob",
                &format!("r{n}"),
                "work",
                true,
                &options,
                allow_provider,
            )
            .unwrap()
            .turn;
        let context = db.context(turn).unwrap();
        previous.push(context.previous_call.map(|(_, effort)| effort));
        db.append(turn, vec![assistant(&format!("a{n}"))], &[], None)
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    // A cache written at one effort is not one written at another.
    assert_eq!(
        previous,
        [None, Some(Some("low".into())), Some(Some("high".into()))]
    );
}

#[test]
fn turn_options_are_recorded_and_part_of_idempotency() {
    let mut db = db();
    db.create("Bob", Some("/synthetic/default"), binding())
        .unwrap();
    let options = TurnOptions {
        workspace: Some("/synthetic/elsewhere".into()),
        model: Some("openai/other-model".into()),
        effort: None,
        speed: None,
        delivery: Delivery::Reject,
        expected_turn: None,
        from: None,
        origin: None,
        person: None,
        spoken: false,
        quotes: Vec::new(),
        kept: None,
        budget_tokens: None,
        budget_counts: Default::default(),
        images: Vec::new(),
        wait_ms: None,
        output_schema: None,
        fact: false,
        relates_to: None,
    };
    let started = db
        .begin("Bob", "r1", "work", true, &options, allow_provider)
        .unwrap();
    let accepted = started.entry.unwrap();
    assert_eq!(accepted["data"]["workspace"], "/synthetic/elsewhere");
    assert_eq!(accepted["data"]["model"], "openai/other-model");
    let context = db.context(started.turn).unwrap();
    assert_eq!(
        (context.workspace.as_str(), context.model.as_str()),
        ("/synthetic/elsewhere", "openai/other-model")
    );
    assert!(
        !db.begin("Bob", "r1", "work", true, &options, allow_provider)
            .unwrap()
            .fresh
    );
    // A retry that names no folder means wherever the first attempt went.
    let unnamed = TurnOptions {
        workspace: None,
        ..options.clone()
    };
    assert!(
        !db.begin("Bob", "r1", "work", true, &unnamed, allow_provider)
            .unwrap()
            .fresh
    );
    assert_eq!(
        db.begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap_err()
        .code,
        "idempotency_conflict"
    );
    db.finish(started.turn, None).unwrap();
    let plain = db
        .begin(
            "Bob",
            "r2",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    // The earlier turn moved Bob; a turn that names no folder runs where Bob is.
    let context = db.context(plain.turn).unwrap();
    assert_eq!(
        (context.workspace.as_str(), context.model.as_str()),
        ("/synthetic/elsewhere", "openai/synthetic-model")
    );
    // Work queued before a move runs where the bot was; work after it runs
    // where the bot went.
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let before = db
        .begin("Bob", "r3", "before", true, &queue, allow_provider)
        .unwrap();
    let moving = TurnOptions {
        workspace: Some("/synthetic/third".into()),
        ..queue.clone()
    };
    let mover = db
        .begin("Bob", "r4", "move", true, &moving, allow_provider)
        .unwrap();
    let after = db
        .begin("Bob", "r5", "after", true, &queue, allow_provider)
        .unwrap();
    // A steer's folder becomes the bot's own, as a queued turn's does.
    let steer = TurnOptions {
        workspace: Some("/synthetic/steer".into()),
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    db.begin("Bob", "r6", "aside", true, &steer, allow_provider)
        .unwrap();
    assert_eq!(
        db.inspect("Bob").unwrap().workspace.as_deref(),
        Some("/synthetic/steer")
    );
    for (turn, folder) in [
        (plain.turn, None),
        (before.turn, Some("/synthetic/elsewhere")),
        (mover.turn, Some("/synthetic/third")),
        (after.turn, Some("/synthetic/third")),
    ] {
        if let Some(folder) = folder {
            db.start(turn, allow_provider).unwrap();
            assert_eq!(db.context(turn).unwrap().workspace, folder);
        }
        db.finish(turn, None).unwrap();
    }
}

#[test]
fn a_bot_without_a_default_workspace_needs_one_per_submission() {
    let mut db = db();
    let (bot, _) = db.create("Nomad", None, binding()).unwrap();
    assert!(bot.workspace.is_none());
    assert_eq!(
        db.begin(
            "Nomad",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap_err()
        .code,
        "workspace_required"
    );
    let options = TurnOptions {
        workspace: Some("/synthetic/today".into()),
        model: None,
        effort: None,
        speed: None,
        delivery: Delivery::Reject,
        expected_turn: None,
        from: None,
        origin: None,
        person: None,
        spoken: false,
        quotes: Vec::new(),
        kept: None,
        budget_tokens: None,
        budget_counts: Default::default(),
        images: Vec::new(),
        wait_ms: None,
        output_schema: None,
        fact: false,
        relates_to: None,
    };
    let turn = db
        .begin("Nomad", "r1", "work", true, &options, allow_provider)
        .unwrap()
        .turn;
    assert_eq!(db.context(turn).unwrap().workspace, "/synthetic/today");
}

#[test]
fn an_attached_message_needs_no_workspace_and_joins_the_turn_that_names_one() {
    let mut db = db();
    db.create("Nomad", None, binding()).unwrap();
    let attach = TurnOptions {
        delivery: Delivery::Attach,
        ..TurnOptions::default()
    };
    let note = db
        .begin("Nomad", "n", "fyi", true, &attach, allow_provider)
        .unwrap();
    assert_eq!(note.status, "attached");
    let options = TurnOptions {
        workspace: Some("/synthetic/today".into()),
        ..TurnOptions::default()
    };
    let turn = db
        .begin("Nomad", "r1", "work", true, &options, allow_provider)
        .unwrap()
        .turn;
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes[0].0, note.turn);
    assert_eq!(db.context(turn).unwrap().workspace, "/synthetic/today");
}

#[test]
fn an_attached_message_says_it_rode_along_where_a_steer_does_not() {
    let mut db = db();
    db.create("Nomad", Some("/synthetic/today"), binding())
        .unwrap();
    let by = |delivery, origin: Option<&str>| TurnOptions {
        delivery,
        origin: origin.map(Into::into),
        ..TurnOptions::default()
    };
    // Attached while idle: one from a client, one the person sent.
    db.begin(
        "Nomad",
        "n1",
        "a reply in the commons",
        true,
        &by(Delivery::Attach, Some("commons")),
        allow_provider,
    )
    .unwrap();
    db.begin(
        "Nomad",
        "n2",
        "👍",
        true,
        &by(Delivery::Attach, None),
        allow_provider,
    )
    .unwrap();
    let turn = db
        .begin(
            "Nomad",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.begin(
        "Nomad",
        "s1",
        "task update",
        true,
        &by(Delivery::Steer, Some("tasks")),
        allow_provider,
    )
    .unwrap();
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    let steered: Vec<(Value, Value)> = (absorbed.entries.iter())
        .filter(|e| e["event"] == "steered")
        .map(|e| (e["data"]["origin"].clone(), e["data"]["attached"].clone()))
        .collect();
    assert_eq!(
        steered,
        [
            (json!("commons"), json!(true)),
            (Value::Null, json!(true)),
            (json!("tasks"), Value::Null),
        ]
    );
    // History says the same, with each message's node.
    let nodes: Vec<i64> = (absorbed.entries.iter())
        .filter(|e| e["event"] == "steered")
        .map(|e| e["data"]["node"].as_i64().unwrap())
        .collect();
    let read = db.history_items("Nomad", &nodes).unwrap();
    let attached: Vec<&Value> = (read["items"].as_array().unwrap().iter())
        .map(|item| &item["attached"])
        .collect();
    assert_eq!(attached, [&json!(true), &json!(true), &Value::Null]);
}

#[test]
fn an_attached_message_that_waited_its_time_goes_as_a_steer_would() {
    let mut db = db();
    db.create("Idle", Some("/synthetic"), binding()).unwrap();
    let capped = |wait_ms| TurnOptions {
        delivery: Delivery::Attach,
        origin: Some("lookout".into()),
        wait_ms,
        ..TurnOptions::default()
    };
    let hour = Some(3_600_000);
    let first = db
        .begin("Idle", "n1", "fyi", true, &capped(hour), allow_provider)
        .unwrap();
    let second = db
        .begin("Idle", "n2", "also", true, &capped(hour), allow_provider)
        .unwrap();
    // One sent with no limit waits as long as it takes.
    let open = db
        .begin(
            "Idle",
            "n3",
            "whenever",
            true,
            &capped(None),
            allow_provider,
        )
        .unwrap();
    assert_eq!(db.pending().unwrap().0, 0, "a waiting note is no work");
    let due = db.next_due().unwrap().expect("a capped note is due");
    assert!(
        db.lapse(due - 1, 64).unwrap().is_empty(),
        "not before its time"
    );
    let lapsed = db.lapse(due + 3_600_000, 64).unwrap();
    let seen: Vec<(i64, &str, bool)> = (lapsed.iter())
        .map(|l| (l.turn, l.status, l.joins))
        .collect();
    // The first starts a turn of its own on the idle bot; the next waits
    // behind it, for its first boundary.
    assert_eq!(
        seen,
        [(first.turn, "ready", false), (second.turn, "queued", false)]
    );
    assert_eq!(db.next_due().unwrap(), None);
    assert!(db.lapse(i64::MAX, 64).unwrap().is_empty(), "{}", open.turn);
    assert_eq!(db.pending().unwrap().0, 2, "both are work now");
    assert_eq!(db.next_ready().unwrap(), Some(("Idle".into(), first.turn)));
    let events = db.events("Idle", 0, 256).unwrap();
    let said: Vec<&Value> = (events["events"].as_array().unwrap().iter())
        .filter(|e| e["event"] == "queued")
        .map(|e| &e["data"])
        .collect();
    assert_eq!(said.len(), 2);
    assert_eq!(said[0]["lapsed"], true);
    assert_eq!(said[0]["delivery"], "steer");
    assert_eq!(said[0]["status"], "ready");
    assert_eq!(said[0]["origin"], "lookout");
    // A retry is the attach it was sent as, and its wait is part of it.
    let again = db
        .begin("Idle", "n1", "fyi", true, &capped(hour), allow_provider)
        .unwrap();
    assert!(!again.fresh);
    let other = db
        .begin("Idle", "n1", "fyi", true, &capped(Some(1)), allow_provider)
        .unwrap_err();
    assert_eq!(other.code, "idempotency_conflict");
    assert_eq!(other.facts.unwrap()["field"], "wait_ms");
    // It starts as a turn of its own, the next one's message joining it.
    let (started, steers) = db.start(first.turn, allow_provider).unwrap();
    assert_eq!(started["event"], "accepted");
    assert!(steers, "the second waits for the turn's first boundary");
}

#[test]
fn a_bot_being_deleted_has_no_message_coming_due() {
    let mut db = db();
    db.create("Gone", Some("/synthetic"), binding()).unwrap();
    // A turn before it, so a piece of one turn leaves the deletion going.
    let turn = begun(&mut db, "Gone", "r0");
    db.finish(turn, None).unwrap();
    let capped = TurnOptions {
        delivery: Delivery::Attach,
        wait_ms: Some(1),
        ..TurnOptions::default()
    };
    db.begin("Gone", "n1", "fyi", true, &capped, allow_provider)
        .unwrap();
    assert!(db.next_due().unwrap().is_some());
    let (_, piece) = db.start_delete_bot("Gone", 1).unwrap();
    assert_eq!(piece["done"], false, "still being deleted");
    // Its note goes with it: nothing comes due that no look would take.
    assert_eq!(db.next_due().unwrap(), None);
    assert!(db.due_bots(i64::MAX, 64).unwrap().is_empty());
    assert!(db.lapse(i64::MAX, 64).unwrap().is_empty());
}

#[test]
fn an_attached_message_that_waited_its_time_joins_the_running_turn() {
    let mut db = db();
    db.create("Busy", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Busy",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let note = db
        .begin(
            "Busy",
            "n1",
            "fyi",
            true,
            &TurnOptions {
                delivery: Delivery::Attach,
                wait_ms: Some(1),
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
    let lapsed = db.lapse(i64::MAX, 64).unwrap();
    assert_eq!(lapsed.len(), 1);
    assert_eq!((lapsed[0].status, lapsed[0].joins), ("queued", true));
    // A reply that ends the turn's calls, which an attached note never
    // extends, still takes it in: it is a steer now.
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            false,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes[0].0, note.turn);
    let steered = (absorbed.entries.iter())
        .find(|e| e["event"] == "steered")
        .unwrap();
    assert_eq!(
        steered["data"]["attached"],
        Value::Null,
        "it came as a steer"
    );
    assert_eq!(db.pending().unwrap().0, 0);
}

#[test]
fn retention_keeps_every_attached_message_that_waits() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let done = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(done, None).unwrap();
    let attach = TurnOptions {
        delivery: Delivery::Attach,
        ..TurnOptions::default()
    };
    for key in ["n1", "n2"] {
        db.begin("Bob", key, "fyi", true, &attach, allow_provider)
            .unwrap();
    }
    // The finished turn is the newest one kept; nothing before it exists.
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 0);
}

#[test]
fn bot_pages_obey_byte_budget_without_loading_instructions() {
    let mut db = db();
    let workspace = format!("/{}", "x".repeat(4000));
    let instructions = "i".repeat(65536);
    for n in 0..140 {
        let mut config = binding();
        config.instructions = &instructions;
        db.create(&format!("bot-{n:03}"), Some(&workspace), config)
            .unwrap();
    }
    let page = db.list(None, 256, None, false, None, false, None).unwrap();
    let bots = page["bots"].as_array().unwrap();
    assert!(!bots.is_empty() && bots.len() < 140);
    assert!(serde_json::to_vec(&page).unwrap().len() < 524288);
    assert!(bots.iter().all(|b| b.get("instructions").is_none()));
    let rest = db
        .list(
            page["next_after"].as_str(),
            256,
            None,
            false,
            None,
            false,
            None,
        )
        .unwrap();
    assert_eq!(bots.len() + rest["bots"].as_array().unwrap().len(), 140);
    assert!(rest["next_after"].is_null());
    assert_eq!(db.inspect("bot-000").unwrap().instructions, instructions);
}

#[test]
fn a_bot_page_written_once_is_the_bytes_its_value_encodes_to() {
    let mut db = db();
    let workspace = format!("/{}", "x".repeat(4000));
    for n in 0..140 {
        db.create(&format!("bot-{n:03}"), Some(&workspace), binding())
            .unwrap();
    }
    db.close("bot-001", 7).unwrap();
    let written = |after: Option<&str>, limit, name: Option<&str>| match db
        .list_json(after, limit, name, false, None, false, None)
        .unwrap()
    {
        agent_runtime::output::Reply::Json(json) => json,
        agent_runtime::output::Reply::Value(_) => panic!("a listing page is written"),
    };
    // Cut by the byte budget, by the limit, the last page, and none.
    let mut pages = 0;
    for (limit, name) in [
        (256, None),
        (3, None),
        (256, Some("bot-13*")),
        (5, Some("none*")),
    ] {
        let mut after: Option<String> = None;
        loop {
            let value = db
                .list(after.as_deref(), limit, name, false, None, false, None)
                .unwrap();
            let json = written(after.as_deref(), limit, name);
            assert_eq!(String::from_utf8(json).unwrap(), value.to_string());
            pages += 1;
            match value["next_after"].as_str() {
                Some(next) if pages < 60 => after = Some(next.to_owned()),
                _ => break,
            }
        }
    }
    assert!(pages > 4);
}

#[test]
fn bot_pages_filter_by_name_pattern_and_activity() {
    let mut db = db();
    for name in [
        "alpha.lead",
        "alpha.worker",
        "beta.lead",
        "beta.worker",
        "home",
    ] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
    }
    for name in ["alpha.worker", "beta.lead"] {
        db.begin(
            name,
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    }
    let names = |page: Value| -> Vec<String> {
        page["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(
            db.list(None, 64, Some("alpha.*"), false, None, false, None)
                .unwrap()
        ),
        ["alpha.lead", "alpha.worker"]
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("*.lead"), false, None, false, None)
                .unwrap()
        ),
        ["alpha.lead", "beta.lead"]
    );
    assert_eq!(
        names(db.list(None, 64, None, true, None, false, None).unwrap()),
        ["alpha.worker", "beta.lead"]
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("beta.*"), true, None, false, None)
                .unwrap()
        ),
        ["beta.lead"]
    );
    // Names listed read only those rows, in name order; one unknown is
    // left out, and a pattern given too narrows them.
    let listed = [
        "beta.lead".to_owned(),
        "alpha.lead".to_owned(),
        "gone".to_owned(),
    ];
    assert_eq!(
        names(
            db.list(None, 64, None, false, None, false, Some(&listed))
                .unwrap()
        ),
        ["alpha.lead", "beta.lead"]
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("beta.*"), false, None, false, Some(&listed))
                .unwrap()
        ),
        ["beta.lead"]
    );
    assert_eq!(
        db.list(None, 64, None, false, None, false, Some(&[]))
            .unwrap_err()
            .code,
        "invalid_bot_filter"
    );
    // Filtered pages continue from their cursor like any other.
    let page = db
        .list(None, 1, Some("*.lead"), false, None, false, None)
        .unwrap();
    assert_eq!(page["next_after"], "alpha.lead");
    let rest = db
        .list(
            page["next_after"].as_str(),
            1,
            Some("*.lead"),
            false,
            None,
            false,
            None,
        )
        .unwrap();
    assert_eq!(names(rest.clone()), ["beta.lead"]);
    assert!(rest["next_after"].is_null());
    // GLOB is case-sensitive, like names.
    assert!(
        names(
            db.list(None, 64, Some("ALPHA.*"), false, None, false, None)
                .unwrap()
        )
        .is_empty()
    );
    // A pattern's literal prefix bounds the page, as written out in the
    // query: a name that is the whole prefix matches, and a cursor before,
    // inside or past the prefix's range starts where it should.
    assert_eq!(
        names(
            db.list(None, 64, Some("alpha.lead"), false, None, false, None)
                .unwrap()
        ),
        ["alpha.lead"]
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("alpha.lead*"), false, None, false, None)
                .unwrap()
        ),
        ["alpha.lead"]
    );
    assert_eq!(
        names(
            db.list(Some("a"), 64, Some("beta.*"), false, None, false, None)
                .unwrap()
        ),
        ["beta.lead", "beta.worker"]
    );
    assert_eq!(
        names(
            db.list(
                Some("beta.lead"),
                64,
                Some("beta.*"),
                false,
                None,
                false,
                None
            )
            .unwrap()
        ),
        ["beta.worker"]
    );
    assert!(
        names(
            db.list(Some("c"), 64, Some("beta.*"), false, None, false, None)
                .unwrap()
        )
        .is_empty()
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("[ab]*.worker"), false, None, false, None)
                .unwrap()
        ),
        ["alpha.worker", "beta.worker"]
    );
    for bad in ["", &"*".repeat(257)] {
        assert_eq!(
            db.list(None, 64, Some(bad), false, None, false, None)
                .unwrap_err()
                .code,
            "invalid_bot_filter"
        );
    }
    // The active filter reads its own index, not every bot.
    let path = std::env::temp_dir().join(format!("agent-active-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let plan: String = Connection::open(&path)
        .unwrap()
        .query_row(
            "EXPLAIN QUERY PLAN SELECT name FROM bots WHERE name > ?1 AND running_turn IS NOT NULL ORDER BY name LIMIT 2",
            [""],
            |r| r.get(3),
        )
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(plan.contains("bots_running"), "{plan}");
}

#[test]
fn bot_pages_filter_by_maker_from_its_own_index() {
    let mut db = db();
    let lead = db
        .create("lead", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    let other = db
        .create("other", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    for (name, by, id) in [
        ("a.task", "lead", lead),
        ("b.task", "other", other),
        ("c.task", "lead", lead),
    ] {
        let mut made = binding();
        made.created_by = Some(by);
        made.created_by_id = Some(id);
        db.create(name, Some("/synthetic"), made).unwrap();
    }
    db.begin(
        "c.task",
        "r1",
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    )
    .unwrap();
    let names = |page: Value| -> Vec<String> {
        page["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(
            db.list(None, 64, None, false, Some(lead), false, None)
                .unwrap()
        ),
        ["a.task", "c.task"]
    );
    assert_eq!(
        names(
            db.list(None, 64, None, true, Some(lead), false, None)
                .unwrap()
        ),
        ["c.task"]
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("b.*"), false, Some(lead), false, None)
                .unwrap()
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        names(
            db.list(None, 64, Some("*.task"), false, Some(other), false, None)
                .unwrap()
        ),
        ["b.task"]
    );
    // Pages by maker continue from their cursor like any other.
    let page = db
        .list(None, 1, None, false, Some(lead), false, None)
        .unwrap();
    assert_eq!(page["next_after"], "a.task");
    let rest = db
        .list(
            page["next_after"].as_str(),
            1,
            None,
            false,
            Some(lead),
            false,
            None,
        )
        .unwrap();
    assert_eq!(names(rest.clone()), ["c.task"]);
    assert!(rest["next_after"].is_null());
    // A maker reused by name is another id, and sees none of the first's.
    assert!(
        names(
            db.list(None, 64, None, false, Some(lead + 1000), false, None)
                .unwrap()
        )
        .is_empty()
    );
    // The maker filter reads its own index, with or without activity.
    let path = std::env::temp_dir().join(format!("agent-maker-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let connection = Connection::open(&path).unwrap();
    for running in ["", " AND running_turn IS NOT NULL"] {
        let plan: String = connection
            .query_row(
                &format!("EXPLAIN QUERY PLAN SELECT name FROM bots WHERE name > ?1 AND created_by_id = ?3{running} ORDER BY name LIMIT ?2"),
                rusqlite::params!["", 2, 1],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("bots_maker"), "{plan}");
    }
    drop(connection);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn turn_pages_read_newest_first_from_the_end() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=5 {
        converse(&mut db, "Bob", n);
    }
    let ids = |page: &Value| -> Vec<i64> {
        page["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["turn"].as_i64().unwrap())
            .collect()
    };
    let all = ids(&db.turns("Bob", 0, None, 64, false).unwrap());
    let newest = db.turns("Bob", 0, None, 2, true).unwrap();
    assert_eq!(ids(&newest), [all[4], all[3]]);
    assert_eq!(newest["next_before"], all[3]);
    assert!(newest.get("next_after").is_none());
    let older = db
        .turns("Bob", 0, newest["next_before"].as_i64(), 2, true)
        .unwrap();
    assert_eq!(ids(&older), [all[2], all[1]]);
    let last = db
        .turns("Bob", 0, older["next_before"].as_i64(), 2, true)
        .unwrap();
    assert_eq!(ids(&last), [all[0]]);
    assert!(last["next_before"].is_null());
    // `after` and `before` bound either direction.
    assert_eq!(
        ids(&db.turns("Bob", all[0], Some(all[4]), 64, false).unwrap()),
        &all[1..4]
    );
    assert_eq!(
        db.turns("Bob", 0, Some(0), 2, true).unwrap_err().code,
        "invalid_turn_page"
    );
}

/// What a provider reports for one call: `input` sent, `output` generated,
/// on `model`.
fn usage(input: u64, output: u64, model: &str) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        sent_ms: 0,
        models: Vec::new(),
        served_model: model.into(),
        context_window: 0,
        model_ms: 0,
        first_token_ms: 0,
        daemon_ms: 0,
        speed: None,
        tier: Default::default(),
    }
}
/// A model round whose request sent `added` input tokens new.
fn round(db: &mut Database, turn: i64, text: &str, usage: Usage, added: u64) {
    db.append_under(
        turn,
        vec![assistant(text)],
        &[],
        Some(&usage),
        &Default::default(),
        None,
        added,
        None,
    )
    .unwrap();
}
fn begun(db: &mut Database, bot: &str, key: &str) -> i64 {
    db.begin(
        bot,
        key,
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    )
    .unwrap()
    .turn
}

#[test]
fn budgets_count_work_and_turn_listings_carry_accounting() {
    let mut db = db();
    let mut capped = binding();
    (capped.budget_tokens, capped.budget_counts) = (Some(150), Counts::Work);
    db.create("Bob", Some("/synthetic"), capped).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    // A bot's first call has no history yet: all it sends is new.
    db.append(
        turn,
        vec![assistant("one")],
        &[],
        Some(&usage(100, 20, "m")),
    )
    .unwrap();
    let bot = db.inspect("Bob").unwrap();
    assert_eq!((bot.tokens_used, bot.work.used), (120, 120));
    db.finish(turn, None).unwrap();
    // Below the cap, a second turn is admitted. Its call sends the 120 the
    // first sent and got back again, which is free, and 30 new.
    let second = begun(&mut db, "Bob", "r2");
    round(&mut db, second, "two", usage(150, 20, "m"), 30);
    db.finish(second, None).unwrap();
    let bot = db.inspect("Bob").unwrap();
    assert_eq!((bot.tokens_used, bot.work.used), (290, 170));
    let refused = db
        .begin(
            "Bob",
            "r3",
            "again",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap_err();
    assert_eq!(refused.code, "budget_exhausted");
    assert_eq!(
        refused.facts.map(|facts| Value::Object(*facts)),
        Some(json!({"budget_tokens":150,"budget_counts":"work","work_tokens":170}))
    );
    // By default a cap counts the provider's tokens, the history included:
    // the same calls spend Ann's after one turn.
    let mut capped = binding();
    capped.budget_tokens = Some(150);
    db.create("Ann", Some("/synthetic"), capped).unwrap();
    for (key, input, added) in [("a1", 100, 100), ("a2", 150, 30)] {
        let turn = begun(&mut db, "Ann", key);
        round(&mut db, turn, key, usage(input, 20, "m"), added);
        db.finish(turn, None).unwrap();
    }
    let refused = db
        .begin(
            "Ann",
            "a3",
            "again",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap_err();
    assert_eq!(
        refused.facts.map(|facts| Value::Object(*facts)),
        Some(json!({"budget_tokens":150,"budget_counts":"tokens","tokens_used":290}))
    );
    let page = db.turns("Bob", 0, None, 1, false).unwrap();
    let first = &page["turns"][0];
    assert_eq!(
        (
            first["turn"].as_i64(),
            first["input_tokens"].as_i64(),
            first["output_tokens"].as_i64(),
            first["work_tokens"].as_i64()
        ),
        (Some(turn), Some(100), Some(20), Some(120))
    );
    assert_eq!(first["status"], "completed");
    assert!(first["started_ms"].as_i64().unwrap() <= first["finished_ms"].as_i64().unwrap());
    assert_eq!(page["next_after"], turn);
    let rest = db.turns("Bob", turn, None, 64, false).unwrap();
    assert_eq!(rest["turns"].as_array().unwrap().len(), 1);
    assert_eq!(rest["turns"][0]["work_tokens"], 50);
    assert!(rest["next_after"].is_null());
}

#[test]
fn work_charges_what_a_request_sends_new_once_and_survives_a_restart() {
    let path = std::env::temp_dir().join(format!("agent-work-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    let work = |db: &Database| {
        let bot = db.inspect("Bob").unwrap();
        (bot.work.used, bot.work.read, bot.head)
    };
    // Before any call nothing is read: the first call's input is all new,
    // and its history is read through its own items.
    assert_eq!(work(&db).1, None);
    db.append(turn, vec![assistant("a")], &[], Some(&usage(1000, 10, "m")))
        .unwrap();
    let (used, read, head) = work(&db);
    assert_eq!((used, read), (1010, head));
    // A round is charged its output and what its request sent new.
    round(&mut db, turn, "b", usage(1050, 10, "m"), 40);
    let (used, read, head) = work(&db);
    assert_eq!((used, read), (1060, head));
    // A failed attempt is charged what it sent new and its output, and
    // reads through what it sent, so its retry sends nothing new.
    db.failed_usage(turn, &usage(1090, 5, "m"), 30, head)
        .unwrap();
    assert_eq!(work(&db), (1095, head, head));
    round(&mut db, turn, "c", usage(1090, 10, "m"), 0);
    let (used, _, head) = work(&db);
    assert_eq!(used, 1105);
    // A summary re-reads the history: its output alone, and what was read
    // stays read.
    db.compaction_usage(turn, Some(&usage(1100, 50, "m")))
        .unwrap();
    assert_eq!(work(&db), (1155, head, head));
    db.finish(turn, None).unwrap();
    drop(db);
    // A restart reads on from the same node.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(work(&db), (1155, head, head));
    let turn = begun(&mut db, "Bob", "r2");
    round(&mut db, turn, "d", usage(260, 10, "m"), 50);
    db.finish(turn, None).unwrap();
    let (used, read, head) = work(&db);
    assert_eq!((used, read), (1215, head));
    let turns = db.turns("Bob", 0, None, 8, false).unwrap();
    let rows: Vec<i64> = (turns["turns"].as_array().unwrap().iter())
        .map(|t| t["work_tokens"].as_i64().unwrap())
        .collect();
    assert_eq!(rows, [1155, 60]);
    // Each usage event says what it charged.
    let events = db.events("Bob", 0, 256).unwrap();
    let charged: Vec<i64> = (events["events"].as_array().unwrap().iter())
        .filter(|e| e["event"] == "usage")
        .map(|e| e["data"]["work_tokens"].as_i64().unwrap())
        .collect();
    assert_eq!(charged, [1010, 50, 35, 10, 50, 60]);
    // A fork's history is its source's: what the source's calls read is
    // read, through the checkpoint at most.
    let head = head.unwrap();
    for (name, checkpoint) in [("Now", head), ("Before", head - 2)] {
        db.fork(
            "Bob",
            name,
            Fork {
                checkpoint: Some(checkpoint),
                ..Fork::default()
            },
        )
        .unwrap();
        let fork = db.inspect(name).unwrap();
        assert_eq!((fork.work.used, fork.work.read), (0, Some(checkpoint)));
    }
    // A source whose calls have not read through the checkpoint leaves
    // what follows its read new to the fork too.
    db.create("Cy", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Cy", "c1");
    db.append(turn, vec![assistant("e")], &[], Some(&usage(100, 10, "m")))
        .unwrap();
    let read = db.inspect("Cy").unwrap().work.read;
    db.append(turn, vec![assistant("f")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let tip = db.inspect("Cy").unwrap().head;
    assert!(tip > read);
    db.fork(
        "Cy",
        "Later",
        Fork {
            checkpoint: tip,
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Later").unwrap().work.read, read);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn ids_a_switched_agent_held_are_not_given_again_after_it_is_deleted() {
    let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    db.append(turn, vec![assistant("a")], &[], Some(&usage(100, 10, "m")))
        .unwrap();
    db.finish(turn, None).unwrap();
    let to = |family, provider, model| Switch {
        provider,
        model,
        effort: None,
        family,
        custom: Default::default(),
    };
    db.switch_family(
        "Bob",
        None,
        &to(Family::Anthropic, "anthropic", "synthetic-claude"),
        None,
    )
    .unwrap()
    .unwrap();
    let branch = db.inspect("Bob").unwrap().head.unwrap();
    db.switch_family(
        "Bob",
        None,
        &to(Family::Responses, "openai", "synthetic-model"),
        None,
    )
    .unwrap()
    .unwrap();
    assert!(db.inspect("Bob").unwrap().head.unwrap() < branch);
    db.delete_bot("Bob").unwrap();
    db.create("Cy", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Cy", "r1");
    db.finish(turn, None).unwrap();
    assert!(db.inspect("Cy").unwrap().head.unwrap() > branch);
}

#[test]
fn a_long_history_crosses_in_order_a_page_at_a_time() {
    let path =
        std::env::temp_dir().join(format!("agent-long-switch-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    let texts: Vec<String> = (0..1300).map(|n| format!("m{n}")).collect();
    db.append(
        turn,
        texts.iter().map(|t| assistant(t)).collect(),
        &[],
        Some(&usage(100, 10, "m")),
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    db.switch_family(
        "Bob",
        None,
        &Switch {
            provider: "anthropic",
            model: "synthetic-claude",
            effort: None,
            family: Family::Anthropic,
            custom: Default::default(),
        },
        None,
    )
    .unwrap()
    .unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(bob.work.read, bob.head);
    let read = Connection::open(&path).unwrap();
    let crossed: Vec<String> = read
        .prepare(
            "WITH RECURSIVE chain(id,parent,depth) AS (
                SELECT id,parent,depth FROM nodes WHERE id=?1
                UNION ALL SELECT n.id,n.parent,n.depth FROM nodes n JOIN chain c ON n.id=c.parent)
             SELECT n.item FROM chain c JOIN nodes n ON n.id=c.id ORDER BY c.depth",
        )
        .unwrap()
        .query_map([bob.head.unwrap()], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|item| {
            let item: Value = serde_json::from_slice(&item.unwrap()).unwrap();
            assert!(item.get("type").is_none(), "{item}");
            item["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|text| text.starts_with('m'))
        .collect();
    assert_eq!(crossed, texts);
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_switch_written_a_page_at_a_time_holds_its_bot_until_taken_or_let_go() {
    let path =
        std::env::temp_dir().join(format!("agent-pieced-switch-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    let texts: Vec<String> = (0..1300).map(|n| format!("m{n}")).collect();
    db.append(
        turn,
        texts.iter().map(|t| assistant(t)).collect(),
        &[],
        Some(&usage(100, 10, "m")),
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    for n in 0..20 {
        let turn = begun(&mut db, "Bob", &format!("t{n}"));
        db.append(
            turn,
            vec![assistant(&format!("t{n}"))],
            &[],
            Some(&usage(100, 10, "m")),
        )
        .unwrap();
        db.finish(turn, None).unwrap();
    }
    let read = Connection::open(&path).unwrap();
    let nodes = || -> i64 {
        read.query_row("SELECT count(*) FROM nodes", [], |r| r.get(0))
            .unwrap()
    };
    let before = nodes();
    let head = db.inspect("Bob").unwrap().head;
    let custom = Default::default();
    let settings = db.inspect("Bob").unwrap().settings;
    let limits = (
        settings.context_bytes() as i64,
        settings.context_items() as i64,
    );
    let reclaim = |db: &mut Database| {
        let mut at = Reclaim::default();
        while let Some(next) = db.switch_reclaim(at).unwrap() {
            at = next;
        }
    };
    // Let go after a page: what it wrote goes, and the bot is as it was.
    let mut pieces = db
        .switch_begin("Bob", None, Family::Anthropic, &custom, limits)
        .unwrap()
        .unwrap();
    assert!(!db.switch_piece(&mut pieces).unwrap());
    assert!(!db.switch_piece(&mut pieces).unwrap());
    assert!(nodes() > before + 512);
    assert_eq!(
        db.switch_begin("Bob", None, Family::Anthropic, &custom, limits)
            .err()
            .unwrap()
            .code,
        "bot_busy"
    );
    assert_eq!(db.delete_bot("Bob").unwrap_err().code, "bot_busy");
    // Let go, the bot is free at once, and what it wrote is freed a page
    // at a time.
    assert!(db.switch_release(pieces.bot_id()).unwrap());
    assert!(db.switch_reclaim(Reclaim::default()).unwrap().is_some());
    assert!(nodes() > before);
    reclaim(&mut db);
    assert_eq!(nodes(), before);
    assert_eq!(db.inspect("Bob").unwrap().head, head);
    let claude = Switch {
        provider: "anthropic",
        model: "synthetic-claude",
        effort: None,
        family: Family::Anthropic,
        custom: Default::default(),
    };
    // Written for tools the change no longer shows as custom, it is
    // refused as stale, and nothing moves.
    let other: std::collections::HashSet<String> = ["apply_patch".to_owned()].into();
    let mut pieces = db
        .switch_begin("Bob", None, Family::Anthropic, &other, limits)
        .unwrap()
        .unwrap();
    while !db.switch_piece(&mut pieces).unwrap() {}
    assert_eq!(
        db.switch_family("Bob", None, &claude, Some(pieces))
            .unwrap_err()
            .code,
        "switch_stale"
    );
    assert_eq!(db.inspect("Bob").unwrap().head, head);
    assert!(
        db.switch_release(db.inspect("Bob").unwrap().bot_id)
            .unwrap()
    );
    reclaim(&mut db);
    assert_eq!(nodes(), before);
    // Taken: a turn sent while it translates waits, then runs in the new
    // family, on the history the pages wrote. Translated for the smaller
    // window the same change gives, which it takes before it switches.
    let mut pieces = db
        .switch_begin("Bob", None, Family::Anthropic, &custom, (limits.0, 100))
        .unwrap()
        .unwrap();
    let waiting = begun(&mut db, "Bob", "r2");
    assert_eq!(
        db.start(waiting, allow_provider).unwrap_err().code,
        "bot_busy"
    );
    let mut pages = 1;
    while !db.switch_piece(&mut pieces).unwrap() {
        pages += 1;
    }
    assert_eq!(pages, 3);
    let written = nodes() - before;
    let mut smaller = db.inspect("Bob").unwrap().settings.clone();
    smaller.context_items = Some(100);
    db.set_settings("Bob", None, &["context_items".to_owned()], &smaller)
        .unwrap();
    let switched = db
        .switch_family("Bob", None, &claude, Some(pieces))
        .unwrap()
        .unwrap();
    assert_eq!(switched["translated"], json!(written));
    assert_eq!(nodes() - before, written);
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(bob.family, "anthropic");
    let crossed: Vec<String> = read
        .prepare(
            "WITH RECURSIVE chain(id,parent) AS (
                SELECT id,parent FROM nodes WHERE id=?1
                UNION ALL SELECT n.id,n.parent FROM nodes n JOIN chain c ON n.id=c.parent)
             SELECT n.item FROM chain c JOIN nodes n ON n.id=c.id ORDER BY n.depth",
        )
        .unwrap()
        .query_map([bob.head.unwrap()], |r| r.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|item| {
            let item: Value = serde_json::from_slice(&item.unwrap()).unwrap();
            item["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|text| text.starts_with('m'))
        .collect();
    assert_eq!(crossed, texts);
    assert!(db.inspect("Bob").unwrap().settings.context_items() == 100);
    // Each closed point the original had, its copy has too.
    let closed = |of: &str| -> i64 {
        read.query_row(
            &format!("SELECT count(*) FROM checkpoints WHERE bot='Bob' AND head IN (SELECT {of} FROM translated)"),
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(closed("source") >= 21, "{}", closed("source"));
    assert!(closed("node") >= closed("source"));
    db.start(waiting, allow_provider).unwrap();
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_search_result_written_as_words_reads_through_its_handle_after_a_switch_and_a_fork() {
    let path =
        std::env::temp_dir().join(format!("agent-words-result-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    let item = |value: Value| -> Bytes { serde_json::to_vec(&value).unwrap().into() };
    db.append(
        turn,
        vec![
            item(
                json!({"type":"function_call","namespace":"web","name":"run",
                "call_id":"s1","arguments":"{\"q\":\"rust\"}"}),
            ),
            item(json!({"type":"function_call_output","call_id":"s1",
                "output":"first line\nsecond line\nthird line"})),
            assistant("found"),
        ],
        &[],
        Some(&usage(100, 10, "m")),
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    let read = Connection::open(&path).unwrap();
    let output: i64 = read
        .query_row(
            "SELECT id FROM nodes WHERE CAST(item AS TEXT) LIKE '%function_call_output%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.switch_family(
        "Bob",
        None,
        &Switch {
            provider: "anthropic",
            model: "synthetic-claude",
            effort: None,
            family: Family::Anthropic,
            custom: Default::default(),
        },
        None,
    )
    .unwrap()
    .unwrap();
    let words: i64 = read
        .query_row(
            "SELECT node FROM translated WHERE source=?",
            [output],
            |r| r.get(0),
        )
        .unwrap();
    let text: Vec<u8> = read
        .query_row("SELECT item FROM nodes WHERE id=?", [words], |r| r.get(0))
        .unwrap();
    let text: Value = serde_json::from_slice(&text).unwrap();
    assert_eq!(text["content"][0]["type"], "text", "{text}");
    let lines = db
        .result_lines("Bob", words, 2, 2, false, usize::MAX)
        .unwrap();
    assert!(lines.contains("second line"), "{lines}");
    assert!(lines.contains("third line"), "{lines}");
    assert!(!lines.contains("first line"), "{lines}");
    // A fork keeps reading it after the original is gone.
    db.fork("Bob", "Cy", Fork::default()).unwrap();
    db.delete_bot("Bob").unwrap();
    let gone: i64 = read
        .query_row("SELECT count(*) FROM nodes WHERE id=?", [output], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(gone, 0);
    let lines = db
        .result_lines("Cy", words, 2, 2, false, usize::MAX)
        .unwrap();
    assert!(lines.contains("second line"), "{lines}");
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_small_bot_is_deleted_in_one_piece_and_a_large_one_in_several() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 0..3 {
        converse(&mut db, "Bob", n);
    }
    db.fork(
        "Bob",
        "Bob.copy",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    converse(&mut db, "Bob.copy", 3);
    // A throwaway copy, one turn of its own: records, turn rows, nodes and
    // the bot in the job that starts the deletion, with nothing for
    // `switch_reclaim` to look at.
    let (copy, piece) = db.start_delete_bot("Bob.copy", 4).unwrap();
    assert_eq!(piece["done"], true, "{piece}");
    assert_eq!(piece["reclaim"], false, "{piece}");
    assert_eq!(piece["turns"], 1, "{piece}");
    assert!(piece["events"].as_i64().unwrap() > 0, "{piece}");
    assert!(piece["nodes"].as_i64().unwrap() > 0, "{piece}");
    assert_eq!(db.inspect("Bob.copy").unwrap_err().code, "bot_not_found");
    assert!(db.gone("Bob.copy", copy).unwrap());
    // Its source keeps the shared history.
    assert_eq!(stored(&mut db, "Bob").len(), 6);
    // A bot with a piece of turns or more still goes a piece at a time.
    converse(&mut db, "Bob", 4);
    let (id, mut piece) = db.start_delete_bot("Bob", 4).unwrap();
    assert_eq!(piece["done"], false, "{piece}");
    let mut pieces = 1;
    while piece["done"] != true {
        piece = db.delete_bot_piece("Bob", id, None, 4).unwrap();
        pieces += 1;
    }
    assert!(pieces >= 2, "{pieces}");
    assert_eq!(piece["reclaim"], false, "{piece}");
    assert_eq!(db.inspect("Bob").unwrap_err().code, "bot_not_found");
}

#[test]
fn a_deletion_takes_its_switch_rows_a_page_at_a_time() {
    let path =
        std::env::temp_dir().join(format!("agent-switch-rows-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let to = |family, provider, model| Switch {
        provider,
        model,
        effort: None,
        family,
        custom: Default::default(),
    };
    for _ in 0..10 {
        db.switch_family(
            "Bob",
            None,
            &to(Family::Anthropic, "anthropic", "synthetic-claude"),
            None,
        )
        .unwrap()
        .unwrap();
        db.switch_family(
            "Bob",
            None,
            &to(Family::Responses, "openai", "synthetic-model"),
            None,
        )
        .unwrap()
        .unwrap();
    }
    let read = Connection::open(&path).unwrap();
    let rows = || -> i64 {
        read.query_row("SELECT count(*) FROM switches", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(rows(), 20);
    let (id, mut piece) = db.start_delete_bot("Bob", 4).unwrap();
    let mut pieces = 1;
    while piece["done"] != true {
        piece = db.delete_bot_piece("Bob", id, None, 4).unwrap();
        pieces += 1;
    }
    assert!(pieces >= 5, "{pieces}");
    assert_eq!(rows(), 0);
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_way_back_starts_where_the_other_models_window_did_and_copies_keep_their_times() {
    let path = std::env::temp_dir().join(format!(
        "agent-switch-back-window-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut small = db.inspect("Bob").unwrap().settings.clone();
    small.context_items = Some(6);
    db.set_settings("Bob", None, &["context_items".to_owned()], &small)
        .unwrap();
    let turn = begun(&mut db, "Bob", "r0");
    db.append(turn, vec![assistant("a")], &[], Some(&usage(100, 10, "m")))
        .unwrap();
    db.finish(turn, None).unwrap();
    let left = db.inspect("Bob").unwrap().head.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let to = |family, provider, model| Switch {
        provider,
        model,
        effort: None,
        family,
        custom: Default::default(),
    };
    db.switch_family(
        "Bob",
        None,
        &to(Family::Anthropic, "anthropic", "synthetic-claude"),
        None,
    )
    .unwrap()
    .unwrap();
    let read = Connection::open(&path).unwrap();
    // Each copy was written when its source was.
    let (copies, moved): (i64, i64) = read
        .query_row(
            "SELECT count(*),COALESCE(SUM(n.written_ms IS NOT s.written_ms),0)
             FROM translated t JOIN nodes n ON n.id=t.node JOIN nodes s ON s.id=t.source",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(copies >= 2, "{copies}");
    assert_eq!(moved, 0);
    // Many turns on the other side, then back: the window starts where the
    // other model's did, not where it was when it left.
    for n in 0..20 {
        let turn = begun(&mut db, "Bob", &format!("r{}", n + 1));
        let reply = serde_json::to_vec(
            &json!({"role":"assistant","content":[{"type":"text","text":format!("b{n}")}]}),
        )
        .unwrap()
        .into();
        db.append(turn, vec![reply], &[], Some(&usage(100, 10, "m")))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    db.switch_family(
        "Bob",
        None,
        &to(Family::Responses, "openai", "synthetic-model"),
        None,
    )
    .unwrap()
    .unwrap();
    let head = db.inspect("Bob").unwrap().head.unwrap();
    let (start, start_depth, head_depth): (i64, i64, i64) = read
        .query_row(
            "SELECT b.context_start,s.depth,h.depth FROM bots b JOIN nodes s ON s.id=b.context_start
             JOIN nodes h ON h.id=b.head WHERE b.name='Bob'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert!(start > left, "{start} {left}");
    assert!(head_depth - start_depth < 8, "{head_depth} {start_depth}");
    assert!(
        db.window("Bob", 1 << 30, 6)
            .unwrap()
            .is_some_and(|w| w.ids.len() <= 6)
    );
    assert!(head > left);
    drop(read);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_reclaim_sweeps_again_once_a_later_branch_lets_go_of_an_earlier_one() {
    let path =
        std::env::temp_dir().join(format!("agent-switch-sweep-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    for name in ["X", "Y"] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
        let turn = begun(&mut db, name, "r1");
        db.append(turn, vec![assistant("a")], &[], Some(&usage(100, 10, "m")))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    let x = db.inspect("X").unwrap().head.unwrap();
    let y = db.inspect("Y").unwrap().head.unwrap();
    // Two branches no bot owns, the later one's summary made on the
    // earlier one's: the earlier is held until the later is freed.
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(&format!(
        "UPDATE bots SET head=NULL,context_start=NULL,work_read=NULL;
         UPDATE messages SET node=NULL;
         DELETE FROM checkpoints;
         INSERT INTO compactions(node,previous,cut,summary,prompts,covered_from,covered_to)
            VALUES ({x},NULL,{x},'s','[]',0,0),({y},{x},{y},'s','[]',0,0);
         INSERT INTO switches(bot_id,node,root,first,left,back,from_provider,from_family,from_model,
            to_provider,to_family,to_model,state,at_ms)
            VALUES (NULL,{x},NULL,{x},{x},0,'openai','responses','m','anthropic','anthropic','c','{{}}',0),
                   (NULL,{y},NULL,{y},{y},0,'openai','responses','m','anthropic','anthropic','c','{{}}',0);"
    ))
    .unwrap();
    let count = |sql: &str| -> i64 { raw.query_row(sql, [], |r| r.get(0)).unwrap() };
    let nodes = count("SELECT count(*) FROM nodes");
    let mut at = Reclaim::default();
    while let Some(next) = db.switch_reclaim(at).unwrap() {
        at = next;
    }
    assert_eq!(count("SELECT count(*) FROM switches"), 0);
    assert_eq!(count("SELECT count(*) FROM compactions"), 0);
    assert_eq!(count("SELECT count(*) FROM nodes"), nodes - 4);
    drop(raw);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn what_was_read_moves_with_the_history_to_the_other_family_and_back() {
    let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = begun(&mut db, "Bob", "r1");
    db.append(turn, vec![assistant("a")], &[], Some(&usage(100, 10, "m")))
        .unwrap();
    db.finish(turn, None).unwrap();
    let left = db.inspect("Bob").unwrap();
    assert_eq!(left.work.read, left.head);
    let to = |family, provider, model| Switch {
        provider,
        model,
        effort: None,
        family,
        custom: Default::default(),
    };
    let claude = to(Family::Anthropic, "anthropic", "synthetic-claude");
    let back = to(Family::Responses, "openai", "synthetic-model");
    // Everything read was translated: its copy is read, and the next call
    // sends nothing new.
    db.switch_family("Bob", None, &claude, None)
        .unwrap()
        .unwrap();
    let moved = db.inspect("Bob").unwrap();
    assert_ne!(moved.head, left.head);
    assert_eq!(moved.work.read, moved.head);
    // Straight back: the branch it left, read as it was.
    db.switch_family("Bob", None, &back, None).unwrap().unwrap();
    let home = db.inspect("Bob").unwrap();
    assert_eq!((home.head, home.work.read), (left.head, left.head));
    // What the other model read and added comes back read.
    db.switch_family("Bob", None, &claude, None)
        .unwrap()
        .unwrap();
    let turn = begun(&mut db, "Bob", "r2");
    let reply =
        serde_json::to_vec(&json!({"role":"assistant","content":[{"type":"text","text":"b"}]}))
            .unwrap()
            .into();
    db.append(turn, vec![reply], &[], Some(&usage(100, 10, "m")))
        .unwrap();
    db.finish(turn, None).unwrap();
    db.switch_family("Bob", None, &back, None).unwrap().unwrap();
    let home = db.inspect("Bob").unwrap();
    assert!(home.head > left.head);
    assert_eq!(home.work.read, home.head);
}

#[test]
fn a_turn_that_completes_on_a_limits_last_call_names_the_limit() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    // Its last call went without tool calls for the turn's budget, and the
    // turn completed on its reply: it ended at that budget, not failing.
    let turn = begun(&mut db, "Bob", "r1");
    db.append_under(
        turn,
        vec![assistant("done so far")],
        &[],
        Some(&usage(100, 10, "m")),
        &Default::default(),
        Some(Limit::TurnBudget),
        110,
        None,
    )
    .unwrap();
    let ended = db.finish(turn, None).unwrap();
    let data = &ended.last().unwrap()["data"];
    assert_eq!(
        (&data["status"], &data["limit"]),
        (&json!("completed"), &json!("turn_budget"))
    );
    let row = &db.turns("Bob", 0, None, 8, false).unwrap()["turns"][0];
    assert_eq!(
        (&row["status"], &row["limit"]),
        (&json!("completed"), &json!("turn_budget"))
    );
    // One whose limited call was followed by another, or that did not
    // complete, names none.
    let limited = |db: &mut Database, turn, limit| {
        db.append_under(
            turn,
            vec![assistant("x")],
            &[],
            None,
            &Default::default(),
            limit,
            0,
            None,
        )
        .unwrap();
    };
    let turn = begun(&mut db, "Bob", "r2");
    limited(&mut db, turn, Some(Limit::Rounds));
    limited(&mut db, turn, None);
    db.finish(turn, None).unwrap();
    let turn = begun(&mut db, "Bob", "r3");
    limited(&mut db, turn, Some(Limit::Budget));
    let ended = db
        .finish(turn, Some(&Error::new("provider_incomplete")))
        .unwrap();
    assert!(ended.last().unwrap()["data"].get("limit").is_none());
    let rows = db.turns("Bob", 0, None, 8, false).unwrap();
    for row in &rows["turns"].as_array().unwrap()[1..] {
        assert!(row.get("limit").is_none(), "{row}");
    }
}

#[test]
fn schema_79_counts_on_from_usage_and_reads_through_a_history() {
    let path =
        std::env::temp_dir().join(format!("agent-schema79-work-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let mut capped = binding();
        capped.budget_tokens = Some(1000);
        db.create("Bob", Some("/synthetic"), capped).unwrap();
        db.create("New", Some("/synthetic"), binding()).unwrap();
        let turn = begun(&mut db, "Bob", "r1");
        db.append(turn, vec![assistant("a")], &[], Some(&usage(500, 10, "m")))
            .unwrap();
        turn
    };
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN work; ALTER TABLE bots DROP COLUMN work_read;
             ALTER TABLE turns DROP COLUMN work;
             ALTER TABLE turns DROP COLUMN limited; ALTER TABLE bots DROP COLUMN budget_counts;
             ALTER TABLE turns DROP COLUMN budget_counts; PRAGMA user_version=79;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // What was counted stays counted, for the bot and its turn.
    assert_eq!(db.inspect("Bob").unwrap().work.used, 510);
    let row = &db.turns("Bob", 0, None, 8, false).unwrap()["turns"][0];
    assert_eq!(
        (row["turn"].as_i64(), row["work_tokens"].as_i64()),
        (Some(turn), Some(510))
    );
    // Its history is read through its head: what joins it is new.
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(bob.work.read, bob.head);
    assert!(bob.head.is_some());
    // A bot with no history has everything to send.
    let fresh = begun(&mut db, "New", "n1");
    db.append(fresh, vec![assistant("d")], &[], Some(&usage(40, 10, "m")))
        .unwrap();
    assert_eq!(db.inspect("New").unwrap().work.used, 50);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn tool_selection_migration_rejects_unknown_policy_without_changing_data() {
    let path =
        std::env::temp_dir().join(format!("agent-tool-migrate-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
    }
    let conn = Connection::open(&path).unwrap();
    conn.older("ALTER TABLE bots DROP COLUMN tools; PRAGMA user_version=17;")
        .unwrap();
    let nodes: Vec<(i64, Vec<u8>)> = conn
        .prepare("SELECT id,item FROM nodes ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        Database::initialize(conn).err().unwrap().code,
        "store_migration_tools_unknown"
    );
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
            .unwrap(),
        17
    );
    assert!(
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bots') WHERE name='tools')",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    assert_eq!(
        conn.query_row("SELECT name FROM bots", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "Bob"
    );
    let retained: Vec<(i64, Vec<u8>)> = conn
        .prepare("SELECT id,item FROM nodes ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(retained, nodes);
    drop(conn);
    std::fs::remove_file(path).unwrap();

    // No existing bot means there is no policy to invent.
    let path = std::env::temp_dir().join(format!(
        "agent-empty-tool-migrate-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.older("ALTER TABLE bots DROP COLUMN tools; PRAGMA user_version=17;")
        .unwrap();
    let mut db = Database::initialize(conn).unwrap();
    let tools = vec!["echo".to_owned()];
    db.create(
        "New",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            compaction_instructions: None,
            compaction_model: None,
            fallback: None,
            gate: None,
            ..binding()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("New").unwrap().tools, tools);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn stores_carry_a_schema_version_and_migrate_older_ones_forward() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE bots(name TEXT PRIMARY KEY)")
        .unwrap();
    assert_eq!(
        Database::initialize(conn).err().unwrap().code,
        "store_schema_unsupported"
    );
    let conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "user_version", Database::SCHEMA + 1)
        .unwrap();
    assert_eq!(
        Database::initialize(conn).err().unwrap().code,
        "store_schema_newer"
    );
    // A fresh store carries the version, read back from its file.
    let fresh = std::env::temp_dir().join(format!("agent-fresh-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&fresh);
    drop(Database::initialize(Connection::open(&fresh).unwrap()).unwrap());
    let version: i32 = Connection::open(&fresh)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", fresh.display()));
    }
    // A version-6 store (no turn ordinals) is migrated forward at open:
    // ordinals are rebuilt from the accepted events, so windows and history
    // reads work on the old data.
    let path = std::env::temp_dir().join(format!("agent-migrate-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=3 {
            converse(&mut db, "Bob", n);
        }
        db.fork(
            "Bob",
            "branch",
            Fork {
                workspace: Some("/synthetic"),
                ..Fork::default()
            },
        )
        .unwrap();
        converse(&mut db, "branch", 4);
        converse(&mut db, "Bob", 5);
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "DROP TABLE retained_turns;
             DROP TABLE node_sequence; DROP TABLE turn_sequence; DROP INDEX nodes_turn_seq; DROP INDEX nodes_turn; DROP INDEX nodes_parent; DROP INDEX bots_head;
             DROP INDEX bots_context_start; ALTER TABLE bots DROP COLUMN pruned_cursor;
             ALTER TABLE nodes DROP COLUMN turn; ALTER TABLE nodes DROP COLUMN turn_seq;
             ALTER TABLE bots DROP COLUMN context_start;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 6).unwrap();
    }
    // A late malformed event must roll back earlier streamed backfill as well
    // as the DDL, so repairing that event permits a clean retry.
    let conn = Connection::open(&path).unwrap();
    let (event, saved): (i64, String) = conn
        .query_row(
            "SELECT id,data FROM events WHERE kind='accepted' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    conn.execute("UPDATE events SET data='{}' WHERE id=?", [event])
        .unwrap();
    assert_eq!(
        Database::initialize(conn).err().unwrap().code,
        "store_migration_invalid_event"
    );
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
            .unwrap(),
        6
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM pragma_table_info('nodes') WHERE name='turn_seq'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    conn.execute(
        "UPDATE events SET data=? WHERE id=?",
        rusqlite::params![saved, event],
    )
    .unwrap();
    drop(conn);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(
        db.history_read("Bob", 3, 0, 1024).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("r3")
    );
    assert!(
        db.history_read("branch", 4, 0, 1024).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p4")
    );
    assert!(
        db.history_read("Bob", 4, 0, 1024).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p5")
    );
    let window = db.window("branch", i64::MAX, 3).unwrap().unwrap();
    assert_eq!((window.omitted_items, window.omitted_turns), (6, 3));
    drop(db);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(path.with_file_name(format!(
            "{}{suffix}",
            path.file_name().unwrap().to_string_lossy()
        )));
    }
}

#[test]
fn creation_and_fork_reject_incomplete_deleted_and_reused_creator_identities() {
    let mut db = db();
    let (creator, _) = db.create("Creator", Some("/synthetic"), binding()).unwrap();
    db.create("Source", Some("/synthetic"), binding()).unwrap();
    for reused in [false, true] {
        db.delete_bot("Creator").unwrap();
        if reused {
            db.create("Creator", Some("/synthetic"), binding()).unwrap();
        }
        for (name, id, code) in [
            (Some("Creator"), Some(creator.bot_id), "creator_not_found"),
            (Some("Creator"), None, "creator_identity_required"),
            (None, Some(creator.bot_id), "creator_identity_required"),
        ] {
            let before = db.list(None, 64, None, false, None, false, None).unwrap();
            let mut b = binding();
            b.created_by = name;
            b.created_by_id = id;
            assert_eq!(
                db.create("Child", Some("/synthetic"), b).unwrap_err().code,
                code
            );
            assert_eq!(
                db.fork(
                    "Source",
                    "Child",
                    Fork {
                        created_by: name,
                        created_by_id: id,
                        ..Fork::default()
                    }
                )
                .unwrap_err()
                .code,
                code
            );
            assert_eq!(
                db.list(None, 64, None, false, None, false, None).unwrap(),
                before
            );
        }
        if !reused {
            db.create("Creator", Some("/synthetic"), binding()).unwrap();
        }
    }
}

#[test]
fn a_bot_is_made_no_deeper_below_the_start_of_its_line_than_the_bound() {
    let mut db = db();
    db.set_max_depth(Some(2));
    let by = |name: &'static str, bot: &Bot| {
        let mut b = binding();
        b.created_by = Some(name);
        b.created_by_id = Some(bot.bot_id);
        b
    };
    let fork_by = |name: &'static str, bot: &Bot| Fork {
        created_by: Some(name),
        created_by_id: Some(bot.bot_id),
        ..Fork::default()
    };
    // No creator starts a line; each bot another makes is one below it.
    let (lead, event) = db.create("Lead", Some("/synthetic"), binding()).unwrap();
    assert_eq!(
        (lead.depth, &event.unwrap()["data"]["depth"]),
        (0, &json!(0))
    );
    let (task, _) = db
        .create("Task", Some("/synthetic"), by("Lead", &lead))
        .unwrap();
    let (helper, _) = db
        .create("Helper", Some("/synthetic"), by("Task", &task))
        .unwrap();
    assert_eq!((task.depth, helper.depth), (1, 2));
    // Past the bound, a typed refusal with the facts, and nothing made.
    let before = db.list(None, 64, None, false, None, false, None).unwrap();
    let refused = db
        .create("Deeper", Some("/synthetic"), by("Helper", &helper))
        .unwrap_err();
    assert_eq!(refused.code, "depth_limit");
    assert_eq!(
        refused.detail.as_deref(),
        Some("Deeper would be 3 generations below the bot that starts its line; max_depth is 2")
    );
    let facts = refused.facts.as_deref().unwrap();
    assert_eq!(
        (&facts["depth"], &facts["max_depth"]),
        (&json!(3), &json!(2))
    );
    assert_eq!(
        db.list(None, 64, None, false, None, false, None).unwrap(),
        before
    );
    // A fork another makes is one below its maker, wherever its source is:
    // a bot at the bound can't fork its way back up.
    let refused = db
        .fork("Lead", "Up", fork_by("Helper", &helper))
        .unwrap_err();
    assert_eq!(refused.code, "depth_limit");
    let (twin, _) = db.fork("Helper", "Twin", fork_by("Lead", &lead)).unwrap();
    assert_eq!(twin.depth, 1);
    // One its source makes, a side copy, stands where its source does.
    let (copy, event) = db
        .fork("Helper", "Copy", fork_by("Helper", &helper))
        .unwrap();
    assert_eq!(
        (copy.depth, &event.unwrap()["data"]["depth"]),
        (2, &json!(2))
    );
    // One no bot makes starts a line.
    let (theirs, _) = db.fork("Helper", "Theirs", Fork::default()).unwrap();
    assert_eq!(theirs.depth, 0);
    // A bot made to start a line is at 0 though another made it.
    let mut fresh = by("Helper", &helper);
    fresh.starts_line = true;
    let (fresh, _) = db.create("Fresh", Some("/synthetic"), fresh).unwrap();
    assert_eq!((fresh.depth, fresh.created_by_id), (0, Some(helper.bot_id)));
    db.create("Below", Some("/synthetic"), by("Fresh", &fresh))
        .unwrap();
    // Listed and inspected with it.
    let listed = db.list(None, 64, None, false, None, false, None).unwrap();
    let depth_of = |name: &str| {
        (listed["bots"].as_array().unwrap().iter())
            .find(|bot| bot["name"] == name)
            .map(|bot| bot["depth"].clone())
    };
    assert_eq!(depth_of("Helper"), Some(json!(2)));
    assert_eq!(depth_of("Below"), Some(json!(1)));
    assert_eq!(db.inspect("Below").unwrap().depth, 1);
    // A keyed creation resent answers as before, whatever the bound is
    // now, and one that names another mark is another request.
    let keyed = |starts_line: bool| Binding {
        request_id: Some("k"),
        starts_line,
        ..by("Task", &task)
    };
    db.create("Keyed", Some("/synthetic"), keyed(false))
        .unwrap();
    db.set_max_depth(Some(1));
    assert_eq!(
        db.create("Keyed", Some("/synthetic"), keyed(false))
            .unwrap()
            .1,
        None
    );
    assert_eq!(
        db.create("Keyed", Some("/synthetic"), keyed(true))
            .unwrap_err()
            .code,
        "idempotency_conflict"
    );
    // With no bound, any depth.
    db.set_max_depth(None);
    db.create("Deeper", Some("/synthetic"), by("Helper", &helper))
        .unwrap();
}

#[test]
fn lineage_pins_the_creator_identity_so_a_reused_name_is_a_stranger() {
    let mut db = db();
    let (first_a, _) = db.create("A", Some("/synthetic"), binding()).unwrap();
    let mut by_a = binding();
    by_a.created_by = Some("A");
    by_a.created_by_id = Some(first_a.bot_id);
    let (b, _) = db.create("B", Some("/synthetic"), by_a).unwrap();
    assert_eq!(b.created_by_id, Some(first_a.bot_id));
    db.delete_bot("A").unwrap();
    let (second_a, _) = db.create("A", Some("/synthetic"), binding()).unwrap();
    assert_ne!(second_a.bot_id, first_a.bot_id);
    let b = db.inspect("B").unwrap();
    assert_eq!(b.created_by.as_deref(), Some("A"));
    assert_eq!(
        b.created_by_id,
        Some(first_a.bot_id),
        "B still names the A that made it"
    );
    let page = db.list(None, 64, None, false, None, false, None).unwrap();
    let listed = page["bots"].as_array().unwrap();
    let b_row = listed.iter().find(|r| r["name"] == "B").unwrap();
    assert_eq!(b_row["created_by_id"], first_a.bot_id);
    assert_ne!(b_row["created_by_id"], second_a.bot_id);
}

#[test]
fn fork_lineage_pages_are_bounded_and_survive_source_deletion() {
    let mut db = db();
    db.create("source", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "source",
            "r1",
            "prompt",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("answer")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    let checkpoint = db.inspect("source").unwrap().head.unwrap();
    db.fork("source", "branch", Fork::default()).unwrap();
    let later = db
        .begin(
            "source",
            "r2",
            "later",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(later, vec![assistant("later answer")], &[], None)
        .unwrap();
    db.finish(later, None).unwrap();
    let unrelated = db.inspect("source").unwrap().head.unwrap();
    assert!(
        db.history_nodes("branch", Some(unrelated), 1, None, false)
            .is_err()
    );
    assert!(db.history_nodes("branch", None, 0, None, false).is_err());
    assert!(db.history_nodes("branch", None, 401, None, false).is_err());
    db.delete_bot("source").unwrap();
    let first = db
        .history_nodes("branch", Some(checkpoint), 1, None, false)
        .unwrap();
    assert_eq!(first["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(first["nodes"][0]["node"], checkpoint);
    assert_eq!(first["nodes"][0]["turn"], turn);
    let older = first["next_from"].as_i64().unwrap();
    let forward = db
        .history_nodes("branch", Some(checkpoint), 1, Some(older), true)
        .unwrap();
    assert_eq!(forward["nodes"][0]["node"], older);
    assert_eq!(forward["nodes"][0]["turn"], turn);
    let forward = db
        .history_nodes(
            "branch",
            Some(checkpoint),
            1,
            forward["next_newer"].as_i64(),
            true,
        )
        .unwrap();
    assert_eq!(forward["nodes"][0]["node"], checkpoint);
    assert!(forward["next_newer"].is_null());
    let second = db
        .history_nodes("branch", Some(older), 1, None, false)
        .unwrap();
    assert_eq!(second["nodes"][0]["node"], older);
    assert_eq!(second["nodes"][0]["turn"], turn);
    assert!(second["next_from"].is_null());
    assert_eq!(read_item(&db, "branch", older).unwrap()["role"], "user");
    db.create("empty", None, binding()).unwrap();
    assert_eq!(
        db.history_nodes("empty", None, 10, None, false).unwrap()["nodes"],
        json!([])
    );
}

#[test]
fn fork_events_publish_the_persisted_workspace() {
    let mut db = db();
    db.create("source", Some("/source"), binding()).unwrap();
    // A fork without a folder of its own starts in its source's.
    for (name, workspace, kept) in [
        ("default", None, "/source"),
        ("explicit", Some("/branch"), "/branch"),
    ] {
        let (fork, event) = db
            .fork(
                "source",
                name,
                Fork {
                    workspace,
                    ..Fork::default()
                },
            )
            .unwrap();
        let event = event.unwrap();
        assert_eq!(fork.workspace.as_deref(), Some(kept));
        assert_eq!(event["data"]["workspace"], json!(kept));
        let replay = db.events(name, 0, 10).unwrap();
        assert_eq!(replay["events"][0]["data"]["workspace"], json!(kept));
    }
}

#[test]
fn forks_keep_the_binding_and_instructions_and_record_a_creator() {
    let mut db = db();
    let mut created = binding();
    created.instructions = "first text";
    let (parent, _) = db.create("Parent", Some("/synthetic"), binding()).unwrap();
    created.created_by = Some("Parent");
    created.created_by_id = Some(parent.bot_id);
    let (bot, event) = db.create("Bob", Some("/synthetic"), created).unwrap();
    let event = event.unwrap();
    assert_eq!(bot.created_by.as_deref(), Some("Parent"));
    assert_eq!(event["data"]["created_by"], "Parent");
    // The event carries the validated creator identity.
    assert_eq!(bot.created_by_id, Some(parent.bot_id));
    assert_eq!(event["data"]["status"], "idle");
    assert_eq!(event["data"]["provider"], "openai");
    assert_eq!(event["data"]["workspace"], "/synthetic");
    // A fork keeps the source's text and names its own creator.
    let (same, _) = db
        .fork(
            "Bob",
            "same",
            Fork {
                created_by: Some("Bob"),
                created_by_id: Some(bot.bot_id),
                ..Fork::default()
            },
        )
        .unwrap();
    assert_eq!(same.instructions, "first text");
    assert_eq!(same.created_by.as_deref(), Some("Bob"));
    assert_eq!(
        same.created_by_id,
        Some(bot.bot_id),
        "the creator's identity, not its name"
    );
    // Without a creator the fork records none; the source is untouched.
    let (changed, forked) = db.fork("Bob", "changed", Fork::default()).unwrap();
    assert_eq!(changed.instructions, "first text");
    assert_eq!(changed.created_by, None);
    assert_eq!(
        forked.unwrap()["data"]["created_by"],
        serde_json::Value::Null
    );
    assert_eq!(db.inspect("Bob").unwrap().instructions, "first text");
    // Listing carries the creator; a fork keeps the model and tools.
    let page = db.list(None, 64, None, false, None, false, None).unwrap();
    let listed: Vec<(&str, Option<&str>)> = page["bots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["name"].as_str().unwrap(), b["created_by"].as_str()))
        .collect();
    assert_eq!(
        listed,
        vec![
            ("Bob", Some("Parent")),
            ("Parent", None),
            ("changed", None),
            ("same", Some("Bob"))
        ]
    );
    assert_eq!(changed.model, bot.model);
}

#[test]
fn forks_start_at_any_answered_message_and_default_to_the_head() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        custom: false,
        name: "echo".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    let call_item: Bytes = serde_json::to_vec(&json!({"type":"function_call","name":"echo",
        "call_id":"c1","arguments":"{}"}))
    .unwrap()
    .into();
    let planned = db
        .append(
            turn,
            vec![assistant("planning"), call_item],
            std::slice::from_ref(&call),
            None,
        )
        .unwrap();
    let mid = planned[1]["data"]["node"].as_i64().unwrap();
    // Between a planned call and its result there is an unanswered tool call.
    assert_eq!(
        db.fork(
            "Bob",
            "early",
            Fork {
                checkpoint: Some(mid),
                ..Fork::default()
            }
        )
        .unwrap_err()
        .code,
        "fork_point_has_open_tool_calls"
    );
    // While the turn runs, a default fork starts at its newest finished
    // round: before any round finishes, the turn's prompt.
    let (live, forked) = db.fork("Bob", "live", Fork { ..Fork::default() }).unwrap();
    assert_eq!(live.head, Some(mid - 2));
    assert_eq!(forked.unwrap()["data"]["node"], mid - 2);
    db.tool_start(turn, &call, false, false).unwrap();
    let (_, entry) = db.tool_finish(turn, "c1", &result("hi")).unwrap();
    let answered = entry["data"]["node"].as_i64().unwrap();
    let (branch, _) = db
        .fork(
            "Bob",
            "branch",
            Fork {
                checkpoint: Some(answered),
                ..Fork::default()
            },
        )
        .unwrap();
    assert_eq!(branch.head, Some(answered));
    assert_eq!(stored(&mut db, "branch").len(), 4);
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let (tip, _) = db.fork("Bob", "tip", Fork { ..Fork::default() }).unwrap();
    assert_eq!(tip.head, db.inspect("Bob").unwrap().head);
    assert_eq!(stored(&mut db, "tip").len(), 5);
    // Branches are independent of the source and of each other.
    let b = db
        .begin(
            "branch",
            "b",
            "go",
            true,
            &TurnOptions {
                workspace: Some("/synthetic/b".into()),
                model: None,
                effort: None,
                speed: None,
                delivery: Delivery::Reject,
                expected_turn: None,
                from: None,
                origin: None,
                person: None,
                spoken: false,
                quotes: Vec::new(),
                kept: None,
                budget_tokens: None,
                budget_counts: Default::default(),
                images: Vec::new(),
                wait_ms: None,
                output_schema: None,
                fact: false,
                relates_to: None,
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(b, vec![assistant("branch reply")], &[], None)
        .unwrap();
    db.finish(b, None).unwrap();
    assert_eq!(stored(&mut db, "branch").len(), 6);
    assert_eq!(stored(&mut db, "Bob").len(), 5);
    assert_eq!(stored(&mut db, "tip").len(), 5);
    // Historical reads honor the exact fork cut, even after both branches
    // acquire different turns with the same ordinal.
    converse(&mut db, "Bob", 2);
    let branch_first = db.history_read("branch", 1, 0, 65536).unwrap();
    assert_eq!(branch_first["items"], 4);
    assert!(!branch_first["text"].as_str().unwrap().contains("done"));
    assert_eq!(db.history_read("Bob", 1, 0, 65536).unwrap()["items"], 5);
    let branch_second = db.history_read("branch", 2, 0, 65536).unwrap();
    assert_eq!(branch_second["items"], 2);
    assert!(
        branch_second["text"]
            .as_str()
            .unwrap()
            .contains("branch reply")
    );
    assert!(!branch_second["text"].as_str().unwrap().contains("r2"));
    assert!(
        db.history_read("Bob", 2, 0, 65536).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("r2")
    );
    assert_eq!(
        db.history_read("Bob", i64::MAX, 0, 65536).unwrap_err().code,
        "turn_not_in_history"
    );
}

fn call(call_id: &str) -> (Bytes, ToolCall) {
    let item = serde_json::to_vec(&json!({"type":"function_call","name":"echo",
        "call_id":call_id,"arguments":"{}"}))
    .unwrap()
    .into();
    let call = ToolCall {
        custom: false,
        name: "echo".into(),
        call_id: call_id.into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    (item, call)
}
fn head(db: &Database, bot: &str) -> i64 {
    db.inspect(bot).unwrap().head.unwrap()
}
/// The node a default fork of a running bot starts at, read from the fork.
fn fork_point(db: &mut Database, source: &str, name: &str) -> Result<i64> {
    let (fork, _) = db.fork(source, name, Fork::default())?;
    Ok(fork.head.unwrap())
}

#[test]
fn a_running_turn_forks_at_its_newest_finished_round() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = head(&db, "Bob");
    // A busy submission is told what is in the way and which requests get
    // past it, with the same facts for programs.
    let busy = db
        .begin(
            "Bob",
            "r3",
            "ask",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap_err();
    assert_eq!(busy.code, "bot_busy");
    assert_eq!(
        busy.detail.unwrap(),
        format!(
            "turn {turn} is running; submit with delivery \"steer\" and expected_turn {turn} \
             to add this to it, or delivery \"queue\" to run it afterwards; to ask without \
             interrupting, fork this bot and submit to the fork"
        )
    );
    assert_eq!(
        busy.facts.map(|facts| Value::Object(*facts)),
        Some(json!({"running_turn":turn,"fork_point":prompt}))
    );
    assert_eq!(fork_point(&mut db, "Bob", "f0").unwrap(), prompt);

    // Two calls in one round: the round closes only at its last result.
    let ((a_item, a), (b_item, b)) = (call("a"), call("b"));
    db.append(turn, vec![a_item, b_item], &[a.clone(), b.clone()], None)
        .unwrap();
    assert_eq!(fork_point(&mut db, "Bob", "f1").unwrap(), prompt);
    db.tool_start(turn, &a, false, false).unwrap();
    db.tool_finish(turn, "a", &result("one")).unwrap();
    assert_eq!(fork_point(&mut db, "Bob", "f2").unwrap(), prompt);
    db.tool_start(turn, &b, false, false).unwrap();
    db.tool_finish(turn, "b", &result("two")).unwrap();
    let round = head(&db, "Bob");
    assert_eq!(fork_point(&mut db, "Bob", "f3").unwrap(), round);
    // The fork holds the whole round and can run on its own.
    assert_eq!(stored(&mut db, "f3").len(), stored(&mut db, "Bob").len());

    // The next model call is in flight: nothing new is closed yet.
    let (c_item, c) = call("c");
    db.append(
        turn,
        vec![assistant("again"), c_item],
        std::slice::from_ref(&c),
        None,
    )
    .unwrap();
    assert_eq!(fork_point(&mut db, "Bob", "f4").unwrap(), round);

    // Parked on a wait, the turn keeps its closed node.
    db.tool_start(turn, &c, false, false).unwrap();
    db.tool_finish(turn, "c", &result("three")).unwrap();
    let answered = head(&db, "Bob");
    let (w_item, w) = call("w");
    db.append(turn, vec![w_item], std::slice::from_ref(&w), None)
        .unwrap();
    db.tool_start(turn, &w, false, false).unwrap();
    db.suspend(
        turn,
        "w",
        &["Nobody/1".into()],
        None,
        false,
        &[],
        None,
        None,
    )
    .unwrap();
    assert_eq!(fork_point(&mut db, "Bob", "f5").unwrap(), answered);

    // A forking bot's own fork: the round before the running one.
    db.fork("f5", "f5-self", Fork::default()).unwrap();
    assert_eq!(head(&db, "f5-self"), answered);

    // A final answer closes at once; a reasoning item left last does not.
    db.resume(turn).unwrap();
    db.tool_finish(turn, "w", &result("{}")).unwrap();
    let waited = head(&db, "Bob");
    let reasoning: Bytes = serde_json::to_vec(&json!({"type":"reasoning","id":"rs1",
        "encrypted_content":"synthetic","summary":[]}))
    .unwrap()
    .into();
    db.append(turn, vec![reasoning], &[], None).unwrap();
    assert_eq!(fork_point(&mut db, "Bob", "f6").unwrap(), waited);
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    let done = head(&db, "Bob");
    assert_eq!(fork_point(&mut db, "Bob", "f7").unwrap(), done);
    db.finish(turn, None).unwrap();
    // Idle again, a default fork takes the head as before.
    assert_eq!(fork_point(&mut db, "Bob", "f8").unwrap(), done);
}

#[test]
fn a_steer_closes_the_round_it_joins() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, a) = call("a");
    db.append(turn, vec![item], std::slice::from_ref(&a), None)
        .unwrap();
    db.tool_start(turn, &a, false, false).unwrap();
    db.tool_finish(turn, "a", &result("one")).unwrap();
    for n in 0..2 {
        db.begin(
            "Bob",
            &format!("s{n}"),
            &format!("steer {n}"),
            true,
            &TurnOptions {
                delivery: Delivery::Steer,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
    }
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let steered = head(&db, "Bob");
    assert_eq!(fork_point(&mut db, "Bob", "fork").unwrap(), steered);
    let text = serde_json::to_string(&stored(&mut db, "fork")).unwrap();
    assert!(
        text.contains("steer 0") && text.contains("steer 1"),
        "{text}"
    );
}

#[test]
fn a_round_that_reuses_a_call_id_of_its_turn_is_refused_whole() {
    // A model that starts over after a steer may send the first round's call
    // id again; the turn's calls are keyed by id.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, a) = call("a");
    db.append(turn, vec![item], std::slice::from_ref(&a), None)
        .unwrap();
    db.tool_start(turn, &a, false, false).unwrap();
    db.tool_finish(turn, "a", &result("one")).unwrap();
    db.begin(
        "Bob",
        "s",
        "steer",
        true,
        &TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        },
        allow_provider,
    )
    .unwrap();
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let steered = head(&db, "Bob");
    let seen = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .len();
    let (fresh, b) = call("b");
    let (again, a) = call("a");
    let refused = db
        .append(turn, vec![fresh, again], &[b, a], None)
        .unwrap_err();
    assert_eq!(refused.code, "invalid_tool_call_id");
    assert_eq!(head(&db, "Bob"), steered);
    let events = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events, seen);
    // Nothing of the refused round was planned, so its fresh id stays free.
    let (item, b) = call("b");
    db.append(turn, vec![item], std::slice::from_ref(&b), None)
        .unwrap();
}

#[test]
fn a_fork_keeps_its_sources_window_start() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=12 {
        converse(&mut db, "Bob", n);
    }
    // A budget the history has outgrown, so the source's start has moved.
    let window = db.window("Bob", i64::MAX, 12).unwrap().unwrap();
    assert!(window.ids.len() <= 9);
    // It grows again past three quarters, where a fresh start would differ.
    converse(&mut db, "Bob", 13);
    assert!(db.window("Bob", i64::MAX, 12).unwrap().unwrap().ids.len() > 9);
    let turn = db
        .begin(
            "Bob",
            "r14",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let source = db.window("Bob", i64::MAX, 12).unwrap().unwrap();
    db.fork("Bob", "fork", Fork::default()).unwrap();
    let fork = db.window("fork", i64::MAX, 12).unwrap().unwrap();
    assert_eq!(
        fork.ids, source.ids,
        "the fork's request begins where the source's does"
    );
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
}

#[test]
fn a_fork_waits_on_its_own_commands_and_reads_only_delivered_output() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, bg) = call("bg");
    db.append(turn, vec![item], std::slice::from_ref(&bg), None)
        .unwrap();
    db.tool_start(turn, &bg, false, false).unwrap();
    let process = db
        .process_start(turn, "bg", ProcessKind::Background, "")
        .unwrap();
    db.tool_finish(turn, "bg", &result(&format!("proc:{process}")))
        .unwrap();
    // The fork's history holds the handle, but the command is Bob's.
    db.fork("Bob", "early", Fork::default()).unwrap();
    let refused = |db: &Database, bot, id| db.unowned_process(bot, &[id]).unwrap().map(|e| e.code);
    assert_eq!(
        refused(&db, "early", process),
        Some("handle_unavailable".into())
    );
    assert_eq!(refused(&db, "Bob", process), None);
    // A command not started yet could be started by anyone before the wait attaches.
    assert_eq!(
        refused(&db, "Bob", process + 1),
        Some("unknown_handle".into())
    );
    db.process_finish(
        process,
        &json!({"stdout":"large"}),
        false,
        &[("stdout", Retained::Whole(b"synthetic output".to_vec()))],
        &[],
    )
    .unwrap();
    // Its stored output is Bob's, and a branch's only once delivered there.
    assert!(db.artifact_page("Bob", turn, "bg", "stdout", 0, 64).is_ok());
    assert_eq!(
        db.artifact_page("early", turn, "bg", "stdout", 0, 64)
            .unwrap_err()
            .code,
        "turn_not_found"
    );
    let (item, w) = call("w");
    db.append(turn, vec![item], std::slice::from_ref(&w), None)
        .unwrap();
    db.tool_start(turn, &w, false, false).unwrap();
    let (_, entry) = db.tool_finish(turn, "w", &result("{}")).unwrap();
    let delivered = entry["data"]["node"].as_i64().unwrap();
    db.delivered(delivered, &[process]).unwrap();
    db.fork("Bob", "late", Fork::default()).unwrap();
    assert_eq!(head(&db, "late"), delivered);
    assert!(
        db.artifact_page("late", turn, "bg", "stdout", 0, 64)
            .is_ok()
    );
    assert_eq!(
        db.artifact_page("early", turn, "bg", "stdout", 0, 64)
            .unwrap_err()
            .code,
        "turn_not_found"
    );
}

#[test]
fn schema_36_ends_a_turn_in_flight_and_keeps_its_history() {
    let path = std::env::temp_dir().join(format!("agent-closed-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (turn, kept) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        let turn = db
            .begin(
                "Bob",
                "r2",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        // Parked, so the turn is still there when the store opens again.
        let (item, w) = call("w");
        db.append(turn, vec![item], std::slice::from_ref(&w), None)
            .unwrap();
        db.tool_start(turn, &w, false, false).unwrap();
        db.suspend(
            turn,
            "w",
            &["Nobody/1".into()],
            None,
            false,
            &[],
            None,
            None,
        )
        .unwrap();
        (turn, stored(&mut db, "Bob"))
    };
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN closed; ALTER TABLE bots DROP COLUMN open_calls;
             DROP INDEX processes_untold; ALTER TABLE processes DROP COLUMN told;
             ALTER TABLE processes DROP COLUMN delivered; PRAGMA user_version=35;",
        )
        .unwrap();
    // Its closed node cannot be read back, so the upgrade ends the turn
    // rather than guessing, and the bot keeps its whole history.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.turn_status("Bob", turn).unwrap(), "interrupted");
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(
        (bot.status.as_str(), bot.running_turn),
        ("interrupted", None)
    );
    let history = stored(&mut db, "Bob");
    assert_eq!(history[..kept.len()], kept[..]);
    // The parked call is answered, so a default fork starts at the head.
    assert_eq!(history.len(), kept.len() + 1);
    assert_eq!(
        fork_point(&mut db, "Bob", "after").unwrap(),
        head(&db, "Bob")
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn forks_preserve_reasoning_pairs_and_require_every_parallel_result() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin("Bob", "r", "work", true, &TurnOptions::default(), |_, _| {
            Ok(())
        })
        .unwrap()
        .turn;
    let reasoning: Bytes = serde_json::to_vec(&json!({"type":"reasoning",
        "id":"rs_synthetic", "summary":[], "encrypted_content":"synthetic"}))
    .unwrap()
    .into();
    let calls: Vec<ToolCall> = ["c1", "c2"]
        .into_iter()
        .map(|id| ToolCall {
            custom: false,
            name: "echo".into(),
            call_id: id.into(),
            arguments: "{}".into(),
            links: Default::default(),
        })
        .collect();
    let mut items = vec![reasoning.clone()];
    for call in &calls {
        items.push(
            serde_json::to_vec(&json!({"type":"function_call","name":call.name,
            "call_id":call.call_id,"arguments":call.arguments}))
            .unwrap()
            .into(),
        );
    }
    let events = db.append(turn, items, &calls, None).unwrap();
    let reasoning_node = events[0]["data"]["node"].as_i64().unwrap();
    assert_eq!(
        db.fork(
            "Bob",
            "split",
            Fork {
                checkpoint: Some(reasoning_node),
                ..Fork::default()
            }
        )
        .unwrap_err()
        .code,
        "fork_point_splits_reasoning"
    );
    assert!(db.inspect("split").is_err());
    for (index, call) in calls.iter().enumerate() {
        db.tool_start(turn, call, false, false).unwrap();
        let (_, event) = db.tool_finish(turn, &call.call_id, &result("ok")).unwrap();
        let node = event["data"]["node"].as_i64().unwrap();
        if index == 0 {
            assert_eq!(
                db.fork(
                    "Bob",
                    "partial",
                    Fork {
                        checkpoint: Some(node),
                        ..Fork::default()
                    }
                )
                .unwrap_err()
                .code,
                "fork_point_has_open_tool_calls"
            );
        } else {
            db.fork(
                "Bob",
                "answered",
                Fork {
                    checkpoint: Some(node),
                    ..Fork::default()
                },
            )
            .unwrap();
            assert_eq!(
                serde_json::to_vec(&stored(&mut db, "answered")[1]).unwrap(),
                reasoning
            );
            // A validated intermediate checkpoint is also safe for another branch.
            db.fork("answered", "nested", Fork { ..Fork::default() })
                .unwrap();
        }
    }
    // A reasoning-only completion must not bypass the boundary check either.
    db.append(turn, vec![reasoning], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    assert_eq!(
        db.fork("Bob", "unpaired_head", Fork { ..Fork::default() })
            .unwrap_err()
            .code,
        "fork_point_splits_reasoning"
    );
}

#[test]
fn anthropic_forks_check_the_whole_tool_batch_after_a_checkpoint() {
    let mut db = db();
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            family: Family::Anthropic,
            compaction_instructions: None,
            compaction_model: None,
            fallback: None,
            gate: None,
            ..binding()
        },
    )
    .unwrap();
    let first = db
        .begin(
            "Bob",
            "first",
            "hello",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let reply =
        serde_json::to_vec(&json!({"role":"assistant", "content":[{"type":"text","text":"hi"}]}))
            .unwrap()
            .into();
    db.append(first, vec![reply], &[], None).unwrap();
    db.finish(first, None).unwrap();
    let turn = db
        .begin(
            "Bob",
            "tools",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = ["a", "b"]
        .into_iter()
        .map(|id| ToolCall {
            custom: false,
            name: "echo".into(),
            call_id: id.into(),
            arguments: "{}".into(),
            links: Default::default(),
        })
        .collect();
    let blocks: Vec<Value> = calls
        .iter()
        .map(|call| {
            json!({"type":"tool_use",
        "id":call.call_id,"name":call.name,"input":{}})
        })
        .collect();
    let item = serde_json::to_vec(&json!({"role":"assistant","content":blocks}))
        .unwrap()
        .into();
    db.append(turn, vec![item], &calls, None).unwrap();
    for (index, call) in calls.iter().enumerate() {
        db.tool_start(turn, call, false, false).unwrap();
        let (_, event) = db.tool_finish(turn, &call.call_id, &result("ok")).unwrap();
        let node = event["data"]["node"].as_i64().unwrap();
        if index == 0 {
            assert_eq!(
                db.fork(
                    "Bob",
                    "partial",
                    Fork {
                        checkpoint: Some(node),
                        ..Fork::default()
                    }
                )
                .unwrap_err()
                .code,
                "fork_point_has_open_tool_calls"
            );
        } else {
            db.fork(
                "Bob",
                "answered",
                Fork {
                    checkpoint: Some(node),
                    ..Fork::default()
                },
            )
            .unwrap();
            assert_eq!(stored(&mut db, "answered").len(), 6);
        }
    }
}

fn user(text: &str) -> Bytes {
    Family::Responses.user_item(text).unwrap().into()
}
/// One finished turn: the prompt then an assistant reply.
fn converse(db: &mut Database, bot: &str, n: usize) {
    let turn = db
        .begin(
            bot,
            &format!("r{n}"),
            &format!("p{n}"),
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant(&format!("r{n}"))], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
}

#[test]
fn window_read_stays_read_only_in_steady_state_and_guards_context_start_updates() {
    let (mut writer, path) = file_db("reader-window-read");
    let reader = Database::reader(Connection::open(&path).unwrap(), writer.shared()).unwrap();
    writer
        .create("Bob", Some("/synthetic"), binding_for(Family::Responses))
        .unwrap();

    // First turn: start_locked initializes context_start, so window_read on a
    // reader needs zero writes and projects effort directly from the CTE.
    let opts = TurnOptions {
        effort: Some("high".into()),
        ..Default::default()
    };
    let turn1 = writer
        .begin("Bob", "r1", "first prompt", true, &opts, |_, _| Ok(()))
        .unwrap()
        .turn;
    let (w1, next1) = reader
        .window_read("Bob", 64 << 10, 256, None)
        .unwrap()
        .unwrap();
    assert_eq!(next1, None);
    assert_eq!(w1.efforts, vec![(0, Some(Box::from("high")))]);
    writer
        .append(turn1, vec![assistant("first reply")], &[], None)
        .unwrap();
    writer.finish(turn1, None).unwrap();

    // Second turn fits in the budget: steady-state window_read still returns
    // next_start == None and reports both turns' efforts in order.
    let opts2 = TurnOptions {
        effort: Some("low".into()),
        ..Default::default()
    };
    let turn2 = writer
        .begin("Bob", "r2", "second prompt", true, &opts2, |_, _| Ok(()))
        .unwrap()
        .turn;
    let (w2, next2) = reader
        .window_read("Bob", 64 << 10, 256, None)
        .unwrap()
        .unwrap();
    assert_eq!(next2, None);
    assert_eq!(
        w2.efforts,
        vec![(0, Some(Box::from("high"))), (2, Some(Box::from("low")))]
    );
    writer
        .append(turn2, vec![assistant("second reply")], &[], None)
        .unwrap();
    writer.finish(turn2, None).unwrap();

    // Shrinking the budget slides the window: window_read plans a WindowStart
    // without mutating the store, and set_context_start applies it guardedly.
    let before_start = reader.context_start("Bob").unwrap();
    let (slid, planned) = reader
        .window_read("Bob", 64 << 10, 3, None)
        .unwrap()
        .unwrap();
    let planned = planned.expect("sliding window plans a context_start update");
    assert_eq!(reader.context_start("Bob").unwrap(), before_start);
    assert_eq!(slid.ids[0], planned.start);
    assert_eq!(slid.efforts, vec![(0, Some(Box::from("low")))]);

    // A stale expected_head is ignored by the guard.
    let mut stale = planned;
    stale.expected_head += 999;
    writer.set_context_start("Bob", stale).unwrap();
    assert_eq!(reader.context_start("Bob").unwrap(), before_start);

    // Matching expected_head and expected_start applies cleanly.
    writer.set_context_start("Bob", planned).unwrap();
    assert_eq!(reader.context_start("Bob").unwrap(), Some(planned.start));
    let (_, steady) = reader
        .window_read("Bob", 64 << 10, 3, None)
        .unwrap()
        .unwrap();
    assert_eq!(steady, None);

    drop(reader);
    drop(writer);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn context_windows_start_at_turn_boundaries_and_move_with_hysteresis() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=10 {
        converse(&mut db, "Bob", n);
    }
    // Unbounded: every item, nothing omitted, and the byte count matches the
    // encoded items exactly (the request Content-Length depends on it).
    let all = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!(all.ids.len(), 20);
    assert_eq!((all.omitted_items, all.omitted_turns), (0, 0));
    let joined = db.items_by_ids(&all.ids, 0, 0).unwrap();
    assert_eq!(joined.len() as i64, all.item_bytes + 19);
    let parsed: Vec<Value> = serde_json::from_slice(&[b"[", &joined[..], b"]"].concat()).unwrap();
    assert_eq!(parsed[0]["content"][0]["text"], "p1");
    assert_eq!(parsed[19]["content"][0]["text"], "r10");
    // Five items allow two turns, but the start lands at the oldest turn
    // boundary within three quarters of the budget: only the newest turn.
    let bounded = db.window("Bob", i64::MAX, 5).unwrap().unwrap();
    assert_eq!(bounded.ids, all.ids[18..]);
    assert_eq!((bounded.omitted_items, bounded.omitted_turns), (18, 9));
    // The start is persisted and stays while the window still fits.
    converse(&mut db, "Bob", 11);
    let grown = db.window("Bob", i64::MAX, 5).unwrap().unwrap();
    assert_eq!(grown.ids[0], bounded.ids[0]);
    assert_eq!(grown.ids.len(), 4);
    // Overflow moves the start forward again, to a turn boundary.
    converse(&mut db, "Bob", 12);
    let moved = db.window("Bob", i64::MAX, 5).unwrap().unwrap();
    assert_eq!(moved.ids.len(), 2);
    assert_eq!((moved.omitted_items, moved.omitted_turns), (22, 11));
    // Bytes bound the same way; a turn that cannot fit alone is an error
    // rather than a silently truncated request.
    let small = db
        .window("Bob", all.item_bytes / 5, i64::MAX)
        .unwrap()
        .unwrap();
    assert!(small.ids.len() >= 2 && small.ids.len().is_multiple_of(2));
    assert_eq!(
        db.window("Bob", 10, i64::MAX).unwrap_err().code,
        "context_limit"
    );
    // A running turn's own items are always part of its window.
    let turn = db
        .begin(
            "Bob",
            "live",
            "p13",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("partial"), user("more")], &[], None)
        .unwrap();
    let live = db.window("Bob", i64::MAX, 5).unwrap().unwrap();
    assert_eq!(live.ids.len(), 5);
    assert_eq!(
        db.window("Bob", i64::MAX, 2).unwrap_err().code,
        "context_limit"
    );
    assert!(db.window("Nobody", i64::MAX, i64::MAX).is_err());
}

#[test]
fn history_reads_one_turn_by_ordinal_along_the_lineage() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Empty", Some("/synthetic"), binding()).unwrap();
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    let first = db.history_read("Bob", 1, 0, 64 * 1024).unwrap();
    assert_eq!(first["turn"], 1);
    assert_eq!(first["items"], 2);
    assert_eq!(first["truncated"], false);
    let text = first["text"].as_str().unwrap();
    assert!(text.contains("p1") && text.contains("r1") && !text.contains("p2"));
    let last = db.history_read("Bob", 3, 0, 64 * 1024).unwrap();
    assert!(last["text"].as_str().unwrap().contains("r3"));
    let clipped = db.history_read("Bob", 2, 0, 12).unwrap();
    assert_eq!(clipped["truncated"], true);
    assert!(clipped["items"].as_i64().unwrap() < 2);
    assert_eq!(
        db.history_read("Bob", 4, 0, 1024).unwrap_err().code,
        "turn_not_in_history"
    );
    assert_eq!(
        db.history_read("Empty", 1, 0, 1024).unwrap_err().code,
        "turn_not_in_history"
    );
    // A fork shares the numbering of its source up to the fork point and
    // continues it; the source never sees the branch's turns.
    db.fork(
        "Bob",
        "branch",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    converse(&mut db, "branch", 4);
    assert!(
        db.history_read("branch", 1, 0, 1024).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p1")
    );
    assert!(
        db.history_read("branch", 4, 0, 1024).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p4")
    );
    assert_eq!(
        db.history_read("Bob", 4, 0, 1024).unwrap_err().code,
        "turn_not_in_history"
    );
    let window = db.window("branch", i64::MAX, 3).unwrap().unwrap();
    assert_eq!((window.omitted_items, window.omitted_turns), (6, 3));
}

/// A turn with `prompt` and one reply, left running unless `finish`.
fn searched_turn(db: &mut Database, bot: &str, key: &str, prompt: &str, reply: &str, finish: bool) {
    let turn = db
        .begin(
            bot,
            key,
            prompt,
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant(reply)], &[], None).unwrap();
    if finish {
        db.finish(turn, None).unwrap();
    }
}

#[test]
fn history_search_finds_text_newest_first_and_continues_before_a_turn() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=30 {
        let reply = if n % 2 == 0 {
            format!("the NEEDLE is {n}")
        } else {
            format!("nothing at {n}")
        };
        searched_turn(
            &mut db,
            "Bob",
            &format!("k{n}"),
            &format!("task {n}"),
            &reply,
            true,
        );
    }
    let found = db.history_search("Bob", "needle", None, false).unwrap();
    let turns: Vec<i64> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["turn"].as_i64().unwrap())
        .collect();
    assert_eq!(turns, (1..=15).rev().map(|n| n * 2).collect::<Vec<_>>());
    assert_eq!(found["done"], true);
    assert_eq!(found["next_before"], Value::Null);
    let first = &found["matches"][0];
    assert_eq!(first["type"], "message");
    assert!(first["text"].as_str().unwrap().contains("the NEEDLE is 30"));
    // A turn with more than one match lists each; past 20 the search ends
    // at a turn's start and names it to continue from.
    let found = db.history_search("Bob", "task 2", None, false).unwrap();
    let turns: Vec<i64> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["turn"].as_i64().unwrap())
        .collect();
    assert_eq!(turns, vec![29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 2]);
    let found = db.history_search("Bob", "is", None, false).unwrap();
    assert_eq!(found["matches"].as_array().unwrap().len(), 20);
    assert_eq!(found["done"], false);
    assert_eq!(found["next_before"], 11);
    let older = db.history_search("Bob", "is", Some(11), false).unwrap();
    assert_eq!(older["matches"][0]["turn"], 10);
    assert_eq!(older["done"], true);
    assert_eq!(
        db.history_search("Bob", "is", Some(31), false)
            .unwrap_err()
            .code,
        "turn_not_in_history"
    );
    assert_eq!(
        db.history_search("Bob", "", None, false).unwrap_err().code,
        "invalid_history_search"
    );
    // A search of the caller's own history leaves out the turn it runs in,
    // which holds the call itself.
    searched_turn(
        &mut db,
        "Bob",
        "k31",
        "find the needle",
        "searching for needle",
        false,
    );
    let own = db.history_search("Bob", "needle", None, true).unwrap();
    assert_eq!(own["matches"][0]["turn"], 30);
    let other = db.history_search("Bob", "needle", None, false).unwrap();
    assert_eq!(other["matches"][0]["turn"], 31);
    assert_eq!(other["matches"][1]["turn"], 31);
}

#[test]
fn history_search_follows_the_lineage_of_a_fork() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    searched_turn(&mut db, "Bob", "k1", "shared fact", "ok", true);
    db.fork(
        "Bob",
        "branch",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    searched_turn(&mut db, "branch", "k2", "branch fact", "ok", true);
    let found = db.history_search("branch", "fact", None, false).unwrap();
    let turns: Vec<i64> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["turn"].as_i64().unwrap())
        .collect();
    assert_eq!(turns, vec![2, 1]);
    // A multiline item is searched as history reads show it, compacted.
    let turn = db
        .begin(
            "branch",
            "k3",
            "multiline",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let item = "{\n  \"type\": \"message\",\n  \"role\": \"assistant\",\n  \"content\": [{\"type\": \"output_text\", \"text\": \"spaced\"}]\n}";
    db.append(turn, vec![Bytes::from(item)], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let found = db
        .history_search("branch", r#""role":"assistant","content""#, None, false)
        .unwrap();
    assert_eq!(found["matches"][0]["turn"], 3);
    assert!(
        found["matches"][0]["text"]
            .as_str()
            .unwrap()
            .contains("spaced")
    );
    let source = db.history_search("Bob", "branch", None, false).unwrap();
    assert!(source["matches"].as_array().unwrap().is_empty());
    assert_eq!(
        db.history_search("nobody", "fact", None, false)
            .unwrap_err()
            .code,
        "bot_not_found"
    );
}

#[test]
fn a_long_history_search_reads_in_pieces_and_misses_nothing() {
    // More nodes than one piece of the walk (256), matches spread through
    // them: every one is found, newest first, for one bot and a pattern.
    let mut db = db();
    db.create("p.lead", Some("/synthetic"), binding()).unwrap();
    db.create("p.task", Some("/synthetic"), binding()).unwrap();
    for n in 1..=200 {
        let reply = if n % 40 == 0 {
            format!("the needle at {n}")
        } else {
            format!("nothing at {n}")
        };
        searched_turn(
            &mut db,
            "p.lead",
            &format!("k{n}"),
            &format!("step {n}"),
            &reply,
            true,
        );
    }
    for n in 1..=150 {
        let reply = if n % 50 == 0 {
            format!("a needle built at {n}")
        } else {
            format!("built {n}")
        };
        searched_turn(
            &mut db,
            "p.task",
            &format!("k{n}"),
            &format!("build {n}"),
            &reply,
            true,
        );
    }
    let found = db.history_search("p.lead", "needle", None, false).unwrap();
    let turns: Vec<i64> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["turn"].as_i64().unwrap())
        .collect();
    assert_eq!(turns, vec![200, 160, 120, 80, 40]);
    assert_eq!(found["done"], true);
    let found = db.history_search_bots("p.*", "needle", None, None).unwrap();
    let texts: Vec<&str> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), 8, "{texts:?}");
    for (bot, count) in [("p.lead", 5), ("p.task", 3)] {
        let of_bot = (found["matches"].as_array().unwrap().iter())
            .filter(|m| m["bot"] == bot)
            .count();
        assert_eq!(of_bot, count, "{bot}");
    }
    assert_eq!(found["done"], true);
}

#[test]
fn history_search_of_a_pattern_searches_every_bot_it_matches_newest_first() {
    let mut db = db();
    db.create("p.lead", Some("/synthetic"), binding()).unwrap();
    db.create("p.task", Some("/synthetic"), binding()).unwrap();
    db.create("other", Some("/synthetic"), binding()).unwrap();
    searched_turn(&mut db, "p.lead", "k1", "plan the needle", "ok", true);
    searched_turn(&mut db, "p.task", "k1", "build", "needle built", true);
    searched_turn(&mut db, "other", "k1", "needle elsewhere", "ok", true);
    db.fork(
        "p.lead",
        "p.side",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    searched_turn(&mut db, "p.side", "k2", "side needle", "ok", true);
    searched_turn(&mut db, "p.lead", "k2", "nothing here", "ok", true);
    let found = db.history_search_bots("p.*", "needle", None, None).unwrap();
    let matches = found["matches"].as_array().unwrap();
    let bots: Vec<&str> = matches.iter().map(|m| m["bot"].as_str().unwrap()).collect();
    // Newest first by turn ID; the fork's shared first turn is listed once,
    // under the lead it came from, and `other` is not searched.
    assert_eq!(bots, vec!["p.side", "p.task", "p.lead"]);
    assert_eq!(matches[0]["turn"], 2);
    assert_eq!(matches[2]["turn"], 1);
    let handle = matches[1]["handle"].as_str().unwrap();
    assert!(handle.starts_with("p.task/"), "{handle}");
    assert_eq!(found["done"], true);
    // The turn a search runs in is left out.
    let side: i64 = matches[0]["handle"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let skipped = db
        .history_search_bots("*", "needle", None, Some(side))
        .unwrap();
    let bots: Vec<&str> = skipped["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["bot"].as_str().unwrap())
        .collect();
    assert_eq!(bots, vec!["other", "p.task", "p.lead"]);
    assert!(
        db.history_search_bots("nobody*", "needle", None, None)
            .unwrap()["matches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.history_search_bots("*", "", None, None)
            .unwrap_err()
            .code,
        "invalid_history_search"
    );
}

#[test]
fn history_search_of_a_pattern_credits_a_fork_with_what_only_it_has() {
    let mut db = db();
    db.create("src", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "src",
            "k1",
            "the prompt",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let mut heads = Vec::new();
    for text in ["alpha", "between", "omega"] {
        db.append(turn, vec![assistant(text)], &[], None).unwrap();
        heads.push(db.inspect("src").unwrap().head.unwrap());
    }
    db.finish(turn, None).unwrap();
    // Two forks cut the same turn at different points; the source is not
    // searched.
    for (name, head) in [("f.one", heads[0]), ("f.two", heads[1])] {
        db.fork(
            "src",
            name,
            Fork {
                checkpoint: Some(head),
                workspace: Some("/synthetic"),
                ..Fork::default()
            },
        )
        .unwrap();
    }
    let bots = |query: &str| -> Vec<String> {
        db.history_search_bots("f.*", query, None, None).unwrap()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["bot"].as_str().unwrap().to_owned())
            .collect()
    };
    // What both have is listed once, under the older fork; what only the
    // later one has, under it, where its handle reads it.
    assert_eq!(bots("the prompt"), ["f.one"]);
    assert_eq!(bots("alpha"), ["f.one"]);
    assert_eq!(bots("between"), ["f.two"]);
    assert!(bots("omega").is_empty());
    let found = db
        .history_search_bots("f.*", "between", None, None)
        .unwrap();
    assert_eq!(found["matches"][0]["handle"], format!("f.two/{turn}"));
    assert_eq!(found["matches"][0]["turn"], 1);
}

#[test]
fn history_search_of_a_pattern_goes_on_from_where_it_had_enough() {
    let mut db = db();
    db.create("a", Some("/synthetic"), binding()).unwrap();
    db.create("b", Some("/synthetic"), binding()).unwrap();
    for n in 1..=15 {
        for bot in ["a", "b"] {
            searched_turn(
                &mut db,
                bot,
                &format!("k{n}"),
                &format!("{bot} {n} zq"),
                "ok",
                true,
            );
        }
    }
    let found = db.history_search_bots("[ab]", "zq", None, None).unwrap();
    assert_eq!(found["matches"].as_array().unwrap().len(), 20);
    assert_eq!(found["done"], false);
    let next = found["next_before"].as_i64().unwrap();
    let rest = db
        .history_search_bots("[ab]", "zq", Some(next), None)
        .unwrap();
    assert_eq!(rest["matches"].as_array().unwrap().len(), 10);
    assert_eq!(rest["done"], true);
    assert_eq!(rest["matches"][9]["bot"], "a");
    assert_eq!(rest["matches"][9]["turn"], 1);
}

#[test]
fn history_preserves_content_beyond_the_preview() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let prompt = format!("{} final fact", "é🦀".repeat(1000));
    let turn = db
        .begin(
            "Bob",
            "long",
            &prompt,
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let reasoning: Bytes = serde_json::to_vec(&json!({"type":"reasoning","id":"rs_1",
        "summary":[{"type":"summary_text","text":"Résumé 🦀"}],
        "encrypted_content":"opaque-and-large".repeat(16384)}))
    .unwrap()
    .into();
    db.append(turn, vec![reasoning, assistant("done")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    let replay = db.items_by_ids(&window.ids, 0, 0).unwrap();
    let page = db.history_read("Bob", 1, 0, 65536).unwrap();
    assert!(page["text"].as_str().unwrap().contains("final fact"));
    // The reading view keeps reasoning summaries but excludes opaque state.
    assert!(!page["text"].as_str().unwrap().contains("encrypted_content"));
    assert_eq!(page["truncated"], false);
    let full = page["text"].as_str().unwrap();
    let mut joined = String::new();
    let mut offset = 0;
    loop {
        let page = db.history_read("Bob", 1, offset, 97).unwrap();
        let text = page["text"].as_str().unwrap();
        assert!(text.len() <= 97 && !text.is_empty());
        assert_eq!(page["offset"], offset);
        assert_eq!(page["next_offset"], offset + text.len() as u64);
        joined.push_str(text);
        offset = page["next_offset"].as_u64().unwrap();
        if page["done"] == true {
            assert_eq!(page["truncated"], false);
            break;
        }
        assert_eq!(page["truncated"], true);
    }
    assert_eq!(joined, full);
    let records: Vec<Value> = joined
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records[0]["content"][0]["text"], prompt);
    assert_eq!(records.len(), 3);
    assert_eq!(records[1]["summary"][0]["text"], "Résumé 🦀");
    assert_eq!(records[1]["type"], "reasoning");
    assert_eq!(db.items_by_ids(&window.ids, 0, 0).unwrap(), replay);
    assert!(
        String::from_utf8(replay)
            .unwrap()
            .contains("opaque-and-large")
    );
    assert_eq!(db.history_read("Bob", 1, offset, 97).unwrap()["text"], "");
    assert_eq!(
        db.history_read("Bob", 1, offset + 1, 97).unwrap_err().code,
        "invalid_history_page"
    );
    // An offset past any history names that bound, not the page size.
    let far = db.history_read("Bob", 1, u64::MAX, 97).unwrap_err();
    assert_eq!(
        (far.code.as_str(), far.detail.as_deref()),
        (
            "invalid_history_page",
            Some(format!("offset may be up to {}", i64::MAX).as_str())
        )
    );
    let unicode_offset = full.find('é').unwrap() as u64 + 1;
    assert_eq!(
        db.history_read("Bob", 1, unicode_offset, 97)
            .unwrap_err()
            .code,
        "invalid_history_page"
    );
}

#[test]
fn history_normalizes_multiline_items_without_changing_fields_or_replay() {
    let mut db = db();
    for (name, family, item) in [
        (
            "Bob",
            Family::Responses,
            r#"{
                "type":"reasoning",
                "summary":[{"type":"summary_text","text":"é🦀\nnext"}],
                "extra":{"encrypted_content":"nested"}
            }"#,
        ),
        (
            "Alice",
            Family::Anthropic,
            r#"{
                "role":"assistant",
                "content":[
                    {"type":"thinking","thinking":"é🦀","signature":"signed"},
                    {"type":"redacted_thinking","data":"opaque"}
                ],
                "encrypted_content":"not-a-reasoning-item"
            }"#,
        ),
        (
            "Eve",
            Family::Responses,
            r#"{ "type":"message", "role":"assistant", "content":[{"type":"output_text","text":"one\né🦀"}] }"#,
        ),
    ] {
        db.create(
            name,
            Some("/synthetic"),
            Binding {
                family,
                compaction_instructions: None,
                compaction_model: None,
                fallback: None,
                gate: None,
                ..binding()
            },
        )
        .unwrap();
        let turn = db
            .begin(
                name,
                "r1",
                "prompt",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![Bytes::from_static(item.as_bytes())], &[], None)
            .unwrap();
        db.finish(turn, None).unwrap();
        let window = db.window(name, i64::MAX, i64::MAX).unwrap().unwrap();
        let replay = db.items_by_ids(&window.ids, 0, 0).unwrap();
        assert!(replay.ends_with(item.as_bytes()));
        let mut joined = String::new();
        let mut offset = 0;
        let mut completed_items = 0;
        loop {
            let page = db.history_read(name, 1, offset, 4).unwrap();
            completed_items += page["items"].as_u64().unwrap();
            joined.push_str(page["text"].as_str().unwrap());
            if page["done"] == true {
                break;
            }
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset);
            offset = next;
        }
        let records: Vec<Value> = joined
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(completed_items, 2);
        // The view leaves out only what a provider replays: a thinking
        // block's signature and a redacted one's data. A top-level field of
        // that name on anything else stays.
        let mut read = serde_json::from_str::<Value>(item).unwrap();
        if family == Family::Anthropic {
            let content = read["content"].as_array_mut().unwrap();
            content[0].as_object_mut().unwrap().remove("signature");
            content[1].as_object_mut().unwrap().remove("data");
        }
        assert_eq!(records[1], read);
        if !item.contains(['\r', '\n']) {
            assert_eq!(joined.lines().nth(1).unwrap(), item);
        }
        assert_eq!(db.items_by_ids(&window.ids, 0, 0).unwrap(), replay);
    }
}

#[test]
fn deleting_a_bot_frees_only_its_exclusive_history() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    db.fork(
        "Bob",
        "branch",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    converse(&mut db, "branch", 4);
    converse(&mut db, "Bob", 5);
    let before: i64 = db
        .window("Bob", i64::MAX, i64::MAX)
        .unwrap()
        .unwrap()
        .ids
        .len() as i64;
    assert_eq!(before, 8);
    // A running bot cannot be deleted.
    let turn = db
        .begin("Bob", "live", "p", true, &TurnOptions::default(), |_, _| {
            Ok(())
        })
        .unwrap()
        .turn;
    assert_eq!(db.delete_bot("Bob").unwrap_err().code, "bot_busy");
    db.append(turn, vec![assistant("r")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    // Deleting the source frees its suffix after the fork point (turn 5 and
    // the live turn: four nodes) and keeps the six the branch still reaches.
    let freed = db.delete_bot("Bob").unwrap();
    assert_eq!(freed["nodes"], 4);
    assert_eq!(freed["turns"], 5);
    assert!(db.inspect("Bob").is_err());
    assert_eq!(stored(&mut db, "branch").len(), 8);
    assert!(
        db.history_read("branch", 1, 0, 65536).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p1")
    );
    // Deleting the last bot on a lineage frees everything.
    let freed = db.delete_bot("branch").unwrap();
    assert_eq!(freed["nodes"], 8);
    assert_eq!(db.events("branch", 0, 8).unwrap_err().code, "bot_not_found");
    assert_eq!(db.delete_bot("branch").unwrap_err().code, "bot_not_found");
}

#[test]
fn completion_retention_prunes_one_piece_of_the_oldest_turns() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=7 {
        converse(&mut db, "Bob", n);
    }
    // A backlog drains a piece per completion, so no one job rewrites a
    // long history: six turns past the one kept, three events each.
    let piece = Database::RETENTION_PIECE;
    assert_eq!(
        db.prune_except("Bob", 1, None).unwrap()["events"],
        3 * piece
    );
    assert_eq!(
        db.prune_except("Bob", 1, None).unwrap()["events"],
        3 * (6 - piece)
    );
    assert_eq!(db.prune_except("Bob", 1, None).unwrap()["events"], 0);
    let left = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event"] == "turn_finished")
        .count();
    assert_eq!(left, 1);
}

#[test]
fn completion_retention_passes_turns_whose_processes_still_run() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let piece = Database::RETENTION_PIECE;
    let mut processes = Vec::new();
    for n in 0..piece {
        let turn = db
            .begin(
                "Bob",
                &format!("bg{n}"),
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        processes.push(
            db.process_start(turn, "bg", ProcessKind::Background, "")
                .unwrap(),
        );
        db.append(turn, vec![assistant("launched")], &[], None)
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    // The oldest piece launched processes that still run: pruning keeps
    // their rows, and the next pass must reach the two turns after them.
    assert!(
        db.prune_except("Bob", 1, None).unwrap()["events"]
            .as_i64()
            .unwrap()
            > 0
    );
    assert_eq!(db.prune_except("Bob", 1, None).unwrap()["events"], 3 * 2);
    assert_eq!(db.prune_except("Bob", 1, None).unwrap()["events"], 0);
    assert_eq!(db.running_processes().unwrap(), piece as i64);
    // A process that ends makes its turn prunable again.
    db.process_finish(processes[0], &json!({"stdout":"done"}), false, &[], &[])
        .unwrap();
    // Once Bob has been told of it.
    hear_out(&mut db, "Bob");
    db.prune_except("Bob", 1, None).unwrap();
    assert!(db.process_result(processes[0]).unwrap().is_none());
}

#[test]
fn pruning_takes_the_events_of_messages_that_ended_in_line() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    // Bob is busy; one message waits behind its turn and is withdrawn,
    // another fails there.
    let busy = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let mut ended = Vec::new();
    for (key, error) in [("w", "cancelled"), ("f", "stale_turn")] {
        let message = db
            .begin("Bob", key, "never", true, &queue, allow_provider)
            .unwrap()
            .turn;
        db.end_queued(message, &Error::new(error)).unwrap();
        ended.push(message);
    }
    db.append(busy, vec![assistant("done")], &[], None).unwrap();
    db.finish(busy, None).unwrap();
    let in_line = |db: &Database| -> i64 {
        db.events("Bob", 0, 256).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| ended.iter().any(|m| e["message"] == *m))
            .count() as i64
    };
    assert_eq!(in_line(&db), 4, "queued and message_ended for each");
    // While they are newer than the turns kept, they stay.
    db.prune("Bob", 1).unwrap();
    assert_eq!(in_line(&db), 4);
    // Older than every turn kept, they go with the turns before them.
    converse(&mut db, "Bob", 2);
    let pruned = db.prune("Bob", 1).unwrap();
    assert_eq!(in_line(&db), 0);
    assert!(pruned["events"].as_i64().unwrap() >= 4, "{pruned}");
    // Each message keeps its row: history stays.
    for message in &ended {
        assert_eq!(
            messages_page(&db, "Bob", message - 1, None, 1, false, false).unwrap()["messages"][0]["message"],
            *message
        );
    }
}

#[test]
fn pruning_keeps_the_transcript_and_marks_the_replay_gap() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=5 {
        converse(&mut db, "Bob", n);
    }
    assert_eq!(db.prune("Bob", 0).unwrap_err().code, "invalid_retention");
    let full = db.events("Bob", 0, 256).unwrap();
    let first_turn = full["events"][1]["turn"].as_i64().unwrap();
    assert_eq!(
        db.turn_outcome("Bob", first_turn).unwrap().unwrap()["text"],
        "r1"
    );
    assert!(full.get("pruned_before").is_none());
    let pruned = db.prune("Bob", 2).unwrap();
    assert_eq!(
        db.turn_outcome("Bob", first_turn).unwrap_err().code,
        "turn_result_pruned"
    );
    // Turns 1 to 3: accepted, message, and turn_finished each (no usage here).
    assert_eq!(pruned["events"], 9);
    let cursor = pruned["pruned_cursor"].as_i64().unwrap();
    let page = db.events("Bob", 0, 256).unwrap();
    assert_eq!(page["pruned_before"], cursor);
    let kinds: Vec<&str> = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(kinds[0], "created");
    assert_eq!(page["events"].as_array().unwrap().len(), 1 + 2 * 3);
    assert!(
        db.events("Bob", cursor, 256)
            .unwrap()
            .get("pruned_before")
            .is_none()
    );
    // The transcript is untouched: the window and history reads still see turn 1.
    assert_eq!(stored(&mut db, "Bob").len(), 10);
    assert!(
        db.history_read("Bob", 1, 0, 65536).unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("p1")
    );
    assert_eq!(
        db.turns("Bob", 0, None, 64, false).unwrap()["turns"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    // Pruning again with a wider window changes nothing; a narrower one moves the floor.
    assert_eq!(db.prune("Bob", 3).unwrap()["events"], 0);
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 3);
}

#[test]
fn turn_identity_migrates_above_fork_retained_history() {
    let path =
        std::env::temp_dir().join(format!("agent-turn-identity-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let last;
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        converse(&mut db, "Bob", 2);
        last = db.turns("Bob", 0, None, 64, false).unwrap()["turns"][1]["turn"]
            .as_i64()
            .unwrap();
        db.fork(
            "Bob",
            "branch",
            Fork {
                workspace: Some("/synthetic"),
                ..Fork::default()
            },
        )
        .unwrap();
        db.delete_bot("Bob").unwrap();
    }
    {
        // Version 8 has no surviving turn rows, but the branch retains their
        // transcript markers. Migration must include those IDs in its floor.
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "DROP TABLE retained_turns;
             DROP TABLE node_sequence; DROP TABLE turn_sequence; PRAGMA user_version=8;",
        )
        .unwrap();
        let mut db = Database::initialize(conn).unwrap();
        let turn = db
            .begin(
                "branch",
                "next",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        assert!(turn > last);
        db.finish(turn, None).unwrap();
        assert!(
            db.history_read("branch", 1, 0, 1024).unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("p1")
        );
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn checkpoint_identity_survives_migration_deletion_and_restart() {
    let path =
        std::env::temp_dir().join(format!("agent-node-identity-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let checkpoint;
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        checkpoint = db.inspect("Bob").unwrap().head.unwrap();
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "DROP TABLE retained_turns;
                            DROP TABLE IF EXISTS node_sequence; PRAGMA user_version=9;",
        )
        .unwrap();
        let mut db = Database::initialize(conn).unwrap();
        assert_eq!(
            read_item(&db, "Bob", checkpoint).unwrap()["content"][0]["text"],
            "r1"
        );
        db.delete_bot("Bob").unwrap();
    }
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 2);
        assert!(db.inspect("Bob").unwrap().head.unwrap() > checkpoint);
        assert_eq!(
            read_item(&db, "Bob", checkpoint).unwrap_err().code,
            "item_not_in_bot_history"
        );
        assert_eq!(
            db.fork(
                "Bob",
                "stale",
                Fork {
                    checkpoint: Some(checkpoint),
                    ..Fork::default()
                }
            )
            .unwrap_err()
            .code,
            "node_not_in_source_history"
        );
        // Deleting the newest branch must also preserve its IDs while an
        // older bot survives and appends more messages.
        db.fork(
            "Bob",
            "newer",
            Fork {
                workspace: Some("/synthetic"),
                ..Fork::default()
            },
        )
        .unwrap();
        converse(&mut db, "newer", 3);
        let removed = db.inspect("newer").unwrap().head.unwrap();
        db.delete_bot("newer").unwrap();
        converse(&mut db, "Bob", 4);
        assert!(db.inspect("Bob").unwrap().head.unwrap() > removed);
        assert_eq!(
            read_item(&db, "Bob", removed).unwrap_err().code,
            "item_not_in_bot_history"
        );
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn retention_keeps_running_processes_until_their_results_commit() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "bg",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let process = db
        .process_start(turn, "bg", ProcessKind::Background, "")
        .unwrap();
    db.append(turn, vec![assistant("launched")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    assert_eq!(db.delete_bot("Bob").unwrap_err().code, "bot_busy");
    converse(&mut db, "Bob", 2);
    db.prune("Bob", 1).unwrap();
    assert_eq!(db.running_processes().unwrap(), 1);
    db.process_finish(
        process,
        &json!({"stdout":"done"}),
        false,
        &[("stdout", Retained::Whole(b"full output".to_vec()))],
        &[],
    )
    .unwrap();
    assert_eq!(
        db.process_result(process).unwrap().unwrap().1.unwrap()["stdout"],
        "done"
    );
    // Late artifacts and completed process rows are removed on the next
    // prune after Bob has been told of the command's end.
    hear_out(&mut db, "Bob");
    db.prune("Bob", 1).unwrap();
    assert!(db.process_result(process).unwrap().is_none());
    assert!(db.artifact_page("Bob", turn, "bg", "stdout", 0, 4).is_err());
    db.delete_bot("Bob").unwrap();
}

#[test]
fn retention_candidates_migrate_and_stay_scoped_to_their_bot() {
    let path = std::env::temp_dir().join(format!(
        "agent-retention-index-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for bot in ["Alice", "Bob"] {
            db.create(bot, Some("/synthetic"), binding()).unwrap();
            for n in 1..=3 {
                converse(&mut db, bot, n);
            }
        }
        db.prune("Bob", 2).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    // Version 10 retains turn rows but has no operational-retention index.
    conn.older(
        "DROP TABLE retained_turns;
                        PRAGMA user_version=10;",
    )
    .unwrap();
    let mut db = Database::initialize(conn).unwrap();
    assert_eq!(
        Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM retained_turns WHERE bot='Bob'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        2,
    );
    let alice = db.events("Alice", 0, 256).unwrap();
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 3);
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 0);
    assert_eq!(db.events("Alice", 0, 256).unwrap(), alice);
    assert_eq!(stored(&mut db, "Bob").len(), 6);
    drop(db);
    let conn = Connection::open(&path).unwrap();
    let rows: Vec<(String, i64)> = conn
        .prepare("SELECT bot,count(*) FROM retained_turns GROUP BY bot ORDER BY bot")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows, vec![("Alice".into(), 3), ("Bob".into(), 1)]);
    // A restart and a wider retention request cannot restore expired records.
    let mut db = Database::initialize(conn).unwrap();
    assert_eq!(db.prune("Bob", 3).unwrap()["events"], 0);
    converse(&mut db, "Bob", 4);
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 3);
    assert_eq!(db.events("Alice", 0, 256).unwrap(), alice);
    drop(db);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn global_replay_gap_survives_deletion_restart_and_migration() {
    let path = std::env::temp_dir().join(format!("agent-global-gap-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let high;
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        converse(&mut db, "Bob", 2);
        db.prune("Bob", 1).unwrap();
        let gap = db.events("Bob", 0, 256).unwrap()["pruned_before"].clone();
        assert_eq!(db.events_after(0, 256).unwrap()["pruned_before"], gap);
        high = db.events_after(0, 256).unwrap()["next_cursor"]
            .as_i64()
            .unwrap();
        db.delete_bot("Bob").unwrap();
        let empty = db.events_after(0, 256).unwrap();
        assert_eq!(empty["events"], json!([]));
        assert_eq!(empty["pruned_before"], high);
    }
    for migrate in [false, true] {
        if migrate {
            let conn = Connection::open(&path).unwrap();
            conn.older("DROP TABLE event_retention; PRAGMA user_version=13;")
                .unwrap();
        }
        let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.events_after(0, 256).unwrap()["pruned_before"], high);
        assert!(
            db.events_after(high, 256)
                .unwrap()
                .get("pruned_before")
                .is_none()
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn global_gap_migration_finds_interior_holes_but_not_contiguous_events() {
    let path =
        std::env::temp_dir().join(format!("agent-interior-gap-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let deleted;
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let (_, first) = db.create("First", None, binding()).unwrap();
        let first = first.unwrap();
        let (_, second) = db.create("Second", None, binding()).unwrap();
        let second = second.unwrap();
        let (_, third) = db.create("Third", None, binding()).unwrap();
        assert!(first["cursor"].as_i64().unwrap() < second["cursor"].as_i64().unwrap());
        deleted = second["cursor"].as_i64().unwrap();
        assert_eq!(third.unwrap()["cursor"], deleted + 1);
    }
    for remove in [false, true] {
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            if remove {
                db.delete_bot("Second").unwrap();
            }
        }
        let conn = Connection::open(&path).unwrap();
        conn.older("DROP TABLE event_retention; PRAGMA user_version=13;")
            .unwrap();
        let db = Database::initialize(conn).unwrap();
        let page = db.events_after(0, 256).unwrap();
        if remove {
            assert_eq!(page["pruned_before"], deleted);
        } else {
            assert!(page.get("pruned_before").is_none());
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn queued_turns_wait_for_the_bot_and_steers_join_the_running_turn() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let first = db
        .begin(
            "Bob",
            "r1",
            "first",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    assert_eq!(first.status, "running");
    let second = db
        .begin("Bob", "r2", "second", true, &queue, allow_provider)
        .unwrap();
    assert_eq!(second.status, "queued");
    assert_eq!(second.entry.as_ref().unwrap()["event"], "queued");
    let third = db
        .begin("Bob", "r3", "third", true, &steer, allow_provider)
        .unwrap();
    assert_eq!(third.status, "queued");
    assert!(db.steers_waiting("Bob").unwrap());
    assert_eq!(
        db.begin(
            "Bob",
            "r4",
            "fourth",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap_err()
        .code,
        "bot_busy"
    );
    // A retry of a queued submission is a duplicate, not a second row.
    assert!(
        !db.begin("Bob", "r2", "second", true, &queue, allow_provider)
            .unwrap()
            .fresh
    );
    assert!(db.turn_outcome("Bob", second.turn).unwrap().is_none());

    // The boundary takes the steer, not the queued turn, and answers its waiters.
    let absorbed = db
        .absorb(
            first.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes.len(), 1);
    let (steered, outcome) = &absorbed.outcomes[0];
    assert_eq!(*steered, third.turn);
    assert_eq!(outcome["status"], "taken");
    assert_eq!(outcome["turn"], first.turn);
    let kinds: Vec<&str> = absorbed
        .entries
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["steered"]);
    assert!(!db.steers_waiting("Bob").unwrap());
    let items = stored(&mut db, "Bob");
    assert_eq!(items.len(), 2);
    assert_eq!(items[1]["content"][0]["text"], "third");
    assert_eq!(db.turn_status("Bob", second.turn).unwrap(), "queued");
    assert!(
        db.absorb(
            first.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true
        )
        .unwrap()
        .outcomes
        .is_empty()
    );

    // Finishing promotes the bot's oldest queued turn to ready; starting it
    // puts its prompt after the whole first turn.
    db.append(first.turn, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(first.turn, None).unwrap();
    assert_eq!(db.turn_status("Bob", second.turn).unwrap(), "ready");
    assert_eq!(db.next_ready().unwrap(), Some(("Bob".into(), second.turn)));
    assert_eq!(db.delete_bot("Bob").unwrap_err().code, "bot_busy");
    let (accepted, _) = db.start(second.turn, allow_provider).unwrap();
    assert_eq!(accepted["event"], "accepted");
    assert_eq!(db.inspect("Bob").unwrap().running_turn, Some(second.turn));
    assert_eq!(db.next_ready().unwrap(), None);
    let items = stored(&mut db, "Bob");
    assert_eq!(items[3]["content"][0]["text"], "second");
    assert_eq!(
        db.start(second.turn, allow_provider).unwrap_err().code,
        "stale_turn"
    );

    // A queued turn can be ended where it stands; a ready one hands its
    // place to the next in line.
    let fourth = db
        .begin("Bob", "r4", "fourth", false, &steer, allow_provider)
        .unwrap();
    let fifth = db
        .begin("Bob", "r5", "fifth", false, &queue, allow_provider)
        .unwrap();
    assert_eq!((fourth.status, fifth.status), ("queued", "queued"));
    assert!(db.steers_waiting("Bob").unwrap());
    db.append(second.turn, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(second.turn, None).unwrap();
    // The steer at the head of the line is promoted, so it is no longer
    // absorbable and leaves the count.
    assert_eq!(db.turn_status("Bob", fourth.turn).unwrap(), "ready");
    assert!(!db.steers_waiting("Bob").unwrap());
    let (entries, outcome) = db
        .end_queued(fourth.turn, &Error::new("cancelled"))
        .unwrap();
    assert_eq!(entries[0]["data"]["status"], "withdrawn");
    assert_eq!(outcome["status"], "withdrawn");
    assert_eq!(db.turn_status("Bob", fifth.turn).unwrap(), "ready");
    db.end_queued(fifth.turn, &Error::new("cancelled")).unwrap();
    assert_eq!(
        db.end_queued(fifth.turn, &Error::new("cancelled"))
            .unwrap_err()
            .code,
        "stale_turn"
    );
    assert_eq!(db.counts().unwrap().2, 0);
    db.delete_bot("Bob").unwrap();
}

#[test]
fn start_next_ready_claims_in_one_job_and_defers_only_pending_configure() {
    use agent_runtime::store::NextReady;

    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    assert!(matches!(
        db.start_next_ready(|_, _| Ok(())).unwrap(),
        NextReady::None
    ));

    // Queue a ready turn (no slot at submit) and a steer behind it;
    // start_next_ready claims and starts it in one call and reports steers.
    let queued = db
        .begin(
            "Bob",
            "r1",
            "queued work",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..Default::default()
            },
            |_, _| Ok(()),
        )
        .unwrap();
    assert_eq!(queued.status, "ready");
    db.begin(
        "Bob",
        "r2",
        "steer ahead",
        false,
        &TurnOptions {
            delivery: Delivery::Steer,
            ..Default::default()
        },
        |_, _| Ok(()),
    )
    .unwrap();
    match db.start_next_ready(|_, _| Ok(())).unwrap() {
        NextReady::Started { bot, turn, steers } => {
            assert_eq!((bot.as_str(), turn, steers), ("Bob", queued.turn, true));
        }
        _ => panic!("expected Started for Bob"),
    }

    // Finish Bob's turn and queue work on Carol behind a pending configure:
    // start_next_ready defers with NextReady::Configure and leaves it ready.
    db.finish(queued.turn, None).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let carol_running = begun(&mut db, "Carol", "c1");
    let pending = db
        .begin(
            "Carol",
            "c2",
            "after configure",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..Default::default()
            },
            |_, _| Ok(()),
        )
        .unwrap();
    db.begin(
        "Carol",
        "c3",
        "steer with effort",
        false,
        &TurnOptions {
            delivery: Delivery::Steer,
            effort: Some("high".into()),
            ..Default::default()
        },
        |_, _| Ok(()),
    )
    .unwrap();
    db.finish(carol_running, None).unwrap();
    // Drain Bob's leftover queued steer first so Carol's ready message is oldest.
    while let NextReady::Started { turn, .. } = db.start_next_ready(|_, _| Ok(())).unwrap() {
        db.finish(turn, None).unwrap();
    }
    match db.start_next_ready(|_, _| Ok(())).unwrap() {
        NextReady::Configure { bot, turn } => {
            assert_eq!((bot.as_str(), turn), ("Carol", pending.turn));
        }
        _ => panic!("expected Configure for Carol"),
    }
    assert_eq!(db.turn_status("Carol", pending.turn).unwrap(), "ready");

    // Clear Carol's ready turns, then verify validation failures return
    // NextReady::Failed rather than storage_error.
    db.end_queued(pending.turn, &agent_runtime::Error::new("cancelled"))
        .unwrap();
    while let NextReady::Configure { turn, .. } | NextReady::Started { turn, .. } =
        db.start_next_ready(|_, _| Ok(())).unwrap()
    {
        if db.turn_status("Carol", turn).as_deref() == Ok("ready") {
            db.end_queued(turn, &agent_runtime::Error::new("cancelled"))
                .unwrap();
        } else {
            db.finish(turn, None).unwrap();
        }
    }
    db.create("Dan", Some("/synthetic"), binding()).unwrap();
    let dan = db
        .begin(
            "Dan",
            "d1",
            "bad provider",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..Default::default()
            },
            |_, _| Ok(()),
        )
        .unwrap();
    match db
        .start_next_ready(|_, _| Err(agent_runtime::Error::new("provider_unavailable")))
        .unwrap()
    {
        NextReady::Failed { bot, turn, error } => {
            assert_eq!(bot, "Dan");
            assert_eq!(turn, dan.turn);
            assert_eq!(error.code, "provider_unavailable");
        }
        _ => panic!("expected Failed for Dan"),
    }
}

#[test]
fn ready_turns_wait_for_a_slot_and_survive_interrupted_predecessors() {
    let mut db = db();
    db.create("Alice", Some("/synthetic"), binding()).unwrap();
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    assert_eq!(
        db.begin(
            "Alice",
            "r0",
            "work",
            false,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap_err()
        .code,
        "active_agent_limit"
    );
    let waiting = db
        .begin("Alice", "r1", "work", false, &queue, allow_provider)
        .unwrap();
    assert_eq!(waiting.status, "ready");
    assert_eq!(waiting.entry.as_ref().unwrap()["data"]["status"], "ready");
    assert_eq!(db.counts().unwrap().2, 1);
    assert_eq!(
        db.next_ready().unwrap(),
        Some(("Alice".into(), waiting.turn))
    );
    db.start(waiting.turn, allow_provider).unwrap();

    // An interrupted predecessor closes its planned calls and releases queued work.
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let first = db
        .begin(
            "Carol",
            "c1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    let second = db
        .begin("Carol", "c2", "more", true, &queue, allow_provider)
        .unwrap();
    let call = ToolCall {
        custom: false,
        name: "echo".into(),
        call_id: "call-1".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    db.append(first.turn, vec![assistant("calling")], &[call], None)
        .unwrap();
    db.finish(first.turn, Some(&Error::new("process_interrupted")))
        .unwrap();
    assert_eq!(db.inspect("Carol").unwrap().status, "interrupted");
    assert_eq!(db.turn_status("Carol", second.turn).unwrap(), "ready");
    db.start(second.turn, allow_provider).unwrap();
    db.finish(second.turn, None).unwrap();
    assert!(
        db.begin("Carol", "c3", "again", true, &queue, allow_provider)
            .unwrap()
            .fresh
    );
}

#[test]
fn ready_work_cannot_be_overtaken_when_capacity_opens() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let first = db
        .begin("Bob", "a", "first", false, &queue, allow_provider)
        .unwrap();
    assert_eq!(
        db.begin(
            "Bob",
            "reject",
            "no",
            true,
            &TurnOptions::default(),
            allow_provider
        )
        .unwrap_err()
        .code,
        "bot_busy"
    );
    let next = db
        .begin("Bob", "b", "next", true, &queue, allow_provider)
        .unwrap();
    assert_eq!((first.status, next.status), ("ready", "queued"));
    db.start(first.turn, allow_provider).unwrap();
    db.finish(first.turn, None).unwrap();
    let last = db
        .begin("Bob", "c", "last", true, &queue, allow_provider)
        .unwrap();
    assert_eq!(last.status, "queued");
    assert_eq!(db.next_ready().unwrap(), Some(("Bob".into(), next.turn)));
}

#[test]
fn restart_keeps_one_ready_head_per_bot() {
    let path = std::env::temp_dir().join(format!("agent-ready-head-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let (first, next);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        first = db
            .begin("Bob", "a", "first", false, &queue, allow_provider)
            .unwrap()
            .turn;
        next = db
            .begin("Bob", "b", "next", false, &queue, allow_provider)
            .unwrap()
            .turn;
    }
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.turn_status("Bob", next).unwrap(), "queued");
        db.start(first, allow_provider).unwrap();
        assert_eq!(db.next_ready().unwrap(), None);
        db.finish(first, None).unwrap();
        assert_eq!(db.next_ready().unwrap(), Some(("Bob".into(), next)));
    }
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn retention_preserves_unfinished_turns_and_their_completed_prefix() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let first = db
        .begin(
            "Bob",
            "a",
            "active",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let next = db
        .begin("Bob", "b", "next", true, &queue, allow_provider)
        .unwrap();
    let cancelled = db
        .begin("Bob", "c", "cancelled", true, &queue, allow_provider)
        .unwrap();
    db.end_queued(cancelled.turn, &Error::new("cancelled"))
        .unwrap();
    // A newer terminal row must not move retention past live tool intents.
    let call = ToolCall {
        custom: false,
        name: "echo".into(),
        call_id: "live".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    db.append(first.turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(first.turn, &call, false, false).unwrap();
    assert_eq!(db.prune("Bob", 1).unwrap()["events"], 0);
    db.tool_finish(first.turn, "live", &result("done")).unwrap();
    db.finish(first.turn, None).unwrap();
    db.prune("Bob", 1).unwrap();
    assert_eq!(
        db.turn_outcome("Bob", first.turn).unwrap().unwrap()["status"],
        "completed"
    );
    assert_eq!(db.turn_status("Bob", next.turn).unwrap(), "ready");
    db.start(next.turn, allow_provider).unwrap();
    db.finish(next.turn, None).unwrap();
    assert!(db.prune("Bob", 1).unwrap()["events"].as_u64().unwrap() > 0);
}

#[test]
fn a_steer_s_model_and_effort_are_kept_for_the_bot_s_next_turn() {
    let mut db = db();
    let at_high = || Binding {
        effort: Some("high"),
        ..binding()
    };
    db.create("Bob", Some("/synthetic"), at_high()).unwrap();
    let running = db
        .begin(
            "Bob",
            "r0",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    let steer = |model: Option<&str>, effort: Option<&str>| TurnOptions {
        model: model.map(Into::into),
        effort: effort.map(Into::into),
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    // An effort alone keeps the bot's model with it.
    let raised = db
        .begin(
            "Bob",
            "s1",
            "harder",
            true,
            &steer(None, Some("xhigh")),
            allow_provider,
        )
        .unwrap();
    assert!(raised.carried);
    // The steer's own event says so.
    assert_eq!(raised.entry.unwrap()["data"]["carried"], true);
    let kept = |db: &Database| db.inspect("Bob").unwrap().configure_pending;
    assert_eq!(
        kept(&db),
        Some(json!({"model": "openai/synthetic-model", "effort": "xhigh"}))
    );
    // A model alone keeps the effort already kept with it.
    db.begin(
        "Bob",
        "s2",
        "other",
        true,
        &steer(Some("openai/other"), None),
        allow_provider,
    )
    .unwrap();
    assert_eq!(
        kept(&db),
        Some(json!({"model": "openai/other", "effort": "xhigh"}))
    );
    // A steer that names neither keeps nothing more; a retry keeps nothing.
    let plain = db
        .begin(
            "Bob",
            "s3",
            "go on",
            true,
            &steer(None, None),
            allow_provider,
        )
        .unwrap();
    assert!(!plain.carried);
    assert!(
        !db.begin(
            "Bob",
            "s1",
            "harder",
            true,
            &steer(None, Some("xhigh")),
            allow_provider
        )
        .unwrap()
        .carried
    );
    // The turn goes on with its own, the steers in it.
    let absorbed = db
        .absorb(
            running.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes.len(), 3);
    let context = db.context(running.turn).unwrap();
    assert_eq!(
        (context.model.as_str(), context.effort.as_deref()),
        ("openai/synthetic-model", Some("high"))
    );
    // A model alone on a bot with nothing kept keeps the bot's effort.
    db.create("Ann", Some("/synthetic"), at_high()).unwrap();
    db.begin(
        "Ann",
        "r0",
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    )
    .unwrap();
    db.begin(
        "Ann",
        "s1",
        "other",
        true,
        &steer(Some("openai/other"), None),
        allow_provider,
    )
    .unwrap();
    assert_eq!(
        db.inspect("Ann").unwrap().configure_pending,
        Some(json!({"model": "openai/other", "effort": "high"}))
    );
    // A steer to a bot at rest starts a turn on its own model, as any
    // turn does, and keeps nothing.
    db.create("Cid", Some("/synthetic"), binding()).unwrap();
    let started = db
        .begin(
            "Cid",
            "s1",
            "work",
            true,
            &steer(Some("openai/other"), Some("low")),
            allow_provider,
        )
        .unwrap();
    assert_eq!(started.status, "running");
    assert!(!started.carried);
    assert_eq!(db.inspect("Cid").unwrap().configure_pending, None);
}

#[test]
fn every_steer_joins_the_running_turn_which_keeps_its_own_folder_and_model() {
    let mut db = db();
    db.create("Bob", Some("/default"), binding()).unwrap();
    let active = TurnOptions {
        workspace: Some("/active".into()),
        model: Some("openai/active".into()),
        ..TurnOptions::default()
    };
    let first = db
        .begin("Bob", "first", "work", true, &active, allow_provider)
        .unwrap()
        .turn;
    let matching = TurnOptions {
        delivery: Delivery::Steer,
        ..active.clone()
    };
    let matched = db
        .begin("Bob", "match", "match", true, &matching, allow_provider)
        .unwrap()
        .turn;
    let moved = db
        .begin(
            "Bob",
            "move",
            "move",
            true,
            &TurnOptions {
                workspace: Some("/elsewhere".into()),
                ..matching.clone()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    // Its folder is the bot's own at once, for the turns after this one.
    assert_eq!(
        db.inspect("Bob").unwrap().workspace.as_deref(),
        Some("/elsewhere")
    );
    let changed = db
        .begin(
            "Bob",
            "model",
            "model",
            true,
            &TurnOptions {
                model: Some("openai/other".into()),
                ..matching
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    let inherited = db
        .begin(
            "Bob",
            "inherit",
            "inherit",
            true,
            &TurnOptions {
                delivery: Delivery::Steer,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    // Every steer joins the running turn in order, whatever folder or model
    // it names, as Codex steers any input into its running turn.
    let result = db
        .absorb(
            first,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(
        result
            .outcomes
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        [matched, moved, changed, inherited]
    );
    assert!(!db.steers_waiting("Bob").unwrap());
    // The turn goes on in its own folder and on its own model; the last
    // folder a steer named, /active again, is the bot's.
    let context = db.context(first).unwrap();
    assert_eq!(
        (context.workspace.as_str(), context.model.as_str()),
        ("/active", "openai/active")
    );
    assert_eq!(
        db.inspect("Bob").unwrap().workspace.as_deref(),
        Some("/active")
    );
    db.finish(first, None).unwrap();
}

#[test]
fn steer_batches_bound_count_and_utf8_bytes_without_losing_the_remainder() {
    // A steer longer than a batch is taken in alone, never left waiting.
    for (prompt, count, batch) in [
        ("small".into(), 70, 32),
        ("é".repeat(128 * 1024), 3, 1),
        ("y".repeat(Database::PROMPT_BYTES), 2, 1),
    ] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let first = db
            .begin(
                "Bob",
                "first",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let options = TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        };
        let mut submitted = Vec::new();
        for n in 0..count {
            submitted.push(
                db.begin(
                    "Bob",
                    &n.to_string(),
                    &prompt,
                    true,
                    &options,
                    allow_provider,
                )
                .unwrap()
                .turn,
            );
        }
        let mut seen = Vec::new();
        let mut through = None;
        let mut late = None;
        while seen.len() < count {
            let absorbed = db
                .absorb(
                    first,
                    through,
                    8 << 20,
                    4096,
                    ContextUsage::default(),
                    false,
                    true,
                )
                .unwrap();
            through = absorbed.next_through;
            assert_eq!(absorbed.outcomes.len(), batch.min(count - seen.len()));
            seen.extend(absorbed.outcomes.into_iter().map(|(id, _)| id));
            if late.is_none() {
                late = Some(
                    db.begin("Bob", "late", "late", true, &options, allow_provider)
                        .unwrap()
                        .turn,
                );
            }
            assert!(db.steers_waiting("Bob").unwrap());
        }
        assert!(through.is_none());
        assert_eq!(seen, submitted);
        assert_eq!(db.turn_status("Bob", late.unwrap()).unwrap(), "queued");
        assert_eq!(
            db.absorb(
                first,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true
            )
            .unwrap()
            .outcomes[0]
                .0,
            late.unwrap()
        );
        assert!(
            db.absorb(
                first,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true
            )
            .unwrap()
            .outcomes
            .is_empty()
        );
    }
}

#[test]
fn a_deletion_is_published_before_a_replacement_in_the_same_commit() {
    use agent_runtime::store::Publication;
    let mut db = db();
    db.create("Source", None, binding()).unwrap();
    let (first, _) = db
        .fork(
            "Source",
            "Bob",
            Fork {
                expire_ms: Some(900_000),
                ..Fork::default()
            },
        )
        .unwrap();
    let mut watermark = db.last_event_id().unwrap();
    let through = watermark;
    // A rolled back deletion must leave no notice behind.
    db.begin_group().unwrap();
    db.delete_bot("Bob").unwrap();
    db.abandon_group().unwrap();
    db.begin_group().unwrap();
    let piece = db
        .delete_bot_piece("Bob", first.bot_id, Some(first.expires_at.unwrap()), 4)
        .unwrap();
    assert_eq!(piece["done"], true);
    let (second, _) = db.create("Bob", None, binding()).unwrap();
    db.commit_group().unwrap();
    let mut seen = Vec::new();
    db.publish_since(&mut watermark, |publication| {
        seen.push(publication);
        true
    })
    .unwrap();
    assert!(
        matches!(
            &seen[..],
            [Publication::Deleted { bot, bot_id, expired: true, through: at }, Publication::Event(created)]
                if bot == "Bob" && *bot_id == first.bot_id && *at == through
                    && created["event"] == "created" && created["data"]["bot_id"] == second.bot_id
        ),
        "{seen:?}"
    );
}

#[test]
fn the_worker_publishes_only_what_committed_in_commit_order() {
    use agent_runtime::store::Publication;
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Alice", Some("/synthetic"), binding()).unwrap();
    let mut watermark = 0;
    let mut seen = Vec::new();
    db.publish_since(&mut watermark, |p| {
        seen.push(p);
        true
    })
    .unwrap();
    assert!(watermark > 0);
    let kinds: Vec<&str> = seen
        .iter()
        .map(|p| match p {
            Publication::Event(e) => e["event"].as_str().unwrap(),
            Publication::Deleted { .. } => "deleted",
            Publication::Through(_) => "through",
            Publication::Approval(_) => "approval",
            Publication::Finished { .. } => "finished",
            Publication::Stepped(_) => "stepped",
        })
        .collect();
    assert_eq!(kinds, ["created", "created"]);
    // Nothing new: nothing published, watermark unchanged.
    let before = watermark;
    let mut none = 0;
    db.publish_since(&mut watermark, |_| {
        none += 1;
        true
    })
    .unwrap();
    assert_eq!((none, watermark), (0, before));
    // A job that fails after inserting an event leaves nothing to publish:
    // only committed rows are read.
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let first = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            |_, _| Ok(()),
        )
        .unwrap();
    assert!(
        db.begin("Bob", "r2", "more", true, &queue, |_, _| Err(Error::new(
            "provider_unavailable"
        )))
        .is_err()
    );
    let mut cursors = Vec::new();
    db.publish_since(&mut watermark, |p| {
        if let Publication::Event(e) = p {
            cursors.push(e["cursor"].as_i64().unwrap());
        }
        true
    })
    .unwrap();
    assert_eq!(
        cursors.len(),
        1,
        "the accepted event, and no trace of the refused submission"
    );
    // A finished turn publishes its events, then its outcome for waiters,
    // and a sink that stops reading stops publication without losing the
    // watermark's meaning.
    db.append(first.turn, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(first.turn, None).unwrap();
    db.announce("Bob", first.turn, json!({"status":"completed"}));
    let mut order = Vec::new();
    db.publish_since(&mut watermark, |p| {
        order.push(match p {
            Publication::Event(e) => e["event"].as_str().unwrap().to_owned(),
            Publication::Deleted { bot_id, .. } => format!("deleted:{bot_id}"),
            Publication::Through(through) => format!("through:{through}"),
            Publication::Approval(a) => format!("approval:{}", a.cursor),
            Publication::Finished { turn, .. } => format!("finished:{turn}"),
            Publication::Stepped(approval) => format!("stepped:{approval}"),
        });
        true
    })
    .unwrap();
    assert_eq!(
        order,
        [
            "message",
            "turn_finished",
            format!("finished:{}", first.turn).as_str()
        ]
    );
    assert_eq!(watermark, db.last_event_id().unwrap());
}

#[test]
fn strict_steers_are_for_one_running_turn_or_nobody() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let first = db
        .begin(
            "Bob",
            "r1",
            "first",
            true,
            &TurnOptions::default(),
            |_, _| Ok(()),
        )
        .unwrap();
    let strict = |turn| TurnOptions {
        delivery: Delivery::Steer,
        expected_turn: Some(turn),
        ..TurnOptions::default()
    };
    // The wrong turn, or the wrong mode, is stale before anything is written.
    assert_eq!(
        db.begin("Bob", "s0", "no", true, &strict(first.turn + 1), |_, _| Ok(
            ()
        ))
        .unwrap_err()
        .code,
        "stale_turn"
    );
    let wrong_mode = TurnOptions {
        delivery: Delivery::Queue,
        expected_turn: Some(first.turn),
        ..TurnOptions::default()
    };
    assert_eq!(
        db.begin("Bob", "s0", "no", true, &wrong_mode, |_, _| Ok(()))
            .unwrap_err()
            .code,
        "stale_turn"
    );
    assert_eq!(
        db.turns("Bob", 0, None, 10, false).unwrap()["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // The right turn absorbs it like any steer.
    let hit = db
        .begin(
            "Bob",
            "s1",
            "correction",
            true,
            &strict(first.turn),
            |_, _| Ok(()),
        )
        .unwrap();
    assert_eq!(hit.status, "queued");
    let absorbed = db
        .absorb(
            first.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    assert_eq!(absorbed.outcomes[0].0, hit.turn);
    // One that misses its boundary is never absorbed by the next turn and
    // never starts as new work.
    let late = db
        .begin(
            "Bob",
            "s2",
            "too late",
            true,
            &strict(first.turn),
            |_, _| Ok(()),
        )
        .unwrap();
    let plain = db
        .begin(
            "Bob",
            "r2",
            "next",
            true,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            |_, _| Ok(()),
        )
        .unwrap();
    db.append(first.turn, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(first.turn, None).unwrap();
    // The strict steer is the head of the line and cannot start.
    assert_eq!(db.turn_status("Bob", late.turn).unwrap(), "ready");
    assert_eq!(
        db.start(late.turn, |_, _| Ok(())).unwrap_err().code,
        "stale_turn"
    );
    let (_, outcome) = db.end_queued(late.turn, &Error::new("stale_turn")).unwrap();
    assert_eq!(
        (outcome["status"].as_str(), outcome["error"].as_str()),
        (Some("failed"), Some("stale_turn"))
    );
    db.start(plain.turn, |_, _| Ok(())).unwrap();
    // A strict steer for the finished turn is not absorbed by the running one.
    assert_eq!(
        db.begin("Bob", "s3", "stale", true, &strict(first.turn), |_, _| Ok(
            ()
        ))
        .unwrap_err()
        .code,
        "stale_turn"
    );
    assert!(
        db.absorb(
            plain.turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true
        )
        .unwrap()
        .outcomes
        .is_empty()
    );
}

/// A bot keeps how full its context is as its conversation's last round
/// left it: that round's input and output, the last attempt's after a
/// fallback, with the window it was served in. A summary's call, or a
/// round whose window is unknown, leaves what it says alone.
#[test]
fn a_bot_keeps_its_context_as_its_last_round_left_it() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    assert_eq!(db.inspect("Bob").unwrap().context, None);
    let listed = serde_json::to_value(db.inspect("Bob").unwrap()).unwrap();
    assert!(listed.get("context_tokens").is_none());
    let turn = db
        .begin(
            "Bob",
            "c1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let served = |input, output, window| Usage {
        input_tokens: input,
        output_tokens: output,
        context_window: window,
        ..Usage::default()
    };
    db.append(
        turn,
        vec![assistant("one")],
        &[],
        Some(&served(1000, 50, 200_000)),
    )
    .unwrap();
    let record = serde_json::to_value(db.inspect("Bob").unwrap()).unwrap();
    assert_eq!(
        (&record["context_tokens"], &record["context_window"]),
        (&json!(1050), &json!(200_000))
    );
    // A summary is not the conversation's own round.
    db.compaction_usage(turn, Some(&served(9000, 400, 400_000)))
        .unwrap();
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(
        (bot.context, bot.context_window),
        (Some(1050), Some(200_000))
    );
    // After a fallback the totals add up both attempts; the next call reads
    // what the last one read and wrote. Its window unknown, the last stays.
    let attempt = |input, output| ModelTokens {
        model: "m".into(),
        provider: None,
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        tier: Default::default(),
    };
    let fell_back = Usage {
        models: vec![attempt(1200, 0), attempt(1300, 70)],
        ..served(2500, 70, 0)
    };
    db.append(turn, vec![assistant("two")], &[], Some(&fell_back))
        .unwrap();
    db.finish(turn, None).unwrap();
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(
        (bot.context, bot.context_window),
        (Some(1370), Some(200_000))
    );
}

/// Schema 127 keeps each bot's context on its row: a store from 126 comes
/// forward with each bot's read from its newest round still kept, a
/// summary's passed over, the window from the newest round that knew it,
/// and none for a bot that never ran one.
#[test]
fn schema_127_reads_each_bot_s_context_from_its_newest_round() {
    let path = std::env::temp_dir().join(format!("agent-schema127-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.create("Carol", Some("/synthetic"), binding()).unwrap();
        let round = |db: &mut Database, request: &str, input, output| {
            let turn = (db.begin(
                "Bob",
                request,
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            ))
            .unwrap()
            .turn;
            let usage = Usage {
                input_tokens: input,
                output_tokens: output,
                context_window: 128_000,
                ..Usage::default()
            };
            db.append(turn, vec![assistant("done")], &[], Some(&usage))
                .unwrap();
            turn
        };
        let first = round(&mut db, "c1", 500, 20);
        db.finish(first, None).unwrap();
        let newest = round(&mut db, "c2", 800, 30);
        db.compaction_usage(newest, Some(&usage(5000, 300, "m")))
            .unwrap();
        // A failed attempt is billed with no window: the one before stands.
        db.failed_usage(newest, &usage(900, 0, "m"), 0, None)
            .unwrap();
        db.finish(newest, None).unwrap();
    }
    // As 126 wrote it: what release/store_down.py's step leaves.
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE bots DROP COLUMN context_tokens; ALTER TABLE bots DROP COLUMN context_window;
             PRAGMA user_version=126;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(
        (bob.context, bob.context_window),
        (Some(900), Some(128_000))
    );
    let carol = db.inspect("Carol").unwrap();
    assert_eq!((carol.context, carol.context_window), (None, None));
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cached_input_tokens_are_kept_per_turn_and_per_bot_with_their_ratio() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            |_, _| Ok(()),
        )
        .unwrap()
        .turn;
    let cold = Usage {
        input_tokens: 100,
        output_tokens: 10,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        sent_ms: 0,
        models: Vec::new(),
        served_model: String::new(),
        context_window: 0,
        model_ms: 0,
        first_token_ms: 0,
        daemon_ms: 0,
        speed: None,
        tier: Default::default(),
    };
    let warm = Usage {
        input_tokens: 300,
        output_tokens: 10,
        cached_input_tokens: 240,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        sent_ms: 0,
        models: Vec::new(),
        served_model: String::new(),
        context_window: 0,
        model_ms: 0,
        first_token_ms: 0,
        daemon_ms: 0,
        speed: None,
        tier: Default::default(),
    };
    db.append(turn, vec![assistant("one")], &[], Some(&cold))
        .unwrap();
    db.append(turn, vec![assistant("two")], &[], Some(&warm))
        .unwrap();
    db.finish(turn, None).unwrap();
    let listed = db.turns("Bob", 0, None, 10, false).unwrap();
    let row = &listed["turns"][0];
    assert_eq!(
        (
            row["input_tokens"].as_i64(),
            row["cached_input_tokens"].as_i64()
        ),
        (Some(400), Some(240))
    );
    assert_eq!(row["cache_hit"], 0.6);
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(
        (bot.input_tokens, bot.cached_input_tokens, bot.cache_hit),
        (400, 240, 0.6)
    );
    assert_eq!(bot.tokens_used, 420);
    let page = db.list(None, 10, None, false, None, false, None).unwrap();
    assert_eq!(page["bots"][0]["cache_hit"], 0.6);
    assert_eq!(agent_runtime::store::cache_hit(0, 0), 0.0);
    assert_eq!(agent_runtime::store::cache_hit(1, 3), 0.333);
}

#[test]
fn cache_migration_rebuilds_retained_usage_or_rolls_back_when_pruned() {
    for pruned in [false, true] {
        let path = std::env::temp_dir().join(format!(
            "agent-cache-migrate-{}-{pruned}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            db.create("Bob", Some("/synthetic"), binding()).unwrap();
            let first = db
                .begin(
                    "Bob",
                    "1",
                    "first",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            for (input, cached) in [(100, 0), (300, 240)] {
                db.append(
                    first,
                    vec![assistant("answer")],
                    &[],
                    Some(&Usage {
                        input_tokens: input,
                        cached_input_tokens: cached,
                        cache_write_tokens: 0,
                        cache_write_1h_tokens: 0,
                        sent_ms: 0,
                        output_tokens: 10,
                        models: Vec::new(),
                        served_model: String::new(),
                        context_window: 0,
                        model_ms: 0,
                        first_token_ms: 0,
                        daemon_ms: 0,
                        speed: None,
                        tier: Default::default(),
                    }),
                )
                .unwrap();
            }
            db.finish(first, None).unwrap();
            db.fork(
                "Bob",
                "Fork",
                Fork {
                    workspace: Some("/synthetic"),
                    ..Fork::default()
                },
            )
            .unwrap();
            let second = db
                .begin(
                    "Bob",
                    "2",
                    "second",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            db.failed_usage(
                second,
                &Usage {
                    input_tokens: 100,
                    cached_input_tokens: 40,
                    cache_write_tokens: 0,
                    cache_write_1h_tokens: 0,
                    sent_ms: 0,
                    output_tokens: 10,
                    models: Vec::new(),
                    served_model: String::new(),
                    context_window: 0,
                    model_ms: 0,
                    first_token_ms: 0,
                    daemon_ms: 0,
                    speed: None,
                    tier: Default::default(),
                },
                100,
                None,
            )
            .unwrap();
            db.finish(second, Some(&Error::new("provider_incomplete")))
                .unwrap();
            if pruned {
                db.prune("Bob", 1).unwrap();
            }
        }
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "ALTER TABLE turns DROP COLUMN cached_input_tokens;
            ALTER TABLE bots DROP COLUMN input_tokens;
            ALTER TABLE bots DROP COLUMN cached_input_tokens; PRAGMA user_version=18;",
        )
        .unwrap();
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        if pruned {
            assert_eq!(
                Database::initialize(conn).err().unwrap().code,
                "store_migration_usage_unavailable"
            );
            let conn = Connection::open(&path).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                    .unwrap(),
                18
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('bots') WHERE name='input_tokens'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                0
            );
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                events
            );
            assert_eq!(
                conn.query_row("SELECT tokens_used FROM bots WHERE name='Bob'", [], |r| r
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
                530
            );
        } else {
            let db = Database::initialize(conn).unwrap();
            let bot = db.inspect("Bob").unwrap();
            assert_eq!(
                (bot.input_tokens, bot.cached_input_tokens, bot.tokens_used),
                (500, 280, 530)
            );
            assert_eq!(bot.cache_hit, 0.56);
            let turns = db.turns("Bob", 0, None, 10, false).unwrap();
            assert_eq!(turns["turns"][0]["cached_input_tokens"], 240);
            assert_eq!(turns["turns"][1]["cached_input_tokens"], 40);
            let fork = db.inspect("Fork").unwrap();
            assert_eq!(
                (
                    fork.input_tokens,
                    fork.cached_input_tokens,
                    fork.tokens_used
                ),
                (0, 0, 0)
            );
            drop(db);
            let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            assert_eq!(db.inspect("Bob").unwrap().cache_hit, 0.56);
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn schema_45_events_name_identities_bot_id() {
    let path = std::env::temp_dir().join(format!("agent-schema45-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
    }
    // Before 46 a made bot's event named its identity `id`, and a sender's too.
    Connection::open(&path)
        .unwrap()
        .older(
            "UPDATE events SET data=json_set(json_remove(data,'$.bot_id'),'$.id',json_extract(data,'$.bot_id'))
             WHERE kind='created';
             UPDATE events SET data=json_set(data,'$.from',json_object('bot','Ann','turn',3,'id',7))
             WHERE kind='accepted';
             PRAGMA user_version=45;",
        )
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let conn = Connection::open(&path).unwrap();
    let data = |kind: &str| -> Value {
        let text: String = conn
            .query_row(
                "SELECT data FROM events WHERE kind=? ORDER BY id LIMIT 1",
                [kind],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let created = data("created");
    assert_eq!((&created["bot_id"], created.get("id")), (&json!(1), None));
    assert_eq!(
        data("accepted")["from"],
        json!({"bot":"Ann","turn":3,"bot_id":7})
    );
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    drop(conn);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_46_settings_keep_turns_as_prune_names_it() {
    let path = std::env::temp_dir().join(format!("agent-schema46-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let settings = Settings {
        keep_turns: Some(1),
        ..Settings::default()
    };
    let made = || Binding {
        settings: settings.clone(),
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), made()).unwrap();
    }
    // Before 47 a bot's settings and its creation named retention `retain_turns`.
    Connection::open(&path)
        .unwrap()
        .older(
            "UPDATE bots SET settings='{\"retain_turns\":1}',
             creation=json_set(json_remove(creation,'$.request.settings.keep_turns'),'$.request.settings.retain_turns',1);
             PRAGMA user_version=46;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // The bot reads its setting, and a resend of its creation is still the same request.
    let (again, event) = db.create("Bob", Some("/synthetic"), made()).unwrap();
    assert_eq!((again.settings, event), (settings, None));
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    db.retain("Bob", None).unwrap();
    let finished = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event"] == "turn_finished")
        .count();
    assert_eq!(finished, 1);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_98_hidden_senders_become_an_empty_trailer() {
    let path = std::env::temp_dir().join(format!("agent-schema98-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let quiet = Settings {
        trailer: Some(Vec::new()),
        ..Settings::default()
    };
    let made = |settings: &Settings| Binding {
        settings: settings.clone(),
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), made(&quiet)).unwrap();
        db.create("Carol", Some("/synthetic"), made(&Settings::default()))
            .unwrap();
    }
    // Before 99 a bot hid its senders with `hide_senders`, in its settings,
    // its creation and a change kept for its turn's end.
    Connection::open(&path)
        .unwrap()
        .before_107(
            "UPDATE bots SET settings='{\"hide_senders\":true}',
             creation=json_set(json_remove(creation,'$.request.settings.trailer'),'$.request.settings.hide_senders',json('true'))
             WHERE name='Bob';
             UPDATE bots SET configure_pending='{\"settings\":{\"hide_senders\":true}}' WHERE name='Carol';
             PRAGMA user_version=98;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // It names nothing, and a resend of its creation is still the same request.
    let (again, event) = db.create("Bob", Some("/synthetic"), made(&quiet)).unwrap();
    assert_eq!((again.settings, event), (quiet, None));
    assert_eq!(
        db.inspect("Carol").unwrap().configure_pending,
        Some(json!({"settings": {"trailer": []}}))
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A store in a file, which a second connection can read.
fn file_db(tag: &str) -> (Database, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("agent-{tag}-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    (
        Database::initialize(Connection::open(&path).unwrap()).unwrap(),
        path,
    )
}
/// A number the store at `path` holds, read as SQL.
fn count(path: &std::path::Path, sql: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}
/// A declared tool for these tests, by name.
fn tool_named(name: &str) -> Declared {
    serde_json::from_value(json!({"name": name, "description": "A tool.",
        "parameters": {"type": "object"}}))
    .unwrap()
}

#[test]
fn a_declared_list_is_stored_once_and_let_go_when_no_bot_holds_it() {
    let (mut db, path) = file_db("lists-once");
    let tools: Vec<Declared> = (0..8).map(|i| tool_named(&format!("t{i}"))).collect();
    let list = ToolList::new(tools.clone()).unwrap();
    let digest = list.digest().unwrap().to_owned();
    assert!(agent_runtime::tools::is_digest(&digest));
    for name in ["A", "B", "C"] {
        db.create(
            name,
            Some("/synthetic"),
            Binding {
                declared: Some(&list),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    }
    // One row for the list; each bot's row holds its digest.
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 1);
    assert_eq!(
        count(&path, "SELECT MAX(length(declared)) FROM bots"),
        digest.len() as i64
    );
    // A bot read shows the tools and their digest; a listing the digest.
    let a = db.inspect("A").unwrap();
    assert_eq!(**a.declared, tools);
    let record = serde_json::to_value(&a).unwrap();
    assert_eq!(record["declared_digest"], json!(digest));
    assert_eq!(record["declared"].as_array().unwrap().len(), 8);
    let listed = db.list(None, 64, None, false, None, false, None).unwrap();
    assert!(
        (listed["bots"].as_array().unwrap())
            .iter()
            .all(|bot| bot["declared_digest"] == json!(digest) && bot["declared"].is_null())
    );
    // Every holder in this process shares one parsed copy.
    let b = db.inspect("B").unwrap();
    assert!(std::ptr::eq(a.declared.as_ptr(), b.declared.as_ptr()));
    // The same list again is no change.
    assert!(!db.set_declared("A", None, &list).unwrap());
    // Moving every holder off the list lets it go; until then it stays.
    let other = ToolList::new(vec![tool_named("other")]).unwrap();
    assert!(db.set_declared("A", None, &other).unwrap());
    assert!(db.set_declared("B", None, &ToolList::default()).unwrap());
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 2);
    assert_eq!(db.tool_list(&digest).unwrap(), list);
    db.delete_bot("C").unwrap();
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 1);
    assert_eq!(
        count(
            &path,
            "SELECT COUNT(*) FROM tool_lists WHERE digest IN (SELECT declared FROM bots)"
        ),
        1
    );
    drop((list, a, b));
    assert_eq!(db.tool_list(&digest).unwrap_err().code, "tool_list_unknown");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_bot_made_by_another_takes_one_stored_list() {
    let (mut db, path) = file_db("lists-made");
    let mut once: Declared = tool_named("own");
    once.inherit = Inherit::Generations(1);
    let lead = ToolList::new(vec![tool_named("start"), once]).unwrap();
    let (made, _) = db
        .create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&lead),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    let child = |db: &mut Database, name: &str| {
        let mut b = binding();
        b.created_by = Some("Lead");
        b.created_by_id = Some(made.bot_id);
        db.create(name, Some("/synthetic"), b).unwrap().0
    };
    // Each takes the list a generation fewer, one list for all of them.
    let (one, two) = (child(&mut db, "T1"), child(&mut db, "T2"));
    assert_eq!(one.declared.digest(), two.declared.digest());
    assert_ne!(one.declared.digest(), lead.digest());
    assert_eq!(one.declared[1].inherit, Inherit::Generations(0));
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 2);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_100_declared_tools_move_to_lists_by_digest() {
    let path = std::env::temp_dir().join(format!("agent-schema100-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let tools = vec![tool_named("start"), tool_named("react")];
    let text = serde_json::to_string(&tools).unwrap();
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for name in ["Bob", "Carol"] {
            db.create(
                name,
                Some("/synthetic"),
                Binding {
                    request_id: Some("once"),
                    starts_line: false,
                    profile: None,
                    ..binding()
                },
            )
            .unwrap();
        }
    }
    // Before 101 each bot's row held its own copy, and so did the record of
    // a creation that declared some.
    let old = Connection::open(&path).unwrap();
    old.before_107("DROP TABLE tool_lists; DROP INDEX bots_declared; PRAGMA user_version=100;")
        .unwrap();
    old.execute(
        "UPDATE bots SET declared=?1, creation=json_set(creation,'$.request.declare',json(?1))",
        [&text],
    )
    .unwrap();
    drop(old);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let list = ToolList::new(tools.clone()).unwrap();
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 1);
    assert_eq!(**db.inspect("Bob").unwrap().declared, tools);
    assert_eq!(
        db.inspect("Carol").unwrap().declared.digest(),
        list.digest()
    );
    // A resend of the creation, with the list or its digest, is the same request.
    let (again, event) = db
        .create(
            "Bob",
            Some("/synthetic"),
            Binding {
                declared: Some(&list),
                sets: None,
                select: None,
                request_id: Some("once"),
                starts_line: false,
                profile: None,
                ..binding()
            },
        )
        .unwrap();
    assert_eq!((again.name.as_str(), event), ("Bob", None));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_47_turns_take_their_own_token_cap() {
    let path = std::env::temp_dir().join(format!("agent-schema47-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let usage = |input_tokens, output_tokens| Usage {
        input_tokens,
        output_tokens,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        sent_ms: 0,
        models: Vec::new(),
        served_model: String::new(),
        context_window: 0,
        model_ms: 0,
        first_token_ms: 0,
        daemon_ms: 0,
        speed: None,
        tier: Default::default(),
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r1",
                "p1",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("one")], &[], Some(&usage(100, 20)))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    // Before 48 no turn had a cap of its own.
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN budget_tokens; PRAGMA user_version=47;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let capped = TurnOptions {
        budget_tokens: Some(300),
        budget_counts: Counts::Work,
        ..TurnOptions::default()
    };
    let turn = db
        .begin("Bob", "r2", "p2", true, &capped, allow_provider)
        .unwrap()
        .turn;
    // The cap counts from the bot's total when the turn began, however much
    // of it the turn has already spent when its engine reloads it.
    let check = |db: &Database| {
        let mut bot = db.inspect("Bob").unwrap();
        bot.turn_budget = db.context(turn).unwrap().budget;
        bot
    };
    // Its history is read through its head: the call sends nothing new.
    round(&mut db, turn, "two", usage(100, 20), 0);
    let bot = check(&db);
    let cap = TurnBudget {
        tokens: 300,
        until: 420,
        counts: Counts::Work,
    };
    assert_eq!(
        (bot.turn_budget, bot.room()),
        (Some(cap), Some((280, Limit::TurnBudget)))
    );
    assert!(bot.exhausted().is_none());
    // A call that sends 280 new, and 20 come out.
    round(&mut db, turn, "three", usage(400, 20), 280);
    let error = check(&db).exhausted().unwrap();
    assert_eq!(error.code, "turn_budget_exhausted");
    assert_eq!(
        error.facts.map(|facts| Value::Object(*facts)),
        Some(json!({"turn_budget_tokens":300,"budget_counts":"work","turn_work_tokens":320}))
    );
    db.finish(turn, None).unwrap();
    // A resend names the same cap; the earlier turn reports none.
    let other = TurnOptions {
        budget_tokens: Some(200),
        budget_counts: Counts::Work,
        ..TurnOptions::default()
    };
    assert_eq!(
        db.begin("Bob", "r2", "p2", true, &other, allow_provider)
            .unwrap_err()
            .code,
        "idempotency_conflict"
    );
    let page = db.turns("Bob", 0, None, 256, false).unwrap();
    let caps: Vec<_> = page["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["budget_tokens"].clone())
        .collect();
    assert_eq!(caps, [Value::Null, json!(300)]);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn bot_identities_are_assigned_in_creation_order_and_never_reused() {
    let path = std::env::temp_dir().join(format!("agent-identity-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let (bob, event) = db.create("Bob", Some("/synthetic"), binding()).unwrap();
        assert_eq!(
            (bob.bot_id, event.unwrap()["data"]["bot_id"].as_i64()),
            (1, Some(1))
        );
        converse(&mut db, "Bob", 1);
        let (fork, event) = db
            .fork(
                "Bob",
                "Fork",
                Fork {
                    workspace: Some("/synthetic"),
                    ..Fork::default()
                },
            )
            .unwrap();
        assert_eq!(
            (fork.bot_id, event.unwrap()["data"]["bot_id"].as_i64()),
            (2, Some(2))
        );
        assert_eq!(db.identity("Bob", Some(1)).unwrap(), 1);
        let stale = db.identity("Fork", Some(1)).unwrap_err();
        assert_eq!(stale.code, "bot_not_found");
        assert!(stale.detail.unwrap().contains("identity 2"));
        assert_eq!(
            db.identity("Nobody", None).unwrap_err().code,
            "bot_not_found"
        );
        db.delete_bot("Fork").unwrap();
        assert_eq!(
            db.create("Fork", Some("/synthetic"), binding())
                .unwrap()
                .0
                .bot_id,
            3
        );
    }
    // A schema-20 store numbers its bots in creation order once; a reset
    // version keeps the identities it already has.
    {
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "DROP INDEX bots_id; ALTER TABLE bots DROP COLUMN id; DROP TABLE bot_sequence;
             PRAGMA user_version=20;",
        )
        .unwrap();
    }
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.inspect("Bob").unwrap().bot_id, 1);
        assert_eq!(db.inspect("Fork").unwrap().bot_id, 2);
        assert_eq!(
            db.create("New", Some("/synthetic"), binding())
                .unwrap()
                .0
                .bot_id,
            3
        );
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.older("PRAGMA user_version=20;").unwrap();
    }
    {
        let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.inspect("New").unwrap().bot_id, 3);
        assert_eq!(
            db.list(None, 8, None, false, None, false, None).unwrap()["bots"][0]["bot_id"],
            1
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn identity_migration_seeds_allocation_after_sparse_and_empty_stores() {
    for empty in [false, true] {
        let path = std::env::temp_dir().join(format!(
            "agent-identity-gaps-{}-{empty}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            if !empty {
                for name in ["First", "Deleted", "Last"] {
                    db.create(name, Some("/synthetic"), binding()).unwrap();
                }
                db.delete_bot("Deleted").unwrap();
            }
        }
        {
            let conn = Connection::open(&path).unwrap();
            conn.older(
                "DROP INDEX bots_id; ALTER TABLE bots DROP COLUMN id; DROP TABLE bot_sequence;
                 PRAGMA user_version=20;",
            )
            .unwrap();
        }
        let last;
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            let maximum = if empty {
                0
            } else {
                let first = db.inspect("First").unwrap().bot_id;
                let last = db.inspect("Last").unwrap().bot_id;
                assert!(first > 0 && last > first);
                last
            };
            let created = db.create("New", Some("/synthetic"), binding()).unwrap().0;
            assert!(created.bot_id > maximum);
            last = db
                .fork("New", "Fork", Fork { ..Fork::default() })
                .unwrap()
                .0
                .bot_id;
            assert!(last > created.bot_id);
            db.delete_bot("Fork").unwrap();
        }
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            assert!(db.create("AfterRestart", None, binding()).unwrap().0.bot_id > last);
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn deletion_runs_in_pieces_refuses_work_and_resumes_after_interruption() {
    let path =
        std::env::temp_dir().join(format!("agent-delete-pieces-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=40 {
            converse(&mut db, "Bob", n);
        }
        db.fork(
            "Bob",
            "branch",
            Fork {
                workspace: Some("/synthetic"),
                ..Fork::default()
            },
        )
        .unwrap();
        for n in 41..=44 {
            converse(&mut db, "Bob", n);
        }
        // Pieces of 16 turns: records, then turn rows, then nodes, then the bot.
        let (id, first) = db.start_delete_bot("Bob", 16).unwrap();
        assert_eq!(
            (
                first["done"].as_bool(),
                first["events"].as_i64().unwrap() > 0
            ),
            (Some(false), true)
        );
        assert_eq!(db.inspect("Bob").unwrap().status, "deleting");
        assert_eq!(db.identity("Bob", None).unwrap_err().code, "bot_not_found");
        assert_eq!(
            db.begin(
                "Bob",
                "late",
                "p",
                true,
                &TurnOptions::default(),
                allow_provider
            )
            .unwrap_err()
            .code,
            "bot_not_found"
        );
        assert_eq!(
            db.begin(
                "Bob",
                "r1",
                "p1",
                true,
                &TurnOptions::default(),
                allow_provider
            )
            .unwrap_err()
            .code,
            "bot_not_found"
        );
        assert_eq!(
            db.fork("Bob", "late", Fork { ..Fork::default() })
                .unwrap_err()
                .code,
            "bot_not_found"
        );
        // The name is held, by the identity being deleted, until it is gone.
        let taken = db.create("Bob", None, binding()).unwrap_err();
        assert_eq!(
            (taken.code.as_str(), taken.facts.unwrap()["bot_id"].as_i64()),
            ("bot_exists", Some(id))
        );
        assert_eq!(
            db.delete_bot_piece("Bob", id, None, 16).unwrap()["done"],
            false
        );
    }
    // Reopening finishes the deletion; the branch keeps the shared prefix.
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.inspect("Bob").unwrap_err().code, "bot_not_found");
        assert_eq!(stored(&mut db, "branch").len(), 80);
        assert!(
            db.history_read("branch", 40, 0, 65536).unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("p40")
        );
    }
    let conn = Connection::open(&path).unwrap();
    for (table, column) in [
        ("turns", "bot"),
        ("events", "bot"),
        ("retained_turns", "bot"),
        ("checkpoints", "bot"),
    ] {
        let left: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {column}='Bob'"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    // The branch's 80 nodes are all that survive: Bob's suffix of 8 is gone.
    let nodes: i64 = conn
        .query_row("SELECT count(*) FROM nodes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(nodes, 80);
    drop(conn);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn explicit_prune_pieces_cover_the_same_records_as_one_pass() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=40 {
        converse(&mut db, "Bob", n);
    }
    let id = db.inspect("Bob").unwrap().bot_id;
    let mut after = 0;
    let mut events = 0;
    let mut pieces = 0;
    loop {
        let piece = db.prune_piece("Bob", id, 2, after, 16).unwrap();
        events += piece["events"].as_i64().unwrap();
        pieces += 1;
        match piece["next_after"].as_i64() {
            Some(next) => after = next,
            None => break,
        }
    }
    // 38 turns of three events each, in three pieces of at most 16 turns.
    assert_eq!((events, pieces), (38 * 3, 3));
    assert_eq!(db.prune("Bob", 2).unwrap()["events"], 0);
    let page = db.events("Bob", 0, 256).unwrap();
    assert!(page["pruned_before"].as_i64().unwrap() > 0);
    assert_eq!(page["events"].as_array().unwrap().len(), 1 + 2 * 3);
}

#[test]
fn stale_deletion_piece_cannot_remove_a_replacement_bot() {
    let mut db = db();
    let original = db
        .create("Bob", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    converse(&mut db, "Bob", 1);
    converse(&mut db, "Bob", 2);
    let (id, first) = db.start_delete_bot("Bob", 1).unwrap();
    assert_eq!(id, original);
    assert_eq!(first["done"], false);
    // Another deletion finishes while the first caller is between pieces.
    db.delete_bot("Bob").unwrap();
    let replacement = db
        .create("Bob", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    assert_ne!(original, replacement);
    converse(&mut db, "Bob", 3);
    let history = stored(&mut db, "Bob");
    assert_eq!(
        db.delete_bot_piece("Bob", original, None, 1)
            .unwrap_err()
            .code,
        "bot_not_found"
    );
    assert_eq!(db.inspect("Bob").unwrap().bot_id, replacement);
    assert_eq!(db.inspect("Bob").unwrap().status, "completed");
    assert_eq!(stored(&mut db, "Bob"), history);
    assert!(db.delete_bot("Bob").is_ok());
}

#[test]
fn deletion_pieces_report_replay_gaps_until_the_bot_is_gone() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=10 {
        converse(&mut db, "Bob", n);
    }
    let original = db.events("Bob", 0, 256).unwrap();
    let first_cursor = original["events"][0]["cursor"].as_i64().unwrap();
    let last_cursor = original["next_cursor"].as_i64().unwrap();
    db.create("Other", None, binding()).unwrap();
    let other = db.events("Other", 0, 256).unwrap();
    let (id, mut piece) = db.start_delete_bot("Bob", 4).unwrap();
    while piece["done"] != true {
        let page = db.events("Bob", first_cursor, 256).unwrap();
        // Deletion reserves its whole event range as a conservative gap,
        // including the later piece that removes all remaining bot events.
        assert_eq!(page["pruned_before"], last_cursor);
        assert_eq!(
            db.events_after(first_cursor, 256).unwrap()["pruned_before"],
            last_cursor
        );
        assert!(
            db.events("Bob", last_cursor, 256)
                .unwrap()
                .get("pruned_before")
                .is_none()
        );
        assert_eq!(db.events("Other", 0, 256).unwrap(), other);
        piece = db.delete_bot_piece("Bob", id, None, 4).unwrap();
    }
    assert_eq!(db.events("Bob", 0, 256).unwrap_err().code, "bot_not_found");
}

#[test]
fn stale_prune_piece_preserves_replacement_records() {
    let mut db = db();
    let original = db
        .create("Bob", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    for n in 1..=10 {
        converse(&mut db, "Bob", n);
    }
    let first = db.prune_piece("Bob", original, 1, 0, 4).unwrap();
    let after = first["next_after"].as_i64().unwrap();
    db.delete_bot("Bob").unwrap();
    let replacement = db
        .create("Bob", Some("/synthetic"), binding())
        .unwrap()
        .0
        .bot_id;
    assert_ne!(original, replacement);
    for n in 11..=12 {
        converse(&mut db, "Bob", n);
    }
    let events = db.events("Bob", 0, 256).unwrap();
    let history = stored(&mut db, "Bob");
    // Both a delayed first piece and a continuation must reject name reuse.
    for cursor in [0, after] {
        assert_eq!(
            db.prune_piece("Bob", original, 1, cursor, 4)
                .unwrap_err()
                .code,
            "bot_not_found"
        );
        assert_eq!(db.events("Bob", 0, 256).unwrap(), events);
        assert_eq!(stored(&mut db, "Bob"), history);
    }
    assert!(db.prune("Bob", 1).unwrap()["events"].as_i64().unwrap() > 0);
}

#[test]
fn lineage_pages_preserve_turns_and_visit_every_node_in_both_directions() {
    let mut db = db();
    db.create("source", Some("/synthetic"), binding()).unwrap();
    let mut expected = Vec::new();
    for i in 0..6 {
        let turn = db
            .begin(
                "source",
                &format!("r{i}"),
                "prompt",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let user = db.inspect("source").unwrap().head.unwrap();
        db.append(turn, vec![assistant("answer")], &[], None)
            .unwrap();
        let reply = db.inspect("source").unwrap().head.unwrap();
        db.finish(turn, None).unwrap();
        expected.extend([(user, turn), (reply, turn)]);
    }
    db.fork("source", "branch", Fork::default()).unwrap();
    db.delete_bot("source").unwrap();
    let mut backward = Vec::new();
    let mut from = None;
    loop {
        let page = db.history_nodes("branch", from, 3, None, false).unwrap();
        backward.extend(
            page["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| (n["node"].as_i64().unwrap(), n["turn"].as_i64().unwrap())),
        );
        from = page["next_from"].as_i64();
        if from.is_none() {
            break;
        }
    }
    backward.reverse();
    assert_eq!(backward, expected);
    let mut forward = Vec::new();
    let mut min = None;
    loop {
        let page = db.history_nodes("branch", None, 3, min, true).unwrap();
        forward.extend(
            page["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .map(|n| (n["node"].as_i64().unwrap(), n["turn"].as_i64().unwrap())),
        );
        min = page["next_newer"].as_i64();
        if min.is_none() {
            break;
        }
    }
    assert_eq!(forward, expected);
}

#[test]
fn history_pages_stop_at_their_byte_budget_and_continue() {
    // 120 turns, each in its own 3 KB folder: a page of all 240 nodes would
    // list 360 KB of folders.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut expected = Vec::new();
    for n in 0..120 {
        let options = TurnOptions {
            workspace: Some(format!("/synthetic/{n:03}/{}", "f".repeat(3000))),
            ..TurnOptions::default()
        };
        let turn = db
            .begin(
                "Bob",
                &format!("r{n}"),
                "go",
                true,
                &options,
                allow_provider,
            )
            .unwrap()
            .turn;
        expected.push(db.inspect("Bob").unwrap().head.unwrap());
        db.append(turn, vec![assistant("done")], &[], None).unwrap();
        expected.push(db.inspect("Bob").unwrap().head.unwrap());
        db.finish(turn, None).unwrap();
    }
    let check = |page: &Value| -> Vec<i64> {
        assert!(
            page.to_string().len() <= 256 * 1024 + 256,
            "{}",
            page.to_string().len()
        );
        let nodes: Vec<&Value> = page["nodes"].as_array().unwrap().iter().collect();
        let mut turns: Vec<i64> = nodes.iter().map(|n| n["turn"].as_i64().unwrap()).collect();
        turns.dedup();
        turns.reverse();
        // Each turn on the page, and only those, with its own folder.
        let listed: Vec<i64> = page["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|w| {
                w["turns"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| t.as_i64().unwrap())
            })
            .collect();
        assert_eq!(listed, turns);
        nodes.iter().map(|n| n["node"].as_i64().unwrap()).collect()
    };
    let mut backward = Vec::new();
    let mut from = None;
    let mut pages = 0;
    loop {
        let page = db.history_nodes("Bob", from, 400, None, false).unwrap();
        let nodes = check(&page);
        assert!(nodes.len() < 240);
        backward.extend(nodes);
        pages += 1;
        from = page["next_from"].as_i64();
        if from.is_none() {
            break;
        }
    }
    assert!(pages > 1);
    backward.reverse();
    assert_eq!(backward, expected);
    let mut forward = Vec::new();
    let mut min = None;
    loop {
        let page = db.history_nodes("Bob", None, 400, min, true).unwrap();
        forward.extend(check(&page).into_iter().rev());
        min = page["next_newer"].as_i64();
        if min.is_none() {
            break;
        }
    }
    assert_eq!(forward, expected);
}

#[test]
fn a_store_from_before_skip_pointers_places_every_node() {
    let path = std::env::temp_dir().join(format!("agent-lineage-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("source", Some("/synthetic"), binding()).unwrap();
    for n in 1..=40 {
        converse(&mut db, "source", n);
    }
    db.fork("source", "branch", Fork::default()).unwrap();
    for n in 41..=50 {
        converse(&mut db, "source", n);
        converse(&mut db, "branch", n + 100);
    }
    let pages = |db: &Database| -> Vec<Value> {
        ["source", "branch"]
            .iter()
            .flat_map(|bot| {
                [
                    db.history_nodes(bot, None, 7, None, false).unwrap(),
                    db.history_nodes(bot, None, 7, Some(30), true).unwrap(),
                ]
            })
            .collect()
    };
    // node, parent, depth, skip, start
    type Place = (i64, Option<i64>, i64, Option<i64>, Option<i64>);
    let lineage = || -> Vec<Place> {
        Connection::open(&path)
            .unwrap()
            .prepare("SELECT node,parent,depth,skip,start FROM lineage ORDER BY node")
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let before = (lineage(), pages(&db));
    assert_eq!(before.0.len(), 120);
    drop(db);
    Connection::open(&path)
        .unwrap()
        .older("DROP TABLE lineage; PRAGMA user_version=72;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!((lineage(), pages(&db)), before);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_halt_keeps_where_a_refusal_s_recovery_was() {
    let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
    for (bot, full) in [
        ("Bob", (false, Some("past the window".to_owned()), None)),
        ("Ann", (true, None, None)),
        (
            "Cid",
            (
                false,
                Some("prompt is too long".to_owned()),
                Some(Unproven {
                    sent: (60_000, 20_000),
                    before: Some((80_000, 20_000)),
                }),
            ),
        ),
    ] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                bot,
                "first",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.suspend_halted(turn, Halt::Pause, (0, 0, 0), None, full.clone())
            .unwrap();
        let parked = db.waiting_turns().unwrap();
        let parked = parked.iter().find(|w| w.turn == turn).unwrap();
        assert_eq!(
            (parked.refilled, parked.refused.clone(), parked.unproven),
            full
        );
    }
}

#[test]
fn a_turn_parked_by_a_stop_continues_and_one_a_pull_parked_before_74_keeps_its_pause() {
    let path = std::env::temp_dir().join(format!("agent-halt-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "first",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.suspend_halted(turn, Halt::Shutdown, (0, 0, 0), None, (false, None, None))
        .unwrap();
    // A stop leaves no deadline: the next start wakes it at once.
    let parked = db.waiting_turns().unwrap();
    assert_eq!(
        (parked.len(), parked[0].halt, parked[0].deadline_ms),
        (1, Some(Halt::Shutdown), None)
    );
    assert_eq!(
        db.turn_view("Bob", turn).unwrap()["waiting_on"],
        json!({"resume_at_ms":null,"stopped":true})
    );
    drop(db);
    // As schema 73 wrote a pull's park.
    Connection::open(&path)
        .unwrap()
        .older(
            "UPDATE turns SET waiting=json_set(json_remove(waiting,'$.halt'),'$.pulled',json('true'));
             PRAGMA user_version=73;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.waiting_turns().unwrap()[0].halt, Some(Halt::Pause));
    assert_eq!(
        db.turn_view("Bob", turn).unwrap()["waiting_on"],
        json!({"resume_at_ms":null,"paused":true})
    );
    let raw: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT waiting FROM turns WHERE id=?", [turn], |r| r.get(0))
        .unwrap();
    assert!(!raw.contains("pulled"), "{raw}");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_halt_says_a_call_it_cut_off_has_an_unknown_outcome_and_keeps_one_it_never_started() {
    for halt in [Halt::Pause, Halt::Shutdown] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "request",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let calls = ["executing", "planned"].map(|id| ToolCall {
            custom: false,
            name: "write".into(),
            call_id: id.into(),
            arguments: r#"{"path":"file","content":"hello"}"#.into(),
            links: Default::default(),
        });
        let items = calls
            .iter()
            .map(|call| {
                serde_json::to_vec(&json!({"type":"function_call","call_id":call.call_id,
                    "name":call.name,"arguments":call.arguments}))
                .unwrap()
                .into()
            })
            .collect();
        db.append(turn, items, &calls, None).unwrap();
        db.tool_start(turn, &calls[0], false, false).unwrap();
        let Halted::Parked(events) = db
            .suspend_halted(turn, halt, (0, 0, 0), None, (false, None, None))
            .unwrap()
        else {
            panic!("a running turn parks");
        };
        let completed: Vec<_> = events
            .iter()
            .filter(|event| event["event"] == "tool_completed")
            .map(|event| {
                let data = &event["data"];
                (
                    data["call_id"].clone(),
                    data["outcome_unknown"].clone(),
                    data["cancelled"].clone(),
                )
            })
            .collect();
        assert_eq!(
            completed,
            [(json!("executing"), json!(true), json!(false))],
            "{halt:?}"
        );
        // The call it never started runs when the turn goes on.
        let (waiting, _) = cut_off(&db, turn);
        assert_eq!(waiting.pending, calls[1..], "{halt:?}");
        assert_eq!(db.inspect("Bob").unwrap().status, "paced", "{halt:?}");
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
/// A turn the daemon's process was cut off in, read back for the next start.
fn cut_off(db: &Database, turn: i64) -> (Waiting, Value) {
    let parked = db.waiting_turns().unwrap();
    let waiting = parked.into_iter().find(|w| w.turn == turn).unwrap();
    (waiting, db.turn_view("Bob", turn).unwrap())
}

#[test]
fn a_turn_the_process_ended_under_goes_on_its_model_call_charged_as_one_failed_attempt() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let before = now_ms();
    db.continue_cut_off(Some(5), |_| 300).unwrap();
    let (waiting, view) = cut_off(&db, turn);
    assert_eq!(view["status"], "paced");
    assert_eq!(view["waiting_on"]["retrying"], "process_interrupted");
    let at = view["waiting_on"]["resume_at_ms"].as_i64().unwrap();
    assert!(at >= before + 300, "{view}");
    assert_eq!(
        (
            waiting.call_attempts,
            waiting.retrying.as_deref(),
            waiting.halt,
            waiting.compaction
        ),
        (1, Some("process_interrupted"), None, true)
    );
    // The retry and the park say how many times in a row it was cut off.
    let events = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    let retry = events.iter().find(|e| e["event"] == "retry").unwrap();
    assert_eq!(
        (
            &retry["data"]["attempt"],
            &retry["data"]["error"],
            &retry["data"]["delay_ms"],
            &retry["data"]["restarts"]
        ),
        (
            &json!(1),
            &json!("process_interrupted"),
            &json!(300),
            &json!(1)
        )
    );
    let paced = events
        .iter()
        .rev()
        .find(|e| e["event"] == "turn_paced")
        .unwrap();
    assert_eq!(paced["data"]["restarts"], 1);
    // Nothing was answered for it: the bot's history is as it was.
    assert_eq!(db.inspect("Bob").unwrap().status, "paced");
}

#[test]
fn a_call_the_process_ended_under_is_answered_and_one_it_never_started_is_kept() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls = ["executing", "planned"].map(|id| ToolCall {
        custom: false,
        name: "write".into(),
        call_id: id.into(),
        arguments: r#"{"path":"file","content":"hello"}"#.into(),
        links: Default::default(),
    });
    let items = calls
        .iter()
        .map(|call| {
            serde_json::to_vec(&json!({"type":"function_call","call_id":call.call_id,
                "name":call.name,"arguments":call.arguments}))
            .unwrap()
            .into()
        })
        .collect();
    db.append(turn, items, &calls, None).unwrap();
    db.tool_start(turn, &calls[0], false, false).unwrap();
    db.continue_cut_off(Some(5), |_| 300).unwrap();
    let (waiting, view) = cut_off(&db, turn);
    // No model call was open: it goes on at once, with no attempt charged.
    assert_eq!((waiting.call_attempts, waiting.call_spent_ms), (0, 0));
    assert!(view["waiting_on"]["resume_at_ms"].as_i64().unwrap() <= now_ms());
    let events = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    assert!(!events.iter().any(|e| e["event"] == "retry"));
    let completed: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "tool_completed")
        .map(|e| {
            (
                e["data"]["call_id"].clone(),
                e["data"]["outcome_unknown"].clone(),
            )
        })
        .collect();
    assert_eq!(completed, [(json!("executing"), json!(true))]);
    let head = db.inspect("Bob").unwrap().head.unwrap();
    let said = read_item(&db, "Bob", head).unwrap();
    let output: Value = serde_json::from_str(said["output"].as_str().unwrap()).unwrap();
    assert_eq!(output["error"], "process_interrupted");
    assert!(
        output["detail"]
            .as_str()
            .unwrap()
            .contains("may have had effects"),
        "{output}"
    );
    // The call it never started waits to run, read back from the reply.
    assert_eq!(waiting.pending, calls[1..]);
}

#[test]
fn calls_never_started_are_read_back_from_either_familys_reply() {
    // An Anthropic reply's tool uses and a Responses custom call come back
    // as their provider read them.
    for (family, item, call) in [
        (
            Family::Anthropic,
            json!({"type":"message","role":"assistant","content":[
                {"type":"text","text":"on it"},
                {"type":"tool_use","id":"toolu_1","name":"write","input":{"path":"file"}}]}),
            ToolCall {
                custom: false,
                name: "write".into(),
                call_id: "toolu_1".into(),
                arguments: r#"{"path":"file"}"#.into(),
                links: Default::default(),
            },
        ),
        (
            Family::Responses,
            json!({"type":"custom_tool_call","call_id":"custom_1","name":"apply_patch",
                "input":"*** Begin Patch"}),
            ToolCall {
                custom: true,
                name: "apply_patch".into(),
                call_id: "custom_1".into(),
                arguments: json!({"input":"*** Begin Patch"}).to_string(),
                links: Default::default(),
            },
        ),
    ] {
        let mut db = db();
        let bound = Binding {
            provider: if family == Family::Anthropic {
                "anthropic"
            } else {
                "openai"
            },
            family,
            ..binding()
        };
        db.create("Bob", Some("/synthetic"), bound).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let items = vec![serde_json::to_vec(&item).unwrap().into()];
        db.append(turn, items, std::slice::from_ref(&call), None)
            .unwrap();
        db.continue_cut_off(Some(5), |_| 0).unwrap();
        let (waiting, _) = cut_off(&db, turn);
        assert_eq!(waiting.pending, [call], "{family:?}");
    }
}

#[test]
fn a_turn_cut_off_again_and_again_with_nothing_recorded_ends_at_the_limit() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let queued = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let next = db
        .begin("Bob", "n", "next", true, &queued, allow_provider)
        .unwrap()
        .turn;
    let cut = |db: &mut Database| {
        db.continue_cut_off(Some(3), |_| 0).unwrap();
        // The next start resumes it, and the process ends under it again.
        if db.turn_status("Bob", turn).unwrap() == "paced" {
            db.resume(turn).unwrap();
        }
    };
    cut(&mut db);
    cut(&mut db);
    assert_eq!(db.turn_view("Bob", turn).unwrap()["status"], "running");
    // A round recorded between is progress: the count starts over.
    let (item, asked) = call("between");
    db.append(turn, vec![item], &[asked], None).unwrap();
    cut(&mut db);
    cut(&mut db);
    let events = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    let counts: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "turn_paced")
        .map(|e| e["data"]["restarts"].clone())
        .collect();
    assert_eq!(counts, [json!(1), json!(2), json!(1), json!(2)]);
    // The third in a row ends it, saying so, and the queued message goes on.
    cut(&mut db);
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(
        (&view["status"], &view["error"], &view["restarts"]),
        (
            &json!("interrupted"),
            &json!("process_interrupted"),
            &json!(3)
        ),
        "{view}"
    );
    assert_eq!(db.turn_status("Bob", next).unwrap(), "ready");
    // No limit continues it always.
    db.start(next, allow_provider).unwrap();
    for _ in 0..8 {
        db.continue_cut_off(None, |_| 0).unwrap();
        db.resume(next).unwrap();
    }
    assert_eq!(db.turn_status("Bob", next).unwrap(), "running");
}

#[test]
fn a_turn_cut_off_after_its_final_reply_ends_with_it_and_asks_nothing_again() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // A round with a call, answered, then the reply that ends the turn,
    // recorded before the process ended and the turn's end was not.
    let (item, asked) = call("first");
    db.append(turn, vec![item], std::slice::from_ref(&asked), None)
        .unwrap();
    db.tool_start(turn, &asked, false, false).unwrap();
    db.tool_finish(turn, "first", &result("ok")).unwrap();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.continue_cut_off(Some(5), |_| 300).unwrap();
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(
        (&view["status"], &view["error"]),
        (&json!("completed"), &json!(null)),
        "{view}"
    );
    let events = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        !events
            .iter()
            .any(|e| e["event"] == "retry" || e["event"] == "turn_paced")
    );
}

#[test]
fn a_turn_cut_off_after_a_round_that_ended_it_ends_with_no_final_text() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // Words and two calls, each answered with the end mark, recorded
    // before the process ended and the turn's end was not.
    let (first, one) = call("first");
    let (second, two) = call("second");
    db.append(
        turn,
        vec![assistant("nothing to add"), first, second],
        &[one.clone(), two.clone()],
        None,
    )
    .unwrap();
    let marked = Outcome {
        ends_turn: true,
        ..result("ended")
    };
    db.tool_start(turn, &one, false, false).unwrap();
    db.tool_finish(turn, "first", &marked).unwrap();
    // One of the round's results still to come ends nothing.
    assert_eq!(db.round_ended("Bob").unwrap(), None);
    db.tool_start(turn, &two, false, false).unwrap();
    db.tool_finish(turn, "second", &marked).unwrap();
    assert_eq!(db.round_ended("Bob").unwrap(), Some(false));
    db.continue_cut_off(Some(5), |_| 300).unwrap();
    let view = db.turn_view("Bob", turn).unwrap();
    assert_eq!(view["status"], "completed", "{view}");
    let outcome = db.turn_outcome("Bob", turn).unwrap().unwrap();
    assert_eq!(
        (&outcome["ended_by_call"], &outcome["text"]),
        (&json!(true), &json!(""))
    );
    // The next turn starts with nothing counted.
    assert_eq!(db.round_ended("Bob").unwrap(), None);
}

#[test]
fn a_turn_cut_off_after_a_round_that_ended_it_is_continued_for_a_steer_that_joins() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (first, one) = call("first");
    db.append(turn, vec![first], std::slice::from_ref(&one), None)
        .unwrap();
    db.tool_start(turn, &one, false, false).unwrap();
    let marked = Outcome {
        ends_turn: true,
        ..result("ended")
    };
    db.tool_finish(turn, "first", &marked).unwrap();
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    db.begin("Bob", "r2", "also this", true, &steer, allow_provider)
        .unwrap();
    assert_eq!(db.round_ended("Bob").unwrap(), Some(true));
    // The turn goes on, as it would have, so the steer gets its round.
    db.continue_cut_off(Some(5), |_| 300).unwrap();
    let view = db.turn_view("Bob", turn).unwrap();
    assert_ne!(view["status"], "completed", "{view}");
    assert_eq!(db.round_ended("Bob").unwrap(), Some(true));
}

#[test]
fn a_round_with_an_unmarked_or_failed_result_ends_no_turn() {
    for second in [
        result("ok"),
        Outcome {
            ends_turn: true,
            failed: true,
            ..result("failed")
        },
    ] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let (first, one) = call("first");
        let (other, two) = call("second");
        db.append(turn, vec![first, other], &[one.clone(), two.clone()], None)
            .unwrap();
        db.tool_start(turn, &one, false, false).unwrap();
        let marked = Outcome {
            ends_turn: true,
            ..result("ended")
        };
        db.tool_finish(turn, "first", &marked).unwrap();
        db.tool_start(turn, &two, false, false).unwrap();
        db.tool_finish(turn, "second", &second).unwrap();
        assert_eq!(db.round_ended("Bob").unwrap(), None);
    }
}

#[test]
fn a_bots_own_restart_limit_stands_over_the_daemons() {
    let mut db = db();
    let own = |max_restarts| Binding {
        settings: Settings {
            max_restarts: Some(max_restarts),
            ..Settings::default()
        },
        ..binding()
    };
    db.create("Ann", Some("/synthetic"), own(0)).unwrap();
    db.create("Bob", Some("/synthetic"), own(2)).unwrap();
    let begin = |db: &mut Database, bot: &str| {
        db.begin(
            bot,
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    let (ann, bob) = (begin(&mut db, "Ann"), begin(&mut db, "Bob"));
    for limit in [Some(1), None] {
        db.continue_cut_off(limit, |_| 0).unwrap();
        for (bot, turn) in [("Ann", ann), ("Bob", bob)] {
            if db.turn_status(bot, turn).unwrap() == "paced" {
                db.resume(turn).unwrap();
            }
        }
    }
    // Ann set none: past the daemon's one, she goes on. Bob set two: with
    // the daemon setting none, his second ends him.
    assert_eq!(db.turn_status("Ann", ann).unwrap(), "running");
    let view = db.turn_view("Bob", bob).unwrap();
    assert_eq!(
        (&view["status"], &view["restarts"]),
        (&json!("interrupted"), &json!(2)),
        "{view}"
    );
}

#[test]
fn schema_112_counts_cut_offs_and_ends_what_an_older_daemon_left_running() {
    let path = std::env::temp_dir().join(format!("agent-restarts-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    Connection::open(&path)
        .unwrap()
        .before_114(
            "ALTER TABLE turns DROP COLUMN restarts; ALTER TABLE turns DROP COLUMN restart_head;
             PRAGMA user_version=111;",
        )
        .unwrap();
    // The daemon that left it running would have ended it at its next open.
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.turn_status("Bob", turn).unwrap(), "interrupted");
    drop(db);
    let restarts: (i64, Option<i64>) = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT restarts,restart_head FROM turns WHERE id=?",
            [turn],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(restarts, (0, None));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn schema_113_keeps_each_prompts_effort_and_a_running_turns_own() {
    let path = std::env::temp_dir().join(format!("agent-efforts-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let boosted = TurnOptions {
        effort: Some("xhigh".into()),
        ..TurnOptions::default()
    };
    let turn = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin("Bob", "r", "work", true, &boosted, allow_provider)
            .unwrap()
            .turn;
        let effort: Option<String> = Connection::open(&path)
            .unwrap()
            .query_row("SELECT effort FROM nodes WHERE turn=?", [turn], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(effort.as_deref(), Some("xhigh"));
        turn
    };
    // A store from before 113, its turn still running.
    Connection::open(&path)
        .unwrap()
        .before_114("ALTER TABLE nodes DROP COLUMN effort; PRAGMA user_version=112;")
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let effort: Option<String> = Connection::open(&path)
        .unwrap()
        .query_row("SELECT effort FROM nodes WHERE turn=?", [turn], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(effort.as_deref(), Some("xhigh"));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn absorption_leaves_steers_that_do_not_fit_the_context_queued() {
    // Bytes: a 4 KiB context keeps three quarters, 3,072 bytes, for the
    // running turn; its prompt item takes some, and two of three 1,000-byte
    // steers fit. Items: with room for two more items, two fit as well.
    // What the view sends ahead of the turn, a summary or notes, leaves
    // room for one. The whole budget takes one more.
    let reserved = |bytes, items| ContextUsage { bytes, items };
    for (context_bytes, context_items, ahead, fit) in [
        (4096usize, 4096usize, reserved(0, 0), 2),
        (8 << 20, 4, reserved(0, 0), 2),
        (4096, 4096, reserved(1100, 1), 1),
        (8 << 20, 4, reserved(0, 1), 1),
    ] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let first = db
            .begin(
                "Bob",
                "first",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let options = TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        };
        let steers: Vec<i64> = (0..3)
            .map(|n| {
                db.begin(
                    "Bob",
                    &n.to_string(),
                    &"s".repeat(1000),
                    true,
                    &options,
                    allow_provider,
                )
                .unwrap()
                .turn
            })
            .collect();
        let absorbed = db
            .absorb(
                first,
                None,
                context_bytes,
                context_items,
                ahead,
                false,
                true,
            )
            .unwrap();
        let taken: Vec<i64> = absorbed.outcomes.iter().map(|(id, _)| *id).collect();
        assert_eq!(taken, steers[..fit]);
        assert!(absorbed.capped && absorbed.next_through.is_none());
        // The next does not fit now and is not retried into a full turn.
        let again = db
            .absorb(
                first,
                None,
                context_bytes,
                context_items,
                ahead,
                false,
                true,
            )
            .unwrap();
        assert!(again.outcomes.is_empty() && again.capped);
        assert_eq!(db.turn_status("Bob", steers[fit]).unwrap(), "queued");
        // Against the whole budget, as when no summary made room, the
        // next one fits: the budget is the only reason.
        let whole = db
            .absorb(first, None, context_bytes, context_items, ahead, true, true)
            .unwrap();
        let taken: Vec<i64> = whole.outcomes.iter().map(|(id, _)| *id).collect();
        assert_eq!(taken, steers[fit..fit + 1]);
        assert_eq!(whole.capped, fit + 1 < steers.len());
    }
}

#[test]
fn absorption_counts_the_separator_of_every_item_the_request_sends() {
    // The request puts a comma between items, so a steer that fits the
    // whole budget by its bytes alone does not fit the request: the turn's
    // prompt, its reply, and the steer each take one byte more.
    for (spare, taken) in [(0, false), (2, false), (3, true)] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let options = TurnOptions::default();
        let first = db
            .begin("Bob", "first", "work", true, &options, allow_provider)
            .unwrap()
            .turn;
        // A round a summary could take, so the whole budget applies.
        db.append(first, vec![assistant(&"r".repeat(4000))], &[], None)
            .unwrap();
        let steer = db
            .begin(
                "Bob",
                "s",
                "steer",
                true,
                &TurnOptions {
                    delivery: Delivery::Steer,
                    ..TurnOptions::default()
                },
                allow_provider,
            )
            .unwrap()
            .turn;
        let (family, used, _) = db.turn_usage("Bob", first).unwrap();
        // The steer as the model reads it: its words, then its line.
        let line = [format!("[Message Bob/{steer}.]")];
        let steer_bytes = family.user_item_from("steer", &line, &[]).unwrap().len();
        let budget = used + steer_bytes + spare;
        let absorbed = db
            .absorb(first, None, budget, 64, ContextUsage::default(), true, true)
            .unwrap();
        let ids: Vec<i64> = absorbed.outcomes.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, if taken { vec![steer] } else { vec![] }, "{spare}");
    }
}

#[test]
fn a_steer_goes_past_three_quarters_only_over_what_a_summary_can_take() {
    // The same budget and steer, and the same bytes in the turn: as a
    // round, which a summary can take once the model has answered past
    // it, the steer goes in against the whole budget; as the turn's
    // prompt, which no summary takes, it would leave the turn no room
    // after any summary, so it keeps to three quarters and stays queued.
    for (prompt, round, taken) in [
        ("work".to_owned(), "r".repeat(4000), true),
        ("w".repeat(4000), String::new(), false),
    ] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let first = db
            .begin(
                "Bob",
                "first",
                &prompt,
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        if !round.is_empty() {
            db.append(first, vec![assistant(&round)], &[], None)
                .unwrap();
        }
        let steer = db
            .begin(
                "Bob",
                "s",
                "steer",
                true,
                &TurnOptions {
                    delivery: Delivery::Steer,
                    ..TurnOptions::default()
                },
                allow_provider,
            )
            .unwrap()
            .turn;
        let absorbed = db
            .absorb(first, None, 4400, 64, ContextUsage::default(), true, true)
            .unwrap();
        let ids: Vec<i64> = absorbed.outcomes.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, if taken { vec![steer] } else { vec![] }, "{taken}");
        assert_eq!(absorbed.capped, !taken);
    }
}

#[test]
fn turn_usage_counts_only_the_active_branch_including_absorbed_steers() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let old = db
        .begin(
            "Bob",
            "old",
            "old history",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(old, vec![assistant("old answer")], &[], None)
        .unwrap();
    db.finish(old, None).unwrap();
    db.fork(
        "Bob",
        "Alice",
        Fork {
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    let options = TurnOptions::default();
    let bob = db
        .begin("Bob", "current", "bob", true, &options, allow_provider)
        .unwrap()
        .turn;
    let alice = db
        .begin("Alice", "current", "alice", true, &options, allow_provider)
        .unwrap()
        .turn;
    let answer = assistant("unicode: é🙂");
    db.append(bob, vec![answer.clone(); 64], &[], None).unwrap();
    let steer_options = TurnOptions {
        delivery: Delivery::Steer,
        ..options
    };
    let steer = db
        .begin(
            "Bob",
            "steer",
            "correction",
            true,
            &steer_options,
            allow_provider,
        )
        .unwrap()
        .turn;
    db.absorb(
        bob,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let (_, bytes, count) = db.turn_usage("Bob", bob).unwrap();
    assert_eq!(count, 66);
    // Each prompt as the model reads it: its words, then its line.
    let item = |words: &str, line: String| {
        (Family::Responses.user_item_from(words, &[line], &[]))
            .unwrap()
            .len()
    };
    assert_eq!(
        bytes,
        item("bob", format!("[Message Bob/{bob}.]"))
            + 64 * answer.len()
            + item("correction", format!("[Message Bob/{steer}.]"))
    );
    let (_, bytes, count) = db.turn_usage("Alice", alice).unwrap();
    assert_eq!(
        (bytes, count),
        (item("alice", format!("[Message Alice/{alice}.]")), 1)
    );
    assert_eq!(db.turn_usage("Alice", bob).unwrap_err().code, "stale_turn");
    db.finish(bob, None).unwrap();
    assert_eq!(db.turn_usage("Bob", bob).unwrap_err().code, "stale_turn");
}

#[test]
fn pending_counters_follow_every_transition_and_bound_admission() {
    let path = std::env::temp_dir().join(format!("agent-pending-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let options = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.create("Ann", Some("/synthetic"), binding()).unwrap();
        assert_eq!(db.pending().unwrap(), (0, 0));
        let first = db
            .begin(
                "Bob",
                "r1",
                "first",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        // A running turn is not pending; queued ones count with their prompt bytes.
        assert_eq!(db.pending().unwrap(), (0, 0));
        let second = db
            .begin("Bob", "r2", "sécond", true, &options, allow_provider)
            .unwrap()
            .turn;
        let third = db
            .begin("Bob", "r3", "third", true, &steer, allow_provider)
            .unwrap()
            .turn;
        assert_eq!(db.pending().unwrap(), (2, 7 + 5));
        // A ready turn on another bot counts too; a duplicate does not.
        let ready = db
            .begin("Ann", "a1", "ready", false, &options, allow_provider)
            .unwrap();
        assert_eq!(ready.status, "ready");
        assert_eq!(db.pending().unwrap(), (3, 17));
        assert!(
            !db.begin("Ann", "a1", "ready", false, &options, allow_provider)
                .unwrap()
                .fresh
        );
        assert_eq!(db.pending().unwrap(), (3, 17));
        // Bounds: a count, then bytes; refusals write nothing.
        db.set_pending_limits(3, 0);
        let refused = db
            .begin("Ann", "a2", "more", false, &options, allow_provider)
            .unwrap_err();
        assert_eq!(refused.code, "pending_limit");
        db.set_pending_limits(0, 20);
        assert_eq!(
            db.begin("Ann", "a2", "four", false, &options, allow_provider)
                .unwrap_err()
                .code,
            "pending_limit"
        );
        assert_eq!(
            db.begin("Ann", "a2", "abc", false, &options, allow_provider)
                .unwrap()
                .status,
            "queued"
        );
        assert_eq!(db.pending().unwrap(), (4, 20));
        // A running submission is never refused by the pending bounds.
        db.create("Cid", Some("/synthetic"), binding()).unwrap();
        assert_eq!(
            db.begin("Cid", "c1", "now", true, &options, allow_provider)
                .unwrap()
                .status,
            "running"
        );
        db.set_pending_limits(0, 0);
        // Leaving: absorbed into the running turn, cancelled, started.
        assert_eq!(
            db.absorb(
                first,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true
            )
            .unwrap()
            .outcomes[0]
                .0,
            third
        );
        assert_eq!(db.pending().unwrap(), (3, 15));
        db.end_queued(second, &Error::new("cancelled")).unwrap();
        assert_eq!(db.pending().unwrap(), (2, 8));
        let (ann, turn) = db.next_ready().unwrap().unwrap();
        assert_eq!(ann, "Ann");
        db.start(turn, |_, _| Ok(())).unwrap();
        assert_eq!(db.pending().unwrap(), (1, 3));
        db.set_pending_limits(1, 0);
        assert_eq!(
            db.begin("Bob", "r4", "wait", true, &options, allow_provider)
                .unwrap_err()
                .code,
            "pending_limit"
        );
    }
    // The counters are recounted from the rows at open, after recovery has
    // ended the running turns.
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        assert_eq!(db.pending().unwrap(), (1, 3));
        // Recovery ended Bob's running turn; without a slot the next waits.
        db.begin("Bob", "r5", "again", false, &options, allow_provider)
            .unwrap();
        assert_eq!(db.pending().unwrap(), (2, 8));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn quoted_words_wait_with_their_turn_and_count_against_the_pending_bytes() {
    let path = std::env::temp_dir().join(format!(
        "agent-pending-quotes-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let quoting = |delivery| TurnOptions {
        delivery,
        quotes: vec![quote("Ann", 1, false)],
        ..TurnOptions::default()
    };
    let words = "x".repeat(4096);
    let waiting = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Ann", Some("/synthetic"), binding()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let said = db
            .begin(
                "Ann",
                "a1",
                &words,
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        assert_eq!(said, 1);
        db.finish(said, None).unwrap();
        let running = db
            .begin(
                "Bob",
                "b1",
                "go",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        // An empty prompt quoting 4 KiB waits with those 4 KiB.
        db.begin(
            "Bob",
            "b2",
            "",
            true,
            &quoting(Delivery::Queue),
            allow_provider,
        )
        .unwrap();
        let (turns, bytes) = db.pending().unwrap();
        assert_eq!(turns, 1);
        assert!(bytes as usize > words.len(), "{bytes}");
        // The bound counts them too.
        db.set_pending_limits(0, bytes as usize + 1024);
        assert_eq!(
            db.begin(
                "Bob",
                "b3",
                "",
                true,
                &quoting(Delivery::Queue),
                allow_provider
            )
            .unwrap_err()
            .code,
            "pending_limit"
        );
        db.set_pending_limits(0, 0);
        // A steer quoting them leaves the count when it is taken in.
        db.begin(
            "Bob",
            "b4",
            "",
            true,
            &quoting(Delivery::Steer),
            allow_provider,
        )
        .unwrap();
        assert_eq!(db.pending().unwrap(), (2, 2 * bytes));
        db.absorb(
            running,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        assert_eq!(db.pending().unwrap(), (1, bytes));
        bytes
    };
    // Recounted at open: the waiting turn still holds its quoted words.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.pending().unwrap(), (1, waiting));
    // It waits behind the running turn until that ends.
    assert_eq!(db.next_ready().unwrap(), None);
    db.continue_cut_off(Some(1), |_| 0).unwrap();
    assert_eq!(db.pending().unwrap(), (1, waiting));
    let (_, turn) = db.next_ready().unwrap().unwrap();
    db.start(turn, |_, _| Ok(())).unwrap();
    assert_eq!(db.pending().unwrap(), (0, 0));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn one_absorption_takes_in_quoted_words_within_its_batch_bytes() {
    let mut db = db();
    db.create("Ann", Some("/synthetic"), binding()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let said = db
        .begin(
            "Ann",
            "a1",
            &"x".repeat(200 * 1024),
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(said, None).unwrap();
    let running = db
        .begin(
            "Bob",
            "b1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // Two short steers quoting 200 KiB each: the first is always taken in,
    // the second waits for the next batch.
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        quotes: vec![quote("Ann", said, false)],
        ..TurnOptions::default()
    };
    for id in ["s1", "s2"] {
        db.begin("Bob", id, "", true, &steer, allow_provider)
            .unwrap();
    }
    let absorb = |db: &mut Database, through| {
        db.absorb(
            running,
            through,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap()
    };
    let absorbed = absorb(&mut db, None);
    assert_eq!(absorbed.outcomes.len(), 1);
    assert!(absorbed.next_through.is_some());
    let absorbed = absorb(&mut db, absorbed.next_through);
    assert_eq!(absorbed.outcomes.len(), 1);
    assert_eq!(db.pending().unwrap(), (0, 0));
}

#[test]
fn batched_history_items_validate_the_branch_and_bound_payloads() {
    let mut db = db();
    db.create("source", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "source",
            "r1",
            "prompt",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(
        turn,
        vec![
            assistant(&"x".repeat(512 * 1024)),
            assistant("small"),
            assistant("last"),
        ],
        &[],
        None,
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    db.fork("source", "branch", Fork::default()).unwrap();
    let refs = db.history_nodes("branch", None, 400, None, false).unwrap();
    let ids: Vec<i64> = refs["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node"].as_i64().unwrap())
        .collect();
    let batch = db.history_items("branch", &ids).unwrap();
    for row in batch["items"].as_array().unwrap() {
        assert_eq!(
            row["item"],
            read_item(&db, "branch", row["node"].as_i64().unwrap()).unwrap()
        );
    }
    assert_eq!(batch["items"].as_array().unwrap().len(), ids.len());
    assert!(serde_json::to_vec(&batch).unwrap().len() < 1024 * 1024);
    assert!(db.history_items("branch", &[]).is_err());
    assert!(db.history_items("branch", &[ids[0]; 401]).is_err());
    assert!(db.history_items("branch", &[ids[0], ids[0]]).is_err());
    let other = db
        .begin(
            "source",
            "r2",
            "other branch",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(
        other,
        vec![
            assistant(&"y".repeat(512 * 1024)),
            assistant(&"z".repeat(512 * 1024)),
        ],
        &[],
        None,
    )
    .unwrap();
    db.finish(other, None).unwrap();
    let refs = db.history_nodes("source", None, 400, None, false).unwrap();
    let other_ids: Vec<i64> = refs["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node"].as_i64().unwrap())
        .collect();
    assert!(db.history_items("branch", &[ids[0], other_ids[0]]).is_err());
    let batch = db.history_items("source", &other_ids).unwrap();
    assert_eq!(
        batch["items"].as_array().unwrap().len(),
        1,
        "stop before the second large item"
    );
    db.delete_bot("source").unwrap();
    assert_eq!(
        db.history_items("branch", &ids).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        ids.len()
    );
}

#[test]
fn the_context_note_lists_omitted_turns_newest_first_from_the_window_start() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=5 {
        converse(&mut db, "Bob", n);
    }
    // A prompt with a second line and one too long for the preview.
    let long = format!("{}\nsecond line", "w".repeat(300));
    let turn = db
        .begin(
            "Bob",
            "r6",
            &long,
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("r6")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    converse(&mut db, "Bob", 7);
    // The window's start is turn 7's prompt node: everything before is omitted.
    let start: i64 = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|e| e["event"] == "accepted")
        .unwrap()["data"]["node"]
        .as_i64()
        .unwrap();
    let listed = db.omitted_turns(start, 3).unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(
        (listed[0].0, listed[0].1.len()),
        (6, "w".repeat(120).len() + '…'.len_utf8())
    );
    assert!(listed[0].1.ends_with('…'));
    assert_eq!(listed[1], (5, "p5".into()));
    assert_eq!(listed[2], (4, "p4".into()));
    let all = db.omitted_turns(start, 48).unwrap();
    assert_eq!(
        all.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        vec![6, 5, 4, 3, 2, 1]
    );
    assert_eq!(all[5], (1, "p1".into()));
    // The first turn's window omits nothing.
    let first: i64 = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "accepted")
        .unwrap()["data"]["node"]
        .as_i64()
        .unwrap();
    assert!(db.omitted_turns(first, 48).unwrap().is_empty());
}

#[test]
fn schema_96_drops_the_carry_forward_note() {
    let path = std::env::temp_dir().join(format!("agent-note-96-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("done")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
    }
    // The note as schema 95 kept it: a version on the bot's head node.
    let conn = Connection::open(&path).unwrap();
    conn.before_107(
        "CREATE TABLE notes(node INTEGER PRIMARY KEY REFERENCES nodes(id),
            previous INTEGER REFERENCES notes(node), text TEXT NOT NULL);
         CREATE INDEX notes_previous ON notes(previous);
         ALTER TABLE bots ADD COLUMN note INTEGER REFERENCES notes(node);
         CREATE INDEX bots_note ON bots(note);
         INSERT INTO notes SELECT head,NULL,'rule' FROM bots WHERE name='Bob';
         UPDATE bots SET note=head WHERE name='Bob';
         PRAGMA user_version=95;",
    )
    .unwrap();
    let mut db = Database::initialize(conn).unwrap();
    let left = |sql: &str| -> bool {
        (Connection::open(&path).unwrap())
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert!(!left(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('bots') WHERE name='note')"
    ));
    assert!(!left(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name IN ('notes','bots_note','notes_previous'))"
    ));
    // The bot goes on, and its whole lineage frees.
    let turn = db
        .begin(
            "Bob",
            "2",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("ok")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    db.delete_bot("Bob").unwrap();
    assert!(!left("SELECT EXISTS(SELECT 1 FROM nodes)"));
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn fork_prompt_views_survive_source_deletion_and_reopen() {
    for family in [Family::Responses, Family::Anthropic] {
        let path = std::env::temp_dir().join(format!(
            "agent-fork-prompts-{}-{}.sqlite",
            std::process::id(),
            family.name()
        ));
        let prompts = [
            "Keep \"quotes\" and \\ paths.\nSecond line.",
            "Unicode: λ🦀",
            "",
            "latest",
        ];
        let expected;
        let cut;
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            db.create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    family,
                    ..binding()
                },
            )
            .unwrap();
            for (n, prompt) in prompts.iter().enumerate() {
                let turn = db
                    .begin(
                        "Bob",
                        &n.to_string(),
                        prompt,
                        true,
                        &TurnOptions::default(),
                        allow_provider,
                    )
                    .unwrap()
                    .turn;
                let item = match family {
                    Family::Responses => assistant(&"answer ".repeat(100)),
                    Family::Anthropic => serde_json::to_vec(&json!({"role":"assistant","content":[{"type":"text","text":"answer ".repeat(100)}]})).unwrap().into(),
                };
                db.append(turn, vec![item], &[], None).unwrap();
                db.finish(turn, None).unwrap();
            }
            let plan = compaction_plan(&db, "Bob", 1, 4096, 256).unwrap().unwrap();
            assert_eq!(plan.covered, (1, 3));
            expected = prompts[..3]
                .iter()
                .enumerate()
                .map(|(n, p)| (n as i64 + 1, (*p).to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(plan.prompts, expected);
            cut = plan.cut;
            db.fork(
                "Bob",
                "Alice",
                Fork {
                    checkpoint: None,
                    workspace: Some("/synthetic"),
                    budget_tokens: None,
                    ..Fork::default()
                },
            )
            .unwrap();
            db.delete_bot("Bob").unwrap();
        }
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            let plan = compaction_plan(&db, "Alice", 1, 4096, 256)
                .unwrap()
                .unwrap();
            assert_eq!(plan.covered, (1, 3));
            assert_eq!(plan.prompts, expected);
            assert_eq!(
                db.omitted_turns(cut, 3).unwrap(),
                vec![
                    (3, "".into()),
                    (2, prompts[1].into()),
                    (1, format!("{}…", prompts[0].lines().next().unwrap())),
                ]
            );
            db.compact(
                "Alice",
                &plan,
                "retained summary",
                None,
                0,
                agent_runtime::store::ContextUsage {
                    bytes: 4096,
                    items: 256,
                },
                Value::Null,
            )
            .unwrap();
            let view = db
                .window("Alice", 4096, 256)
                .unwrap()
                .unwrap()
                .compaction
                .unwrap();
            assert_eq!(view.covered, (1, 3));
            assert_eq!(view.prompts, expected);
            // Compaction leaves the original native items retrievable, the
            // empty prompt's text included, which a request leaves out.
            let items = db.history_items("Alice", &plan.ids).unwrap()["items"].clone();
            let items = items.as_array().unwrap();
            assert_eq!(items.len(), 6);
            for (item, prompt) in items.iter().step_by(2).zip(prompts) {
                assert_eq!(item["item"]["content"][0]["text"], prompt);
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_compaction_keeps_the_persons_messages_steers_included_and_no_one_elses() {
    // Planned whole, and walked as a catch-up in pieces.
    for max_bytes in [1 << 20, 1200] {
        let mut db = db();
        db.create("Carol", Some("/synthetic"), binding()).unwrap();
        let lookout = TurnOptions {
            origin: Some("lookout".into()),
            ..TurnOptions::default()
        };
        let steer = |options: &TurnOptions| TurnOptions {
            delivery: Delivery::Steer,
            ..options.clone()
        };
        let dana = TurnOptions {
            person: Some("Dana".into()),
            ..TurnOptions::default()
        };
        let person = TurnOptions::default();
        // Each turn: who opened it, then who steered into it.
        type Turn<'a> = (&'a str, &'a TurnOptions, &'a [(&'a str, &'a TurnOptions)]);
        let turns: [Turn; 4] = [
            (
                "first ask",
                &person,
                &[
                    ("steer one", &person),
                    ("a note from the lookout", &lookout),
                ],
            ),
            ("the lookout opens", &lookout, &[("Dana steers", &dana)]),
            ("third ask", &person, &[]),
            ("newest ask", &person, &[]),
        ];
        for (n, (opening, from, steers)) in turns.iter().enumerate() {
            let turn = db
                .begin(
                    "Carol",
                    &format!("t{n}"),
                    opening,
                    true,
                    from,
                    allow_provider,
                )
                .unwrap()
                .turn;
            for (k, (words, from)) in steers.iter().enumerate() {
                db.begin(
                    "Carol",
                    &format!("s{n}.{k}"),
                    words,
                    true,
                    &steer(from),
                    allow_provider,
                )
                .unwrap();
                db.absorb(
                    turn,
                    None,
                    8 << 20,
                    4096,
                    ContextUsage::default(),
                    false,
                    true,
                )
                .unwrap();
            }
            db.append(turn, vec![assistant(&"answer ".repeat(20))], &[], None)
                .unwrap();
            db.finish(turn, None).unwrap();
        }
        let plan = compaction_plan(&db, "Carol", 1, max_bytes, 256)
            .unwrap()
            .unwrap();
        let kept: Vec<(i64, &str)> = (plan.prompts.iter())
            .map(|(ordinal, words)| (*ordinal, words.as_str()))
            .collect();
        let whole = [
            (1, "first ask"),
            (1, "steer one"),
            (2, "Dana steers"),
            (3, "third ask"),
        ];
        // A catch-up step may stop before the newest covered turn.
        assert!(!kept.is_empty(), "{max_bytes}");
        assert_eq!(kept, whole[..kept.len()], "{max_bytes}");
    }
}

#[test]
fn the_persons_newest_messages_are_kept_and_the_one_past_the_budget_is_cut() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let words = |n: usize| format!("{n} {}", "w".repeat(1800));
    for n in 1..=20 {
        let turn = db
            .begin(
                "Bob",
                &n.to_string(),
                &words(n),
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.finish(turn, None).unwrap();
    }
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    let entry = std::mem::size_of::<(i64, String)>();
    let cost: usize = (plan.prompts.iter()).map(|(_, w)| entry + w.len()).sum();
    assert!(cost <= Database::COMPACTION_PROMPTS_BYTES);
    // Turns 1 to 19 are covered; the newest whole, in order, and the one
    // before them cut to what was left.
    let (first, rest) = plan.prompts.split_first().unwrap();
    let whole: Vec<i64> = rest.iter().map(|(ordinal, _)| *ordinal).collect();
    assert_eq!(whole, ((20 - rest.len() as i64)..20).collect::<Vec<_>>());
    for (ordinal, kept) in rest {
        assert_eq!(kept, &words(*ordinal as usize));
    }
    assert_eq!(first.0, 19 - rest.len() as i64);
    assert!(
        first.1.ends_with('…')
            && words(first.0 as usize).starts_with(&first.1[..first.1.len() - 3])
    );
}

#[test]
fn a_turns_end_says_when_its_last_summary_did_not_apply() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let finished = |entries: Vec<Value>| -> Value {
        (entries.into_iter())
            .find(|e| e["event"] == "turn_finished")
            .unwrap()["data"]
            .clone()
    };
    let refused = json!({"error":"provider_refusal","detail":"category cyber","category":"cyber"});
    let turn = db
        .begin(
            "Bob",
            "1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.compaction_failed("Bob", turn, refused.clone()).unwrap();
    db.append(turn, vec![assistant(&"answer ".repeat(200))], &[], None)
        .unwrap();
    let data = finished(db.finish(turn, None).unwrap());
    assert_eq!(data["status"], "completed");
    assert_eq!(data["compaction"], refused);
    // Kept as the turn's event, which outlives the live stream.
    let kinds: Vec<Value> = db.events("Bob", 0, 100).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["turn"] == turn && e["event"] == "compaction_failed")
        .map(|e| e["data"].clone())
        .collect();
    assert_eq!(kinds, std::slice::from_ref(&refused));
    // A turn whose summary failed, then applied, says nothing.
    let turn = db
        .begin(
            "Bob",
            "2",
            "again",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.compaction_failed("Bob", turn, refused.clone()).unwrap();
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    db.compact(
        "Bob",
        &plan,
        "summary",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 1 << 20,
            items: 4096,
        },
        Value::Null,
    )
    .unwrap();
    assert!(
        finished(db.finish(turn, None).unwrap())
            .get("compaction")
            .is_none()
    );
    // One recorded after its turn ended, by a summary started as it
    // ended, is that turn's event too.
    db.compaction_failed("Bob", turn, refused.clone()).unwrap();

    // The bot keeps its newest refusal apart from the events retention
    // prunes; a later failure of another kind lets it go.
    let last = db
        .begin(
            "Bob",
            "3",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(last, vec![assistant("done")], &[], None).unwrap();
    db.finish(last, None).unwrap();
    db.prune("Bob", 1).unwrap();
    let left = db.events("Bob", 0, 100).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "compaction_failed")
        .count();
    assert_eq!(left, 0);
    assert_eq!(db.refused_summary("Bob").unwrap(), Some(refused));
    let other = json!({"error":"compaction_not_smaller","detail":"no smaller"});
    db.compaction_failed("Bob", turn, other).unwrap();
    assert_eq!(db.refused_summary("Bob").unwrap(), None);
}

#[test]
fn compaction_prompt_metadata_stays_bounded_across_planning_and_merging() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    // Empty prompts are valid protocol input. Even their ordinals and empty
    // strings occupy memory and appear in the summary prefix.
    for n in 0..1800 {
        let turn = db
            .begin(
                "Bob",
                &n.to_string(),
                "",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.finish(turn, None).unwrap();
        if (n + 1) % 600 != 0 {
            continue;
        }
        let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
            .unwrap()
            .unwrap();
        let cost = |prompts: &[(i64, String)]| {
            prompts
                .iter()
                .map(|(_, text)| std::mem::size_of::<(i64, String)>() + text.len())
                .sum::<usize>()
        };
        assert!(cost(&plan.prompts) <= Database::COMPACTION_PROMPTS_BYTES);
        assert_eq!(plan.prompts.last().unwrap().0, n as i64);
        db.compact(
            "Bob",
            &plan,
            "summary",
            None,
            0,
            agent_runtime::store::ContextUsage {
                bytes: 4096,
                items: 256,
            },
            Value::Null,
        )
        .unwrap();
        let view = db
            .window("Bob", i64::MAX, i64::MAX)
            .unwrap()
            .unwrap()
            .compaction
            .unwrap();
        assert!(cost(&view.prompts) <= Database::COMPACTION_PROMPTS_BYTES);
        // The newest are kept, in order, and the oldest left to the summary.
        let kept = view.prompts.len() as i64;
        assert_eq!(
            view.prompts.first().unwrap(),
            &(n as i64 - kept + 1, String::new())
        );
        assert_eq!(view.prompts.last().unwrap(), &(n as i64, String::new()));
        assert_eq!(view.covered, (1, n as i64));
        // The omitted excerpt is only a view; the original empty prompt is
        // still present in its native history item.
        assert_eq!(db.history_read("Bob", 300, 0, 65536).unwrap()["items"], 1);
    }
}

#[test]
fn compaction_summarizes_older_turns_keeps_prompts_and_versions_bind_forks() {
    let mut db = db();
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            compaction_instructions: Some("Summarize."),
            ..binding()
        },
    )
    .unwrap();
    assert_eq!(
        db.inspect("Bob")
            .unwrap()
            .compaction_instructions
            .as_deref(),
        Some("Summarize.")
    );
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    let checkpoint_early = db.inspect("Bob").unwrap().head.unwrap();
    for n in 4..=6 {
        converse(&mut db, "Bob", n);
    }
    let before = db.unsummarized_bytes("Bob").unwrap();
    assert!(before > 0);
    // Keep at least one byte verbatim: the cut lands at the newest turn's
    // prompt, and everything older is the span.
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!(plan.covered, (1, 5));
    assert_eq!(
        plan.prompts
            .iter()
            .map(|(o, p)| (*o, p.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "p1"), (2, "p2"), (3, "p3"), (4, "p4"), (5, "p5")]
    );
    assert_eq!(plan.ids.len(), 10);
    assert_eq!(plan.ids.len(), plan.sizes.len());
    assert!(plan.previous_summary.is_none());
    let checkpoint_before = db.inspect("Bob").unwrap().head.unwrap();
    let event = db
        .compact(
            "Bob",
            &plan,
            "summary one",
            None,
            0,
            agent_runtime::store::ContextUsage {
                bytes: 4096,
                items: 256,
            },
            Value::Null,
        )
        .unwrap();
    assert_eq!(event["event"], "compacted");
    assert_eq!(event["data"]["covered_turns"], json!([1, 5]));
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(bot.compaction, Some(checkpoint_before));
    // The window now starts at the cut and carries the view.
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!(window.omitted_turns, 5);
    let view = window.compaction.unwrap();
    assert_eq!(
        (view.version, view.summary.as_str(), view.covered),
        (checkpoint_before, "summary one", (1, 5))
    );
    assert_eq!(view.prompts.len(), 5);
    assert!(db.unsummarized_bytes("Bob").unwrap() < before);
    // Nothing older than the cut is left: no second compaction yet.
    assert!(
        compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
            .unwrap()
            .is_none()
    );
    // More turns, then a second compaction merges from the previous summary.
    for n in 7..=9 {
        converse(&mut db, "Bob", n);
    }
    let second_version = db.inspect("Bob").unwrap().head.unwrap();
    let second = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    assert_eq!(second.covered, (6, 8));
    assert_eq!(second.previous_summary.as_deref(), Some("summary one"));
    assert!(second.ids.len() < 10);
    db.compact(
        "Bob",
        &second,
        "summary two",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 4096,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    let view = db
        .window("Bob", i64::MAX, i64::MAX)
        .unwrap()
        .unwrap()
        .compaction
        .unwrap();
    // The second stands for everything since the first: its coverage starts
    // at turn 1 and the kept prompts carry over.
    assert_eq!(
        (view.summary.as_str(), view.covered),
        ("summary two", (1, 8))
    );
    assert_eq!(view.prompts.len(), 8);
    // Forks bind to the newest compaction whose cut is at or before their
    // checkpoint: its summary covers only turns the fork shares. Before the
    // first cut there is none; after it, the first; at the head, the second.
    db.fork(
        "Bob",
        "Early",
        Fork {
            checkpoint: Some(checkpoint_early),
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Early").unwrap().compaction, None);
    db.fork(
        "Bob",
        "Mid",
        Fork {
            checkpoint: Some(checkpoint_before),
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.inspect("Mid").unwrap().compaction,
        Some(checkpoint_before)
    );
    assert_eq!(
        db.inspect("Early")
            .unwrap()
            .compaction_instructions
            .as_deref(),
        Some("Summarize.")
    );
    db.fork(
        "Bob",
        "Late",
        Fork {
            checkpoint: None,
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Late").unwrap().compaction, Some(second_version));
    // Deletion frees a fork's suffix and the source's exclusive versions,
    // leaving the fork that still points at one whole.
    db.delete_bot("Early").unwrap();
    db.delete_bot("Mid").unwrap();
    db.delete_bot("Bob").unwrap();
    assert_eq!(
        db.window("Late", i64::MAX, i64::MAX)
            .unwrap()
            .unwrap()
            .compaction
            .unwrap()
            .version,
        second_version
    );
    db.delete_bot("Late").unwrap();
}

#[test]
fn independent_branches_can_compact_the_same_cut_without_rewriting_each_other() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=5 {
        converse(&mut db, "Bob", n);
    }
    let shared = db.inspect("Bob").unwrap().head.unwrap();
    db.fork(
        "Bob",
        "Alice",
        Fork {
            checkpoint: None,
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    converse(&mut db, "Bob", 6);
    converse(&mut db, "Alice", 7);
    let p = compaction_plan(&db, "Bob", 250, 4096, 256)
        .unwrap()
        .unwrap();
    let q = compaction_plan(&db, "Alice", 250, 4096, 256)
        .unwrap()
        .unwrap();
    assert_eq!(p.cut, q.cut);
    db.compact(
        "Bob",
        &p,
        "Bob summary",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 4096,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    db.compact(
        "Alice",
        &q,
        "Alice summary",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 4096,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    let b = db.window("Bob", 4096, 256).unwrap().unwrap();
    let a = db.window("Alice", 4096, 256).unwrap().unwrap();
    assert_ne!(
        b.compaction.as_ref().unwrap().version,
        a.compaction.as_ref().unwrap().version
    );
    assert_eq!(b.compaction.as_ref().unwrap().summary, "Bob summary");
    assert_eq!(a.compaction.as_ref().unwrap().summary, "Alice summary");
    db.fork(
        "Bob",
        "Before",
        Fork {
            checkpoint: Some(shared),
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    assert!(db.inspect("Before").unwrap().compaction.is_none());
    db.fork(
        "Bob",
        "After",
        Fork {
            checkpoint: None,
            workspace: Some("/synthetic"),
            budget_tokens: None,
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.window("After", 4096, 256).unwrap().unwrap().ids, b.ids);
    db.delete_bot("Bob").unwrap();
    assert_eq!(
        db.window("After", 4096, 256)
            .unwrap()
            .unwrap()
            .compaction
            .unwrap()
            .summary,
        "Bob summary"
    );
}

#[test]
fn oversized_backlogs_are_summarized_oldest_first_in_bounded_spans() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=100 {
        converse(&mut db, "Bob", n);
    }
    let total = db.unsummarized_bytes("Bob").unwrap();
    let (max_bytes, max_items) = (1024, 4096);
    assert!(total > max_bytes);
    // Each step covers the oldest whole turns not yet summarized whose
    // summarizer request fits the budget, and one round later the next step
    // takes over from its cut.
    let (mut covered_to, mut steps) = (0, 0);
    loop {
        let plan = compaction_plan(&db, "Bob", 1, max_bytes, max_items)
            .unwrap()
            .unwrap();
        let bytes: i64 = plan.sizes.iter().map(|s| *s as i64).sum();
        if !plan.catch_up {
            // Caught up: the ordinary plan keeps its verbatim tail.
            let event = db
                .compact(
                    "Bob",
                    &plan,
                    "summary",
                    None,
                    0,
                    agent_runtime::store::ContextUsage {
                        bytes: 4096,
                        items: 256,
                    },
                    Value::Null,
                )
                .unwrap();
            assert_eq!(event["data"]["catch_up"], false);
            assert_eq!(plan.covered.0, covered_to + 1);
            break;
        }
        let (head_frame, tail_frame) = CompactionPlan::frame(
            Family::Responses,
            plan.previous_summary.as_deref(),
            plan.summary_bytes,
            false,
        )
        .unwrap();
        let request = bytes
            + plan.ids.len().saturating_sub(1) as i64
            + head_frame.len() as i64
            + tail_frame.len() as i64;
        assert!(
            request <= max_bytes,
            "step {steps} summarized {bytes} bytes"
        );
        assert!(
            bytes > max_bytes / 2,
            "step {steps} summarized only {bytes} bytes"
        );
        assert_eq!(plan.covered.0, covered_to + 1);
        assert_eq!(
            plan.prompts.first().unwrap().1,
            format!("p{}", covered_to + 1)
        );
        let event = db
            .compact(
                "Bob",
                &plan,
                &format!("summary {steps}"),
                None,
                0,
                agent_runtime::store::ContextUsage {
                    bytes: 4096,
                    items: 256,
                },
                Value::Null,
            )
            .unwrap();
        assert_eq!(event["data"]["catch_up"], true);
        assert_eq!(event["data"]["covered_turns"], json!([1, plan.covered.1]));
        covered_to = plan.covered.1;
        steps += 1;
        assert!(steps < 64, "catch-up does not converge");
        // Later summaries merge the earlier ones.
        converse(&mut db, "Bob", 100 + steps);
        assert_eq!(
            compaction_plan(&db, "Bob", 1, max_bytes, max_items)
                .unwrap()
                .unwrap()
                .previous_summary,
            Some(format!("summary {}", steps - 1))
        );
    }
    assert!(steps > 1);
    // The view covers every turn since the first; the transcript is intact.
    let view = db
        .window("Bob", max_bytes, max_items)
        .unwrap()
        .unwrap()
        .compaction
        .unwrap();
    assert_eq!(view.covered.0, 1);
    assert_eq!(
        db.window("Bob", i64::MAX, i64::MAX)
            .unwrap()
            .unwrap()
            .ids
            .len() as i64
            + 2 * (view.covered.1),
        2 * (100 + steps as i64)
    );
    assert_eq!(db.history_read("Bob", 1, 0, 65536).unwrap()["items"], 2);
}

#[test]
fn catch_up_is_bounded_by_items_and_rejects_a_turn_larger_than_the_budget() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=100 {
        converse(&mut db, "Bob", n);
    }
    // Items: two per turn, and the request to write takes one of 16.
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, 16)
        .unwrap()
        .unwrap();
    assert_eq!(plan.covered, (1, 7));
    assert_eq!(plan.ids.len(), 14);
    // The walk's pieces do not change the plan, whatever their size.
    for piece in [1, 7, 4096] {
        let Some(Planning::CatchUp(mut walk)) = db
            .compaction_plan("Bob", 1, i64::MAX, i64::MAX, 16, false, false)
            .unwrap()
        else {
            panic!("expected a catch-up walk");
        };
        while !walk.done() {
            db.catch_up_piece(&mut walk, piece).unwrap();
        }
        let split = db.catch_up_plan("Bob", walk).unwrap().unwrap();
        assert_eq!(
            (split.cut, &split.ids, &split.sizes, &split.prompts),
            (plan.cut, &plan.ids, &plan.sizes, &plan.prompts)
        );
    }
    // No whole turn fits: nothing is planned, nothing moves.
    assert_eq!(
        compaction_plan(&db, "Bob", 1, 16, 4096).unwrap_err().code,
        "compaction_span_limit"
    );
    assert_eq!(
        compaction_plan(&db, "Bob", 1, i64::MAX, 1)
            .unwrap_err()
            .code,
        "compaction_span_limit"
    );
    assert!(db.inspect("Bob").unwrap().compaction.is_none());
    assert_eq!(
        db.window("Bob", i64::MAX, i64::MAX)
            .unwrap()
            .unwrap()
            .ids
            .len(),
        200
    );
}

#[test]
fn catch_up_keeps_less_than_the_tail_target_rather_than_refuse() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=100 {
        converse(&mut db, "Bob", n);
    }
    // No step can leave a tail this large: the shortest step goes, which
    // keeps the most, as Pi keeps less than its target when it must.
    let plan = compaction_plan(&db, "Bob", i64::MAX, i64::MAX, 16)
        .unwrap()
        .unwrap();
    assert_eq!(plan.covered, (1, 1));
    assert_eq!(plan.ids.len(), 2);
    assert!(plan.catch_up && !plan.unread);
    // A tail the step can leave is still left whole.
    let tail = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    let keep = tail.item_bytes - tail.sizes[..170].iter().map(|&s| i64::from(s)).sum::<i64>();
    let plan = compaction_plan(&db, "Bob", keep, i64::MAX, 16)
        .unwrap()
        .unwrap();
    assert_eq!(plan.covered, (1, 7));
}

/// A round of `count` calls made together, each answered with `output`.
fn parallel(db: &mut Database, turn: i64, tag: &str, count: usize, output: &str) {
    let calls: Vec<ToolCall> = (0..count)
        .map(|n| ToolCall {
            custom: false,
            name: "shell".into(),
            call_id: format!("{tag}{n}"),
            arguments: "{}".into(),
            links: Default::default(),
        })
        .collect();
    let items = calls
        .iter()
        .map(|call| {
            let item = json!({"type":"function_call","call_id":call.call_id,"name":"shell","arguments":"{}"});
            Bytes::from(serde_json::to_vec(&item).unwrap())
        })
        .collect();
    db.append(turn, items, &calls, None).unwrap();
    for call in &calls {
        db.tool_start(turn, call, false, false).unwrap();
        db.tool_finish(turn, &call.call_id, &result(output))
            .unwrap();
    }
}

/// A turn whose one round of six calls answered at length has no place
/// to cut inside it, then `later` short turns.
fn wide_turn(db: &mut Database, later: usize) {
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "wide task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    parallel(db, turn, "c", 6, &lines(1, 400));
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    for n in 2..=later + 1 {
        converse(db, "Bob", n);
    }
}

#[test]
fn a_round_larger_than_a_catch_up_step_goes_to_the_summarizer_as_stubs() {
    let mut db = db();
    wide_turn(&mut db, 20);
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    let round: i64 = window.sizes[..13].iter().map(|&s| i64::from(s)).sum();
    // The step is smaller than the round's results, so before they go as
    // stubs no step fits.
    let max_bytes = round / 2;
    let Some(Planning::CatchUp(mut walk)) = db
        .compaction_plan("Bob", 1, i64::MAX, max_bytes, 256, false, false)
        .unwrap()
    else {
        panic!("expected a catch-up walk");
    };
    while !walk.done() {
        db.catch_up_piece(&mut walk, 16).unwrap();
    }
    assert_eq!(
        db.catch_up_plan("Bob", walk).unwrap_err().code,
        "compaction_span_limit"
    );
    let plan = compaction_plan(&db, "Bob", 1, max_bytes, 256)
        .unwrap()
        .unwrap();
    assert!(plan.catch_up && !plan.unread);
    assert_eq!(plan.covered.0, 1);
    assert_eq!(plan.ids[..14], window.ids[..14]);
    // Each result goes as its stub, and the sizes count them so.
    let mut stubs = 0;
    for (id, size) in plan.ids.iter().zip(&plan.sizes) {
        let bytes = db.items_by_ids(&[*id], 0, plan.elided).unwrap();
        assert_eq!(bytes.len(), *size as usize, "node {id}");
        stubs += String::from_utf8_lossy(&bytes).contains("[tool result elided") as usize;
    }
    assert_eq!(stubs, 6);
    let (head, tail) =
        CompactionPlan::frame(Family::Responses, None, plan.summary_bytes, false).unwrap();
    let sizes: i64 = plan.sizes.iter().map(|&s| i64::from(s)).sum();
    assert!(sizes + plan.ids.len() as i64 - 1 + (head.len() + tail.len()) as i64 <= max_bytes);
}

#[test]
fn summary_requests_ask_for_characters() {
    // Both families, in both a request of its own and a copy's request.
    for family in [Family::Responses, Family::Anthropic] {
        let (_, tail) = CompactionPlan::frame(family, None, 65_536, false).unwrap();
        let request = CompactionPlan::request(family, "Summarize.", 65_536).unwrap();
        for bytes in [tail, request] {
            let text = String::from_utf8(bytes).unwrap();
            assert!(
                text.contains("Keep the summary within 32768 characters."),
                "{text}"
            );
        }
    }
}

#[test]
fn a_round_too_large_even_as_stubs_goes_unread_up_to_the_next_turn() {
    let mut db = db();
    wide_turn(&mut db, 20);
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    // Eight items: the prompt and five calls fit beside the note and the
    // request, but a call goes only with its result, so only the prompt is
    // read; the round, its results and its reply are not.
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, 8)
        .unwrap()
        .unwrap();
    assert!(plan.catch_up && plan.unread);
    assert_eq!(plan.ids, window.ids[..1]);
    assert_eq!(plan.cut, window.ids[14]);
    assert_eq!((plan.covered, plan.pinned), ((1, 1), None));
    let (_, tail) =
        CompactionPlan::frame(Family::Responses, None, plan.summary_bytes, true).unwrap();
    let tail: Value = serde_json::from_slice(&[b"[", &tail[1..], b"]"].concat()).unwrap();
    assert!(
        tail[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[not shown: the rest of this turn")
    );
    // Recorded, the summary's cut starts the next turn.
    db.compact(
        "Bob",
        &plan,
        "summary of a part",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 4096,
            items: 8,
        },
        Value::Null,
    )
    .unwrap();
    let after = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!(after.ids.first(), Some(&window.ids[14]));
}

#[test]
fn compaction_cut_migrates_without_replacing_the_recorded_summary() {
    let path = std::env::temp_dir().join(format!(
        "agent-compaction-migrate-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (version, cut);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=6 {
            converse(&mut db, "Bob", n);
        }
        let plan = compaction_plan(&db, "Bob", 1, 4096, 256).unwrap().unwrap();
        cut = plan.cut;
        version = db.inspect("Bob").unwrap().head.unwrap();
        db.compact(
            "Bob",
            &plan,
            "retained summary",
            None,
            0,
            agent_runtime::store::ContextUsage {
                bytes: 4096,
                items: 256,
            },
            Value::Null,
        )
        .unwrap();
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute("UPDATE compactions SET node=?", [cut])
            .unwrap();
        conn.execute("UPDATE bots SET compaction=?", [cut]).unwrap();
        conn.older("DROP INDEX compactions_cut; ALTER TABLE compactions DROP COLUMN cut; PRAGMA user_version=23;")
            .unwrap();
    }
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let w = db.window("Bob", 4096, 256).unwrap().unwrap();
        assert_eq!(w.ids[0], cut);
        assert_eq!(w.compaction.unwrap().summary, "retained summary");
        converse(&mut db, "Bob", 7);
        let plan = compaction_plan(&db, "Bob", 1, 4096, 256).unwrap().unwrap();
        db.compact(
            "Bob",
            &plan,
            "new summary",
            None,
            0,
            agent_runtime::store::ContextUsage {
                bytes: 4096,
                items: 256,
            },
            Value::Null,
        )
        .unwrap();
        assert!(db.inspect("Bob").unwrap().compaction.unwrap() > version);
        db.delete_bot("Bob").unwrap();
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn merged_schema_preserves_stores_from_both_published_branches() {
    for lineage in [true, false] {
        let path = std::env::temp_dir().join(format!(
            "agent-schema-join-{}-{lineage}.sqlite",
            std::process::id()
        ));
        let (id, parent_id, head, item);
        {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            let parent = db
                .create("Parent", Some("/synthetic"), binding())
                .unwrap()
                .0;
            parent_id = parent.bot_id;
            let mut b = binding();
            b.created_by = Some("Parent");
            b.created_by_id = Some(parent.bot_id);
            b.compaction_instructions = Some("preserve decisions");
            db.create("Bob", Some("/synthetic"), b).unwrap();
            converse(&mut db, "Bob", 1);
            let bot = db.inspect("Bob").unwrap();
            id = bot.bot_id;
            head = bot.head.unwrap();
            item = read_item(&db, "Bob", head).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            if lineage {
                conn.older(
                    "DROP INDEX bots_compaction;
                    ALTER TABLE bots DROP COLUMN compaction;
                    ALTER TABLE bots DROP COLUMN compaction_instructions;
                    ALTER TABLE bots DROP COLUMN compaction_model;
                    DROP TABLE compactions;
                    PRAGMA user_version=23;",
                )
                .unwrap();
            } else {
                // Schema 24 kept a carry-forward note, which schema 96 drops.
                conn.execute_batch(
                    "CREATE TABLE notes(node INTEGER PRIMARY KEY REFERENCES nodes(id),
                        previous INTEGER REFERENCES notes(node), text TEXT NOT NULL);
                    ALTER TABLE bots ADD COLUMN note INTEGER REFERENCES notes(node);
                    CREATE INDEX bots_note ON bots(note);",
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO notes(node, text) VALUES (?, 'retained note')",
                    [head],
                )
                .unwrap();
                conn.execute("UPDATE bots SET note=? WHERE name='Bob'", [head])
                    .unwrap();
                conn.older(
                    "DROP INDEX bots_maker;
                    ALTER TABLE bots DROP COLUMN created_by;
                    ALTER TABLE bots DROP COLUMN created_by_id;
                    PRAGMA user_version=24;",
                )
                .unwrap();
            }
        }
        for _ in 0..2 {
            let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
            let bot = db.inspect("Bob").unwrap();
            assert_eq!((bot.bot_id, bot.head), (id, Some(head)));
            assert_eq!(read_item(&db, "Bob", head).unwrap(), item);
            if lineage {
                assert_eq!(bot.created_by.as_deref(), Some("Parent"));
                assert_eq!(bot.created_by_id, Some(parent_id));
                assert_eq!(bot.compaction_instructions, None);
            } else {
                assert_eq!(bot.created_by_id, None);
                assert_eq!(
                    bot.compaction_instructions.as_deref(),
                    Some("preserve decisions")
                );
            }
            let fork = db.fork("Bob", "Fork", Fork::default()).unwrap().0;
            assert_eq!(fork.head, bot.head);
            assert_eq!(fork.compaction_instructions, bot.compaction_instructions);
            db.delete_bot("Fork").unwrap();
        }
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                .unwrap(),
            Database::SCHEMA
        );
        drop(conn);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn oversized_history_items_do_not_hide_the_rest_of_the_batch() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "prompt",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(
        turn,
        vec![
            assistant("before"),
            assistant(&"x".repeat(2 * 1024 * 1024)),
            assistant("after"),
        ],
        &[],
        None,
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    let refs = db.history_nodes("Bob", None, 400, None, false).unwrap();
    let ids: Vec<i64> = refs["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["node"].as_i64().unwrap())
        .collect();
    let batch = db.history_items("Bob", &ids).unwrap();
    let rows = batch["items"].as_array().unwrap();
    assert_eq!(rows.len(), ids.len());
    assert_eq!(
        rows.iter()
            .filter(|r| r["error"] == "item_too_large")
            .count(),
        1
    );
    for row in rows.iter().filter(|r| r["error"].is_null()) {
        assert_eq!(
            row["item"],
            read_item(&db, "Bob", row["node"].as_i64().unwrap()).unwrap()
        );
    }
    assert!(serde_json::to_vec(&batch).unwrap().len() < 768 * 1024);
}

const THINKING: &[u8] = br#"{"content":[{"type":"thinking","thinking":"plan","signature":"s"},{"type":"text","text":"answer"}],"role":"assistant"}"#;

#[test]
fn requests_leave_out_blank_text_at_the_length_the_store_counted() {
    let mut db = db();
    let anthropic = Binding {
        provider: "anthropic",
        family: Family::Anthropic,
        ..binding()
    };
    db.create("Bob", Some("/synthetic"), anthropic).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "p1",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // A reply of only blank text, one with blank text beside its answer,
    // a zero-width reply, and thinking beside a blank reply.
    let mixed = json!({"content":[{"type":"text","text":"\u{3000}"},{"type":"text","text":"kept"},
        {"type":"text","text":""}],"role":"assistant"});
    let items = [
        Bytes::from_static(br#"{"content":[{"text":" \n\t","type":"text"}],"role":"assistant"}"#),
        Bytes::from(serde_json::to_vec(&mixed).unwrap()),
        Bytes::from_static(br#"{"content":[{"text":"\u200b","type":"text"}],"role":"assistant"}"#),
        Bytes::from_static(
            br#"{"content":[{"type":"thinking","thinking":"plan","signature":"s"},{"type":"text","text":"\n"}],"role":"assistant"}"#,
        ),
    ];
    db.append(turn, items.to_vec(), &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let window = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    // The store keeps every item as it came.
    assert_eq!(window.ids.len(), 5);
    for (size, item) in window.sizes[1..].iter().zip(&items) {
        assert_eq!(*size as usize, item.len());
    }
    let text = |item: &Value| -> Vec<String> {
        item["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| match block["type"].as_str().unwrap() {
                "text" => block["text"].as_str().unwrap().to_owned(),
                kind => kind.to_owned(),
            })
            .collect()
    };
    for (strip, expected) in [
        (0, vec![vec!["kept"], vec!["\u{200b}"], vec!["thinking"]]),
        (i64::MAX, vec![vec!["kept"], vec!["\u{200b}"]]),
    ] {
        let stripped = match strip {
            0 => 0,
            _ => window.thinking.iter().map(|&t| t as usize).sum(),
        };
        let counted = window.sizes.iter().map(|&s| s as usize).sum::<usize>() + window.ids.len()
            - 1
            - stripped;
        let sent = db.items_by_ids(&window.ids, strip, 0).unwrap();
        assert_eq!(sent.len(), counted, "{}", String::from_utf8_lossy(&sent));
        let sent: Vec<Value> = serde_json::from_slice(&[b"[", &sent[..], b"]"].concat()).unwrap();
        assert_eq!(text(&sent[0])[0], "p1");
        assert_eq!(sent[1..].iter().map(text).collect::<Vec<_>>(), expected);
        // Read in batches, each after the ones before it, the request is
        // the same; and a request that starts at a blank reply starts
        // with its spaces.
        for at in 1..window.ids.len() {
            let mut joined = Joined::default();
            let mut batches = db
                .items_sent(&window.ids[..at], strip.into(), false, 0, &[], &mut joined)
                .unwrap();
            batches.extend(
                db.items_sent(&window.ids[at..], strip.into(), false, 0, &[], &mut joined)
                    .unwrap(),
            );
            assert_eq!(
                batches,
                db.items_by_ids(&window.ids, strip, 0).unwrap(),
                "{at}"
            );
        }
        let tail = db.items_by_ids(&window.ids[1..], strip, 0).unwrap();
        assert_eq!(tail.len(), counted - window.sizes[0] as usize - 1);
        assert!(tail.starts_with(b"   "));
        let tail: Vec<Value> = serde_json::from_slice(&[b"[", &tail[..], b"]"].concat()).unwrap();
        assert_eq!(tail.iter().map(text).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn schema_27_migrates_cache_lineage_and_thinking_sizes() {
    let path =
        std::env::temp_dir().join(format!("agent-cache-lineage-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        converse(&mut db, "Bob", 1);
        let turn = db
            .begin(
                "Bob",
                "r2",
                "p2",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![Bytes::from_static(THINKING)], &[], None)
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    {
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "ALTER TABLE bots DROP COLUMN cache_bot; ALTER TABLE bots DROP COLUMN thinking_prefix;
             ALTER TABLE bots DROP COLUMN thinking_floor; ALTER TABLE nodes DROP COLUMN thinking;
             PRAGMA user_version=26;",
        )
        .unwrap();
    }
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // Stored thinking is measured once, so a request knows its stripped
    // length before reading, and reads it back without the block.
    let window = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    let stripped = agent_runtime::store::thinking_bytes(THINKING);
    assert!(stripped > 0);
    assert_eq!(
        window.thinking.iter().map(|&t| t as usize).sum::<usize>(),
        stripped
    );
    let full = db.items_by_ids(&window.ids, 0, 0).unwrap();
    let sent = db.items_by_ids(&window.ids, i64::MAX, 0).unwrap();
    assert_eq!(full.len() - sent.len(), stripped);
    assert!(!String::from_utf8(sent).unwrap().contains("\"thinking\""));
    let bob = db.inspect("Bob").unwrap();
    assert_eq!((bob.cache_bot, bob.cache_bot()), (None, bob.bot_id));
    // A fork repeats its source's prefix, so it shares the source's cache,
    // and so does a fork of that fork.
    db.fork("Bob", "Alice", Fork::default()).unwrap();
    db.fork("Alice", "Ann", Fork::default()).unwrap();
    for name in ["Alice", "Ann"] {
        assert_eq!(db.inspect(name).unwrap().cache_bot(), bob.bot_id, "{name}");
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_store_keeps_its_identity_and_forks_inherit_a_fallback() {
    let dir = std::env::temp_dir().join(format!("agent-identity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    let identity = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let identity = db.store_identity().unwrap();
        // None unless the client names one; named, forks keep it.
        let plain = db.create("plain", None, binding()).unwrap().0;
        assert_eq!(plain.fallback, None);
        let mut asked = binding();
        asked.fallback = Some("anthropic/claude-opus-4-8");
        let bot = db.create("bot", None, asked).unwrap().0;
        assert_eq!(bot.fallback.as_deref(), Some("anthropic/claude-opus-4-8"));
        assert_eq!(
            (db.fork("bot", "fork", Fork::default()).unwrap().0.fallback).as_deref(),
            Some("anthropic/claude-opus-4-8")
        );
        assert_eq!(
            db.fork("plain", "plain-fork", Fork::default())
                .unwrap()
                .0
                .fallback,
            None
        );
        identity
    };
    // The identity is the file's, not the process's or the open's.
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.store_identity().unwrap(), identity);
    let other = Database::initialize(Connection::open(dir.join("other.sqlite")).unwrap()).unwrap();
    assert_ne!(other.store_identity().unwrap(), identity);
    drop((db, other));
    std::fs::remove_dir_all(dir).unwrap();
}

/// One answered model round in a running turn: the model's call, then its
/// result. Returns the call's node and the result's.
fn exchange(db: &mut Database, turn: i64, call_id: &str, output: &str) -> (i64, i64) {
    let call = ToolCall {
        custom: false,
        name: "shell".into(),
        call_id: call_id.into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    let item = json!({"type":"function_call","call_id":call_id,"name":"shell","arguments":"{}"});
    let entries = db
        .append(
            turn,
            vec![serde_json::to_vec(&item).unwrap().into()],
            std::slice::from_ref(&call),
            None,
        )
        .unwrap();
    let asked = entries
        .iter()
        .find_map(|entry| entry["data"]["node"].as_i64())
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let (_, entry) = db.tool_finish(turn, call_id, &result(output)).unwrap();
    (asked, entry["data"]["node"].as_i64().unwrap())
}
fn lines(tag: usize, count: usize) -> String {
    (0..count)
        .map(|n| format!("result {tag} line {n}\n"))
        .collect()
}
/// A window's items as the runtime sends them, checked against the sizes
/// the window counted for them: each one's weight, and what its pictures
/// add beyond it.
fn sent(db: &Database, window: &agent_runtime::store::Window) -> Vec<Value> {
    let mut items = Vec::new();
    for ((id, size), pictured) in window.ids.iter().zip(&window.sizes).zip(&window.pictured) {
        let bytes = db.items_by_ids(&[*id], 0, window.elided).unwrap();
        assert_eq!(
            bytes.len() as i64,
            i64::from(*size) + i64::from(*pictured),
            "node {id}"
        );
        items.push(serde_json::from_slice(&bytes).unwrap());
    }
    let joined = db.items_by_ids(&window.ids, 0, window.elided).unwrap();
    let pictured: i64 = window.pictured.iter().map(|&p| i64::from(p)).sum();
    assert_eq!(
        joined.len() as i64 + 1,
        window.item_bytes + pictured + window.ids.len() as i64
    );
    items
}

/// A picture of `side` × `side` pixels of noise: large for its size, as
/// a photograph is.
fn noise(side: u32) -> agent_runtime::codec::Image {
    use base64::Engine;
    let mut state = 0x2545_f491_u32;
    let picture = image::RgbImage::from_fn(side, side, |_, _| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        image::Rgb([state as u8, (state >> 8) as u8, (state >> 16) as u8])
    });
    let mut png = Vec::new();
    picture
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    agent_runtime::codec::Image {
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(png),
    }
}

#[test]
fn a_picture_that_compresses_below_its_cost_counts_at_its_cost() {
    use base64::Engine;
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    // A blank 1568 × 1568 PNG is a few KB, and still 1600 tokens.
    let mut png = Vec::new();
    image::GrayImage::new(1568, 1568)
        .write_with_encoder(image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Best,
            image::codecs::png::FilterType::NoFilter,
        ))
        .unwrap();
    let blank = agent_runtime::codec::Image {
        media_type: "image/png".into(),
        data: base64::engine::general_purpose::STANDARD.encode(png),
    };
    assert!(blank.data.len() < blank.weight());
    db.begin(
        "Bob",
        "r1",
        "look",
        true,
        &TurnOptions {
            images: vec![blank.clone()],
            ..TurnOptions::default()
        },
        allow_provider,
    )
    .unwrap();
    let window = db.window("Bob", 64 << 10, 1024).unwrap().unwrap();
    assert!(window.item_bytes > 6400, "{}", window.item_bytes);
    assert!(window.pictured[0] < 0, "{:?}", window.pictured);
    sent(&db, &window);
}

#[test]
fn pictures_count_at_their_weight_and_go_whole() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    // 300 × 300 is 120 tokens, which weigh 480 bytes; its PNG is 270 KB.
    let shot = noise(300);
    assert_eq!(shot.weight(), 480);
    assert!(shot.data.len() > 300_000);
    let turn = db
        .begin(
            "Bob",
            "r1",
            "look",
            true,
            &TurnOptions {
                images: vec![shot.clone()],
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    // A read of an image file: a result with a larger picture, whose 480
    // tokens weigh enough for its stub to save something.
    let photo = noise(600);
    let call = ToolCall {
        name: "read".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    let item = json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{}"});
    db.append(
        turn,
        vec![serde_json::to_vec(&item).unwrap().into()],
        std::slice::from_ref(&call),
        None,
    )
    .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let read = Outcome {
        parts: vec![agent_runtime::codec::Part::Image(photo.clone())],
        ..result("photo.png: a PNG image, 600×600; it follows")
    };
    db.tool_finish(turn, "c1", &read).unwrap();
    db.append(turn, vec![assistant("noise")], &[], None)
        .unwrap();
    // Pictures of 360 KB and 1.4 MB fit a 64 KB budget, and go whole.
    let window = db.window("Bob", 64 << 10, 1024).unwrap().unwrap();
    assert_eq!(window.ids.len(), 4);
    assert!(window.item_bytes < 8 << 10, "{}", window.item_bytes);
    assert_eq!(
        window.pictured.iter().filter(|&&p| p > 0).count(),
        2,
        "{:?}",
        window.pictured
    );
    let items = sent(&db, &window);
    let data =
        |image: &agent_runtime::codec::Image| format!("data:image/png;base64,{}", image.data);
    assert_eq!(items[0]["content"][2]["image_url"], data(&shot));
    assert_eq!(items[2]["output"][1]["image_url"], data(&photo));
    // A summary would send them whole too.
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    let raw = db.items_by_ids(&plan.ids, 0, plan.elided).unwrap();
    let span: i64 = plan.sizes.iter().map(|&s| i64::from(s)).sum::<i64>()
        + plan.pictured.iter().map(|&p| i64::from(p)).sum::<i64>();
    assert_eq!(raw.len() as i64, span + plan.ids.len() as i64 - 1);
    // Elided, the result goes as its text, and its picture no longer adds
    // to what it sends.
    let elision = db.elision_plan("Bob", 1, 1).unwrap().unwrap();
    db.elide("Bob", &elision).unwrap();
    let elided = db.window("Bob", 64 << 10, 1024).unwrap().unwrap();
    assert_eq!(elided.pictured, [0, 0, 0, 0]);
    assert_eq!(elided.pictures, 0);
    let items = sent(&db, &elided);
    // So does the prompt, with a line on its picture.
    assert_eq!(
        items[0]["content"],
        json!([{"type":"input_text",
            "text":"look\n[1 picture(s) sent with this message, elided from this request]"},
            {"type":"input_text","text":"[Message Bob/1.]"}])
    );
    assert!(
        items[2]["output"]
            .as_str()
            .unwrap()
            .starts_with("[tool result's pictures elided")
    );
}

#[test]
fn answered_tool_results_go_as_stubs_below_a_versioned_elision_floor() {
    let path = std::env::temp_dir().join(format!("agent-elision-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let mut rounds = Vec::new();
    for n in 0..6 {
        rounds.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 400)));
    }
    let before = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(before.elided, 0);
    let full = sent(&db, &before);
    // Keep about two results verbatim. The newest result is not answered
    // yet, so however little is kept, the floor stays below its call.
    let size = full[2].to_string().len() as i64;
    let plan = db.elision_plan("Bob", 2 * size, 1).unwrap().unwrap();
    assert!(plan.through < rounds[5].0);
    let tight = db.elision_plan("Bob", 1, 1).unwrap().unwrap();
    assert_eq!(tight.through, rounds[5].0);
    assert!(
        db.elision_plan("Bob", 2 * size, plan.saved_bytes + 1)
            .unwrap()
            .is_none()
    );
    let entry = db.elide("Bob", &plan).unwrap();
    assert_eq!(entry["event"], "elided");
    assert_eq!(entry["turn"], turn);
    assert_eq!(entry["data"]["through"], plan.through);
    assert_eq!(entry["data"]["results"], plan.results);
    // Moving the floor is forward only.
    assert_eq!(
        db.elide("Bob", &plan).unwrap_err().code,
        "elision_not_forward"
    );
    let after = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(after.ids, before.ids);
    assert_eq!(after.elided, plan.through);
    assert_eq!(before.item_bytes - after.item_bytes, plan.saved_bytes);
    assert_eq!(
        before.unsummarized.bytes - after.unsummarized.bytes,
        plan.saved_bytes as usize
    );
    let items = sent(&db, &after);
    let mut stubs = 0;
    for (item, id) in items.iter().zip(&after.ids) {
        let output = item["output"].as_str().unwrap_or("");
        if output.starts_with("[tool result elided") {
            stubs += 1;
            assert!(*id <= plan.through);
            // The same call id, the size, the reference, both ends.
            assert!(item["call_id"].as_str().unwrap().starts_with('c'));
            assert!(output.contains(&format!("artifact \"result/{id}\"")));
            let whole = db
                .result_lines("Bob", *id, 1, 5000, false, usize::MAX)
                .unwrap();
            assert!(whole.contains("line 399"), "{whole}");
            assert!(output.contains("line 0") && output.contains("line 399"));
        } else if item["type"] == "function_call_output" {
            assert!(*id > plan.through, "{id}");
        }
    }
    assert_eq!(stubs, plan.results);
    // The stored transcript itself is unchanged.
    assert_eq!(stored(&mut db, "Bob"), full);
    // A result that is not on the reader's lineage is not theirs to read.
    db.create("Other", Some("/synthetic"), binding()).unwrap();
    assert_eq!(
        db.result_lines("Other", rounds[0].1, 1, 10, false, usize::MAX)
            .unwrap_err()
            .code,
        "result_not_found"
    );
    assert_eq!(
        db.result_lines("Bob", rounds[0].0, 1, 10, false, usize::MAX)
            .unwrap_err()
            .code,
        "result_not_found"
    );
    // Forks see what the source saw at their checkpoint: before the move,
    // every result whole; after it, the same stubs.
    let early = rounds[4].1;
    db.fork(
        "Bob",
        "Early",
        Fork {
            checkpoint: Some(early),
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Early").unwrap().elision, None);
    let window = db.window("Early", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(window.elided, 0);
    assert_eq!(sent(&db, &window), full[..window.ids.len()]);
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    let checkpoint = db.finish(turn, None).unwrap().last().unwrap()["data"]["checkpoint"]
        .as_i64()
        .unwrap();
    db.fork(
        "Bob",
        "Late",
        Fork {
            checkpoint: Some(checkpoint),
            ..Fork::default()
        },
    )
    .unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(db.inspect("Late").unwrap().elision, bob.elision);
    let late = db.window("Late", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(late.elided, plan.through);
    let source = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(sent(&db, &late), sent(&db, &source));
    // The version outlives its bot while a fork holds it, then goes with the
    // last holder; stubs go with their nodes.
    db.delete_bot("Bob").unwrap();
    assert_eq!(
        db.window("Late", 1 << 20, 1024).unwrap().unwrap().elided,
        plan.through
    );
    db.delete_bot("Late").unwrap();
    let count = |table: &str| -> i64 {
        Connection::open(&path)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("elisions"), 0);
    // Early keeps its own stubs, for results up to its checkpoint.
    assert_eq!(count("stubs"), 5);
    db.delete_bot("Early").unwrap();
    assert_eq!(count("stubs"), 0);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_current_turn_over_budget_fits_once_its_answered_results_are_elided() {
    for family in [Family::Responses, Family::Anthropic] {
        let mut db = db();
        let mut binding = binding();
        binding.family = family;
        db.create("Bob", Some("/synthetic"), binding).unwrap();
        converse(&mut db, "Bob", 1);
        let turn = db
            .begin(
                "Bob",
                "r2",
                "long task",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        for n in 0..8 {
            let call = ToolCall {
                custom: false,
                name: "shell".into(),
                call_id: format!("c{n}"),
                arguments: "{}".into(),
                links: Default::default(),
            };
            let item = match family {
                Family::Responses => {
                    json!({"type":"function_call","call_id":call.call_id,"name":"shell","arguments":"{}"})
                }
                Family::Anthropic => json!({"role":"assistant","content":[
                    {"type":"tool_use","id":call.call_id,"name":"shell","input":{}}]}),
            };
            db.append(
                turn,
                vec![serde_json::to_vec(&item).unwrap().into()],
                std::slice::from_ref(&call),
                None,
            )
            .unwrap();
            db.tool_start(turn, &call, false, false).unwrap();
            db.tool_finish(turn, &call.call_id, &result(&lines(n, 800)))
                .unwrap();
            // The runtime reads the window each round, which saves its start.
            if n == 0 {
                db.window("Bob", 64 << 10, 1024).unwrap().unwrap();
            }
        }
        // The turn alone exceeds 64 KiB.
        assert_eq!(
            db.window("Bob", 64 << 10, 1024).unwrap_err().code,
            "context_limit"
        );
        let plan = db.elision_plan("Bob", 16 << 10, 1).unwrap().unwrap();
        db.elide("Bob", &plan).unwrap();
        let window = db.window("Bob", 64 << 10, 1024).unwrap().unwrap();
        assert!(window.item_bytes + window.ids.len() as i64 - 1 <= 64 << 10);
        // With the stubs, the saved start fits again: the earlier turn stays.
        assert_eq!(window.omitted_turns, 0);
        let items = sent(&db, &window);
        let stubbed = items
            .iter()
            .filter(|item| item.to_string().contains("[tool result elided"))
            .count();
        assert_eq!(stubbed as i64, plan.results);
        // Admission for history reads and notes counts the stubs as well.
        let (_, bytes, items) = db.turn_usage("Bob", turn).unwrap();
        let current = &window.sizes[window.ids.len() - items..];
        assert_eq!(bytes, current.iter().map(|&b| b as usize).sum::<usize>());
    }
}

#[test]
fn a_result_on_one_line_reads_back_whole_in_pieces() {
    // A shell result is one JSON line, often longer than a read page.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let wide = format!("{}{}", "é".repeat(30_000), "z".repeat(50_000));
    let (_, node) = exchange(&mut db, turn, "wide", &format!("short\n{wide}\nend"));
    let mut read = Vec::new();
    let mut offset = 1;
    loop {
        let page = db
            .result_lines("Bob", node, offset, 5000, false, usize::MAX)
            .unwrap();
        assert!(page.len() < agent_runtime::tools::PREVIEW_BYTES);
        let mut next = None;
        for line in page.lines() {
            match line.split_once('\t') {
                Some((number, piece)) if number.trim().parse::<usize>().is_ok() => {
                    read.push(piece.to_owned())
                }
                _ => {
                    if let Some(n) = line.split("offset=").nth(1) {
                        next = Some(n.trim_end_matches(']').parse::<usize>().unwrap());
                    }
                }
            }
        }
        match next {
            Some(n) => offset = n,
            None => break,
        }
    }
    assert_eq!(read.first().unwrap(), "short");
    assert_eq!(read.last().unwrap(), "end");
    let pieces = &read[1..read.len() - 1];
    assert!(
        pieces
            .iter()
            .all(|p| p.len() <= agent_runtime::tools::PIECE_BYTES)
    );
    assert_eq!(pieces.concat(), wide);
}

#[test]
fn a_piece_wider_than_the_room_reads_in_part_under_its_own_number() {
    // Numbers stay those of whole pieces, so an offset names the same text
    // whatever room a later read has.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let wide = format!("{}{}", "é".repeat(3_000), "z".repeat(6_000));
    let (_, node) = exchange(&mut db, turn, "wide", &wide);
    let whole = db
        .result_lines("Bob", node, 2, 1, false, usize::MAX)
        .unwrap();
    let piece = whole.lines().next().unwrap().split_once('\t').unwrap().1;
    assert_eq!(piece.len(), agent_runtime::tools::PIECE_BYTES);
    let page = db.result_lines("Bob", node, 2, 5000, true, 1024).unwrap();
    assert!(page.len() <= 1024, "{page}");
    let mut lines = page.lines();
    let (number, part) = lines.next().unwrap().split_once('\t').unwrap();
    assert_eq!(number.trim(), "2");
    assert!(!part.is_empty() && part.len() < piece.len());
    assert!(piece.starts_with(part));
    assert!(lines.next().unwrap().contains("read offset=2 again"));
    assert!(lines.next().is_none());
    // Too little room for any of it is still an error.
    assert_eq!(
        db.result_lines("Bob", node, 2, 5000, true, 130)
            .unwrap_err()
            .code,
        "read_line_too_long"
    );
}

#[test]
fn a_bot_without_read_stores_no_stubs() {
    // A stub names a read the model could not make, so its results carry
    // no stub and no saving, and nothing is ever planned for elision.
    let path = std::env::temp_dir().join(format!("agent-no-read-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let shell = vec!["shell".to_owned()];
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &shell,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    exchange(&mut db, turn, "c0", &lines(0, 400));
    exchange(&mut db, turn, "c1", &lines(1, 400));
    let stored = |sql: &str| -> i64 {
        Connection::open(&path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(stored("SELECT count(*) FROM stubs"), 0);
    assert_eq!(stored("SELECT count(*) FROM nodes WHERE elided>0"), 0);
    db.window("Bob", 1 << 20, 1 << 20).unwrap();
    assert!(db.elision_plan("Bob", 1, 1).unwrap().is_none());
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_bot_whose_read_is_kept_for_steps_stores_no_stubs() {
    // Its model is not shown `read`, so it could not follow a stub either.
    let path = std::env::temp_dir().join(format!("agent-steps-read-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let tools = vec!["shell".to_owned(), "read".to_owned()];
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            settings: Settings {
                steps_only: Some(vec!["read".into()]),
                ..Default::default()
            },
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    exchange(&mut db, turn, "c0", &lines(0, 400));
    exchange(&mut db, turn, "c1", &lines(1, 400));
    let stored = |sql: &str| -> i64 {
        Connection::open(&path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(stored("SELECT count(*) FROM stubs"), 0);
    assert_eq!(stored("SELECT count(*) FROM nodes WHERE elided>0"), 0);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_result_s_text_parts_elide_together() {
    // A short output then a long text part: the stub counts and quotes
    // the whole text, as a read of the result returns it.
    let path = std::env::temp_dir().join(format!("agent-parts-stub-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        custom: false,
        name: "shell".into(),
        call_id: "c0".into(),
        arguments: "{}".into(),
        links: Default::default(),
    };
    let item = json!({"type":"function_call","call_id":"c0","name":"shell","arguments":"{}"});
    db.append(
        turn,
        vec![serde_json::to_vec(&item).unwrap().into()],
        std::slice::from_ref(&call),
        None,
    )
    .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let long = format!("{}the end", lines(0, 400));
    let outcome = Outcome {
        parts: vec![agent_runtime::codec::Part::Text { text: long.clone() }],
        ..result("intro")
    };
    db.tool_finish(turn, "c0", &outcome).unwrap();
    let stub: Vec<u8> = Connection::open(&path)
        .unwrap()
        .query_row("SELECT item FROM stubs", [], |r| r.get(0))
        .unwrap();
    let stub: Value = serde_json::from_slice(&stub).unwrap();
    let text = stub["output"].as_str().unwrap();
    let whole = format!("intro\n{long}");
    assert!(text.contains(&format!("{} bytes", whole.len())), "{text}");
    assert!(text.ends_with("the end"), "{text}");
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_custom_tool_s_pictures_are_read_without_their_bytes() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        custom: true,
        name: "shot".into(),
        call_id: "c0".into(),
        arguments: "page".into(),
        links: Default::default(),
    };
    let item = json!({"type":"custom_tool_call","call_id":"c0","name":"shot","input":"page"});
    db.append(
        turn,
        vec![serde_json::to_vec(&item).unwrap().into()],
        std::slice::from_ref(&call),
        None,
    )
    .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let data = "A".repeat(4096);
    let outcome = Outcome {
        parts: vec![agent_runtime::codec::Part::Image(
            agent_runtime::codec::Image {
                media_type: "image/png".into(),
                data: data.clone(),
            },
        )],
        ..result("a page")
    };
    let (_, entry) = db.tool_finish(turn, "c0", &outcome).unwrap();
    let read = read_item(&db, "Bob", entry["data"]["node"].as_i64().unwrap()).unwrap();
    assert_eq!(read["type"], "custom_tool_call_output");
    assert_eq!(
        read["output"][1],
        json!({"type":"input_image","image_url":"data:image/png;base64,","omitted_bytes":data.len()})
    );
}

#[test]
fn schema_29_adds_elision_without_rewriting_stored_results() {
    let path = std::env::temp_dir().join(format!("agent-stubs-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let savings = |path: &std::path::Path| {
        let conn = Connection::open(path).unwrap();
        let nodes: Vec<(i64, i64, i64)> = conn
            .prepare("SELECT id,elided,total_elided FROM nodes ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let stubs: Vec<i64> = conn
            .prepare("SELECT node FROM stubs ORDER BY node")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (nodes, stubs)
    };
    let old = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r1",
                "task",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        exchange(&mut db, turn, "small", "short");
        exchange(&mut db, turn, "large", &lines(0, 400));
        db.append(turn, vec![assistant("done")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
        drop(db);
        savings(&path).0.iter().map(|n| n.0).collect::<Vec<_>>()
    };
    {
        let conn = Connection::open(&path).unwrap();
        conn.older(
            "DROP INDEX bots_elision; ALTER TABLE bots DROP COLUMN elision;
             ALTER TABLE nodes DROP COLUMN elided; ALTER TABLE nodes DROP COLUMN total_elided;
             DROP TABLE stubs; DROP TABLE elisions; PRAGMA user_version=28;",
        )
        .unwrap();
    }
    // Opening reads no stored result: earlier results have no stub and no
    // saving, and are always sent whole.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.inspect("Bob").unwrap().elision, None);
    let (nodes, stubs) = savings(&path);
    assert_eq!(nodes, old.iter().map(|&id| (id, 0, 0)).collect::<Vec<_>>());
    assert!(stubs.is_empty());
    // A result recorded after the migration gets its stub, and savings
    // accumulate from there.
    let turn = db
        .begin(
            "Bob",
            "r2",
            "more",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    exchange(&mut db, turn, "later", &lines(0, 400));
    exchange(&mut db, turn, "last", "short");
    let (nodes, stubs) = savings(&path);
    assert_eq!(stubs.len(), 1);
    let saved = nodes.iter().find(|n| n.0 == stubs[0]).unwrap().1;
    assert!(saved > 0);
    assert_eq!(nodes.last().unwrap().2, saved);
    assert!(nodes.windows(2).all(|w| w[1].2 == w[0].2 + w[1].1));
    // The floor moves over it and leaves the earlier result whole.
    db.window("Bob", 1 << 20, 1 << 20).unwrap();
    let plan = db.elision_plan("Bob", 1, 1).unwrap().unwrap();
    assert_eq!((plan.results, plan.saved_bytes), (1, saved));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn compaction_counts_and_summarizes_stubs_under_the_elision_floor() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let older = db
        .begin(
            "Bob",
            "r1",
            "p1",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    exchange(&mut db, older, "old", &lines(100, 800));
    db.append(older, vec![assistant("r1")], &[], None).unwrap();
    db.finish(older, None).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    for n in 0..8 {
        exchange(&mut db, turn, &format!("c{n}"), &lines(n, 800));
        if n == 0 {
            db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
        }
    }
    let raw = db.unsummarized_bytes("Bob").unwrap();
    let plan = db.elision_plan("Bob", 16 << 10, 1).unwrap().unwrap();
    db.elide("Bob", &plan).unwrap();
    // Bytes not yet summarized count the stubs, one subtraction per node.
    let unsummarized = db.unsummarized_bytes("Bob").unwrap();
    assert_eq!(unsummarized, raw - plan.saved_bytes);
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!(
        window.unsummarized.bytes as i64, window.item_bytes,
        "the whole unsummarized span is in view"
    );
    // The raw span is over the summarizer's 64 KiB; as sent, it plans in
    // one step, the older turn with its result as the stub the model saw.
    let limit = agent_runtime::store::ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    assert!(raw > limit.bytes as i64 && unsummarized < limit.bytes as i64);
    // Keeping the whole current turn cuts at its prompt.
    let (_, current, _) = db.turn_usage("Bob", turn).unwrap();
    let summarized = compaction_plan(&db, "Bob", current as i64, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!(summarized.pinned, None);
    assert!(!summarized.catch_up);
    assert_eq!(summarized.covered, (1, 1));
    assert_eq!(summarized.elided, window.elided);
    let items = db
        .items_by_ids(&summarized.ids, i64::MAX, summarized.elided)
        .unwrap();
    assert_eq!(
        items.len() + 1,
        summarized
            .sizes
            .iter()
            .map(|&s| s as usize + 1)
            .sum::<usize>()
    );
    let text = String::from_utf8(items).unwrap();
    assert!(text.contains("[tool result elided from this request"));
    assert!(!text.contains("result 100 line 400"));
    // The current turn fits only as sent; the new view is checked the same
    // way, so the summary installs.
    db.compact("Bob", &summarized, "summary", None, 0, limit, Value::Null)
        .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(window.omitted_turns, 1);
    assert_eq!(window.unsummarized.bytes as i64, window.item_bytes);
    let (_, bytes, _) = db.turn_usage("Bob", turn).unwrap();
    assert_eq!(bytes as i64, window.item_bytes);
}

#[test]
fn an_elided_event_counts_what_the_move_takes_off_the_view() {
    // A cut summarizes a result the floor had not reached. The next move
    // stubs it too, since a floor covers everything below it, but it is
    // never sent again: the event counts the results and bytes the move
    // takes off the view.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let mut calls = Vec::new();
    for n in 0..8 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 800)));
        if n == 0 {
            db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
        }
    }
    let first = db.elision_plan("Bob", 40 << 10, 1).unwrap().unwrap();
    assert!(first.through < calls[6].1);
    db.elide("Bob", &first).unwrap();
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!(plan.cut, calls[7].0);
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    for n in 8..10 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 800)));
    }
    let before = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    let second = db.elision_plan("Bob", 1, 1).unwrap().unwrap();
    let event = db.elide("Bob", &second).unwrap();
    let after = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    // Results 7 and 8, answered in view; 6 went with the summary.
    assert_eq!(event["data"]["results"], 2);
    assert_eq!(
        event["data"]["saved_bytes"].as_i64().unwrap(),
        before.item_bytes - after.item_bytes
    );
    assert_eq!(after.ids, before.ids);
}

/// The request prefix a window's view renders, as JSON items.
fn prefix_items(window: &agent_runtime::store::Window) -> Vec<Value> {
    let prefix = window.prefix(&[], usize::MAX, false).unwrap().bytes;
    let prefix = &prefix[..prefix.len().saturating_sub(1)];
    serde_json::from_slice(&[b"[", prefix, b"]"].concat()).unwrap()
}

#[test]
fn a_cut_inside_the_running_turn_keeps_its_prompt_ahead_of_the_tail() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let mut calls = Vec::new();
    for n in 0..6 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)));
        if n == 0 {
            db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
        }
    }
    let limit = agent_runtime::store::ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    // Keeping one byte cuts at the newest round that follows a result.
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((plan.cut, plan.pinned), (calls[5].0, Some(prompt)));
    assert_eq!(plan.covered, (1, 2));
    assert_eq!(
        plan.prompts
            .iter()
            .map(|(o, p)| (*o, p.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "p1"), (2, "long task")]
    );
    // The span ends with a completed exchange: every call has its result.
    assert_eq!(*plan.ids.last().unwrap(), calls[4].1);
    let span: Vec<Value> = {
        let items = db.items_by_ids(&plan.ids, i64::MAX, 0).unwrap();
        serde_json::from_slice(&[b"[", &items[..], b"]"].concat()).unwrap()
    };
    let ids = |kind: &str| -> Vec<String> {
        span.iter()
            .filter(|i| i["type"] == kind)
            .map(|i| i["call_id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids("function_call"), ids("function_call_output"));
    let event = db
        .compact("Bob", &plan, "summary one", None, 0, limit, Value::Null)
        .unwrap();
    assert_eq!(event["data"]["pinned"], json!(prompt));
    let first = db.inspect("Bob").unwrap().compaction.unwrap();
    // The turn's prompt goes whole, ahead of the tail from the cut.
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, calls[5].0]);
    assert_eq!(window.omitted_turns, 1);
    // Turn one's two messages, and all of turn two's before the cut but
    // its prompt.
    assert_eq!(window.omitted_items, 2);
    assert_eq!(window.omitted_in_turn as usize, plan.ids.len() - 3);
    let items = sent(&db, &window);
    assert_eq!(items[0]["content"][0]["text"], "long task");
    assert_eq!(window.unsummarized.bytes as i64, window.item_bytes);
    let (_, bytes, count) = db.turn_usage("Bob", turn).unwrap();
    assert_eq!((bytes as i64, count), (window.item_bytes, window.ids.len()));
    // The summary says it covers the start of this turn, and lists only
    // the earlier turns' prompts.
    let view = prefix_items(&window)[0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(view.starts_with(&format!(
        "[compaction summary, version {first}, covering turns 1 to 1 and the start of turn 2]"
    )));
    assert!(view.contains("\n1: p1") && !view.contains("long task"));
    assert_eq!(
        prefix_items(&window)[1]["content"][0]["text"],
        "[context note] 1 earlier turn(s) with 2 messages, and 10 earlier messages of turn 2, are not shown."
    );

    // A second cut in the same turn summarizes from the first, keeping
    // the same prompt in view.
    for n in 6..9 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)));
    }
    let second = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((second.cut, second.pinned), (calls[8].0, Some(prompt)));
    assert_eq!(second.covered, (2, 2));
    assert_eq!(second.ids.first(), Some(&calls[5].0));
    assert_eq!(second.previous_summary.as_deref(), Some("summary one"));
    db.compact("Bob", &second, "summary two", None, 0, limit, Value::Null)
        .unwrap();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();

    // The next turn's window still starts at the cut with its prompt, and
    // a cut at that turn's own prompt covers the earlier one whole.
    converse(&mut db, "Bob", 3);
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, calls[8].0]);
    let third = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!(third.pinned, None);
    assert_eq!(third.covered, (2, 2));
    db.compact("Bob", &third, "summary three", None, 0, limit, Value::Null)
        .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(window.omitted_turns, 2);
    let view = prefix_items(&window)[0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(view.contains("covering turns 1 to 2]"));
    // Turn two is summarized whole now, so its prompt joins the kept
    // messages; while it was cut, the window carried it instead.
    assert!(view.ends_with("\n1: p1\n2: long task"), "{view}");

    // A fork from between the two cuts in turn two binds the first, and
    // sees the prompt ahead of its cut as the source did.
    db.fork(
        "Bob",
        "Branch",
        Fork {
            checkpoint: Some(calls[7].1),
            ..Fork::default()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Branch").unwrap().compaction, Some(first));
    let window = db.window("Branch", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, calls[5].0]);
    assert_eq!(*window.ids.last().unwrap(), calls[7].1);
}

/// A running turn of four small exchanges, then a steer absorbed after the
/// last result, which the model answers with one large exchange.
fn steered_turn(db: &mut Database) -> (i64, i64, Vec<(i64, i64)>) {
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let mut calls: Vec<(i64, i64)> = (0..4)
        .map(|n| exchange(db, turn, &format!("c{n}"), &lines(n, 50)))
        .collect();
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    db.begin(
        "Bob",
        "s",
        "use the other table",
        true,
        &steer,
        allow_provider,
    )
    .unwrap();
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    let steered = absorbed.outcomes[0].1["node"].as_i64().unwrap();
    calls.push(exchange(db, turn, "c4", &lines(4, 400)));
    (prompt, steered, calls)
}

#[test]
fn a_cut_inside_a_turn_may_start_at_a_steer_that_follows_a_result() {
    // The model's next output follows the steer, not the result, so the
    // steer starts that round: the tail may begin with it, whole.
    let mut db = db();
    let (prompt, steered, calls) = steered_turn(&mut db);
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((plan.cut, plan.pinned), (steered, Some(prompt)));
    assert_eq!(plan.ids.last(), Some(&calls[3].1));
    db.compact(
        "Bob",
        &plan,
        "summary",
        None,
        0,
        ContextUsage {
            bytes: 64 << 10,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..3], &[prompt, steered, calls[4].0]);
    assert_eq!(
        sent(&db, &window)[1]["content"][0]["text"],
        "use the other table"
    );
}

#[test]
fn a_catch_up_step_may_end_before_a_steer_that_follows_a_result() {
    // The large result leaves no room for the step to reach the newest
    // round, so the step ends at the steer, keeping the prompt.
    let mut db = db();
    let (prompt, steered, calls) = steered_turn(&mut db);
    let Some(Planning::CatchUp(mut walk)) = db
        .compaction_plan("Bob", 1, i64::MAX, 8192, 256, false, false)
        .unwrap()
    else {
        panic!("expected a catch-up walk");
    };
    while !walk.done() {
        db.catch_up_piece(&mut walk, 16).unwrap();
    }
    let plan = db.catch_up_plan("Bob", walk).unwrap().unwrap();
    assert_eq!((plan.cut, plan.pinned), (steered, Some(prompt)));
    assert_eq!(plan.ids.last(), Some(&calls[3].1));
}

/// A running turn whose prompt `count` steers of about two kilobytes
/// joined at one boundary, before any round: the prompt and the steers.
fn messages_turn(db: &mut Database, count: usize) -> (i64, Vec<i64>) {
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    for n in 0..count {
        db.begin(
            "Bob",
            &format!("s{n}"),
            &format!("note {n} {}", "n".repeat(2000)),
            true,
            &steer,
            allow_provider,
        )
        .unwrap();
    }
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    let steers = absorbed
        .outcomes
        .iter()
        .map(|(_, outcome)| outcome["node"].as_i64().unwrap())
        .collect();
    (prompt, steers)
}

#[test]
fn a_turn_of_messages_and_no_rounds_is_cut_between_two_of_them() {
    // Eight notes joined the prompt before any call (Nov 30 item 8): no
    // round starts, yet the summary may take the older notes, the tail
    // starting at a later one, the prompt kept beside it.
    let mut db = db();
    let (prompt, steers) = messages_turn(&mut db, 8);
    assert_eq!(steers.len(), 8);
    let plan = compaction_plan(&db, "Bob", 5000, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((plan.cut, plan.pinned), (steers[5], Some(prompt)));
    assert!(steers[..5].iter().all(|steer| plan.ids.contains(steer)));
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(window.ids.first(), Some(&prompt));
    assert_eq!(&window.ids[window.ids.len() - 3..], &steers[5..]);
}

#[test]
fn a_catch_up_step_through_a_turn_of_messages_ends_between_two_of_them() {
    // The notes outgrow what one summary request may carry: the first
    // step takes the oldest that fit and ends before a later one, keeping
    // the prompt, and the next step goes on from there, until the view
    // holds only what the request limit allows.
    let mut db = db();
    let (prompt, steers) = messages_turn(&mut db, 12);
    let limit = ContextUsage {
        bytes: 8192,
        items: 256,
    };
    let plan = compaction_plan(&db, "Bob", 1, 8192, 256).unwrap().unwrap();
    assert!(plan.catch_up);
    assert_eq!(plan.pinned, Some(prompt));
    let first = steers.iter().position(|steer| *steer == plan.cut).unwrap();
    assert!(first > 0 && first < steers.len() - 1, "{first}");
    assert!(steers[..first].iter().all(|steer| plan.ids.contains(steer)));
    db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    // Each further step at this head, as an overflow takes them.
    let again = |db: &Database| match db
        .compaction_plan("Bob", 1, i64::MAX, 8192, 256, true, false)
        .unwrap()
    {
        None => None,
        Some(Planning::Plan(plan)) => Some(plan),
        Some(Planning::CatchUp(mut walk)) => {
            while !walk.done() {
                db.catch_up_piece(&mut walk, 16).unwrap();
            }
            db.catch_up_plan("Bob", walk).unwrap()
        }
    };
    let mut cuts = vec![first];
    while let Some(plan) = again(&db) {
        let at = steers.iter().position(|steer| *steer == plan.cut).unwrap();
        assert!(at > *cuts.last().unwrap());
        assert_eq!(plan.pinned, Some(prompt));
        db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
            .unwrap();
        cuts.push(at);
        if at == steers.len() - 1 {
            break;
        }
    }
    assert_eq!(cuts.last(), Some(&(steers.len() - 1)));
    let window = db.window("Bob", 8192, 256).unwrap().unwrap();
    assert_eq!(window.ids, [prompt, steers[steers.len() - 1]]);
}

/// A round of a running turn, then a steer of about a kilobyte absorbed
/// after it: the steer's node.
fn round_and_steer(db: &mut Database, turn: i64, n: usize) -> i64 {
    exchange(db, turn, &format!("c{n}"), &lines(n, 2));
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    db.begin(
        "Bob",
        &format!("s{n}"),
        &format!("steer {n} {}", "x".repeat(1000)),
        true,
        &steer,
        allow_provider,
    )
    .unwrap();
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    absorbed.outcomes[0].1["node"].as_i64().unwrap()
}

#[test]
fn messages_kept_beside_a_cut_s_prompt_take_the_kept_bytes_newest_first() {
    // A steer of about a kilobyte after each small round. The summary
    // keeps 3,000 bytes whole: the tail from the cut, about three rounds,
    // and beside the prompt the newest steers older than the cut that fit
    // that budget, two; the older ones go to the summary, which reads them.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    let mut steers: Vec<i64> = (0..6).map(|n| round_and_steer(&mut db, turn, n)).collect();
    exchange(&mut db, turn, "c6", &lines(6, 2));
    let plan = compaction_plan(&db, "Bob", 3000, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((plan.cut, plan.pinned), (steers[3], Some(prompt)));
    assert_eq!(plan.keep_bytes, 3000);
    // The summary reads every steer before the cut.
    assert!(steers[..3].iter().all(|steer| plan.ids.contains(steer)));
    let event = db
        .compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    assert_eq!(event["data"]["pinned_messages"], json!(steers[1..3]));
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..4], &[prompt, steers[1], steers[2], steers[3]]);

    // The next cut carries them over under the same budget, newest first:
    // each later steer takes an older one's place.
    steers.extend((7..9).map(|n| round_and_steer(&mut db, turn, n)));
    exchange(&mut db, turn, "c9", &lines(9, 2));
    let second = compaction_plan(&db, "Bob", 3000, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((second.cut, second.pinned), (steers[5], Some(prompt)));
    let event = db
        .compact("Bob", &second, "summary two", None, 0, limit, Value::Null)
        .unwrap();
    assert_eq!(event["data"]["pinned_messages"], json!(steers[3..5]));
}

#[test]
fn a_turn_after_a_long_one_summarizes_the_long_one_s_rest_at_a_round() {
    // The previous cut is inside the long turn, so its prompt is behind
    // it. A short next turn alone does not reach the kept bytes; the cut
    // lands at a round start of the long turn's rest, keeping its prompt.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let mut calls = Vec::new();
    for n in 0..6 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)));
    }
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!((plan.cut, plan.pinned), (calls[5].0, Some(prompt)));
    db.compact("Bob", &plan, "summary one", None, 0, limit, Value::Null)
        .unwrap();
    for n in 6..10 {
        calls.push(exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)));
    }
    let entries = db
        .append(turn, vec![assistant(&"done ".repeat(100))], &[], None)
        .unwrap();
    let done = entries
        .iter()
        .find_map(|entry| entry["data"]["node"].as_i64())
        .unwrap();
    db.finish(turn, None).unwrap();
    converse(&mut db, "Bob", 2);
    // More than the next turn's two short messages, less than them with
    // the long turn's last reply.
    let plan = compaction_plan(&db, "Bob", 300, 64 << 10, 256)
        .unwrap()
        .expect("a cut inside the long turn's rest");
    assert_eq!((plan.cut, plan.pinned), (done, Some(prompt)));
    assert_eq!(plan.covered, (1, 1));
    assert_eq!(plan.ids.first(), Some(&calls[5].0));
    assert_eq!(plan.ids.last(), Some(&calls[9].1));
    db.compact("Bob", &plan, "summary two", None, 0, limit, Value::Null)
        .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, done]);
    let items = sent(&db, &window);
    assert_eq!(items[0]["content"][0]["text"], "long task");
    assert_eq!(items.last().unwrap()["content"][0]["text"], "r2");
}

/// An Anthropic bot whose every reply thinks for 3,000 bytes and answers in
/// a few.
fn thinking_turns(db: &mut Database, turns: usize) {
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            family: Family::Anthropic,
            ..binding()
        },
    )
    .unwrap();
    for n in 1..=turns {
        let turn = db
            .begin(
                "Bob",
                &format!("r{n}"),
                &format!("p{n}"),
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let reply = json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"t".repeat(3000),"signature":"s"},
            {"type":"text","text":format!("r{n}")}]});
        db.append(
            turn,
            vec![serde_json::to_vec(&reply).unwrap().into()],
            &[],
            None,
        )
        .unwrap();
        db.finish(turn, None).unwrap();
    }
}

#[test]
fn a_summary_span_is_sized_without_the_thinking_its_request_leaves_out() {
    // No reply fits 2 KiB with its thinking, and every one fits without it,
    // as the summarizer is sent them.
    for (turns, catch_up) in [(4, false), (40, true)] {
        let mut db = db();
        thinking_turns(&mut db, turns);
        let plan = compaction_plan(&db, "Bob", 1, 2048, 256)
            .unwrap()
            .expect("a span that fits once its thinking is left out");
        assert_eq!(plan.catch_up, catch_up);
        assert!(plan.ids.len() >= 4);
        let (head, tail) =
            CompactionPlan::frame(Family::Anthropic, None, plan.summary_bytes, false).unwrap();
        let sent = db.items_by_ids(&plan.ids, i64::MAX, 0).unwrap();
        assert!(!String::from_utf8_lossy(&sent).contains("\"thinking\""));
        assert!(head.len() + sent.len() + tail.len() <= 2048);
    }
}

/// Every step of a catch-up walk through a bot's backlog, recorded with
/// numbered summaries, one step per round as the runtime takes them; each
/// step must end at a completed exchange of the long turn and keep its
/// prompt.
fn catch_up_steps(
    db: &mut Database,
    turn: i64,
    turn_prompt: i64,
    calls: &mut Vec<(i64, i64)>,
    max_bytes: i64,
) -> Vec<CompactionPlan> {
    let mut steps: Vec<CompactionPlan> = Vec::new();
    while let Some(Planning::CatchUp(mut walk)) = db
        .compaction_plan("Bob", 1, i64::MAX, max_bytes, 256, false, false)
        .unwrap()
    {
        while !walk.done() {
            db.catch_up_piece(&mut walk, 16).unwrap();
        }
        let plan = db.catch_up_plan("Bob", walk).unwrap().unwrap();
        assert!(plan.catch_up);
        assert_eq!(plan.pinned, Some(turn_prompt));
        let round = calls
            .iter()
            .position(|(asked, _)| *asked == plan.cut)
            .expect("each step cuts at a round");
        // The span ends with the previous round's result, and every call
        // in it has its result.
        assert_eq!(plan.ids.last(), Some(&calls[round - 1].1));
        let span: Vec<Value> = {
            let items = db.items_by_ids(&plan.ids, i64::MAX, 0).unwrap();
            serde_json::from_slice(&[b"[", &items[..], b"]"].concat()).unwrap()
        };
        let ids = |kind: &str| -> Vec<String> {
            span.iter()
                .filter(|i| i["type"] == kind)
                .map(|i| i["call_id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(ids("function_call"), ids("function_call_output"));
        assert!(plan.sizes.iter().map(|&s| s as i64).sum::<i64>() <= max_bytes);
        if let Some(previous) = steps.last() {
            assert_eq!(plan.ids.first(), Some(&previous.cut));
            assert_eq!(
                plan.previous_summary,
                Some(format!("summary {}", steps.len() - 1))
            );
        }
        let event = db
            .compact(
                "Bob",
                &plan,
                &format!("summary {}", steps.len()),
                None,
                0,
                agent_runtime::store::ContextUsage {
                    bytes: max_bytes as usize,
                    items: 256,
                },
                Value::Null,
            )
            .unwrap();
        assert_eq!(
            (&event["data"]["catch_up"], &event["data"]["pinned"]),
            (&json!(true), &json!(turn_prompt))
        );
        steps.push(plan);
        assert!(steps.len() < 64, "catch-up does not converge");
        let n = calls.len();
        calls.push(exchange(db, turn, &format!("c{n}"), &lines(n, 50)));
    }
    steps
}

#[test]
fn catch_up_through_a_turn_larger_than_the_budget_cuts_at_its_rounds() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let mut calls: Vec<(i64, i64)> = (0..40)
        .map(|n| exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)))
        .collect();
    let max_bytes = 8192;
    // The walk's pieces do not change the first step, whatever their size.
    let mut first = Vec::new();
    for piece in [1, 7, 4096] {
        let Some(Planning::CatchUp(mut walk)) = db
            .compaction_plan("Bob", 1, i64::MAX, max_bytes, 256, false, false)
            .unwrap()
        else {
            panic!("expected a catch-up walk");
        };
        while !walk.done() {
            db.catch_up_piece(&mut walk, piece).unwrap();
        }
        let plan = db.catch_up_plan("Bob", walk).unwrap().unwrap();
        first.push((plan.cut, plan.pinned, plan.ids, plan.covered, plan.prompts));
    }
    assert!(first.windows(2).all(|pair| pair[0] == pair[1]));
    // The first step takes turn one whole and the long turn's start.
    let (_, _, ids, covered, prompts) = &first[0];
    assert_eq!(*covered, (1, 2));
    assert_eq!(
        prompts
            .iter()
            .map(|(o, p)| (*o, p.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "p1"), (2, "long task")]
    );
    assert!(ids.contains(&prompt));

    // Steps walk through the turn a round boundary at a time, then the
    // rest fits one ordinary summary that cuts at the newest round.
    let steps = catch_up_steps(&mut db, turn, prompt, &mut calls, max_bytes);
    assert!(steps.len() > 1);
    assert!(steps[1..].iter().all(|step| step.covered == (2, 2)));
    let last = compaction_plan(&db, "Bob", 1, max_bytes, 256)
        .unwrap()
        .unwrap();
    assert!(!last.catch_up);
    assert_eq!(
        (last.cut, last.pinned),
        (calls.last().unwrap().0, Some(prompt))
    );
    assert_eq!(last.ids.first(), Some(&steps.last().unwrap().cut));
    // The view sends the prompt whole, then the tail from the last cut.
    let window = db.window("Bob", max_bytes, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, steps.last().unwrap().cut]);
    // The transcript is intact.
    assert_eq!(
        db.history_read("Bob", 2, 0, 65536).unwrap()["items"],
        1 + 2 * calls.len()
    );
}

#[test]
fn catch_up_cuts_a_finished_turn_larger_than_the_budget_at_its_rounds() {
    // A finished turn outgrew a budget set after it ran: the walk cuts it
    // at its rounds, keeping its prompt, then goes on at turn boundaries.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let calls: Vec<(i64, i64)> = (0..40)
        .map(|n| exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)))
        .collect();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    for n in 2..=4 {
        converse(&mut db, "Bob", n);
    }
    let Some(Planning::CatchUp(mut walk)) = db
        .compaction_plan("Bob", 1, i64::MAX, 8192, 256, false, false)
        .unwrap()
    else {
        panic!("expected a catch-up walk");
    };
    while !walk.done() {
        db.catch_up_piece(&mut walk, 16).unwrap();
    }
    let plan = db.catch_up_plan("Bob", walk).unwrap().unwrap();
    assert_eq!(plan.pinned, Some(prompt));
    assert_eq!(plan.covered, (1, 1));
    assert!(calls[1..].iter().any(|(asked, _)| *asked == plan.cut));
    db.compact(
        "Bob",
        &plan,
        "summary 0",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 8192,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    // The view keeps the old turn's prompt ahead of the rest of that turn
    // and the turns after it.
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, plan.cut]);
    // Later steps, one a turn, carry on through the old turn and then at
    // turn boundaries until the rest fits.
    let mut cuts = vec![plan.cut];
    let mut n = 5;
    converse(&mut db, "Bob", n);
    while let Some(Planning::CatchUp(mut walk)) = db
        .compaction_plan("Bob", 1, i64::MAX, 8192, 256, false, false)
        .unwrap()
    {
        while !walk.done() {
            db.catch_up_piece(&mut walk, 16).unwrap();
        }
        let next = db.catch_up_plan("Bob", walk).unwrap().unwrap();
        assert_eq!(next.ids.first(), cuts.last());
        assert_eq!(next.covered.0, 1);
        cuts.push(next.cut);
        db.compact(
            "Bob",
            &next,
            "summary",
            None,
            0,
            agent_runtime::store::ContextUsage {
                bytes: 8192,
                items: 256,
            },
            Value::Null,
        )
        .unwrap();
        n += 1;
        converse(&mut db, "Bob", n);
        assert!(n < 64, "catch-up does not converge");
    }
    // The steps cut inside the old turn; the rest then fits one ordinary
    // summary, cut at the newest turn's prompt.
    assert!(cuts.len() > 1);
    assert!(
        cuts.iter()
            .all(|cut| calls.iter().any(|(asked, _)| asked == cut))
    );
    let last = compaction_plan(&db, "Bob", 1, 8192, 256).unwrap().unwrap();
    assert_eq!((last.pinned, last.covered), (None, (1, n as i64 - 1)));
    assert_eq!(last.ids.first(), cuts.last());
    assert_eq!(
        db.history_read("Bob", 1, 0, 65536).unwrap()["items"],
        1 + 2 * calls.len() + 1
    );
}

#[test]
fn schema_30_adds_the_prompt_a_cut_inside_a_turn_keeps() {
    let path = std::env::temp_dir().join(format!("agent-pinned-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=6 {
            converse(&mut db, "Bob", n);
        }
        let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
            .unwrap()
            .unwrap();
        let limit = agent_runtime::store::ContextUsage {
            bytes: 4096,
            items: 256,
        };
        db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
            .unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP INDEX compactions_pinned; ALTER TABLE compactions DROP COLUMN pinned;
             PRAGMA user_version=29;",
        )
        .unwrap();
    // Every earlier cut is a turn's prompt: none keeps one.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let pinned: Vec<Option<i64>> = Connection::open(&path)
        .unwrap()
        .prepare("SELECT pinned FROM compactions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(pinned, vec![None]);
    let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    assert_eq!((window.omitted_turns, window.omitted_in_turn), (5, 0));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_stub_strips_thinking_from_itself_up_to_the_request_that_sent_it() {
    // Nodes below 10 lost their context; the first stub is node 20 and the
    // request that sent it ended at node 30.
    let one = Strip::from(10).and(20, 31);
    assert_eq!(
        one,
        Strip {
            below: 10,
            from: 20,
            to: 31
        }
    );
    assert_eq!(
        (0..33).filter(|id| !one.strips(*id)).collect::<Vec<_>>(),
        [(10..20).collect::<Vec<_>>(), vec![31, 32]].concat()
    );
    // A later stub inside the range, or past it, extends it to the new
    // request; the nodes between two ranges go with them.
    for first in [25, 35] {
        assert_eq!(
            one.and(first, 41),
            Strip {
                below: 10,
                from: 20,
                to: 41
            }
        );
    }
    // A stub at or below the floor strips everything up to the request.
    assert_eq!(one.and(10, 41), Strip::from(41));
    assert_eq!(Strip::default().and(1, 5).from, 1);
}

#[test]
fn schema_31_keeps_each_bots_thinking_and_forks_carry_a_strip_from_before_them() {
    let path = std::env::temp_dir().join(format!("agent-strip-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=3 {
            converse(&mut db, "Bob", n);
        }
        db.set_thinking("Bob", 7, Strip::from(3), 0).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN thinking_from; ALTER TABLE bots DROP COLUMN thinking_to;
             ALTER TABLE bots DROP COLUMN thinking_elided; PRAGMA user_version=30;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(
        (bob.thinking_prefix, bob.thinking, bob.thinking_elided),
        (Some(7), Strip::from(3), 0)
    );
    // A strip recorded by a request that sent the head carries to a fork
    // there, and not to one from before it.
    let head = bob.head.unwrap();
    let strip = Strip {
        below: 3,
        from: head - 2,
        to: head + 1,
    };
    db.set_thinking("Bob", 7, strip, head - 2).unwrap();
    for (name, checkpoint, carried) in [("Now", None, true), ("Before", Some(head - 2), false)] {
        db.fork(
            "Bob",
            name,
            Fork {
                checkpoint,
                ..Fork::default()
            },
        )
        .unwrap();
        let fork = db.inspect(name).unwrap();
        let expected = if carried {
            (Some(7), strip, head - 2)
        } else {
            (None, Strip::default(), 0)
        };
        assert_eq!(
            (fork.thinking_prefix, fork.thinking, fork.thinking_elided),
            expected
        );
    }
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_33_adds_approvals_with_no_gates_on_existing_bots() {
    let path = std::env::temp_dir().join(format!("agent-gates-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP TABLE approval_tags; DROP TABLE approvals;
             ALTER TABLE bots DROP COLUMN gates; PRAGMA user_version=32;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(db.inspect("Bob").unwrap().gates.is_empty());
    // A bot created after it takes a gate, which announces its calls.
    let tools = ["shell".to_owned()];
    let gate = Gate {
        tag: "manual".into(),
        tools: tools.to_vec(),
        expire_ms: None,
        sets: Vec::new(),
    };
    db.create(
        "Ann",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            gate: Some(&gate),
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Ann",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], &[call], None).unwrap();
    let listed = db.approvals(None, Some("manual"), 0, None, 64).unwrap();
    assert_eq!(listed["approvals"][0]["call_id"], "s1");
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_34_records_whether_a_call_or_a_summary_changed_the_view_last() {
    let path = std::env::temp_dir().join(format!("agent-sent-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for n in 1..=6 {
            converse(&mut db, "Bob", n);
        }
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE turns DROP COLUMN view_sent; PRAGMA user_version=33;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let begin = |db: &mut Database, n: usize| {
        db.begin(
            "Bob",
            &format!("r{n}"),
            &format!("p{n}"),
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    // A turn stored before records neither, so none is taken as having
    // sent the view the next turn starts from.
    let turn = begin(&mut db, 7);
    let context = db.context(turn).unwrap();
    assert_eq!((context.view_sent, context.previous_call), (None, None));
    // A call sends the view; a summary after it rewrites the view.
    db.append(turn, vec![assistant("r7")], &[], None).unwrap();
    assert_eq!(db.context(turn).unwrap().view_sent, Some(true));
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    db.compact(
        "Bob",
        &plan,
        "summary",
        None,
        0,
        ContextUsage {
            bytes: 4096,
            items: 256,
        },
        Value::Null,
    )
    .unwrap();
    assert_eq!(db.context(turn).unwrap().view_sent, Some(false));
    db.finish(turn, None).unwrap();
    let next = begin(&mut db, 8);
    assert_eq!(db.context(next).unwrap().previous_call, None);
    db.append(next, vec![assistant("r8")], &[], None).unwrap();
    db.finish(next, None).unwrap();
    let after = begin(&mut db, 9);
    let context = db.context(after).unwrap();
    assert_eq!(context.previous_call, Some((context.model, None)));
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn schema_32_sums_thinking_from_the_nodes_stored_after_it() {
    let path = std::env::temp_dir().join(format!("agent-thought-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        thinking_turns(&mut db, 1);
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE nodes DROP COLUMN total_thinking; PRAGMA user_version=31;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // Nodes stored before count none; each later node adds its own.
    let turn = db
        .begin(
            "Bob",
            "r2",
            "p2",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![Bytes::from_static(THINKING)], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    drop(db);
    let totals: Vec<i64> = Connection::open(&path)
        .unwrap()
        .prepare("SELECT total_thinking FROM nodes ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let thought = agent_runtime::store::thinking_bytes(THINKING) as i64;
    assert_eq!(totals, [0, 0, 0, thought]);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn lineage_checks_reject_a_node_on_another_branch_at_any_depth() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let shared = db.inspect("Bob").unwrap().head.unwrap();
    db.fork(
        "Bob",
        "Branch",
        Fork {
            checkpoint: Some(shared),
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    converse(&mut db, "Bob", 2);
    for n in 3..6 {
        converse(&mut db, "Branch", n);
    }
    let bob = db.inspect("Bob").unwrap().head.unwrap();
    let branch = db.inspect("Branch").unwrap().head.unwrap();
    // Bob's head is shallower than the branch's: the walk down the branch
    // reaches that depth at another node. The branch's head is deeper than
    // anything on Bob's lineage.
    for (reader, node) in [("Branch", bob), ("Bob", branch)] {
        assert_eq!(
            read_item(&db, reader, node).unwrap_err().code,
            "item_not_in_bot_history"
        );
    }
    for reader in ["Bob", "Branch"] {
        assert_eq!(
            read_item(&db, reader, shared).unwrap()["content"][0]["text"],
            "r1"
        );
    }
    assert_eq!(
        read_item(&db, "Branch", branch).unwrap()["content"][0]["text"],
        "r5"
    );
}

#[test]
fn catch_up_steps_at_one_head_extend_the_summary_made_there() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let calls: Vec<(i64, i64)> = (0..40)
        .map(|n| exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50)))
        .collect();
    let head = db.inspect("Bob").unwrap().head;
    let max_bytes = 8192;
    let plan = |db: &Database, again: bool| match db
        .compaction_plan("Bob", 1, i64::MAX, max_bytes, 256, again, false)
        .unwrap()
    {
        None => None,
        Some(Planning::Plan(plan)) => Some(plan),
        Some(Planning::CatchUp(mut walk)) => {
            while !walk.done() {
                db.catch_up_piece(&mut walk, 16).unwrap();
            }
            db.catch_up_plan("Bob", walk).unwrap()
        }
    };
    // No model call answers between the steps, as when a round overflows
    // with a backlog several summarizer budgets long.
    let mut steps: Vec<(CompactionPlan, Value)> = Vec::new();
    while let Some(step) = plan(&db, !steps.is_empty()) {
        let event = db
            .compact(
                "Bob",
                &step,
                &format!("summary {}", steps.len()),
                None,
                0,
                agent_runtime::store::ContextUsage {
                    bytes: max_bytes as usize,
                    items: 256,
                },
                Value::Null,
            )
            .unwrap();
        if steps.is_empty() {
            // A resumed call at this head does not summarize again.
            assert!(plan(&db, false).is_none());
        } else {
            assert_eq!(
                step.previous_summary,
                Some(format!("summary {}", steps.len() - 1))
            );
            assert_eq!(step.ids.first(), Some(&steps.last().unwrap().0.cut));
        }
        let done = !step.catch_up;
        steps.push((step, event));
        assert!(steps.len() < 64, "catch-up does not converge");
        if done {
            break;
        }
    }
    assert!(steps.len() > 2);
    for (_, event) in &steps {
        assert_eq!(event["data"]["version"], json!(head));
        assert_eq!(event["data"]["previous"], Value::Null);
    }
    // The version at the head is the last step, cut at the newest round.
    let (last, _) = steps.last().unwrap();
    assert_eq!(
        (last.cut, last.pinned),
        (calls.last().unwrap().0, Some(prompt))
    );
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(bot.compaction, head);
    let window = db.window("Bob", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(window.ids[..2], [prompt, last.cut]);
}

#[test]
fn a_version_a_fork_sees_is_not_extended_under_it() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "long task",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    for n in 0..40 {
        exchange(&mut db, turn, &format!("c{n}"), &lines(n, 100));
    }
    let head = db.inspect("Bob").unwrap().head;
    let limit = agent_runtime::store::ContextUsage {
        bytes: 8192,
        items: 256,
    };
    let plan = |db: &Database, again: bool| match db
        .compaction_plan("Bob", 1, i64::MAX, 8192, 256, again, false)
        .unwrap()
    {
        None => None,
        Some(Planning::Plan(plan)) => Some(plan),
        Some(Planning::CatchUp(mut walk)) => {
            while !walk.done() {
                db.catch_up_piece(&mut walk, 16).unwrap();
            }
            db.catch_up_plan("Bob", walk).unwrap()
        }
    };
    let first = plan(&db, false).unwrap();
    assert!(first.catch_up);
    db.compact("Bob", &first, "summary 0", None, 0, limit, Value::Null)
        .unwrap();
    let floor = db.elision_plan("Bob", 4096, 1).unwrap().unwrap();
    db.elide("Bob", &floor).unwrap();
    // The next step is planned; a fork at the head binds both versions
    // while its summary is being written.
    let second = plan(&db, true).unwrap();
    db.fork(
        "Bob",
        "Side",
        Fork {
            checkpoint: head,
            workspace: Some("/synthetic"),
            ..Fork::default()
        },
    )
    .unwrap();
    let seen = db.window("Side", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(
        db.compact("Bob", &second, "summary 1", None, 0, limit, Value::Null)
            .unwrap_err()
            .code,
        "compaction_version_shared"
    );
    assert!(plan(&db, true).is_none());
    let further = db.elision_plan("Bob", 1, 1).unwrap().unwrap();
    assert!(further.through > floor.through);
    assert_eq!(
        db.elide("Bob", &further).unwrap_err().code,
        "elision_version_shared"
    );
    let after = db.window("Side", 1 << 20, 1024).unwrap().unwrap();
    assert_eq!(after.ids, seen.ids);
    assert_eq!(after.elided, floor.through);
    assert_eq!(after.compaction.unwrap().summary, "summary 0");
}

#[test]
fn a_fork_narrows_what_it_may_call_and_never_widens() {
    let mut db = db();
    let tools = ["shell".to_owned(), "read".to_owned()];
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["shell".into(), "read".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            gate: Some(&gate),
            ..binding()
        },
    )
    .unwrap();
    converse(&mut db, "Bob", 1);
    let read = ["read".to_owned()];
    let fork = |allow| Fork {
        allow,
        workspace: Some("/synthetic"),
        ..Fork::default()
    };
    let (reader, forked) = db.fork("Bob", "Reader", fork(Some(&read))).unwrap();
    // Still shown every tool, so its requests keep its source's prefix.
    assert_eq!(
        (reader.tools.as_slice(), reader.callable()),
        (&tools[..], &read[..])
    );
    assert_eq!(forked.unwrap()["data"]["allowed"], json!(["read"]));
    // A call it may not make waits for no verdict: it is refused.
    let shell = ToolCall {
        name: "shell".into(),
        call_id: "c".into(),
        arguments: r#"{"command":"true"}"#.into(),
        custom: false,
        links: Default::default(),
    };
    let folder = std::path::Path::new("/synthetic");
    assert!(
        db.inspect("Bob")
            .unwrap()
            .gated(&shell, folder, &Default::default())
    );
    assert!(!reader.gated(&shell, folder, &Default::default()));
    let (plain, _) = db.fork("Reader", "Plain", Fork::default()).unwrap();
    assert_eq!(plain.allowed.as_deref(), Some(&read[..]));
    assert_eq!(
        db.fork("Reader", "Wide", fork(Some(&tools)))
            .unwrap_err()
            .code,
        "allow_not_in_source"
    );
    let (none, _) = db.fork("Reader", "None", fork(Some(&[]))).unwrap();
    assert_eq!(none.callable(), &[] as &[String]);
    let (all, _) = db.fork("Bob", "All", Fork::default()).unwrap();
    assert_eq!((all.allowed.as_deref(), all.callable()), (None, &tools[..]));
    let turn = db
        .begin(
            "Reader",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, call) = shell_call("fc_1", "s", "true");
    let entries = db.append(turn, vec![item], &[call], None).unwrap();
    assert!(entries.iter().all(|e| e["event"] != "approval_requested"));
    // In a round with a call it may make, only that one is announced.
    db.finish(turn, None).unwrap();
    let turn = db
        .begin(
            "Reader",
            "r2",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (shell, s) = shell_call("fc_2", "s2", "true");
    let arguments = json!({"path":"x"}).to_string();
    let read = ToolCall {
        custom: false,
        name: "read".into(),
        call_id: "r2".into(),
        arguments: arguments.clone(),
        links: Default::default(),
    };
    let item = json!({"type":"function_call","id":"fc_3","call_id":"r2","name":"read","arguments":arguments});
    let entries = db
        .append(
            turn,
            vec![shell, serde_json::to_vec(&item).unwrap().into()],
            &[s, read],
            None,
        )
        .unwrap();
    let announced: Vec<&Value> = entries
        .iter()
        .filter(|e| e["event"] == "approval_requested")
        .flat_map(|e| e["data"]["calls"].as_array().unwrap())
        .collect();
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0]["name"], "read");
    let listed = db.list(None, 16, None, false, None, false, None).unwrap();
    let reader = listed["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "Reader")
        .unwrap();
    assert_eq!(reader["allowed"], json!(["read"]));
}

#[test]
fn schema_37_keeps_every_bot_its_tools() {
    let path = std::env::temp_dir().join(format!("agent-allowed-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older("ALTER TABLE bots DROP COLUMN allowed; PRAGMA user_version=36;")
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!((bob.allowed.as_deref(), bob.callable()), (None, &READ[..]));
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_denied_call_closes_its_round() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    db.answer(Decision {
        bot: "Bob",
        turn,
        call_id: "s1",
        request: 1,
        tag: None,
        allow: false,
        unreviewed: false,
        reason: Some("no"),
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.approval_start(turn, &call, false, 0).unwrap(),
        Gated::Denied
    ));
    let denied = head(&db, "Bob");
    assert_eq!(fork_point(&mut db, "Bob", "after").unwrap(), denied);
}

#[test]
fn a_refused_call_is_read_after_the_words_it_came_after() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let refuse = |db: &mut Database, turn: i64, n: &str, command: &str| {
        let (item, call) = shell_call(&format!("fc_{n}"), n, command);
        db.append(turn, vec![item], std::slice::from_ref(&call), None)
            .unwrap();
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id: n,
            request: 1,
            tag: None,
            allow: false,
            unreviewed: false,
            reason: Some("no"),
            by: Some("test"),
            leased: false,
        })
        .unwrap();
        assert!(matches!(
            db.approval_start(turn, &call, false, 0).unwrap(),
            Gated::Denied
        ));
        json!({"name":"shell","arguments":call.arguments})
    };
    let push = refuse(&mut db, turn, "s1", "git push origin main");
    // A person's steer, then another refusal: each refusal is listed with
    // the words it came after, so a go-ahead reads as following only the
    // refusals before it.
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let steered = db
        .begin("Bob", "r2", "yes", true, &steer, allow_provider)
        .unwrap()
        .turn;
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let deploy = refuse(&mut db, turn, "s2", "make deploy");
    let read = db.prompts("Bob", turn, 64 * 1024).unwrap();
    assert_eq!(read["prompts"][0]["refused"], json!([push]));
    assert_eq!(read["prompts"][1]["message"], steered);
    assert_eq!(read["prompts"][1]["refused"], json!([deploy]));
    db.finish(turn, None).unwrap();
    let next = db
        .begin(
            "Bob",
            "next",
            "approved",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // An earlier turn's refusals sit with its prompt and steers the same way.
    let read = db.prompts("Bob", next, 64 * 1024).unwrap();
    assert!(read["prompts"][0].get("refused").is_none());
    assert_eq!(read["earlier"][0]["message"], steered);
    assert_eq!(read["earlier"][0]["refused"], json!([deploy]));
    assert_eq!(read["earlier"][1]["refused"], json!([push]));
    // Cut to the budget like any text, after the words: the turn's prompt
    // and its steer, then its refusals in order.
    let entry = Database::PROMPTS_ENTRY;
    let budget = 8 + entry + 3 + entry + 4 + entry + 5;
    let cut = db.prompts("Bob", next, budget).unwrap();
    assert!(cut["earlier"][0].get("refused").is_none());
    let [first] = &cut["earlier"][1]["refused"].as_array().unwrap()[..] else {
        panic!("{}", cut["earlier"])
    };
    assert_eq!(first["arguments_truncated"], true);
    assert_eq!(first["arguments"].as_str().unwrap().len(), 5);
    // A call past its preview is marked cut, as a started call's is.
    let long = refuse(&mut db, next, "s3", &"x".repeat(4096));
    let previewed = db.prompts("Bob", next, 64 * 1024).unwrap();
    let [listed] = &previewed["prompts"][0]["refused"].as_array().unwrap()[..] else {
        panic!("{}", previewed["prompts"][0])
    };
    assert_eq!(listed["arguments_truncated"], true);
    assert_eq!(listed["arguments"].as_str().unwrap().len(), 2048);
    assert_eq!(listed["name"], long["name"]);
    // A refusal the turn then ran as it was, and finished, is no longer
    // listed: its go-ahead is used.
    refuse(&mut db, next, "s4", "make release");
    let (item, call) = shell_call("fc_s5", "s5", "make release");
    db.append(next, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    allow(&mut db, next, "s5").unwrap();
    assert!(matches!(
        db.approval_start(next, &call, false, 0).unwrap(),
        Gated::Started
    ));
    db.tool_finish(next, "s5", &result("released")).unwrap();
    let read = db.prompts("Bob", next, 64 * 1024).unwrap();
    let lengths: Vec<_> = read["prompts"][0]["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["arguments"].as_str().unwrap().len())
        .collect();
    assert_eq!(lengths, [2048]);
}

#[test]
fn a_turn_reads_with_the_message_its_words_answer() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let begin = |db: &mut Database, key: &str| {
        db.begin(
            "Bob",
            key,
            "yes",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    let first = begin(&mut db, "r1");
    // A bot that never answered asks nothing.
    assert!(
        db.prompts("Bob", first, 64 * 1024).unwrap()["prompts"][0]
            .get("reply")
            .is_none()
    );
    let question = format!("{} Shall I run the tests?", "word ".repeat(1000));
    db.append(
        first,
        vec![assistant("Looking."), assistant(&question)],
        &[],
        None,
    )
    .unwrap();
    db.finish(first, None).unwrap();
    let second = begin(&mut db, "r2");
    // The last message, its end kept and starting at a whole word.
    let reply = &db.prompts("Bob", second, 64 * 1024).unwrap()["prompts"][0]["reply"];
    assert_eq!(reply["truncated"], true);
    let text = reply["text"].as_str().unwrap();
    assert!(text.ends_with("Shall I run the tests?") && text.starts_with("word "));
    assert!(text.len() <= 2048);
    // It counts against the words' budget like any text.
    let read = db.prompts("Bob", second, 3 + 12).unwrap();
    assert_eq!(read["prompts"][0]["reply"]["text"], "the tests?");
    db.finish(second, None).unwrap();
    // What the bot said is shown as it said it, as Codex's guardian is
    // shown the transcript: a key in it included, its end kept.
    let third = begin(&mut db, "r3");
    let key = format!(
        "-----BEGIN PRIVATE KEY-----\n{}-----END PRIVATE KEY-----\nShall I use it?",
        "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo0MjQy\n".repeat(80)
    );
    db.append(third, vec![assistant(&key)], &[], None).unwrap();
    db.finish(third, None).unwrap();
    let fourth = begin(&mut db, "r4");
    let reply = &db.prompts("Bob", fourth, 64 * 1024).unwrap()["prompts"][0]["reply"];
    let text = reply["text"].as_str().unwrap();
    assert_eq!(reply["truncated"], true);
    assert!(
        text.ends_with("-----END PRIVATE KEY-----\nShall I use it?"),
        "{text}"
    );
    // A steer answers what the bot said since the words before it, and
    // only that.
    let steer = |db: &mut Database, key: &str| {
        let steer = TurnOptions {
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        };
        db.begin("Bob", key, "yes", true, &steer, allow_provider)
            .unwrap();
        db.absorb(
            fourth,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    };
    // A call streamed after the question says nothing a person answers.
    let (call_item, call) = shell_call("fc_q", "q", "true");
    db.append(
        fourth,
        vec![assistant("Shall I deploy?"), call_item],
        std::slice::from_ref(&call),
        None,
    )
    .unwrap();
    steer(&mut db, "s1");
    steer(&mut db, "s2");
    let read = db.prompts("Bob", fourth, 64 * 1024).unwrap();
    assert_eq!(read["prompts"][1]["reply"]["text"], "Shall I deploy?");
    assert!(read["prompts"][2].get("reply").is_none());
}

#[test]
fn a_resent_keyed_creation_gets_its_bot_and_a_changed_one_names_the_field() {
    let mut db = db();
    let keyed = || Binding {
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    let (bob, event) = db.create("Bob", Some("/synthetic"), keyed()).unwrap();
    assert!(event.is_some());
    // The bot has worked since; a resend still gets it, with no new event.
    converse(&mut db, "Bob", 1);
    let (again, event) = db.create("Bob", Some("/synthetic"), keyed()).unwrap();
    assert_eq!((again.bot_id, event), (bob.bot_id, None));
    assert_eq!(again.head, db.inspect("Bob").unwrap().head);
    let conflict = |db: &mut Database, binding: Binding<'_>, workspace: &str| {
        let error = db.create("Bob", Some(workspace), binding).unwrap_err();
        assert_eq!(error.code, "idempotency_conflict");
        error.facts.unwrap()["field"].clone()
    };
    let other = Binding {
        model: "other-model",
        ..keyed()
    };
    assert_eq!(conflict(&mut db, other, "/synthetic"), "model");
    assert_eq!(conflict(&mut db, keyed(), "/elsewhere"), "workspace");
    let told = Binding {
        instructions: "other text",
        ..keyed()
    };
    assert_eq!(conflict(&mut db, told, "/synthetic"), "instructions");
    // Another key, or none, is another creation of a taken name.
    for request_id in [Some("twice"), None] {
        let error = db
            .create(
                "Bob",
                Some("/synthetic"),
                Binding {
                    request_id,
                    starts_line: false,
                    profile: None,
                    ..binding()
                },
            )
            .unwrap_err();
        assert_eq!(error.code, "bot_exists");
    }
    // A bot made without a key is never mistaken for a resend.
    db.create("Plain", Some("/synthetic"), binding()).unwrap();
    let error = db.create("Plain", Some("/synthetic"), keyed()).unwrap_err();
    assert_eq!(error.code, "bot_exists");
    let created = db.events("Bob", 0, 10).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "created")
        .count();
    assert_eq!(created, 1);
}

#[test]
fn a_resent_keyed_fork_gets_its_fork_wherever_the_source_moved() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let keyed = Fork {
        request_id: Some("branch"),
        ..Fork::default()
    };
    let (fork, event) = db.fork("Bob", "Side", keyed).unwrap();
    assert!(event.is_some());
    converse(&mut db, "Bob", 2);
    let (again, event) = db.fork("Bob", "Side", keyed).unwrap();
    assert_eq!(
        (again.bot_id, again.head, event),
        (fork.bot_id, fork.head, None)
    );
    let error = db
        .fork(
            "Bob",
            "Side",
            Fork {
                checkpoint: fork.head,
                ..keyed
            },
        )
        .unwrap_err();
    assert_eq!(error.code, "idempotency_conflict");
    assert_eq!(error.facts.unwrap()["field"], "checkpoint");
    // A bot created under the key is not a fork of it.
    let made = Binding {
        request_id: Some("branch"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    db.create("Made", Some("/synthetic"), made).unwrap();
    let error = db.fork("Bob", "Made", keyed).unwrap_err();
    assert_eq!(error.facts.unwrap()["field"], "op");
    assert_eq!(
        db.fork("Bob", "Side", Fork::default()).unwrap_err().code,
        "bot_exists"
    );
}

#[test]
fn a_deleted_identity_is_gone_and_a_later_namesake_is_not() {
    let mut db = db();
    let (first, _) = db.create("Bob", Some("/synthetic"), binding()).unwrap();
    assert!(!db.gone("Bob", first.bot_id).unwrap());
    while db.delete_bot_piece("Bob", first.bot_id, None, 4).unwrap()["done"] != true {}
    let (second, _) = db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let (alice, _) = db.create("Alice", Some("/synthetic"), binding()).unwrap();
    assert!(db.gone("Bob", first.bot_id).unwrap());
    assert!(!db.gone("Bob", second.bot_id).unwrap());
    // An identity never issued, another bot's, or one deleted under another
    // name is not this name's.
    for (name, id) in [
        ("Bob", alice.bot_id + 1),
        ("Other", second.bot_id),
        ("Bob", 0),
        ("Alice", first.bot_id),
        ("Other", first.bot_id),
    ] {
        assert_eq!(db.gone(name, id).unwrap_err().code, "bot_not_found");
    }
    // A keyed creation resent after its bot was deleted does not make it again.
    let keyed = || Binding {
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    let (kay, _) = db.create("Kay", Some("/synthetic"), keyed()).unwrap();
    while db.delete_bot_piece("Kay", kay.bot_id, None, 4).unwrap()["done"] != true {}
    let error = db.create("Kay", Some("/synthetic"), keyed()).unwrap_err();
    assert_eq!(error.code, "bot_deleted");
    assert_eq!(error.facts.unwrap()["bot_id"], kay.bot_id);
    db.create("Kay", Some("/synthetic"), binding()).unwrap();
}

#[test]
fn schema_43_bots_were_made_without_a_key() {
    let path = std::env::temp_dir().join(format!("agent-creation-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN creation; DROP TABLE deleted_bots;
             PRAGMA user_version=43;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let keyed = || Binding {
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    assert_eq!(
        db.create("Bob", Some("/synthetic"), keyed())
            .unwrap_err()
            .code,
        "bot_exists"
    );
    db.create("Ann", Some("/synthetic"), keyed()).unwrap();
    assert!(
        db.create("Ann", Some("/synthetic"), keyed())
            .unwrap()
            .1
            .is_none()
    );
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn instructions_are_replaced_and_a_fork_keys_its_own_cache_after() {
    let mut db = db();
    let (made, _) = db.create("Ann", None, binding()).unwrap();
    let (fork, _) = db.fork("Ann", "Ben", Fork::default()).unwrap();
    assert_eq!(fork.cache_bot(), made.bot_id);
    db.set_thinking("Ben", 7, Strip::from(3), 0).unwrap();
    // The same text again changes nothing.
    assert!(!db.set_instructions("Ben", None, "test").unwrap());
    assert!(
        db.set_instructions("Ben", Some(fork.bot_id), "new rules")
            .unwrap()
    );
    let after = db.inspect("Ben").unwrap();
    assert_eq!(after.instructions, "new rules");
    assert_eq!(after.cache_bot(), fork.bot_id);
    // Thinking bound under the old instructions is withheld from now on.
    assert_eq!(after.thinking_prefix, None);
    assert_eq!(db.inspect("Ann").unwrap().instructions, "test");
    // Another identity under the name is refused.
    let refused = db
        .set_instructions("Ben", Some(made.bot_id), "x")
        .unwrap_err();
    assert_eq!(refused.code, "bot_not_found");
}

#[test]
fn a_bot_is_pointed_at_another_model_and_effort() {
    let mut db = db();
    db.create("Ann", None, binding()).unwrap();
    assert!(
        !db.set_model("Ann", None, "openai", "synthetic-model", None)
            .unwrap()
    );
    assert!(
        db.set_model("Ann", None, "openai", "other", Some("high"))
            .unwrap()
    );
    let ann = db.inspect("Ann").unwrap();
    assert_eq!(
        (ann.model.as_str(), ann.effort.as_deref()),
        ("other", Some("high"))
    );
    assert!(
        !db.set_model("Ann", None, "openai", "other", Some("high"))
            .unwrap()
    );
    assert!(db.set_model("Ann", None, "openai", "other", None).unwrap());
    assert_eq!(db.inspect("Ann").unwrap().effort, None);
}

#[test]
fn a_bot_changes_its_gate_even_one_another_bot_made() {
    let mut db = db();
    let ann = db.create("Ann", None, binding()).unwrap().0;
    let gate = |tool: &str| Gate {
        tag: "auto".into(),
        tools: vec![tool.into()],
        expire_ms: Some(45_000),
        sets: Vec::new(),
    };
    assert!(db.set_gate("Ann", None, Some(gate("read")), None).unwrap());
    assert_eq!(db.inspect("Ann").unwrap().gates, [gate("read")]);
    assert!(!db.set_gate("Ann", None, Some(gate("read")), None).unwrap());
    assert_eq!(
        db.set_gate("Ann", None, Some(gate("shell")), None)
            .unwrap_err()
            .code,
        "approve_not_in_tools"
    );
    assert!(db.set_gate("Ann", None, None, None).unwrap());
    assert!(db.inspect("Ann").unwrap().gates.is_empty());
    // A bot Ann makes takes her gate, and the person can still lift it.
    assert!(db.set_gate("Ann", None, Some(gate("read")), None).unwrap());
    db.create(
        "Bob",
        None,
        Binding {
            created_by: Some(&ann.name),
            created_by_id: Some(ann.bot_id),
            ..binding()
        },
    )
    .unwrap();
    assert_eq!(db.inspect("Bob").unwrap().gates, [gate("read")]);
    assert!(db.set_gate("Bob", None, None, None).unwrap());
    assert!(db.inspect("Bob").unwrap().gates.is_empty());
}

#[test]
fn turns_keep_the_model_they_ran_at_after_the_bot_moves() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    assert!(
        db.set_model("Bob", None, "openai", "other", Some("high"))
            .unwrap()
    );
    let next = db
        .begin(
            "Bob",
            "r-next",
            "next",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // The finished turn ran at the old model and effort; the new one runs
    // at the new.
    let listed = db.turns("Bob", 0, None, 10, false).unwrap();
    let rows = listed["turns"].as_array().unwrap();
    assert_eq!(
        (&rows[0]["model"], &rows[0]["effort"]),
        (&json!("openai/synthetic-model"), &Value::Null)
    );
    assert_eq!(
        (&rows[1]["model"], &rows[1]["effort"]),
        (&json!("openai/other"), &json!("high"))
    );
    // So it does not take the old model's cache as its own.
    let context = db.context(next).unwrap();
    assert_eq!(context.model, "openai/other");
    assert_eq!(
        context.previous_call,
        Some(("openai/synthetic-model".into(), None))
    );
}

#[test]
fn a_keyed_creation_resends_after_its_instructions_change() {
    let mut db = db();
    let made = || Binding {
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    let (bot, _) = db.create("Bob", None, made()).unwrap();
    assert!(db.set_instructions("Bob", None, "new rules").unwrap());
    let (again, event) = db.create("Bob", None, made()).unwrap();
    assert_eq!((again.bot_id, event), (bot.bot_id, None));
    assert_eq!(again.instructions, "new rules");
    let changed = Binding {
        instructions: "new rules",
        ..made()
    };
    assert_eq!(
        db.create("Bob", None, changed).unwrap_err().code,
        "idempotency_conflict"
    );
}

#[test]
fn schema_48_creations_keep_the_instructions_they_were_sent_with() {
    let path = std::env::temp_dir().join(format!("agent-schema48-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let made = || Binding {
        request_id: Some("once"),
        starts_line: false,
        profile: None,
        ..binding()
    };
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), made()).unwrap();
        converse(&mut db, "Bob", 1);
    }
    // Before 49 a creation compared the bot's own instructions, and a turn
    // read the bot's model.
    Connection::open(&path)
        .unwrap()
        .older(
            "UPDATE bots SET creation=json_remove(creation,'$.request.instructions');
             ALTER TABLE turns DROP COLUMN bot_model;
             ALTER TABLE turns DROP COLUMN bot_reasoning;
             PRAGMA user_version=48;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(db.set_instructions("Bob", None, "new rules").unwrap());
    assert!(db.set_model("Bob", None, "openai", "other", None).unwrap());
    let (_, event) = db.create("Bob", Some("/synthetic"), made()).unwrap();
    assert_eq!(event, None);
    let listed = db.turns("Bob", 0, None, 10, false).unwrap();
    assert_eq!(listed["turns"][0]["model"], "openai/synthetic-model");
    drop(db);
    let version: i32 = Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, Database::SCHEMA);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn an_expiring_fork_is_due_once_idle_that_long_and_never_while_a_turn_runs() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    assert_eq!(db.next_expiry(0).unwrap(), (None, false));
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (side, event) = db
        .fork(
            "Bob",
            "Bob.side",
            Fork {
                expire_ms: Some(900_000),
                request_id: Some("side"),
                ..Fork::default()
            },
        )
        .unwrap();
    assert_eq!(event.unwrap()["data"]["expire_ms"], 900_000);
    assert_eq!(side.expire_ms, Some(900_000));
    let at = side.expires_at.unwrap();
    assert!(at >= before + 900_000, "{at} from {before}");
    // Records show it; a source that never asked for one shows none.
    let listed = db.list(None, 10, None, false, None, false, None).unwrap();
    assert_eq!(listed["bots"][0]["name"], "Bob");
    assert!(listed["bots"][0].get("expires_at").is_none());
    assert_eq!(listed["bots"][1]["expires_at"], at);
    assert_eq!(listed["bots"][1]["expire_ms"], 900_000);
    assert!(
        serde_json::to_value(db.inspect("Bob").unwrap())
            .unwrap()
            .get("expire_ms")
            .is_none()
    );
    assert_eq!(db.next_expiry(at - 1).unwrap(), (Some(at), false));
    assert_eq!(db.next_expiry(at).unwrap(), (None, true));
    assert!(db.expired(at - 1, 16).unwrap().is_empty());
    assert_eq!(
        db.expired(at, 16).unwrap(),
        vec![("Bob.side".to_owned(), side.bot_id)]
    );
    // A turn running past its time keeps it; its end starts the time again.
    let turn = db
        .begin(
            "Bob.side",
            "q1",
            "what are you doing?",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    assert!(db.expired(i64::MAX, 16).unwrap().is_empty());
    db.append(turn, vec![assistant("fixing the cart")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    let again = db.inspect("Bob.side").unwrap().expires_at.unwrap();
    assert!(again >= at, "{again} before {at}");
    // A resend gets the same fork; another time is another request.
    let (resent, event) = db
        .fork(
            "Bob",
            "Bob.side",
            Fork {
                expire_ms: Some(900_000),
                request_id: Some("side"),
                ..Fork::default()
            },
        )
        .unwrap();
    assert_eq!((resent.bot_id, event.is_none()), (side.bot_id, true));
    let error = db
        .fork(
            "Bob",
            "Bob.side",
            Fork {
                expire_ms: Some(60_000),
                request_id: Some("side"),
                ..Fork::default()
            },
        )
        .unwrap_err();
    assert_eq!(error.facts.unwrap()["field"], "expire_ms");
    // Deleting it leaves its source as it was.
    db.delete_bot("Bob.side").unwrap();
    assert_eq!(db.next_expiry(0).unwrap(), (None, false));
    assert!(db.expired(i64::MAX, 16).unwrap().is_empty());
    assert_eq!(db.inspect("Bob").unwrap().head, side.head);
}

#[test]
fn an_expiry_leaves_a_copy_whose_turn_ended_after_it_was_found_due() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let (side, _) = db
        .fork(
            "Bob",
            "Bob.side",
            Fork {
                expire_ms: Some(900_000),
                ..Fork::default()
            },
        )
        .unwrap();
    // The sweep's clock finds it due at its time.
    let due = side.expires_at.unwrap();
    assert_eq!(
        db.expired(due, 16).unwrap(),
        vec![("Bob.side".to_owned(), side.bot_id)]
    );
    // Before its deletion runs, a turn ends a millisecond or more after the
    // copy was made, which starts its time again.
    let forked = due - 900_000;
    while (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64)
        <= forked
    {}
    let turn = db
        .begin(
            "Bob.side",
            "q1",
            "what are you doing?",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("fixing the cart")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    let again = db.inspect("Bob.side").unwrap().expires_at.unwrap();
    assert!(again > due, "{again} not after {due}");
    // The deletion the sweep started refuses it and leaves it whole.
    let error = db
        .delete_bot_piece("Bob.side", side.bot_id, Some(due), 4)
        .unwrap_err();
    assert_eq!(error.code, "not_expired");
    assert_ne!(db.inspect("Bob.side").unwrap().status, "deleting");
    let turns = db.turns("Bob.side", 0, None, 10, false).unwrap();
    assert_eq!(turns["turns"].as_array().unwrap().len(), 1);
    assert_eq!(db.next_expiry(due).unwrap(), (Some(again), false));
    // Once its new time runs out, it goes.
    assert_eq!(
        db.expired(again, 16).unwrap(),
        vec![("Bob.side".to_owned(), side.bot_id)]
    );
    while db
        .delete_bot_piece("Bob.side", side.bot_id, Some(again), 4)
        .unwrap()["done"]
        != true
    {}
    assert_eq!(db.inspect("Bob.side").unwrap_err().code, "bot_not_found");
}

#[test]
fn schema_50_bots_never_expire() {
    let path = std::env::temp_dir().join(format!("agent-schema50-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    drop(db);
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP INDEX bots_expiring; ALTER TABLE bots DROP COLUMN expire_ms;
             ALTER TABLE bots DROP COLUMN expires_at; PRAGMA user_version=50;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!((bob.expire_ms, bob.expires_at), (None, None));
    assert_eq!(db.next_expiry(0).unwrap(), (None, false));
    converse(&mut db, "Bob", 1);
    let (side, _) = db
        .fork(
            "Bob",
            "Bob.side",
            Fork {
                expire_ms: Some(1000),
                ..Fork::default()
            },
        )
        .unwrap();
    assert_eq!(db.next_expiry(0).unwrap(), (side.expires_at, false));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn an_expired_fork_still_running_a_command_holds_back_no_other() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let expiring = Fork {
        expire_ms: Some(1000),
        ..Fork::default()
    };
    db.fork("Bob", "busy", expiring).unwrap();
    // Its turn leaves a command running, so `delete` would refuse it.
    let turn = db
        .begin(
            "busy",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, bg) = call("bg");
    db.append(turn, vec![item], std::slice::from_ref(&bg), None)
        .unwrap();
    db.tool_start(turn, &bg, false, false).unwrap();
    let process = db
        .process_start(turn, "bg", ProcessKind::Background, "")
        .unwrap();
    db.tool_finish(turn, "bg", &result(&format!("proc:{process}")))
        .unwrap();
    db.append(turn, vec![assistant("started")], &[], None)
        .unwrap();
    db.finish(turn, None).unwrap();
    let (idle, _) = db
        .fork(
            "Bob",
            "idle",
            Fork {
                expire_ms: Some(60_000),
                ..Fork::default()
            },
        )
        .unwrap();
    assert!(db.delete_bot("busy").is_err());
    // While the busy one is due, the idle one's time is still the next.
    let busy_at = db.inspect("busy").unwrap().expires_at.unwrap();
    assert_eq!(db.next_expiry(busy_at).unwrap(), (idle.expires_at, true));
    assert_eq!(
        db.expired(i64::MAX, 1).unwrap(),
        vec![("idle".to_owned(), idle.bot_id)]
    );
    db.process_finish(process, &json!({}), false, &[], &[])
        .unwrap();
    assert_eq!(db.expired(i64::MAX, 16).unwrap().len(), 2);
}

#[test]
fn steer_batches_bound_the_bytes_of_their_pictures() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let first = db
        .begin(
            "Bob",
            "first",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // Each picture is 3.2 MB of base64, so two fit a batch and the third
    // waits for the next.
    let shot = noise(900);
    assert!(shot.data.len() > 3 << 20);
    let mut submitted = Vec::new();
    for n in 0..3 {
        let options = TurnOptions {
            delivery: Delivery::Steer,
            images: vec![shot.clone()],
            ..TurnOptions::default()
        };
        submitted.push(
            db.begin(
                "Bob",
                &n.to_string(),
                "look",
                true,
                &options,
                allow_provider,
            )
            .unwrap()
            .turn,
        );
    }
    let absorb = |db: &mut agent_runtime::store::Database, through| {
        db.absorb(
            first,
            through,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap()
    };
    let absorbed = absorb(&mut db, None);
    let seen: Vec<_> = absorbed.outcomes.iter().map(|(id, _)| *id).collect();
    assert_eq!(seen, submitted[..2]);
    let absorbed = absorb(&mut db, absorbed.next_through);
    assert_eq!(absorbed.outcomes[0].0, submitted[2]);
    assert!(absorbed.next_through.is_none());
}

#[test]
fn a_request_keeps_its_newest_pictures_and_older_ones_go_as_their_words() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let shot = noise(40);
    for n in 0..6 {
        let turn = db
            .begin(
                "Bob",
                &n.to_string(),
                &format!("look {n}"),
                true,
                &TurnOptions {
                    images: vec![shot.clone(); 20],
                    ..TurnOptions::default()
                },
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("seen")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
    }
    let window = db.window("Bob", 8 << 20, 4096).unwrap().unwrap();
    assert_eq!(window.pictures, 120);
    sent(&db, &window);
    // The newest 50 stay, so the floor goes through the fourth prompt from
    // the end: two turns keep their pictures.
    let plan = db
        .picture_elision_plan("Bob", 50, i64::MAX)
        .unwrap()
        .unwrap();
    db.elide("Bob", &plan).unwrap();
    let window = db.window("Bob", 8 << 20, 4096).unwrap().unwrap();
    assert_eq!(window.pictures, 40);
    let items = sent(&db, &window);
    assert_eq!(
        items[0]["content"][0]["text"],
        "look 0\n[20 picture(s) sent with this message, elided from this request]"
    );
    assert_eq!(items[8]["content"].as_array().unwrap().len(), 22);
    // Their bytes beyond weight bound them too.
    let extra = i64::from(window.pictured[10]);
    assert!(extra > 0);
    let plan = db.picture_elision_plan("Bob", 50, extra).unwrap().unwrap();
    db.elide("Bob", &plan).unwrap();
    let window = db.window("Bob", 8 << 20, 4096).unwrap().unwrap();
    assert_eq!(window.pictures, 20);
    sent(&db, &window);
    // With nothing past the bound, the floor stays.
    assert!(
        db.picture_elision_plan("Bob", 50, i64::MAX)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_pinned_prompt_under_the_floor_counts_as_its_stub() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &TurnOptions {
                images: vec![noise(40); 20],
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    for n in 0..6 {
        exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50));
        if n == 0 {
            db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
        }
    }
    let plan = db
        .picture_elision_plan("Bob", 0, i64::MAX)
        .unwrap()
        .unwrap();
    db.elide("Bob", &plan).unwrap();
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!(plan.pinned, Some(prompt));
    let limit = agent_runtime::store::ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    // The prompt goes ahead of the tail as its words, and the turn counts
    // it that way.
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(window.ids[0], prompt);
    assert_eq!(window.pictures, 0);
    let items = sent(&db, &window);
    assert_eq!(
        items[0]["content"][0]["text"],
        "long task\n[20 picture(s) sent with this message, elided from this request]"
    );
    let (_, bytes, _) = db.turn_usage("Bob", turn).unwrap();
    assert_eq!(bytes as i64, window.item_bytes);
}

#[test]
fn a_cut_s_kept_pictures_count_toward_the_picture_bound() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let look = |delivery| TurnOptions {
        delivery,
        images: vec![noise(40); 20],
        ..TurnOptions::default()
    };
    let turn = db
        .begin(
            "Bob",
            "r2",
            "long task",
            true,
            &look(Delivery::default()),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    exchange(&mut db, turn, "c0", &lines(0, 50));
    db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
    db.begin(
        "Bob",
        "s",
        "this too",
        true,
        &look(Delivery::Steer),
        allow_provider,
    )
    .unwrap();
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let steer = db.inspect("Bob").unwrap().head.unwrap();
    for n in 1..6 {
        exchange(&mut db, turn, &format!("c{n}"), &lines(n, 50));
    }
    let mut plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    assert_eq!(plan.pinned, Some(prompt));
    // Kept bytes that take the steer beside the prompt.
    plan.keep_bytes = 32 << 10;
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
        .unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(&window.ids[..2], &[prompt, steer]);
    assert_eq!(window.pictures, 40);
    // The tail has none; the prompt's and the steer's are past the bound,
    // and any floor in the tail takes them.
    let plan = db
        .picture_elision_plan("Bob", 30, i64::MAX)
        .unwrap()
        .unwrap();
    db.elide("Bob", &plan).unwrap();
    let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
    assert_eq!(window.pictures, 0);
    assert!(
        db.picture_elision_plan("Bob", 30, i64::MAX)
            .unwrap()
            .is_none()
    );
}

#[test]
fn usage_sums_turns_by_bot_model_and_bucket_from_where_each_started() {
    let path = std::env::temp_dir().join(format!("agent-usage-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let spend = |input, cached, output| Usage {
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        sent_ms: 0,
        models: Vec::new(),
        served_model: String::new(),
        context_window: 0,
        model_ms: 0,
        first_token_ms: 0,
        daemon_ms: 0,
        speed: None,
        tier: Default::default(),
    };
    let hour = 3_600_000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let since = now - 3 * hour;
    // Each turn's spend and how long after `since` it started; the first
    // started before the window.
    let turns = [
        ("p.lead", "1", spend(500, 0, 50), -hour),
        ("p.lead", "2", spend(1000, 800, 100), 10),
        ("p.task", "1", spend(400, 300, 40), hour + 5),
        ("p.lead", "3", spend(200, 100, 20), hour + 10),
        ("q.lead", "1", spend(9000, 0, 900), 2 * hour),
    ];
    for bot in ["p.lead", "p.task", "q.lead"] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
    }
    let mut started = Vec::new();
    for (bot, request, usage, at) in &turns {
        // The task's turn is one a client started for the commons.
        let options = TurnOptions {
            origin: (*bot == "p.task").then(|| "commons".to_owned()),
            ..TurnOptions::default()
        };
        let turn = db
            .begin(bot, request, "work", true, &options, allow_provider)
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("done")], &[], Some(usage))
            .unwrap();
        db.finish(turn, None).unwrap();
        started.push((turn, since + at));
    }
    let raw = Connection::open(&path).unwrap();
    for (turn, at) in started {
        raw.execute(
            "UPDATE turns SET started_ms=? WHERE id=?",
            rusqlite::params![at, turn],
        )
        .unwrap();
    }

    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: Some("p.*"),
            names: None,
            since_ms: since,
            until_ms: None,
            bucket_ms: Some(hour),
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        (
            usage["turns"].as_i64(),
            usage["input_tokens"].as_i64(),
            usage["cached_input_tokens"].as_i64(),
            usage["output_tokens"].as_i64()
        ),
        (Some(3), Some(1600), Some(1200), Some(160)),
        "the turn started before the window and the other project's are out"
    );
    let bots: Vec<_> = usage["bots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["bot"].as_str().unwrap(),
                b["input_tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        bots,
        [("p.lead", 1200), ("p.task", 400)],
        "most spent first"
    );
    assert_eq!(usage["other_bots"], Value::Null);
    assert_eq!(usage["models"].as_array().unwrap().len(), 1);
    assert_eq!(usage["models"][0]["turns"], 3);
    let origins: Vec<_> = usage["origins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| (o["origin"].clone(), o["input_tokens"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        origins,
        [(Value::Null, 1200), (json!("commons"), 400)],
        "by the origin each turn was given, most spent first"
    );
    let series: Vec<_> = usage["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["at_ms"].as_i64().unwrap(),
                s["input_tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(series, [(since, 1000), (since + hour, 600)]);

    // Every bot, the one that spent most listed and the rest summed.
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 1,
        })
        .unwrap();
    assert_eq!(usage["turns"], 5);
    assert_eq!(usage["bots"][0]["bot"], "q.lead");
    assert_eq!(usage["other_bots"]["bots"], 2);
    assert_eq!(usage["other_bots"]["input_tokens"], 2100);
    assert!(usage.get("series").is_none());

    // The bots named, up to a time: p.task's turn and q.lead's are past
    // it, p.lead's first before the window.
    let names = [
        "p.lead".to_owned(),
        "p.task".to_owned(),
        "q.lead".to_owned(),
    ];
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: Some(&names[..2]),
            since_ms: since,
            until_ms: Some(since + hour),
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        (usage["turns"].as_i64(), usage["input_tokens"].as_i64()),
        (Some(1), Some(1000))
    );
    assert_eq!(usage["bots"][0]["bot"], "p.lead");
    assert_eq!(usage["models"][0]["turns"], 1);
    assert_eq!(usage["until_ms"], since + hour);
    // Names and a pattern narrow together.
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: Some("q.*"),
            names: Some(&names),
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(usage["turns"], 1);
    for (names, until) in [(&names[..0], None), (&names[..1], Some(since - 1))] {
        let refused = db
            .usage(&agent_runtime::store::UsageQuery {
                name: None,
                names: Some(names),
                since_ms: since,
                until_ms: until,
                bucket_ms: None,
                limit: 64,
            })
            .unwrap_err()
            .code;
        assert!(["invalid_bot_filter", "invalid_usage_window"].contains(&refused.as_str()));
    }

    for (since, bucket) in [
        (0, Some(hour)),
        (since, Some(0)),
        (now - 2000 * hour, Some(hour)),
    ] {
        assert_eq!(
            db.usage(&agent_runtime::store::UsageQuery {
                name: None,
                names: None,
                since_ms: since,
                until_ms: None,
                bucket_ms: bucket,
                limit: 64
            })
            .unwrap_err()
            .code,
            "invalid_usage_window"
        );
    }
    assert_eq!(
        db.usage(&agent_runtime::store::UsageQuery {
            name: Some(""),
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64
        })
        .unwrap_err()
        .code,
        "invalid_bot_filter"
    );
    drop(raw);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn usage_files_each_call_under_the_model_that_spent_it_with_its_cache_writes() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let attempt = |provider: Option<&str>, model: &str, input, written, output| ModelTokens {
        model: model.to_owned(),
        provider: provider.map(str::to_owned),
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: 0,
        cache_write_tokens: written,
        cache_write_1h_tokens: 0,
        tier: Default::default(),
    };
    let of = |models: Vec<ModelTokens>| Usage {
        input_tokens: models.iter().map(|m| m.input_tokens).sum(),
        output_tokens: models.iter().map(|m| m.output_tokens).sum(),
        cache_write_tokens: models.iter().map(|m| m.cache_write_tokens).sum(),
        models,
        ..Usage::default()
    };
    // Two rounds on the turn's own model, one with cache writes.
    let own = Usage {
        input_tokens: 1000,
        cached_input_tokens: 600,
        cache_write_tokens: 300,
        cache_write_1h_tokens: 100,
        output_tokens: 50,
        ..Usage::default()
    };
    db.append(turn, vec![assistant("one")], &[], Some(&own))
        .unwrap();
    db.append(turn, vec![assistant("two")], &[], Some(&own))
        .unwrap();
    // A summary on another binding's model, a refused request's fallback,
    // and a provider-side fallback whose attempts name no binding.
    db.compaction_usage(
        turn,
        Some(&of(vec![attempt(
            Some("bedrock"),
            "summarizer",
            400,
            0,
            40,
        )])),
    )
    .unwrap();
    db.failed_usage(
        turn,
        &of(vec![attempt(Some("anthropic"), "backup", 200, 20, 10)]),
        0,
        None,
    )
    .unwrap();
    db.append(
        turn,
        vec![assistant("three")],
        &[],
        Some(&of(vec![
            attempt(None, "synthetic-model", 70, 0, 0),
            attempt(None, "sturdier-model", 80, 8, 8),
        ])),
    )
    .unwrap();
    db.finish(turn, None).unwrap();

    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(usage["turns"], 1);
    assert_eq!(
        usage["input_tokens"], 2750,
        "every call counts in the total"
    );
    let models: Vec<_> = usage["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["model"].as_str().unwrap(),
                m["input_tokens"].as_i64().unwrap(),
                m["cached_input_tokens"].as_i64().unwrap(),
                m["cache_write_tokens"].as_i64().unwrap(),
                m["cache_write_1h_tokens"].as_i64().unwrap(),
                m["output_tokens"].as_i64().unwrap(),
                m["turns"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        models,
        [
            ("openai/synthetic-model", 2070, 1200, 600, 200, 100, 1),
            ("bedrock/summarizer", 400, 0, 0, 0, 40, 1),
            ("anthropic/backup", 200, 0, 20, 0, 10, 1),
            ("openai/sturdier-model", 80, 0, 8, 0, 8, 1),
        ],
        "most spent first, each under its own binding or the turn's"
    );
    assert!(usage["bots"][0].get("cache_write_tokens").is_none());
}

#[test]
fn usage_files_a_call_past_its_model_s_long_context_threshold_under_the_long_tier() {
    let mut db = db();
    let settings: Settings = serde_json::from_value(json!({"long_context": {
        "openai/synthetic-*": 272_000, "bedrock/summarizer": 100_000}}))
    .unwrap();
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            settings,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Bob",
            "1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = |input, cached, written, output| Usage {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_write_tokens: written,
        output_tokens: output,
        ..Usage::default()
    };
    // At the threshold, standard; past it, counting cache reads and writes,
    // long: the whole call.
    for usage in [
        call(272_000, 0, 0, 10),
        call(272_001, 200_000, 50_000, 20),
        call(300_000, 290_000, 0, 30),
    ] {
        db.append(turn, vec![assistant("round")], &[], Some(&usage))
            .unwrap();
    }
    // A summary on another binding, past that model's own threshold; a
    // provider-side fallback whose attempts each fall by their own input,
    // on the turn's binding; a model with no threshold stays standard.
    let attempt = |provider: Option<&str>, model: &str, input| ModelTokens {
        model: model.to_owned(),
        provider: provider.map(str::to_owned),
        input_tokens: input,
        output_tokens: 1,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        tier: Default::default(),
    };
    let of = |models: Vec<ModelTokens>| Usage {
        input_tokens: models.iter().map(|m| m.input_tokens).sum(),
        output_tokens: models.iter().map(|m| m.output_tokens).sum(),
        models,
        ..Usage::default()
    };
    db.compaction_usage(
        turn,
        Some(&of(vec![attempt(Some("bedrock"), "summarizer", 150_000)])),
    )
    .unwrap();
    db.append(
        turn,
        vec![assistant("fell back")],
        &[],
        Some(&of(vec![
            attempt(None, "synthetic-model", 280_000),
            attempt(None, "sturdier-model", 400_000),
        ])),
    )
    .unwrap();
    db.finish(turn, None).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let mut models: Vec<_> = usage["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["model"].as_str().unwrap().to_owned(),
                m["speed"].as_str().unwrap().to_owned(),
                m["tier"].as_str().unwrap().to_owned(),
                m["input_tokens"].as_i64().unwrap(),
                m["cached_input_tokens"].as_i64().unwrap(),
                m["output_tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    models.sort();
    let row = |model: &str, tier: &str, input, cached, output| {
        (
            model.to_owned(),
            "standard".to_owned(),
            tier.to_owned(),
            input,
            cached,
            output,
        )
    };
    assert_eq!(
        models,
        [
            row("bedrock/summarizer", "long", 150_000, 0, 1),
            row("openai/sturdier-model", "standard", 400_000, 0, 1),
            row("openai/synthetic-model", "long", 852_001, 490_000, 51),
            row("openai/synthetic-model", "standard", 272_000, 0, 10),
        ]
    );
    // Each call's usage event says its tier, as it says its speed.
    let events = db.events("Bob", 0, 64).unwrap();
    let tiers: Vec<Value> = (events["events"].as_array().unwrap().iter())
        .filter(|event| event["event"] == "usage")
        .map(|event| match event["data"]["models"].as_array() {
            Some(models) => json!(models.iter().map(|m| m["tier"].clone()).collect::<Vec<_>>()),
            None => event["data"]["tier"].clone(),
        })
        .collect();
    assert_eq!(
        tiers,
        [
            Value::Null,
            json!("long"),
            json!("long"),
            json!(["long"]),
            json!(["long", Value::Null]),
        ]
    );
}

#[test]
fn schema_121_files_each_earlier_call_at_standard_and_keeps_its_times() {
    let path = std::env::temp_dir().join(format!("agent-tier-121-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let usage = Usage {
            input_tokens: 300_000,
            cached_input_tokens: 100,
            output_tokens: 50,
            model_ms: 900,
            first_token_ms: 40,
            speed: Some(agent_runtime::provider::Speed::Fast),
            ..Usage::default()
        };
        db.append(turn, vec![assistant("done")], &[], Some(&usage))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    // As 121 kept it: no tier.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE old(turn INTEGER NOT NULL, model TEXT NOT NULL,
            speed TEXT NOT NULL DEFAULT 'standard', input_tokens INTEGER NOT NULL DEFAULT 0,
            cached_input_tokens INTEGER NOT NULL DEFAULT 0, cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
            timed_rounds INTEGER NOT NULL DEFAULT 0, timed_output_tokens INTEGER NOT NULL DEFAULT 0,
            model_ms INTEGER NOT NULL DEFAULT 0, first_token_ms INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(turn,model,speed)) WITHOUT ROWID;
         INSERT INTO old SELECT turn,model,speed,input_tokens,cached_input_tokens,cache_write_tokens,
            cache_write_1h_tokens,output_tokens,timed_rounds,timed_output_tokens,model_ms,first_token_ms
            FROM turn_models;
         DROP TABLE turn_models; ALTER TABLE old RENAME TO turn_models;
         PRAGMA user_version=121;",
    )
    .unwrap();
    let db = Database::initialize(conn).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        usage["models"],
        json!([{"model":"openai/synthetic-model","speed":"fast","tier":"standard","turns":1,
            "input_tokens":300_000,"cached_input_tokens":100,"output_tokens":50,
            "cache_write_tokens":0,"cache_write_1h_tokens":0,"timed_rounds":1,
            "timed_output_tokens":50,"model_ms":900,"first_token_ms":40}]),
        "a call from before the tier was kept stays standard, its times with it"
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn schema_85_files_each_earlier_turn_whole_under_its_own_model() {
    let path = std::env::temp_dir().join(format!("agent-spend-85-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        for request in ["1", "2"] {
            let turn = db
                .begin(
                    "Bob",
                    request,
                    "work",
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            if request == "1" {
                let usage = Usage {
                    input_tokens: 500,
                    cached_input_tokens: 100,
                    output_tokens: 50,
                    ..Usage::default()
                };
                db.append(turn, vec![assistant("done")], &[], Some(&usage))
                    .unwrap();
            }
            db.finish(turn, None).unwrap();
        }
    }
    let conn = Connection::open(&path).unwrap();
    conn.older("DROP TABLE turn_models; PRAGMA user_version=84;")
        .unwrap();
    let db = Database::initialize(conn).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(usage["turns"], 2);
    assert_eq!(
        usage["models"],
        json!([{"model":"openai/synthetic-model","speed":"standard","tier":"standard","turns":1,"input_tokens":500,
            "cached_input_tokens":100,"output_tokens":50,
            "cache_write_tokens":0,"cache_write_1h_tokens":0,"timed_rounds":0,
            "timed_output_tokens":0,"model_ms":0,"first_token_ms":0}]),
        "a turn that spent nothing has no row"
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn spend_is_kept_by_model_and_the_speed_that_served_it() {
    use agent_runtime::provider::Speed;
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let at = |speed, input| Usage {
        input_tokens: input,
        output_tokens: 10,
        speed,
        ..Usage::default()
    };
    // Two calls served ultrafast, one the provider served at standard
    // though a faster tier was asked, and one with no tier said.
    for usage in [
        at(Some(Speed::Ultrafast), 300),
        at(Some(Speed::Ultrafast), 300),
        at(Some(Speed::Standard), 100),
        at(None, 50),
    ] {
        db.append(turn, vec![assistant("a")], &[], Some(&usage))
            .unwrap();
    }
    db.finish(turn, None).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let rows: Vec<_> = (usage["models"].as_array().unwrap().iter())
        .map(|m| {
            (
                m["model"].as_str().unwrap(),
                m["speed"].as_str().unwrap(),
                m["input_tokens"].as_i64().unwrap(),
                m["turns"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("openai/synthetic-model", "ultrafast", 600, 1),
            ("openai/synthetic-model", "standard", 150, 1),
        ]
    );
    assert_eq!(usage["turns"], 1, "the turn counts once in the total");
}

#[test]
fn calls_are_timed_by_the_model_that_answered_and_the_daemon_by_turn() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let timed = |output, model_ms, first_token_ms, daemon_ms| Usage {
        input_tokens: 100,
        output_tokens: output,
        model_ms,
        first_token_ms,
        daemon_ms,
        ..Usage::default()
    };
    // Two timed calls and one the turn did not time.
    for usage in [
        timed(40, 2_000, 500, 12),
        timed(60, 3_000, 700, 8),
        timed(25, 0, 0, 0),
    ] {
        db.append(turn, vec![assistant("a")], &[], Some(&usage))
            .unwrap();
    }
    db.finish(turn, None).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let model = &usage["models"][0];
    assert_eq!(
        [
            &model["timed_rounds"],
            &model["timed_output_tokens"],
            &model["model_ms"],
            &model["first_token_ms"],
            &model["output_tokens"],
        ],
        [
            &json!(2),
            &json!(100),
            &json!(5_000),
            &json!(1_200),
            &json!(125)
        ]
    );
    assert!(model.get("daemon_ms").is_none(), "{model}");
    // The totals sum the models' and the turns' own.
    assert_eq!(
        [
            &usage["timed_rounds"],
            &usage["model_ms"],
            &usage["daemon_ms"]
        ],
        [&json!(2), &json!(5_000), &json!(20)]
    );
    assert_eq!(usage["bots"][0]["daemon_ms"], 20);
}

/// A store at `path` with Bob's turn, timed when `model_ms` is not 0, that
/// ran a command and a read together, started 1 and 0.5 s before they ended,
/// 2 s into the turn. Returns the turn and the wall-clock milliseconds from
/// just before the calls start to just after both end: the most real time the
/// store can add to the second the command was moved back.
fn clocked_turn(
    path: &std::path::Path,
    db: &mut Database,
    model_ms: u64,
    request: &str,
) -> (i64, i64) {
    let turn = db
        .begin(
            "Bob",
            request,
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let shell_id = format!("s{request}");
    let read_id = format!("r{request}");
    let (item, shell) = shell_call(&format!("fc_{request}"), &shell_id, "ls");
    let read = read_call(&read_id);
    db.append(turn, vec![item], &[shell.clone(), read.clone()], None)
        .unwrap();
    let calls = std::time::Instant::now();
    db.tool_start(turn, &shell, false, false).unwrap();
    db.tool_start(turn, &read, false, false).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "UPDATE turns SET started_ms=started_ms-2000 WHERE id=?1",
        [turn],
    )
    .unwrap();
    conn.execute(
        "UPDATE audit SET at_ms=at_ms-1000 WHERE turn=?1 AND call_id=?2",
        rusqlite::params![turn, shell_id],
    )
    .unwrap();
    conn.execute(
        "UPDATE audit SET at_ms=at_ms-500 WHERE turn=?1 AND call_id=?2",
        rusqlite::params![turn, read_id],
    )
    .unwrap();
    db.tool_finish(turn, &shell_id, &result("ok")).unwrap();
    db.tool_finish(turn, &read_id, &result("ok")).unwrap();
    let calls_ms = i64::try_from(calls.elapsed().as_millis()).unwrap() + 1;
    let usage = Usage {
        input_tokens: 100,
        output_tokens: 40,
        model_ms,
        first_token_ms: model_ms / 4,
        ..Usage::default()
    };
    db.append(turn, vec![assistant("done")], &[], Some(&usage))
        .unwrap();
    db.finish(turn, None).unwrap();
    (turn, calls_ms)
}

#[test]
fn each_turn_counts_its_calls_and_their_time_once() {
    let path = std::env::temp_dir().join(format!("agent-clock-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let tools = ["shell".to_owned(), "read".to_owned()];
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            ..binding()
        },
    )
    .unwrap();
    let (_, calls_ms) = clocked_turn(&path, &mut db, 2_000, "1");
    // A turn with no timed call is left out of the time.
    clocked_turn(&path, &mut db, 0, "2");
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let time = &usage["time"];
    // The two calls ran together: 1 s plus the real time they took, not
    // 1.5 s plus that time twice. The real time is measured, so a slow runner
    // can't fail it.
    let tool_ms = time["tool_ms"].as_i64().unwrap();
    assert!(
        (1_000..=1_000 + calls_ms).contains(&tool_ms),
        "{time} calls_ms={calls_ms}"
    );
    assert_eq!(
        [
            &time["turns"],
            &time["tool_calls"],
            &time["timed_rounds"],
            &time["timed_output_tokens"],
            &time["model_ms"],
            &time["first_token_ms"],
        ],
        [
            &json!(1),
            &json!(2),
            &json!(1),
            &json!(40),
            &json!(2_000),
            &json!(500)
        ]
    );
    // From its start to its end, which takes in its calls.
    assert!(time["turn_ms"].as_i64().unwrap() >= tool_ms, "{time}");
    assert_eq!(usage["bots"][0]["time"], *time);
    assert_eq!(usage["turns"], 2);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_trimmed_row_a_fallback_and_summaries_leave_a_turns_time_as_it_ran() {
    let path = std::env::temp_dir().join(format!("agent-clock-late-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let turn = tooled_turn(&mut db);
    let (item, shell) = shell_call("fc_1", "s1", "ls");
    let read = read_call("r1");
    db.append(turn, vec![item], &[shell.clone(), read.clone()], None)
        .unwrap();
    db.tool_start(turn, &shell, false, false).unwrap();
    // The read's own time is 0.5 s more than what passes here: a slow
    // runner's time counts too.
    let since = std::time::Instant::now();
    db.tool_start(turn, &read, false, false).unwrap();
    // The command's row goes while both run; the read started 0.5 s ago.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "UPDATE turns SET started_ms=started_ms-2000;
         UPDATE audit SET at_ms=at_ms-500 WHERE call_id='r1';
         DELETE FROM audit WHERE call_id='s1';",
    )
    .unwrap();
    db.tool_finish(turn, "s1", &result("ok")).unwrap();
    db.tool_finish(turn, "r1", &result("ok")).unwrap();
    let ran = since.elapsed().as_millis() as i64;
    // A fallback's round: 3 tokens from the attempt that failed, 40 from
    // the one that answered, which its time is.
    let attempt = |model: &str, output| ModelTokens {
        model: model.to_owned(),
        provider: None,
        input_tokens: 50,
        output_tokens: output,
        cached_input_tokens: 0,
        cache_write_tokens: 0,
        cache_write_1h_tokens: 0,
        tier: Default::default(),
    };
    let usage = Usage {
        input_tokens: 100,
        output_tokens: 43,
        model_ms: 1_000,
        first_token_ms: 300,
        models: vec![attempt("first", 3), attempt("second", 40)],
        ..Usage::default()
    };
    db.append(turn, vec![assistant("done")], &[], Some(&usage))
        .unwrap();
    // A summary made while the turn ran is its spend, and its wait is its
    // `summary_ms`, not model time: it may have run beside a round.
    let beside = Usage {
        input_tokens: 2_000,
        output_tokens: 200,
        model_ms: 5_000,
        first_token_ms: 400,
        ..Usage::default()
    };
    db.compaction_usage(turn, Some(&beside)).unwrap();
    db.finish(turn, None).unwrap();
    // Nor is one billed after the turn ended.
    let summary = Usage {
        input_tokens: 5_000,
        output_tokens: 500,
        model_ms: 10_000,
        first_token_ms: 900,
        ..Usage::default()
    };
    db.compaction_usage_after(turn, Some(&summary)).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let time = &usage["time"];
    // The command counts with no time and leaves the read's whole.
    let tool_ms = time["tool_ms"].as_i64().unwrap();
    assert!((500..=502 + ran).contains(&tool_ms), "{time} in {ran} ms");
    assert_eq!(
        [
            &time["tool_calls"],
            &time["timed_rounds"],
            &time["model_ms"],
            &time["first_token_ms"],
            &time["timed_output_tokens"],
        ],
        [&json!(2), &json!(1), &json!(1_000), &json!(300), &json!(40)]
    );
    assert_eq!(usage["model_ms"], 16_000, "the spend counts the summaries");
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn schema_98_clocks_the_timed_turns_from_the_audit_trail() {
    let path = std::env::temp_dir().join(format!("agent-clock-97-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let tools = ["shell".to_owned(), "read".to_owned()];
        db.create(
            "Bob",
            Some("/synthetic"),
            Binding {
                tools: &tools,
                ..binding()
            },
        )
        .unwrap();
        clocked_turn(&path, &mut db, 0, "1");
        let (timed, _) = clocked_turn(&path, &mut db, 2_000, "2");
        let (lifted, _) = clocked_turn(&path, &mut db, 2_000, "3");
        let (pruned, _) = clocked_turn(&path, &mut db, 2_000, "4");
        // The third turn's read went to the background, as a lifted call
        // does: its row ended with its process, not in its turn. Its
        // command ran as a terminal does, with a process of its own that
        // ended in the turn.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO processes(turn,call_id,status,bot,delivered,told)
                 VALUES ({lifted},'r3','completed','Bob',1,1),({lifted},'s3','completed','Bob',1,1);
             INSERT INTO events(bot,turn,kind,data)
                 VALUES ('Bob',{lifted},'call_lifted','{{\"call_id\":\"r3\",\"handle\":\"proc:1\"}}');"
        ))
        .unwrap();
        conn.execute(
            "UPDATE audit SET ms=ms+60000 WHERE turn=?1 AND call_id='r3'",
            [lifted],
        )
        .unwrap();
        // The fourth turn's read was lifted too, but retention has since
        // removed its turn's events, so only its end, after its turn's,
        // tells.
        conn.execute(
            "UPDATE audit SET ms=ms+60000 WHERE turn=?1 AND call_id='r4'",
            [pruned],
        )
        .unwrap();
        conn.execute("DELETE FROM events WHERE turn=?1", [pruned])
            .unwrap();
        assert!(timed < lifted && lifted < pruned);
    }
    let conn = Connection::open(&path).unwrap();
    conn.before_107(
        "ALTER TABLE turns DROP COLUMN tool_calls;
         ALTER TABLE turns DROP COLUMN tool_ms;
         ALTER TABLE turns DROP COLUMN tools_until_ms;
         ALTER TABLE turns DROP COLUMN timed_rounds;
         ALTER TABLE turns DROP COLUMN timed_output_tokens;
         ALTER TABLE turns DROP COLUMN model_ms;
         ALTER TABLE turns DROP COLUMN first_token_ms;
         PRAGMA user_version=97;",
    )
    .unwrap();
    let db = Database::initialize(conn).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    let time = &usage["time"];
    // Two calls together in the second turn, 1 s; the third and fourth
    // turns' commands alone, 1 s each, their processes notwithstanding;
    // their lifted reads left out.
    let tool_ms = time["tool_ms"].as_i64().unwrap();
    assert!((3_000..3_600).contains(&tool_ms), "{time}");
    assert_eq!(
        [
            &time["turns"],
            &time["tool_calls"],
            &time["timed_rounds"],
            &time["model_ms"],
            &time["first_token_ms"]
        ],
        [
            &json!(3),
            &json!(4),
            &json!(3),
            &json!(6_000),
            &json!(1_500)
        ]
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn schema_95_starts_earlier_spend_untimed() {
    let path = std::env::temp_dir().join(format!("agent-timed-95-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let usage = Usage {
            input_tokens: 500,
            output_tokens: 50,
            ..Usage::default()
        };
        db.append(turn, vec![assistant("done")], &[], Some(&usage))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    conn.before_107(
        "ALTER TABLE turn_models DROP COLUMN timed_rounds;
         ALTER TABLE turn_models DROP COLUMN timed_output_tokens;
         ALTER TABLE turn_models DROP COLUMN model_ms;
         ALTER TABLE turn_models DROP COLUMN first_token_ms;
         ALTER TABLE turns DROP COLUMN daemon_ms;
         PRAGMA user_version=94;",
    )
    .unwrap();
    let mut db = Database::initialize(conn).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        [
            &usage["output_tokens"],
            &usage["timed_rounds"],
            &usage["daemon_ms"]
        ],
        [&json!(50), &json!(0), &json!(0)]
    );
    // A call after it is timed.
    let turn = db
        .begin(
            "Bob",
            "2",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 5,
        model_ms: 900,
        daemon_ms: 3,
        ..Usage::default()
    };
    db.append(turn, vec![assistant("again")], &[], Some(&usage))
        .unwrap();
    db.finish(turn, None).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        [
            &usage["timed_rounds"],
            &usage["model_ms"],
            &usage["daemon_ms"]
        ],
        [&json!(1), &json!(900), &json!(3)]
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn schema_90_files_earlier_spend_at_standard() {
    use agent_runtime::provider::Speed;
    let path = std::env::temp_dir().join(format!("agent-spend-90-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let usage = Usage {
            input_tokens: 500,
            cached_input_tokens: 100,
            cache_write_tokens: 40,
            output_tokens: 50,
            ..Usage::default()
        };
        db.append(turn, vec![assistant("done")], &[], Some(&usage))
            .unwrap();
        db.finish(turn, None).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    // The table as schema 89 kept it: no speed, keyed by turn and model.
    conn.older(
        "CREATE TABLE old_models AS SELECT turn,model,input_tokens,cached_input_tokens,
                cache_write_tokens,cache_write_1h_tokens,output_tokens FROM turn_models;
         DROP TABLE turn_models;
         CREATE TABLE turn_models(turn INTEGER NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
            model TEXT NOT NULL, input_tokens INTEGER NOT NULL DEFAULT 0,
            cached_input_tokens INTEGER NOT NULL DEFAULT 0, cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(turn,model)) WITHOUT ROWID;
         INSERT INTO turn_models SELECT * FROM old_models;
         DROP TABLE old_models;
         PRAGMA user_version=89;",
    )
    .unwrap();
    let mut db = Database::initialize(conn).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(
        usage["models"],
        json!([{"model":"openai/synthetic-model","speed":"standard","tier":"standard","turns":1,"input_tokens":500,
            "cached_input_tokens":100,"output_tokens":50,
            "cache_write_tokens":40,"cache_write_1h_tokens":0,"timed_rounds":0,
            "timed_output_tokens":0,"model_ms":0,"first_token_ms":0}])
    );
    // The migrated table takes a faster tier's row beside the old one.
    let turn = db
        .begin(
            "Bob",
            "2",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let fast = Usage {
        input_tokens: 10,
        output_tokens: 1,
        speed: Some(Speed::Fast),
        ..Usage::default()
    };
    db.append(turn, vec![assistant("fast")], &[], Some(&fast))
        .unwrap();
    db.finish(turn, None).unwrap();
    let usage = db
        .usage(&agent_runtime::store::UsageQuery {
            name: None,
            names: None,
            since_ms: 0,
            until_ms: None,
            bucket_ms: None,
            limit: 64,
        })
        .unwrap();
    assert_eq!(usage["models"][1]["speed"], "fast");
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_waiting_step_ended_in_a_group_that_fails_is_told_of_once_one_commits() {
    let mut db = db();
    let run = Declared {
        name: "run".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["run".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![run.clone()]).unwrap()),
            sets: None,
            select: None,
            gate: Some(&gate),
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "run".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    use agent_runtime::store::{Publication, Step};
    let Step::Pending { approval, .. } = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            0,
        )
        .unwrap()
        .step
    else {
        panic!("a gated step was decided at once");
    };
    let mut watermark = db.last_event_id().unwrap();
    let mut stepped = |db: &mut Database| {
        let mut told = Vec::new();
        db.publish_since(&mut watermark, |p| {
            if let Publication::Stepped(approval) = p {
                told.push(approval);
            }
            true
        })
        .unwrap();
        told
    };
    // The call's answer ends the step, but its group fails to commit:
    // the step still waits, and nothing is told.
    db.begin_group().unwrap();
    db.answer_call("Lead", turn, "c1", result("done"), 0)
        .unwrap();
    db.abandon_group().unwrap();
    assert!(stepped(&mut db).is_empty());
    // Answered again and committed, the step is told of.
    db.begin_group().unwrap();
    db.answer_call("Lead", turn, "c1", result("done"), 0)
        .unwrap();
    db.commit_group().unwrap();
    assert_eq!(stepped(&mut db), [approval]);
}

#[test]
fn each_item_says_when_it_joined_the_history() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let turn = db
        .begin(
            "Bob",
            "r1",
            "hello",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("hi")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    let page = db.history_nodes("Bob", None, 400, None, false).unwrap();
    let nodes: Vec<i64> = (page["nodes"].as_array().unwrap().iter())
        .map(|n| n["node"].as_i64().unwrap())
        .collect();
    let items = db.history_items("Bob", &nodes).unwrap();
    for (listed, read) in page["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .zip(items["items"].as_array().unwrap())
    {
        let written = listed["written_ms"].as_i64().unwrap();
        assert!(written >= before, "{listed}");
        assert_eq!(read["written_ms"], written);
    }
}

#[test]
fn schema_71_held_one_pause_and_forgot_it_when_lifted() {
    let path = std::env::temp_dir().join(format!("agent-schema71-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP TABLE pauses;
             CREATE TABLE pause(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                reason TEXT NOT NULL, pulled_by TEXT, at_ms INTEGER NOT NULL);
             INSERT INTO pause VALUES(1,'the migration deletes rows','calc.a',5);
             PRAGMA user_version=71;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // The pause that held goes on holding; whose turns it parked was not kept.
    let held = db.pause().unwrap().unwrap();
    assert_eq!(
        held,
        json!({"id": 1, "reason": "the migration deletes rows", "by": "calc.a", "at_ms": 5,
            "parked": {"bots": [], "total": 0}})
    );
    let (again, new) = db.put_pause("another", None, 6, &[], 0).unwrap();
    assert_eq!((again, new), (held, false));
    let lifted = db.remove_pause(Some("shop.b"), 7).unwrap().unwrap();
    assert_eq!(
        (&lifted["resumed_by"], &lifted["resumed_ms"]),
        (&json!("shop.b"), &json!(7))
    );
    assert!(db.pause().unwrap().is_none());
    // A new pause is the next in the history.
    let (next, new) = db
        .put_pause("again", None, 8, &["calc.a".to_owned()], 3)
        .unwrap();
    assert!(new);
    assert_eq!(
        (&next["id"], &next["parked"]),
        (&json!(2), &json!({"bots": ["calc.a"], "total": 3}))
    );
    let history = db.pauses(0, None, 64, false).unwrap();
    assert_eq!(history, json!({"pauses": [lifted, next], "more": false}));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_page_of_pauses_fits_one_reply() {
    let mut db = db();
    for n in 0..256 {
        db.put_pause(&"r".repeat(4096), Some(&"b".repeat(128)), n, &[], 0)
            .unwrap();
        db.remove_pause(None, n).unwrap();
    }
    let page = db.pauses(0, None, 256, false).unwrap();
    let shown = page["pauses"].as_array().unwrap().len();
    assert!((1..256).contains(&shown), "{shown}");
    assert_eq!(page["more"], true);
    assert!(serde_json::to_vec(&page).unwrap().len() <= agent_runtime::output::MAX_EVENT / 2);
    let rest = db
        .pauses(
            page["pauses"][shown - 1]["id"].as_i64().unwrap(),
            None,
            256,
            false,
        )
        .unwrap();
    assert_eq!(rest["pauses"][0]["id"], shown as i64 + 1);
}

#[test]
fn a_planned_call_keeps_what_the_rules_made_of_it() {
    use agent_runtime::rules::{Policy, Rules, Ruling};
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let policy: Policy = serde_json::from_value(json!({"prefix_rules": [
        {"pattern": ["rm"], "decision": "forbidden", "source": "test.rules:1"},
        {"pattern": ["git"], "decision": "prompt", "source": "test.rules:2"},
    ]}))
    .unwrap();
    let rules = Rules::new(policy);
    let (rm, rm_call) = shell_call("fc_1", "c1", "rm -rf x");
    let (git, git_call) = shell_call("fc_2", "c2", "git push");
    let (ls, ls_call) = shell_call("fc_3", "c3", "ls");
    let calls = [rm_call.clone(), git_call.clone(), ls_call.clone()];
    db.append_under(turn, vec![rm, git, ls], &calls, None, &rules, None, 0, None)
        .unwrap();
    // The prompt one is announced.
    let page = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let announced: Vec<_> = (page["approvals"].as_array().unwrap().iter())
        .map(|a| a["call_id"].clone())
        .collect();
    assert!(announced.contains(&json!("c2")));
    // Parked on the prompt one and resumed, the park reads them back with
    // no rules at all, as after a restart that changed them.
    db.suspend_approval(turn, &calls[1..], 0, None, None, &[])
        .unwrap()
        .expect("parked");
    let (waiting, _, _) = db.resume(turn).unwrap();
    let ruled = waiting.rules();
    let bot = db.inspect("Bob").unwrap();
    assert_eq!(
        bot.ruling(&rm_call, &ruled),
        Ok(Ruling::Forbidden(
            "the rule at test.rules:1 names `rm`".into()
        ))
    );
    assert!(matches!(
        bot.ruling(&git_call, &ruled),
        Ok(Ruling::Prompt(_))
    ));
    assert_eq!(bot.ruling(&ls_call, &ruled), Ok(Ruling::None));
    // It was announced, so its run waits on it.
    let workspace = std::path::Path::new("/synthetic");
    assert!(bot.gated(&git_call, workspace, &ruled));
}

#[test]
fn a_bots_commands_let_out_of_its_sandbox_leave_its_settings_for_the_rules() {
    let path =
        std::env::temp_dir().join(format!("agent-unsandboxed-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Ann", Some("/synthetic"), binding()).unwrap();
    drop(db);
    // As a store before schema 75 kept them.
    Connection::open(&path)
        .unwrap()
        .older(
            r#"UPDATE bots SET settings='{"sandbox":"read-only","unsandboxed":["mcpx"]}' WHERE name='Bob';
               UPDATE bots SET settings='{"unsandboxed":["mcpx"]}' WHERE name='Ann';
               PRAGMA user_version=73;"#,
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(
        bob.settings.sandbox,
        Some(agent_runtime::sandbox::Mode::ReadOnly)
    );
    assert_eq!(db.inspect("Ann").unwrap().settings, Default::default());
    drop(db);
    // Its planned calls keep their rulings from now on.
    Connection::open(&path)
        .unwrap()
        .prepare("SELECT ruling FROM tools")
        .unwrap();
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_bot_made_by_another_goes_by_its_creators_rules() {
    use agent_runtime::rules::Policy;
    let mut db = db();
    let rules = |words: &[&str]| -> Policy {
        serde_json::from_value(
            json!({"prefix_rules": [{"pattern": words, "decision": "forbidden"}]}),
        )
        .unwrap()
    };
    let ann = db
        .create(
            "Ann",
            Some("/synthetic"),
            Binding {
                settings: Settings {
                    rules: Some(rules(&["rm"])),
                    ..Default::default()
                },
                ..binding()
            },
        )
        .unwrap();
    // Whatever rules a child is made with, it takes its creator's.
    let made = |db: &mut Database, name: &str, by: &str| {
        let by_id = db.inspect(by).unwrap().bot_id;
        db.create(
            name,
            Some("/synthetic"),
            Binding {
                created_by: Some(by),
                created_by_id: Some(by_id),
                settings: Settings {
                    rules: Some(rules(&["ls"])),
                    ..Default::default()
                },
                ..binding()
            },
        )
        .unwrap();
    };
    made(&mut db, "Bob", &ann.0.name.clone());
    made(&mut db, "Cat", "Bob");
    assert_eq!(
        db.inspect("Bob").unwrap().settings.rules,
        Some(rules(&["rm"]))
    );
    // Nor can it be given its own.
    let named = ["rules".to_owned()];
    let own = Settings {
        rules: Some(rules(&["ls"])),
        ..Default::default()
    };
    let refused = db.set_settings("Bob", None, &named, &own).unwrap_err();
    assert_eq!(refused.code, "invalid_setting");
    // The creator's change reaches every bot it made, and theirs.
    let changed = db.set_settings("Ann", None, &named, &own).unwrap();
    assert_eq!(changed, ["rules"]);
    for name in ["Bob", "Cat"] {
        assert_eq!(
            db.inspect(name).unwrap().settings.rules,
            Some(rules(&["ls"]))
        );
    }
    let changed = db
        .set_settings("Ann", None, &named, &Settings::default())
        .unwrap();
    assert_eq!(changed, ["rules"]);
    assert_eq!(db.inspect("Cat").unwrap().settings, Settings::default());
    // A bot whose creator is gone keeps the rules it had, as made by it,
    // and is given its own from then on.
    db.set_settings("Ann", None, &named, &own).unwrap();
    db.delete_bot("Bob").unwrap();
    let cat = db.inspect("Cat").unwrap();
    assert_eq!(cat.created_by.as_deref(), Some("Bob"));
    assert_eq!(cat.settings.rules, Some(rules(&["ls"])));
    let changed = db
        .set_settings("Cat", None, &named, &Settings::default())
        .unwrap();
    assert_eq!(changed, ["rules"]);
    // Rules that could never match are refused.
    let empty = Settings {
        rules: Some(serde_json::from_value(json!({"prefix_rules": [{"pattern": []}]})).unwrap()),
        ..Default::default()
    };
    let refused = db.set_settings("Ann", None, &named, &empty).unwrap_err();
    assert_eq!(refused.code, "invalid_setting");
}

#[test]
fn a_bot_s_variables_are_its_creator_s() {
    let mut db = db();
    let env = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        (pairs.iter())
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    };
    let with = |pairs: &[(&str, &str)]| Settings {
        env: env(pairs),
        ..Default::default()
    };
    db.create(
        "Ann",
        Some("/synthetic"),
        Binding {
            settings: with(&[("SONNY_STATE", "/state/Ann")]),
            ..binding()
        },
    )
    .unwrap();
    // Whatever a child is made with, it takes its creator's: none plants
    // a variable that changes what its approved commands run.
    let made = |db: &mut Database, name: &str, by: &str| {
        let by_id = db.inspect(by).unwrap().bot_id;
        db.create(
            name,
            Some("/synthetic"),
            Binding {
                created_by: Some(by),
                created_by_id: Some(by_id),
                settings: with(&[("LD_PRELOAD", "/tmp/x.so")]),
                ..binding()
            },
        )
        .unwrap();
    };
    made(&mut db, "Bob", "Ann");
    made(&mut db, "Cat", "Bob");
    assert_eq!(
        db.inspect("Cat").unwrap().settings.env,
        env(&[("SONNY_STATE", "/state/Ann")])
    );
    // Nor can it be given its own.
    let named = ["env".to_owned()];
    let refused = db
        .set_settings("Bob", None, &named, &with(&[("PATH", "/tmp")]))
        .unwrap_err();
    assert_eq!(refused.code, "invalid_setting");
    // The creator's change reaches every bot it made, and theirs.
    let moved = with(&[("SONNY_STATE", "/state/Ann2")]);
    let changed = db.set_settings("Ann", None, &named, &moved).unwrap();
    assert_eq!(changed, ["env"]);
    for name in ["Bob", "Cat"] {
        assert_eq!(db.inspect(name).unwrap().settings.env, moved.env);
    }
    let changed = db
        .set_settings("Ann", None, &named, &Settings::default())
        .unwrap();
    assert_eq!(changed, ["env"]);
    assert_eq!(db.inspect("Cat").unwrap().settings, Settings::default());
    // The daemon's own names, names no shell sets and NUL are refused.
    for (name, value) in [
        ("AGENT_SOCKET", "/s"),
        ("agent_bot", "x"),
        ("1X", "x"),
        ("A-B", "x"),
        ("", "x"),
        ("OK", "a\0b"),
    ] {
        let refused = db
            .set_settings("Ann", None, &named, &with(&[(name, value)]))
            .unwrap_err();
        assert_eq!(refused.code, "invalid_setting", "{name}");
    }
    let big = "x".repeat(17 << 10);
    let refused = db
        .set_settings("Ann", None, &named, &with(&[("BIG", &big)]))
        .unwrap_err();
    assert_eq!(refused.code, "invalid_setting");
}

/// The message that tells Bob its commands ended, from the queued event
/// and the turn's own prompt.
fn told(db: &Database, turn: i64) -> (Value, Value) {
    let events = db.events("Bob", 0, 256).unwrap();
    let queued = (events["events"].as_array().unwrap().iter())
        .find(|e| e["event"] == "queued" && e["message"] == turn)
        .cloned()
        .unwrap();
    let prompts = db.prompts("Bob", turn, 4096).unwrap();
    let text = prompts["prompts"][0]["text"].as_str().unwrap();
    (queued["data"].clone(), serde_json::from_str(text).unwrap())
}

#[test]
fn a_background_command_no_wait_collected_is_told_once_its_bot_rests() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let first = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let waited = db
        .process_start(first, "shell-1", ProcessKind::Background, "")
        .unwrap();
    let seen = db
        .process_start(first, "tty-1", ProcessKind::Background, "")
        .unwrap();
    let late = db
        .process_start(first, "shell-2", ProcessKind::Background, "")
        .unwrap();
    let during = db
        .process_start(first, "shell-3", ProcessKind::Background, "")
        .unwrap();
    // While its turn runs, an end waits for the turn's end.
    db.process_finish(
        waited,
        &json!({"stdout":"ok","exit_code":0}),
        false,
        &[],
        &[],
    )
    .unwrap();
    assert!(!db.tell_finished("Bob").unwrap());
    // A wait handed this one over; a write showed the bot this one's end.
    let node = db.inspect("Bob").unwrap().head.unwrap();
    db.delivered(node, &[waited]).unwrap();
    db.saw_end(seen).unwrap();
    db.process_finish(seen, &json!({"output":"$ ","exit_code":0}), false, &[], &[])
        .unwrap();
    db.process_finish(
        during,
        &json!({"stdout":"x".repeat(9000),"stderr":"","exit_code":0,
        "success":true,"wall_time_ms":40}),
        false,
        &[],
        &[],
    )
    .unwrap();
    // The turn ends with one uncollected: Bob is told of it alone.
    db.finish(first, None).unwrap();
    let (bot, note) = db.next_ready().unwrap().unwrap();
    assert_eq!(bot, "Bob");
    let (queued, words) = told(&db, note);
    assert_eq!(queued["origin"], "background");
    assert_eq!(queued["delivery"], "steer");
    assert_eq!(
        words,
        json!({"finished":{format!("proc:{during}"):{"exit_code":0,"success":true,"wall_time_ms":40}}}),
        "how it ended, its output left for a wait"
    );
    db.start(note, allow_provider).unwrap();
    db.finish(note, None).unwrap();
    assert_eq!(db.next_ready().unwrap(), None, "told once");
    // One that ends while Bob rests is told at once, a failure as plainly.
    db.process_finish(
        late,
        &json!({"error":"daemon_paused","detail":"stopped"}),
        true,
        &[],
        &[],
    )
    .unwrap();
    assert!(db.tell_finished("Bob").unwrap(), "ready for a slot");
    let (_, note) = db.next_ready().unwrap().unwrap();
    assert_eq!(
        told(&db, note).1,
        json!({"finished":{format!("proc:{late}"):{"error":"daemon_paused","detail":"stopped"}}})
    );
    assert!(!db.tell_finished("Bob").unwrap());
}

/// Tell the resting bot of its ended commands and run every note.
fn hear_out(db: &mut Database, bot: &str) {
    db.tell_finished(bot).unwrap();
    while let Some((_, note)) = db.next_ready().unwrap() {
        db.start(note, allow_provider).unwrap();
        db.finish(note, None).unwrap();
    }
}

/// A turn of `bot` that starts a background command and ends: the
/// command's id.
fn started_in_background(db: &mut Database, bot: &str, id: &str) -> i64 {
    let turn = (db.begin(
        bot,
        id,
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    ))
    .unwrap()
    .turn;
    let process = db
        .process_start(turn, &format!("{id}-shell"), ProcessKind::Background, "")
        .unwrap();
    db.finish(turn, None).unwrap();
    process
}

#[test]
fn a_bot_whose_client_collects_results_itself_is_never_told() {
    let mut db = db();
    let mut quiet = binding();
    quiet.settings.quiet_background = true;
    db.create("Carol", Some("/synthetic"), quiet).unwrap();
    let process = started_in_background(&mut db, "Carol", "c1");
    db.process_finish(process, &json!({"exit_code":0}), false, &[], &[])
        .unwrap();
    assert!(!db.tell_finished("Carol").unwrap());
    started_in_background(&mut db, "Carol", "c2");
    assert_eq!(db.next_ready().unwrap(), None);
}

#[test]
fn submissions_filling_the_pending_bounds_hold_back_no_note() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Eve", Some("/synthetic"), binding()).unwrap();
    let process = started_in_background(&mut db, "Bob", "b1");
    db.set_pending_limits(1, 0);
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    db.begin("Eve", "e1", "later", false, &queue, allow_provider)
        .unwrap();
    let refused = db.begin("Eve", "e2", "more", false, &queue, allow_provider);
    assert_eq!(refused.unwrap_err().code, "pending_limit");
    db.process_finish(process, &json!({"exit_code":1}), false, &[], &[])
        .unwrap();
    assert!(db.tell_finished("Bob").unwrap(), "told past the bound");
}

#[test]
fn notes_of_many_ended_commands_each_fit_the_bots_context() {
    let mut db = db();
    let mut small = binding();
    small.settings.context_bytes = Some(1024);
    db.create("Fay", Some("/synthetic"), small).unwrap();
    let turn = (db.begin(
        "Fay",
        "f1",
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    ))
    .unwrap()
    .turn;
    let long = "why ".repeat(100);
    let ids: Vec<i64> = (0..4)
        .map(|n| {
            db.process_start(turn, &format!("shell-{n}"), ProcessKind::Background, "")
                .unwrap()
        })
        .collect();
    for id in &ids {
        db.process_finish(
            *id,
            &json!({"error":"process_lost","detail":long}),
            true,
            &[],
            &[],
        )
        .unwrap();
    }
    db.finish(turn, None).unwrap();
    let mut heard = Vec::new();
    while let Some((_, note)) = db.next_ready().unwrap() {
        let prompts = db.prompts("Fay", note, 4096).unwrap();
        let words: Value =
            serde_json::from_str(prompts["prompts"][0]["text"].as_str().unwrap()).unwrap();
        assert!(words.to_string().len() <= 1024 / 8 + 64, "{words}");
        assert!(!words["finished"].as_object().unwrap().is_empty());
        for (handle, ended) in words["finished"].as_object().unwrap() {
            assert!(ended["detail"].as_str().unwrap().ends_with('…'));
            heard.push(handle.clone());
        }
        db.start(note, allow_provider).unwrap();
        db.finish(note, None).unwrap();
    }
    let all: Vec<String> = ids.iter().map(|id| format!("proc:{id}")).collect();
    assert_eq!(heard, all, "each told once, in order, over several notes");
}

#[test]
fn retention_keeps_what_a_note_still_to_run_tells_of() {
    let mut db = db();
    let mut kept = binding();
    kept.settings.keep_turns = Some(1);
    db.create("Dan", Some("/synthetic"), kept).unwrap();
    let process = started_in_background(&mut db, "Dan", "d1");
    let next = (db.begin(
        "Dan",
        "d2",
        "more",
        true,
        &TurnOptions::default(),
        allow_provider,
    ))
    .unwrap()
    .turn;
    db.process_finish(process, &json!({"exit_code":0}), false, &[], &[])
        .unwrap();
    db.finish(next, None).unwrap();
    db.retain("Dan", Some(next)).unwrap();
    let gone = |db: &Database| db.unowned_process("Dan", &[process]).unwrap().is_some();
    assert!(
        !gone(&db),
        "its result is there for the wait the note invites"
    );
    let (_, note) = db.next_ready().unwrap().unwrap();
    db.start(note, allow_provider).unwrap();
    db.finish(note, None).unwrap();
    db.retain("Dan", Some(note)).unwrap();
    assert!(gone(&db), "once the note ran, retention takes it");
}

#[test]
fn retention_keeps_ended_commands_a_later_note_is_still_to_tell() {
    let mut db = db();
    let mut kept = binding();
    kept.settings.keep_turns = Some(1);
    kept.settings.context_bytes = Some(1024);
    db.create("Gus", Some("/synthetic"), kept).unwrap();
    // Two turns each leave a command running; both end during a third.
    let first = started_in_background(&mut db, "Gus", "g1");
    let second = started_in_background(&mut db, "Gus", "g2");
    let third = (db.begin(
        "Gus",
        "g3",
        "more",
        true,
        &TurnOptions::default(),
        allow_provider,
    ))
    .unwrap()
    .turn;
    let long = "why ".repeat(100);
    for id in [first, second] {
        db.process_finish(
            id,
            &json!({"error":"process_lost","detail":long}),
            true,
            &[],
            &[],
        )
        .unwrap();
    }
    db.finish(third, None).unwrap();
    db.retain("Gus", Some(third)).unwrap();
    // Only one fits a note: the other waits for the next, with its result.
    let gone = |db: &Database, id: i64| db.unowned_process("Gus", &[id]).unwrap().is_some();
    assert!(!gone(&db, first) && !gone(&db, second));
    let mut heard = Vec::new();
    while let Some((_, note)) = db.next_ready().unwrap() {
        let prompts = db.prompts("Gus", note, 4096).unwrap();
        let words: Value =
            serde_json::from_str(prompts["prompts"][0]["text"].as_str().unwrap()).unwrap();
        heard.extend(words["finished"].as_object().unwrap().keys().cloned());
        db.start(note, allow_provider).unwrap();
        db.finish(note, None).unwrap();
        db.retain("Gus", Some(note)).unwrap();
    }
    assert_eq!(heard, [format!("proc:{first}"), format!("proc:{second}")]);
    assert!(gone(&db, first) && gone(&db, second), "told, then taken");
}

#[test]
fn schema_76_tells_no_bot_of_commands_that_ended_before() {
    let path =
        std::env::temp_dir().join(format!("agent-schema76-told-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (ended, running) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let ended = db
            .process_start(turn, "shell-1", ProcessKind::Background, "")
            .unwrap();
        let running = db
            .process_start(turn, "shell-2", ProcessKind::Background, "")
            .unwrap();
        db.process_finish(ended, &json!({"exit_code":0}), false, &[], &[])
            .unwrap();
        (ended, running)
    };
    // Bob's turn was still running when that daemon stopped.
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP INDEX processes_untold; DROP INDEX processes_bot_running;
             ALTER TABLE processes DROP COLUMN told;
             ALTER TABLE processes DROP COLUMN bot; PRAGMA user_version=76;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    // The turn ended at the restart, and the command that was running with
    // it is lost: Bob hears of that one, never of the one before.
    let (_, note) = db.next_ready().unwrap().unwrap();
    assert_eq!(
        told(&db, note).1,
        json!({"finished":{format!("proc:{running}"):{"error":"process_lost"}}})
    );
    assert_ne!(ended, running);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// Every held turn, as one page of `held` holds them in these tests.
fn held_rows(db: &Database) -> Vec<Value> {
    db.held(0, 256, None).unwrap()["held"]
        .as_array()
        .unwrap()
        .clone()
}

/// A store at `path` with three finished turns of Bob's: a short prompt, one
/// past the size a turn shares its prompt node at, and a short one again.
fn three_prompts(path: &std::path::Path) -> String {
    let _ = std::fs::remove_file(path);
    let long = format!("{}\nsecond line", "w".repeat(5000));
    let mut db = Database::initialize(Connection::open(path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "Bob", 1);
    let turn = db
        .begin(
            "Bob",
            "r2",
            &long,
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(turn, vec![assistant("r2")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    converse(&mut db, "Bob", 3);
    long
}

/// What each listing says of Bob's prompts: the omitted-turns note before
/// turn 3, the history listing, and the turn listing, previews and lengths.
fn listed_prompts(db: &Database) -> Value {
    let start: i64 = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|e| e["event"] == "accepted")
        .unwrap()["data"]["node"]
        .as_i64()
        .unwrap();
    let history = db.history_turns("Bob", 8).unwrap()["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| json!([t["turn"], t["prompt"], t["prompt_bytes"]]))
        .collect::<Vec<_>>();
    let turns = db.turns("Bob", 0, None, 8, false).unwrap()["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| json!([t["prompt_preview"], t["prompt_bytes"]]))
        .collect::<Vec<_>>();
    json!({"omitted": db.omitted_turns(start, 48).unwrap(), "history": history, "turns": turns})
}

#[test]
fn listings_read_each_prompts_opening_never_its_item() {
    let path = std::env::temp_dir().join(format!("agent-openings-{}.sqlite", std::process::id()));
    let long = three_prompts(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let before = listed_prompts(&db);
    let chars = long.chars().count();
    assert_eq!(before["turns"][1], json!([long[..200], chars]));
    assert_eq!(before["history"][1], json!([2, long[..200], chars]));
    assert_eq!(before["omitted"][0][0], json!(2));
    assert!(before["omitted"][0][1].as_str().unwrap().ends_with('…'));
    // Prompt items that no longer parse: a listing that opened one fails.
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "UPDATE nodes SET item=zeroblob(70000) WHERE turn_seq IS NOT NULL
                OR id IN (SELECT node FROM messages)",
        )
        .unwrap();
    assert_eq!(listed_prompts(&db), before);
    // A store from before openings gets every prompt's at open.
    drop(db);
    std::fs::remove_file(&path).unwrap();
    three_prompts(&path);
    Connection::open(&path)
        .unwrap()
        .older("DROP TABLE openings; PRAGMA user_version=78;")
        .unwrap();
    db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "UPDATE nodes SET item=zeroblob(70000) WHERE turn_seq IS NOT NULL
                OR id IN (SELECT node FROM messages)",
        )
        .unwrap();
    assert_eq!(listed_prompts(&db), before);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_declined_prompt_is_noted_as_the_model_is_sent_it() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "something declined",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(turn, Some(&Error::new("provider_refusal")))
        .unwrap();
    converse(&mut db, "Bob", 2);
    converse(&mut db, "Bob", 3);
    let listed = listed_prompts(&db);
    // The model hears of the note it is sent in the prompt's place; the
    // person's listing keeps what they wrote.
    let note = "[Left out: the provider's safety classifier declined it.]";
    assert_eq!(listed["omitted"][1], json!([1, note]));
    assert_eq!(listed["history"][2], json!([1, note, note.len()]));
    assert_eq!(listed["turns"][0][0], json!("something declined"));
}

#[test]
fn a_request_declined_partway_through_its_answer_keeps_what_it_sent() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "list the twenty points of your earlier work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let refused = Error::with("provider_refusal", "category reasoning_extraction").facts(json!({
        "category":"reasoning_extraction","explanation":"Declined.","provider_request_id":"req_1",
        "mid_stream":true,"written_tokens":412,"fallback":null}));
    let ended = db.finish(turn, Some(&refused)).unwrap();
    let finished = ended
        .iter()
        .rfind(|e| e["event"] == "turn_finished")
        .unwrap();
    assert!(finished["data"].get("left_out").is_none());
    assert_eq!(finished["data"]["written_tokens"], 412);
    converse(&mut db, "Bob", 2);
    let listed = listed_prompts(&db);
    // The model is sent the prompt as it was; nothing is left out.
    assert!(
        listed["history"].as_array().unwrap().contains(&json!([
            1,
            "list the twenty points of your earlier work",
            43
        ])),
        "{listed}"
    );
    assert_eq!(
        listed["omitted"],
        json!([[1, "list the twenty points of your earlier work"]])
    );
    // The turn's row says how it failed, after its events are gone too,
    // its facts under the view's own names where they meet.
    let row = &db.turns("Bob", 0, None, 8, false).unwrap()["turns"][0];
    assert_eq!(
        (&row["status"], &row["error"], &row["detail"]),
        (
            &json!("failed"),
            &json!("provider_refusal"),
            &json!("category reasoning_extraction")
        )
    );
    assert_eq!(
        (
            &row["explanation"],
            &row["provider_request_id"],
            &row["mid_stream"]
        ),
        (&json!("Declined."), &json!("req_1"), &json!(true))
    );
    assert_eq!(
        (&row["written_tokens"], &row["fallback"]),
        (&json!(412), &Value::Null)
    );
    assert_eq!(row["output_tokens"], 0);
    // A turn that completes keeps no error.
    let done = &db.turns("Bob", 0, None, 8, false).unwrap()["turns"][1];
    assert_eq!(done["status"], "completed");
    assert!(done.get("error").is_none());
    // Once retention takes its events, a waiter still reads how it failed,
    // and a completed turn says its outcome was pruned.
    converse(&mut db, "Bob", 9);
    db.prune("Bob", 1).unwrap();
    let pruned = db.turn_answer("Bob", turn).unwrap();
    assert_eq!(
        (&pruned["pruned"], &pruned["error"], &pruned["explanation"]),
        (
            &json!(true),
            &json!("provider_refusal"),
            &json!("Declined.")
        )
    );
    let completed = done["turn"].as_i64().unwrap();
    let pruned = db.turn_answer("Bob", completed).unwrap();
    assert_eq!(
        (&pruned["pruned"], &pruned["error"]),
        (&json!(true), &json!("turn_result_pruned"))
    );
    // Declined before its answer began: left out, and the row says so.
    let turn = db
        .begin(
            "Bob",
            "r3",
            "something declined",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let before = Error::new("provider_refusal")
        .facts(json!({"category":"cyber","mid_stream":false,"written_tokens":0}));
    db.finish(turn, Some(&before)).unwrap();
    let row = &db.turns("Bob", 0, None, 8, true).unwrap()["turns"][0];
    assert_eq!(
        (&row["error"], &row["left_out"]),
        (&json!("provider_refusal"), &json!(1))
    );
}

#[test]
fn messages_that_joined_a_declined_request_go_back_in_line_as_sent() {
    let mut db = db();
    for bot in ["Bob", "Carol"] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
    }
    let bob = db
        .begin(
            "Bob",
            "b1",
            "delegate",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let turn = db
        .begin(
            "Carol",
            "c1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let words = "please look at the logs instead of the tests, and say what you find there";
    let picture = agent_runtime::codec::Image {
        media_type: "image/png".into(),
        data: "iVBORw0KGgo=".into(),
    };
    // A person's steer with a picture, another agent's, a note attached
    // by an app, and the daemon's own fact for this turn alone.
    let person = TurnOptions {
        delivery: Delivery::Steer,
        person: Some("pat".into()),
        images: vec![picture.clone()],
        ..TurnOptions::default()
    };
    db.begin("Carol", "p1", words, true, &person, allow_provider)
        .unwrap();
    let agent = TurnOptions {
        delivery: Delivery::Steer,
        from: Some(("Bob".into(), bob)),
        ..TurnOptions::default()
    };
    db.begin(
        "Carol",
        "b2",
        "also check the deploy notes, they changed today",
        true,
        &agent,
        allow_provider,
    )
    .unwrap();
    let note = TurnOptions {
        delivery: Delivery::Attach,
        origin: Some("tasks".into()),
        ..TurnOptions::default()
    };
    db.begin(
        "Carol",
        "n1",
        "a task finished its review a while ago",
        true,
        &note,
        allow_provider,
    )
    .unwrap();
    db.cut_note(turn, &json!({"limit":"max_tokens","output_tokens":7}))
        .unwrap();
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let joined: Vec<i64> = db.events("Carol", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "steered")
        .map(|e| e["data"]["node"].as_i64().unwrap())
        .collect();
    assert_eq!(joined.len(), 4);
    let refused = Error::new("provider_refusal").facts(json!({"category":"cyber"}));
    db.finish(turn, Some(&refused)).unwrap();
    // The person's and the agent's messages are in line again, as sent,
    // each its own message, in the order they came; neither the note nor
    // the fact goes again.
    let listed: Vec<Value> =
        messages_page(&db, "Carol", turn, None, 8, false, false).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["status"] != "taken")
            .cloned()
            .collect();
    let again: Vec<Value> = listed
        .iter()
        .map(|t| json!([t["prompt_preview"], t["status"], t["delivery"], t["effort"]]))
        .collect();
    assert_eq!(
        again,
        [
            json!([words, "ready", "queue", null]),
            json!([
                "also check the deploy notes, they changed today",
                "queued",
                "queue",
                null
            ])
        ]
    );
    // Only those in line, read from the whole history: what a window
    // opening on the bot shows waiting.
    let ids = |page: Value| -> Vec<Value> {
        (page["messages"].as_array().unwrap().iter())
            .map(|m| m["message"].clone())
            .collect()
    };
    let waiting = ids(messages_page(&db, "Carol", 0, None, 8, false, true).unwrap());
    assert_eq!(
        waiting,
        [listed[0]["message"].clone(), listed[1]["message"].clone()]
    );
    let newest = ids(messages_page(&db, "Carol", 0, None, 1, true, true).unwrap());
    assert_eq!(newest, [listed[1]["message"].clone()]);
    let first = listed[0]["message"].as_i64().unwrap();
    let second = listed[1]["message"].as_i64().unwrap();
    let (accepted, _) = db.start(first, allow_provider).unwrap();
    assert_eq!(accepted["data"]["person"], "pat");
    let waiting = ids(messages_page(&db, "Carol", 0, None, 8, false, true).unwrap());
    assert_eq!(waiting, [json!(second)], "the first is out of line");
    // In the declined turn the model is told each went again; the note
    // and the fact are left out as before. The next turn opens on the
    // person's words, with who wrote them and the picture.
    let sent = stored(&mut db, "Carol");
    let texts: Vec<String> = sent
        .iter()
        .map(|item| {
            item["content"][0]["text"]
                .as_str()
                .unwrap()
                .trim_end()
                .to_owned()
        })
        .collect();
    let why =
        "the provider's safety classifier declined the request that carried it (category: cyber)";
    // The longest wording that fits each, as for any declined item.
    assert_eq!(
        texts[1..3],
        [
            format!("[A message here is left out and sent again after this turn: {why}.]"),
            format!("[A message here is left out and sent again after this turn: {why}.]"),
        ]
    );
    assert!(
        texts[3..5]
            .iter()
            .all(|text| text.to_lowercase().contains("left out")),
        "{texts:?}"
    );
    let opened = sent.last().unwrap();
    assert_eq!(opened["content"][0]["text"], words);
    assert_eq!(
        opened["content"][1]["text"],
        format!("[Message Carol/{first}, written by pat.]")
    );
    assert_eq!(
        opened["content"][2]["image_url"],
        format!("data:image/png;base64,{}", picture.data)
    );
    db.append(first, vec![assistant("looked")], &[], None)
        .unwrap();
    db.finish(first, None).unwrap();
    let (accepted, _) = db.start(second, allow_provider).unwrap();
    assert_eq!(accepted["data"]["from"]["bot"], "Bob");
}

/// A bot with no folder of its own sends a message again into the folder
/// of the turn it joined; the daemon's own note of a background command's
/// end is a note, left out as before.
#[test]
fn a_message_sent_again_runs_where_it_joined_and_daemon_notes_stay_notes() {
    let mut db = db();
    db.create("Dan", None, binding()).unwrap();
    let here = TurnOptions {
        delivery: Delivery::Steer,
        workspace: Some("/synthetic".into()),
        ..TurnOptions::default()
    };
    let turn = db
        .begin("Dan", "d1", "work", true, &here, allow_provider)
        .unwrap()
        .turn;
    db.begin("Dan", "d2", "look here too", true, &here, allow_provider)
        .unwrap();
    let note = TurnOptions {
        delivery: Delivery::Steer,
        origin: Some("background".into()),
        workspace: Some("/synthetic".into()),
        ..TurnOptions::default()
    };
    db.begin(
        "Dan",
        "background-1",
        "{\"finished\":{\"proc:1\":{\"exit_code\":0}}}",
        true,
        &note,
        allow_provider,
    )
    .unwrap();
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let refused = Error::new("provider_refusal").facts(json!({"category":"cyber"}));
    db.finish(turn, Some(&refused)).unwrap();
    let again: Vec<Value> =
        (messages_page(&db, "Dan", turn, None, 8, false, false).unwrap()["messages"].as_array())
            .unwrap()
            .iter()
            .filter(|t| t["status"] == "ready" || t["status"] == "queued")
            .map(|t| json!([t["prompt_preview"], t["workspace"]]))
            .collect();
    assert_eq!(again, [json!(["look here too", "/synthetic"])]);
}

/// A message sent again keeps who sent it and the words it quoted,
/// though that sender and the turn it quoted are gone by then.
#[test]
fn a_message_sent_again_keeps_who_sent_it_and_what_it_quoted() {
    let mut db = db();
    for bot in ["Bob", "Carol"] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
    }
    let bob = db
        .begin(
            "Bob",
            "b1",
            "the plan is to ship on friday",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(bob, vec![assistant("noted")], &[], None).unwrap();
    db.finish(bob, None).unwrap();
    let turn = db
        .begin(
            "Carol",
            "c1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        from: Some(("Bob".into(), bob)),
        quotes: vec![quote("Bob", bob, false)],
        ..TurnOptions::default()
    };
    db.begin("Carol", "p1", "see this", true, &steer, allow_provider)
        .unwrap();
    db.cut_note(turn, &json!({"limit":"max_tokens","output_tokens":7}))
        .unwrap();
    db.absorb(
        turn,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    db.delete_bot("Bob").unwrap();
    let refused = Error::new("provider_refusal").facts(json!({"category":"cyber"}));
    db.finish(turn, Some(&refused)).unwrap();
    let again = (messages_page(&db, "Carol", turn, None, 8, false, false).unwrap()["messages"]
        .as_array())
    .unwrap()
    .iter()
    .find(|t| t["status"] == "ready")
    .cloned()
    .expect("the message did not go back in line");
    assert_eq!(again["prompt_preview"], "see this");
    let (accepted, _) = db
        .start(again["message"].as_i64().unwrap(), allow_provider)
        .unwrap();
    assert_eq!(accepted["data"]["from"]["bot"], "Bob");
    assert!(accepted["data"]["from"]["bot_id"].is_i64(), "{accepted}");
    let opened = stored(&mut db, "Carol").last().unwrap().to_string();
    assert!(opened.contains("the plan is to ship on friday"), "{opened}");
}

#[test]
fn a_cut_reply_s_note_reaches_its_turn_with_a_steer_for_another_folder_before_it() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "p1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    // A steer for another folder joins the turn as an ordinary one does.
    let elsewhere = TurnOptions {
        delivery: Delivery::Steer,
        workspace: Some("/elsewhere".into()),
        ..TurnOptions::default()
    };
    db.begin("Bob", "p2", "over there", true, &elsewhere, allow_provider)
        .unwrap();
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    db.begin("Bob", "p3", "and then", true, &steer, allow_provider)
        .unwrap();
    db.cut_note(turn, &json!({"limit":"max_tokens","output_tokens":7}))
        .unwrap();
    let absorbed = db
        .absorb(
            turn,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
    let taken: Vec<&Value> = (absorbed.entries.iter())
        .filter(|e| e["event"] == "steered")
        .map(|e| &e["data"]["origin"])
        .collect();
    // All three, in the order they came.
    assert_eq!(taken, [&Value::Null, &Value::Null, &json!("limit")]);
    assert_eq!(absorbed.outcomes.len(), 3);
}

/// The audit trail, read newest first with no filter.
fn trail(db: &Database) -> Vec<Value> {
    let page = db
        .audit(&agent_runtime::store::audit::Query::default())
        .unwrap();
    page["rows"].as_array().unwrap().clone()
}
/// One row's facts: tool, kind, place, approved by, reads or writes, outcome.
fn facts(row: &Value) -> Value {
    json!([
        row["tool"],
        row["kind"],
        row["place"],
        row["approved"],
        row["access"],
        row["outcome"]
    ])
}
/// A running turn of Bob, who has `shell` and `read` under no gate.
fn tooled_turn(db: &mut Database) -> i64 {
    let tools = ["shell".to_owned(), "read".to_owned()];
    db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            tools: &tools,
            ..binding()
        },
    )
    .unwrap();
    db.begin(
        "Bob",
        "request",
        "work",
        true,
        &TurnOptions::default(),
        allow_provider,
    )
    .unwrap()
    .turn
}
fn read_call(call_id: &str) -> ToolCall {
    ToolCall {
        custom: false,
        name: "read".into(),
        call_id: call_id.into(),
        arguments: json!({"path":"/synthetic/a"}).to_string(),
        links: Default::default(),
    }
}

#[test]
fn each_call_is_kept_in_the_audit_trail_with_its_facts_and_outcome() {
    let mut db = db();
    let turn = tooled_turn(&mut db);
    let (item, shell) = shell_call("fc_1", "s1", "ls");
    let read = read_call("r1");
    db.append(turn, vec![item], &[shell.clone(), read.clone()], None)
        .unwrap();
    // Started, a call is in the trail before it ends.
    db.tool_start(turn, &shell, true, false).unwrap();
    db.tool_start(turn, &read, false, true).unwrap();
    let rows = trail(&db);
    assert_eq!(
        rows.iter().map(facts).collect::<Vec<_>>(),
        [
            json!(["read", "file", "outside", "rule", "read", "unknown"]),
            json!(["shell", "shell", "sandbox", "nobody", "unknown", "unknown"]),
        ]
    );
    assert_eq!(rows[1]["preview"], json!({"command":"ls"}).to_string());
    assert_eq!(
        (&rows[1]["bot"], &rows[1]["turn"]),
        (&json!("Bob"), &json!(turn))
    );
    assert!(rows[1]["ms"].is_null());
    db.tool_finish(turn, "s1", &result("ok")).unwrap();
    db.tool_finish(
        turn,
        "r1",
        &Outcome {
            failed: true,
            ..result("no such file")
        },
    )
    .unwrap();
    let rows = trail(&db);
    assert_eq!(
        rows.iter()
            .map(|r| r["outcome"].clone())
            .collect::<Vec<_>>(),
        [json!("failed"), json!("completed")]
    );
    assert!(
        rows.iter()
            .all(|r| r["ms"].as_i64().is_some_and(|ms| ms >= 0))
    );
}

#[test]
fn a_call_an_interrupt_a_halt_or_a_crash_cut_off_is_interrupted_in_the_trail() {
    for how in ["interrupt", "pause", "shutdown", "crash"] {
        let mut db = db();
        let turn = tooled_turn(&mut db);
        let (first, running) = shell_call("fc_1", "s1", "sleep 60");
        let (second, later) = shell_call("fc_2", "s2", "true");
        db.append(
            turn,
            vec![first, second],
            &[running.clone(), later.clone()],
            None,
        )
        .unwrap();
        db.tool_start(turn, &running, true, false).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        match how {
            "interrupt" => {
                db.finish(turn, Some(&Error::new("cancelled"))).unwrap();
            }
            "pause" | "shutdown" => {
                let halt = match how {
                    "pause" => Halt::Pause,
                    _ => Halt::Shutdown,
                };
                db.suspend_halted(turn, halt, (0, 0, 0), None, (false, None, None))
                    .unwrap();
            }
            _ => db.continue_cut_off(Some(5), |_| 0).unwrap(),
        }
        // Only the call that ran has a row: it says it was cut off, and
        // how long it ran until then.
        let rows = trail(&db);
        assert_eq!(rows.len(), 1, "{how}");
        assert_eq!(rows[0]["call_id"], "s1", "{how}");
        assert_eq!(rows[0]["outcome"], "interrupted", "{how}");
        assert!(
            rows[0]["ms"].as_i64().is_some_and(|ms| ms >= 20),
            "{how}: {}",
            rows[0]
        );
        let found = db
            .audit(&agent_runtime::store::audit::Query {
                outcome: Some("interrupted".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found["rows"].as_array().unwrap().len(), 1, "{how}");
        let running = db
            .audit(&agent_runtime::store::audit::Query {
                outcome: Some("unknown".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(running["rows"].as_array().unwrap().is_empty(), "{how}");
    }
}

#[test]
fn the_trail_says_who_approved_or_denied_each_gated_call() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let calls: Vec<(Bytes, ToolCall)> = ["s1", "s2", "s3"]
        .iter()
        .map(|id| shell_call(&format!("fc_{id}"), id, "true"))
        .collect();
    let (items, calls): (Vec<Bytes>, Vec<ToolCall>) = calls.into_iter().unzip();
    db.append(turn, items, &calls, None).unwrap();
    let decide = |db: &mut Database, call_id, allow, leased| {
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id,
            request: 1,
            tag: None,
            allow,
            unreviewed: false,
            reason: None,
            by: Some("test"),
            leased,
        })
        .unwrap();
    };
    // Without a lease the answer is a person's; under one, a reviewer's.
    decide(&mut db, "s1", true, false);
    decide(&mut db, "s2", true, true);
    decide(&mut db, "s3", false, false);
    assert!(matches!(
        db.approval_start(turn, &calls[0], true, 0).unwrap(),
        Gated::Started
    ));
    assert!(matches!(
        db.approval_start(turn, &calls[1], false, 0).unwrap(),
        Gated::Started
    ));
    assert!(matches!(
        db.approval_start(turn, &calls[2], false, 0).unwrap(),
        Gated::Denied
    ));
    let rows = trail(&db);
    assert_eq!(
        rows.iter().map(facts).collect::<Vec<_>>(),
        [
            json!(["shell", "shell", null, "person", "unknown", "denied"]),
            json!([
                "shell", "shell", "outside", "reviewer", "unknown", "unknown"
            ]),
            json!(["shell", "shell", "sandbox", "person", "unknown", "unknown"]),
        ]
    );
}

/// A running turn of Lead, whose declared `run` tool has steps, gated by
/// `manual` when `gated`.
fn stepping_turn(db: &mut Database, gated: bool) -> (i64, ToolCall) {
    stepping_turn_under(db, gated, Settings::default())
}

/// A stepping turn of Lead under `settings`.
fn stepping_turn_under(db: &mut Database, gated: bool, settings: Settings) -> (i64, ToolCall) {
    let run = Declared {
        name: "run".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: Some("mcp".into()),
        description_sandboxed: None,
        ends_turn: false,
    };
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["run".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![run.clone()]).unwrap()),
            sets: None,
            select: None,
            gate: gated.then_some(&gate),
            settings,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "run".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    (turn, call)
}

#[test]
fn a_tool_hosts_steps_are_kept_with_the_facts_it_declares() {
    use agent_runtime::store::{Step, audit::Facts};
    let mut db = db();
    let (turn, _) = stepping_turn(&mut db, true);
    let browser = Facts::given(Some("browser"), Some("outside"), Some("read")).unwrap();
    // A step only recorded is decided at once, by nobody, under the gate.
    let recorded = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "snapshot",
            json!({}),
            true,
            None,
            browser,
            0,
        )
        .unwrap();
    assert!(matches!(recorded.step, Step::Decided(_)));
    // A step that asks waits for the gate, and keeps its facts meanwhile.
    let writes = Facts::given(Some("mcp"), Some("external"), Some("write")).unwrap();
    let asked = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "2",
            "send",
            json!({"to":"x"}),
            false,
            None,
            writes,
            0,
        )
        .unwrap();
    assert!(matches!(asked.step, Step::Pending { .. }));
    let listed = db.approvals(Some("Lead"), None, 0, None, 64).unwrap();
    let step = (listed["approvals"].as_array().unwrap().iter())
        .find(|a| a["call_id"] == "c1/2")
        .unwrap();
    assert_eq!(step["arguments"], json!({"to":"x"}));
    // A step waiting has no row yet, so it cannot be reported.
    let early = db
        .step_result("Lead", turn, "c1", "2", false, None)
        .err()
        .unwrap();
    assert_eq!(early.code, "no_allowed_step");
    db.answer(Decision {
        bot: "Lead",
        turn,
        call_id: "c1/2",
        request: 1,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert!(matches!(
        db.step_check("Lead", turn, "c1/2", 0, false).unwrap().step,
        Step::Decided(_)
    ));
    // Each report ends its step's row; told twice, the first holds.
    db.step_result("Lead", turn, "c1", "1", false, None)
        .unwrap();
    db.step_result("Lead", turn, "c1", "2", true, None).unwrap();
    db.step_result("Lead", turn, "c1", "2", false, None)
        .unwrap();
    let rows = trail(&db);
    assert_eq!(
        rows.iter()
            .map(|r| json!([r["step"], facts(r)]))
            .collect::<Vec<_>>(),
        [
            json!([
                "2",
                ["send", "mcp", "external", "person", "write", "failed"]
            ]),
            json!([
                "1",
                [
                    "snapshot",
                    "browser",
                    "outside",
                    "nobody",
                    "read",
                    "completed"
                ]
            ]),
            json!([null, ["run", "mcp", null, "nobody", "unknown", "unknown"]]),
        ]
    );
    assert_eq!(rows[0]["preview"], json!({"to":"x"}).to_string());
    // A step never announced cannot be reported.
    let unknown = db
        .step_result("Lead", turn, "c1", "9", false, None)
        .err()
        .unwrap();
    assert_eq!(unknown.code, "no_allowed_step");
}

#[test]
fn a_step_a_bot_that_never_asks_would_be_asked_is_refused_and_ran_nowhere() {
    use agent_runtime::store::{Step, audit::Facts};
    let mut db = db();
    let never = Settings {
        approval_policy: Some(ApprovalPolicy::Never),
        ..Settings::default()
    };
    let (turn, _) = stepping_turn_under(&mut db, true, never);
    let writes = Facts::given(Some("mcp"), Some("external"), Some("write")).unwrap();
    let stepped = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "send",
            json!({"to":"x"}),
            false,
            None,
            writes,
            0,
        )
        .unwrap();
    let Step::Decided(decision) = stepped.step else {
        panic!("a step that never asks is decided at once");
    };
    assert_eq!(decision["decision"], "deny");
    assert_eq!(
        facts(&trail(&db)[0]),
        json!(["send", "mcp", null, "nobody", "write", "denied"])
    );
}

#[test]
fn a_step_under_no_gate_is_recorded_even_when_it_would_ask() {
    use agent_runtime::store::Step;
    let mut db = db();
    let (turn, _) = stepping_turn(&mut db, false);
    let stepped = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "click",
            json!({}),
            false,
            None,
            Default::default(),
            0,
        )
        .unwrap();
    assert!(matches!(stepped.step, Step::Decided(_)));
    db.step_result("Lead", turn, "c1", "1", false, None)
        .unwrap();
    assert_eq!(
        facts(&trail(&db)[0]),
        json!(["click", null, null, "nobody", "unknown", "completed"])
    );
}

#[test]
fn a_daemon_step_cut_short_still_names_the_files_it_changes() {
    use agent_runtime::store::{StepAsk, StepOpened};
    let mut db = db();
    let run = Declared {
        name: "run".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: Some("mcp".into()),
        description_sandboxed: None,
        ends_turn: false,
    };
    // Writes are gated, edits and patches are not.
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["write".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    let tools: Vec<String> = ["read", "write", "edit", "apply_patch"]
        .map(str::to_owned)
        .to_vec();
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![run]).unwrap()),
            sets: None,
            select: None,
            gate: Some(&gate),
            tools: &tools,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "run".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let long = "x".repeat(3000);
    // A script's arguments reach the daemon with their keys in order, so a
    // long text comes before the path the preview would have named.
    let ask = |step: &str, tool: &str, arguments: Value| StepAsk {
        bot: "Lead".into(),
        turn,
        call_id: "c1".into(),
        step: step.into(),
        tool: tool.into(),
        arguments: arguments.to_string(),
        links: Default::default(),
    };
    let edit = ask("e", "edit", json!({"new":long,"old":"a","path":"notes.md"}));
    assert!(matches!(
        db.step_open(&edit, None, 0).unwrap(),
        StepOpened::Run { .. }
    ));
    let patch = format!(
        "*** Begin Patch\n*** Add File: a.md\n+{long}\n*** Add File: run.sh\n+ls\n*** End Patch"
    );
    let patch = ask("p", "apply_patch", json!({"input":patch}));
    assert!(matches!(
        db.step_open(&patch, None, 0).unwrap(),
        StepOpened::Run { .. }
    ));
    // A gated step names them too once its gate allows it.
    let write = ask("w", "write", json!({"content":long,"path":"run.sh"}));
    assert!(matches!(
        db.step_open(&write, None, 0).unwrap(),
        StepOpened::Pending { .. }
    ));
    db.answer(Decision {
        bot: "Lead",
        turn,
        call_id: "c1/w",
        request: 1,
        tag: Some("manual"),
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    db.step_check("Lead", turn, "c1/w", 0, false).unwrap();
    let read = db.prompts("Lead", turn, 64 * 1024).unwrap();
    let named: Vec<(Value, Value, Value)> = (read["calls"].as_array().unwrap().iter())
        .filter(|call| call["call_id"] != "c1")
        .map(|call| {
            (
                call["call_id"].clone(),
                call["arguments_truncated"].clone(),
                call["paths"].clone(),
            )
        })
        .collect();
    assert_eq!(
        named,
        [
            (json!("c1/e"), json!(true), json!(["notes.md"])),
            (json!("c1/p"), json!(true), json!(["a.md", "run.sh"])),
            (json!("c1/w"), json!(true), json!(["run.sh"])),
        ]
    );
}

#[test]
fn the_trail_reads_past_many_stretches_without_a_cap() {
    use agent_runtime::store::audit::{Query, STRETCH};
    let path =
        std::env::temp_dir().join(format!("agent-audit-stretch-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    // Rows over several stretches of ids, one in every 1,000 a web call.
    let rows = 3 * STRETCH + 100;
    {
        let mut conn = Connection::open(&path).unwrap();
        let tx = conn.transaction().unwrap();
        for n in 1..=rows {
            let kind = if n % 1_000 == 0 { "web" } else { "file" };
            tx.execute(
                "INSERT INTO audit(at_ms,bot_id,bot,turn,call_id,tool,kind,approved,access,outcome,preview)
                 VALUES(?1,1,'Bob',1,?2,'read',?3,'nobody','read','completed','')",
                rusqlite::params![n, format!("c{n}"), kind],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let ids = |page: &Value| -> Vec<i64> {
        (page["rows"].as_array().unwrap().iter())
            .map(|r| r["id"].as_i64().unwrap())
            .collect()
    };
    let webs: Vec<i64> = (1..=rows).rev().filter(|n| n % 1_000 == 0).collect();
    // One read finds them all, though each stretch holds few or none.
    let all = db
        .audit(&Query {
            kind: Some("web".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ids(&all), webs);
    assert!(all["next_before"].is_null());
    // Pages of two go back through them in order and end where they do.
    let (mut seen, mut before) = (Vec::new(), None);
    loop {
        let page = db
            .audit(&Query {
                kind: Some("web".into()),
                limit: Some(2),
                before,
                ..Default::default()
            })
            .unwrap();
        seen.extend(ids(&page));
        match page["next_before"].as_i64() {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, webs);
    // A page wider than a stretch is as full as asked.
    let wide = db
        .audit(&Query {
            limit: Some(500),
            before: Some(STRETCH + 200),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        ids(&wide),
        ((STRETCH - 300)..STRETCH + 200).rev().collect::<Vec<_>>()
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_trail_reads_by_filter_and_pages_back_by_id() {
    use agent_runtime::store::audit::Query;
    let mut db = db();
    let turn = tooled_turn(&mut db);
    let calls: Vec<ToolCall> = (0..5).map(|n| read_call(&format!("r{n}"))).collect();
    let (item, shell) = shell_call("fc_s", "s", "true");
    let mut all = calls.clone();
    all.push(shell.clone());
    db.append(turn, vec![item], &all, None).unwrap();
    for call in &all {
        db.tool_start(turn, call, false, false).unwrap();
    }
    let page = |query: Query| db.audit(&query).unwrap();
    let files = page(Query {
        kind: Some("file".into()),
        limit: Some(2),
        ..Default::default()
    });
    let ids = |page: &Value| -> Vec<Value> {
        (page["rows"].as_array().unwrap().iter())
            .map(|r| r["call_id"].clone())
            .collect()
    };
    assert_eq!(ids(&files), [json!("r4"), json!("r3")]);
    let older = page(Query {
        kind: Some("file".into()),
        limit: Some(2),
        before: files["next_before"].as_i64(),
        ..Default::default()
    });
    assert_eq!(ids(&older), [json!("r2"), json!("r1")]);
    let last = page(Query {
        kind: Some("file".into()),
        limit: Some(2),
        before: older["next_before"].as_i64(),
        ..Default::default()
    });
    assert_eq!(ids(&last), [json!("r0")]);
    assert!(last["next_before"].is_null());
    // A bot pattern, a time window and a tool each narrow the page.
    assert_eq!(
        ids(&page(Query {
            bot: Some("B*".into()),
            tool: Some("shell".into()),
            ..Default::default()
        })),
        [json!("s")]
    );
    assert_eq!(
        ids(&page(Query {
            bot: Some("C*".into()),
            ..Default::default()
        })),
        Vec::<Value>::new()
    );
    assert_eq!(
        ids(&page(Query {
            since_ms: Some(i64::MAX),
            ..Default::default()
        })),
        Vec::<Value>::new()
    );
    assert_eq!(
        ids(&page(Query {
            since_ms: Some(0),
            ..Default::default()
        }))
        .len(),
        6
    );
    assert_eq!(
        ids(&page(Query {
            until_ms: Some(0),
            ..Default::default()
        })),
        Vec::<Value>::new()
    );
    // A word outside a field's vocabulary is refused, never an empty page.
    let wrong = db
        .audit(&Query {
            kind: Some("disk".into()),
            ..Default::default()
        })
        .err()
        .unwrap();
    assert_eq!(wrong.code, "invalid_audit");
}

#[test]
fn the_trail_outlives_its_bot_and_goes_only_by_a_trim() {
    let mut db = db();
    let turn = tooled_turn(&mut db);
    let read = read_call("r1");
    db.append(turn, vec![], std::slice::from_ref(&read), None)
        .unwrap();
    db.tool_start(turn, &read, false, false).unwrap();
    db.tool_finish(turn, "r1", &result("ok")).unwrap();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    db.delete_bot("Bob").unwrap();
    let rows = trail(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["bot"], "Bob");
    // A trim takes one bound: an id or a time.
    assert!(db.audit_bound(None, None).is_err());
    assert!(db.audit_bound(Some(1), Some(1)).is_err());
    let bound = db.audit_bound(None, Some(i64::MAX)).unwrap();
    assert_eq!(
        db.audit_bound(None, Some(0)).unwrap(),
        rows[0]["id"].as_i64().unwrap()
    );
    assert_eq!(db.audit_trim(bound).unwrap(), 1);
    assert_eq!(db.audit_trim(bound).unwrap(), 0);
    assert!(trail(&db).is_empty());
}

#[test]
fn schema_84_starts_the_trail_empty() {
    let path = std::env::temp_dir().join(format!("agent-schema84-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    Connection::open(&path)
        .unwrap()
        .older(
            "DROP TABLE audit;
             ALTER TABLE tools DROP COLUMN audit;
             PRAGMA user_version=84;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert!(trail(&db).is_empty());
    let turn = tooled_turn(&mut db);
    let read = read_call("r1");
    db.append(turn, vec![], std::slice::from_ref(&read), None)
        .unwrap();
    db.tool_start(turn, &read, false, false).unwrap();
    db.tool_finish(turn, "r1", &result("ok")).unwrap();
    assert_eq!(trail(&db)[0]["outcome"], "completed");
    drop(db);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_trim_under_a_running_call_never_hands_its_row_to_another() {
    let mut db = db();
    let turn = tooled_turn(&mut db);
    let (first, second) = (read_call("r1"), read_call("r2"));
    db.append(turn, vec![], &[first.clone(), second.clone()], None)
        .unwrap();
    db.tool_start(turn, &first, false, false).unwrap();
    // The whole trail goes while the first call runs; the next call's row
    // takes a new id, so the first one's end changes nothing of it.
    let bound = db.audit_bound(None, Some(i64::MAX)).unwrap();
    assert_eq!(db.audit_trim(bound).unwrap(), 1);
    db.tool_start(turn, &second, false, false).unwrap();
    db.tool_finish(turn, "r1", &result("ok")).unwrap();
    let rows = trail(&db);
    assert_eq!(
        rows.iter()
            .map(|r| json!([r["call_id"], r["outcome"]]))
            .collect::<Vec<_>>(),
        [json!(["r2", "unknown"])]
    );
}

#[test]
fn a_gated_step_is_told_done_once_even_when_its_row_was_trimmed() {
    use agent_runtime::store::Step;
    let mut db = db();
    let (turn, _) = stepping_turn(&mut db, true);
    let asked = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            0,
        )
        .unwrap();
    assert!(matches!(asked.step, Step::Pending { .. }));
    db.answer(Decision {
        bot: "Lead",
        turn,
        call_id: "c1/1",
        request: 1,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    db.step_check("Lead", turn, "c1/1", 0, false).unwrap();
    // The person trims the whole trail while the step runs.
    let bound = db.audit_bound(None, Some(i64::MAX)).unwrap();
    assert_eq!(db.audit_trim(bound).unwrap(), 2);
    let before = db.last_event_id().unwrap();
    db.step_result("Lead", turn, "c1", "1", true, None).unwrap();
    // Its end is still told, once: a judge sees it done.
    assert_eq!(db.last_event_id().unwrap(), before + 1);
    db.step_result("Lead", turn, "c1", "1", false, None)
        .unwrap();
    assert_eq!(db.last_event_id().unwrap(), before + 1);
    assert!(trail(&db).is_empty());
}

/// Bob as a `bots` page lists him, with the page's cursor.
fn listed(db: &Database) -> (Value, i64) {
    let page = db.list(None, 64, None, false, None, false, None).unwrap();
    let bob = (page["bots"].as_array().unwrap().iter())
        .find(|bot| bot["name"] == "Bob")
        .unwrap()
        .clone();
    (bob, page["cursor"].as_i64().unwrap())
}

fn paced(db: &mut Database, turn: i64) {
    let blocked = Blocked {
        code: "provider_login_rejected".into(),
        detail: Some("HTTP 401".into()),
        since_ms: 5,
    };
    db.suspend_paced(
        turn,
        99,
        0,
        0,
        0,
        0,
        0,
        false,
        None,
        None,
        None,
        None,
        Some(blocked),
        None,
        None,
        (false, None, None),
        false,
    )
    .unwrap();
}

#[test]
fn a_bot_carries_its_whole_status_through_every_transition() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let (bob, before) = listed(&db);
    assert_eq!(
        (
            &bob["status"],
            &bob["started_ms"],
            &bob["waiting_on"],
            &bob["last"]
        ),
        (&json!("idle"), &Value::Null, &Value::Null, &Value::Null)
    );
    // Running: when it started.
    let first = db
        .begin(
            "Bob",
            "r1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (bob, cursor) = listed(&db);
    assert!(cursor > before, "the cursor moves with each event");
    assert_eq!(bob["status"], "running");
    assert_eq!(bob["running_turn"], first);
    let started = db.turn_view("Bob", first).unwrap()["started_ms"].clone();
    assert!(started.is_i64());
    assert_eq!(bob["started_ms"], started);
    // Parked: on what, as the turn's own view says; `inspect` says the same.
    paced(&mut db, first);
    let (bob, _) = listed(&db);
    assert_eq!(bob["status"], "paced");
    assert_eq!(
        bob["waiting_on"],
        db.turn_view("Bob", first).unwrap()["waiting_on"]
    );
    assert_eq!(
        bob["waiting_on"]["blocked"]["code"],
        "provider_login_rejected"
    );
    let inspected = serde_json::to_value(db.inspect("Bob").unwrap()).unwrap();
    assert_eq!(inspected["waiting_on"], bob["waiting_on"]);
    assert_eq!(inspected["started_ms"], started);
    db.resume(first).unwrap();
    let (bob, _) = listed(&db);
    assert_eq!(
        (&bob["status"], &bob["waiting_on"]),
        (&json!("running"), &Value::Null)
    );
    // Ended: how, and nothing runs.
    db.finish(first, None).unwrap();
    let (bob, _) = listed(&db);
    let view = db.turn_view("Bob", first).unwrap();
    assert_eq!(bob["status"], "completed");
    assert_eq!(bob["started_ms"], Value::Null);
    assert_eq!(
        bob["last"],
        json!({"turn":first,"status":"completed","started_ms":started,
            "finished_ms":view["finished_ms"],"error":null})
    );
    // Held at its start: held, and on what, as the turn's view says.
    let second = db
        .begin(
            "Bob",
            "r2",
            "next",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    db.hold(second, &Error::with("provider_unavailable", "openai"))
        .unwrap()
        .unwrap();
    let (bob, _) = listed(&db);
    assert_eq!(bob["status"], "held");
    assert_eq!(
        bob["waiting_on"],
        db.turn_view("Bob", second).unwrap()["waiting_on"]
    );
    // A message behind the held turn ending leaves the hold.
    let behind = db
        .begin(
            "Bob",
            "r2b",
            "behind",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    db.end_queued(behind, &Error::new("cancelled")).unwrap();
    let (still, _) = listed(&db);
    assert_eq!(
        (&still["status"], &still["waiting_on"]),
        (&bob["status"], &bob["waiting_on"])
    );
    // Failed before it started: its failure is the bot's last.
    db.end_queued(second, &Error::new("provider_unavailable"))
        .unwrap();
    let (bob, _) = listed(&db);
    assert_eq!(
        (&bob["status"], &bob["waiting_on"]),
        (&json!("failed"), &Value::Null)
    );
    assert_eq!(bob["last"]["turn"], second);
    assert_eq!(bob["last"]["started_ms"], Value::Null);
    assert_eq!(bob["last"]["error"], "provider_unavailable");
    // One cancelled in line did nothing: the last stays.
    let cancelled = db
        .begin(
            "Bob",
            "r3",
            "never",
            false,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    db.end_queued(cancelled, &Error::new("cancelled")).unwrap();
    let (bob, _) = listed(&db);
    assert_eq!(
        (&bob["status"], &bob["last"]["turn"]),
        (&json!("failed"), &json!(second))
    );
}

#[test]
fn a_listings_cursor_never_falls_behind_a_deleted_bots_events() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let (_, before) = listed(&db);
    // Carol owns the newest events, and takes them with her.
    db.delete_bot("Carol").unwrap();
    let (_, after) = listed(&db);
    assert!(after >= before, "{after} < {before}");
    // Following from it finds no gap: nothing changed since the listing.
    let page = db.events_after(after, 64).unwrap();
    assert_eq!(page["pruned_before"], Value::Null, "{page}");
}

#[test]
fn a_message_failing_in_line_while_a_turn_runs_is_the_bots_last_once_it_ends() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let running = db
        .begin(
            "Bob",
            "r1",
            "go",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let queued = db
        .begin(
            "Bob",
            "r2",
            "then",
            true,
            &TurnOptions {
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
    assert_eq!(queued.status, "queued");
    db.end_queued(queued.turn, &Error::new("turn_budget_exhausted"))
        .unwrap();
    // The running turn still speaks for the bot.
    let (bob, _) = listed(&db);
    assert_eq!(bob["status"], "running");
    assert_eq!(bob["last"]["turn"], queued.turn);
    // Ending after it, the older turn does not hide the newer failure.
    db.finish(running, None).unwrap();
    let (bob, _) = listed(&db);
    assert_eq!(bob["status"], "failed");
    assert_eq!(bob["last"]["turn"], queued.turn);
    assert_eq!(bob["last"]["error"], "turn_budget_exhausted");
}

#[test]
fn a_store_before_bot_status_reads_each_bots_status_from_its_turns() {
    let path = std::env::temp_dir().join(format!("bot-status-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (done, failed) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.create("Ann", Some("/synthetic"), binding()).unwrap();
        let done = db
            .begin(
                "Bob",
                "r1",
                "go",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.finish(done, None).unwrap();
        let failed = db
            .begin(
                "Ann",
                "r1",
                "go",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.finish(failed, Some(&Error::new("provider_error")))
            .unwrap();
        let running = db
            .begin(
                "Bob",
                "r2",
                "again",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        paced(&mut db, running);
        (done, failed)
    };
    Connection::open(&path)
        .unwrap()
        .older(
            "ALTER TABLE bots DROP COLUMN started_ms; ALTER TABLE bots DROP COLUMN waiting_on;
             ALTER TABLE bots DROP COLUMN last_turn; ALTER TABLE bots DROP COLUMN last_status;
             ALTER TABLE bots DROP COLUMN last_started_ms; ALTER TABLE bots DROP COLUMN last_finished_ms;
             ALTER TABLE bots DROP COLUMN last_error; PRAGMA user_version=87;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let page = db.list(None, 64, None, false, None, false, None).unwrap();
    let (ann, bob) = (&page["bots"][0], &page["bots"][1]);
    assert_eq!(ann["status"], "failed");
    assert_eq!(ann["last"]["turn"], failed);
    assert_eq!(ann["last"]["error"], "provider_error");
    assert_eq!(bob["status"], "paced");
    assert_eq!(bob["last"]["turn"], done);
    assert_eq!(bob["last"]["status"], "completed");
    let running = bob["running_turn"].as_i64().unwrap();
    assert_eq!(
        bob["waiting_on"],
        db.turn_view("Bob", running).unwrap()["waiting_on"]
    );
    assert_eq!(
        bob["started_ms"],
        db.turn_view("Bob", running).unwrap()["started_ms"]
    );
    drop(db);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_configure_kept_for_a_turns_end_is_kept_once_and_let_go_when_taken() {
    let mut db = db();
    let (bot, _) = db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let id = bot.bot_id;
    let kept = json!({"instructions": "new", "settings": {"rules": {}, "speed": null}});
    let answer = db.keep_configure("Bob", id, 7, &kept).unwrap();
    assert_eq!(
        answer,
        json!({"bot": "Bob", "bot_id": id, "running_turn": 7, "configure_pending": kept})
    );
    // Kept again as it is, it is said once.
    db.keep_configure("Bob", id, 7, &kept).unwrap();
    let told = |db: &Database, kind: &str| -> Vec<Value> {
        db.events_of_kinds(&[kind], 0, 256).unwrap()["events"]
            .as_array()
            .unwrap()
            .clone()
    };
    let said = |db: &Database| told(db, "configure_pending").len();
    assert_eq!(said(&db), 1);
    assert_eq!(
        db.inspect("Bob").unwrap().configure_pending,
        Some(kept.clone())
    );
    assert_eq!(db.configures_kept().unwrap(), ["Bob"]);
    // A change of rules alone taken while the turn runs lets go of the
    // older rules kept, and nothing else.
    db.taken_configure(id, true).unwrap();
    assert_eq!(
        db.kept_configure(id).unwrap(),
        Some(json!({"instructions": "new", "settings": {"speed": null}}))
    );
    db.taken_configure(id, false).unwrap();
    assert_eq!(db.kept_configure(id).unwrap(), None);
    assert!(db.configures_kept().unwrap().is_empty());
    // One that cannot be taken is let go, and said with why.
    db.keep_configure("Bob", id, 8, &kept).unwrap();
    db.configure_failed("Bob", &Error::with("provider_unavailable", "gone"))
        .unwrap();
    assert_eq!(db.kept_configure(id).unwrap(), None);
    let failed = told(&db, "configure_failed")[0]["data"].clone();
    assert_eq!(failed["code"], "provider_unavailable");
    assert_eq!(failed["configure_pending"], kept);
    // A trial's writes are undone, its answer kept.
    let set = db
        .trial(|db| db.set_instructions("Bob", Some(id), "tried"))
        .unwrap();
    assert!(set);
    assert_ne!(db.inspect("Bob").unwrap().instructions, "tried");
}

#[test]
fn schema_90_turns_become_messages_each_with_its_number() {
    let path = std::env::temp_dir().join(format!("agent-schema90-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let big = "b".repeat(5000);
    let (run, steers, attached, quoting, queued, withdrawn, held, forked) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for bot in ["Bob", "Carol", "Dave", "Gone"] {
            db.create(bot, Some("/synthetic"), binding()).unwrap();
        }
        // An attached note rides Bob's turn; three steers join it, one
        // long, one short, and one whose events retention will take.
        let attach = TurnOptions {
            delivery: Delivery::Attach,
            ..TurnOptions::default()
        };
        let attached = db
            .begin("Bob", "n", "fyi", true, &attach, allow_provider)
            .unwrap()
            .turn;
        let run = db
            .begin(
                "Bob",
                "r",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let mut steers = Vec::new();
        for (key, words) in [("s1", big.as_str()), ("s2", "small"), ("s3", "lost words")] {
            steers.push(
                db.begin("Bob", key, words, true, &steer, allow_provider)
                    .unwrap()
                    .turn,
            );
        }
        db.absorb(
            run,
            None,
            8 << 20,
            4096,
            ContextUsage::default(),
            false,
            true,
        )
        .unwrap();
        db.append(run, vec![assistant("done")], &[], None).unwrap();
        db.finish(run, None).unwrap();
        // Carol quotes the short steer while busy, so the rest wait in line.
        let quoting = db
            .begin(
                "Carol",
                "c",
                "see this",
                true,
                &TurnOptions {
                    quotes: vec![quote("Bob", steers[1], false)],
                    ..TurnOptions::default()
                },
                allow_provider,
            )
            .unwrap()
            .turn;
        let queued = (db.begin("Carol", "q", "later", true, &queue, allow_provider))
            .unwrap()
            .turn;
        let withdrawn = (db.begin("Carol", "w", "never", true, &queue, allow_provider))
            .unwrap()
            .turn;
        db.end_queued(withdrawn, &Error::new("cancelled")).unwrap();
        // Dave's message is held in line on a cause a person can fix.
        let held = (db.begin("Dave", "h", "held", false, &queue, allow_provider))
            .unwrap()
            .turn;
        let (_, ready) = db.next_ready().unwrap().unwrap();
        assert_eq!(ready, held);
        db.hold(held, &Error::new("provider_unavailable")).unwrap();
        // A fork outlives the bot it came from.
        converse(&mut db, "Gone", 1);
        db.fork("Gone", "Fork", Fork::default()).unwrap();
        db.delete_bot("Gone").unwrap();
        let forked = db.inspect("Fork").unwrap().head.unwrap();
        (
            run, steers, attached, quoting, queued, withdrawn, held, forked,
        )
    };
    // As schema 90 kept them, with the last steer's events pruned, and
    // Bob's turn ending in the millisecond it took that steer in, as a run
    // after it began: only the run going before the steer was sent took it.
    Connection::open(&path)
        .unwrap()
        .older(&format!(
            "DELETE FROM events WHERE (kind='steered' AND json_extract(data,'$.steer')={lost})
                OR (kind='turn_finished' AND turn={lost});
             UPDATE turns SET finished_ms=(SELECT finished_ms FROM turns WHERE id={lost})
                WHERE id={run};
             INSERT INTO turns(id,bot,request_id,prompt,status,started_ms,finished_ms,waiting)
                SELECT 900000,'Bob','next','next','completed',finished_ms,finished_ms,
                    json_object('call_id','w','handles',json_array('turn:Bob/{run}','proc:7'))
                FROM turns WHERE id={lost};",
            lost = steers[2]
        ))
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    let row = |id: i64| -> (String, Option<i64>, Option<i64>, String) {
        conn.query_row(
            "SELECT status,turn,node,text FROM messages WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    };
    // Every message Bob's turn took in names it, with the node holding its
    // words; the long one's words live only there.
    for id in [attached, run, steers[0], steers[1], steers[2]] {
        let (status, turn, node, _) = row(id);
        assert_eq!((status.as_str(), turn), ("taken", Some(run)), "{id}");
        let node = node.unwrap();
        let named: Option<i64> = conn
            .query_row("SELECT message FROM nodes WHERE id=?", [node], |r| r.get(0))
            .unwrap();
        assert_eq!(named, Some(id));
    }
    assert_eq!(row(steers[0]).3, "");
    assert_eq!(row(steers[1]).3, "small");
    // Those in line stay there, the first now at its head as Carol's turn
    // ended with the restart; one withdrawn ended there.
    assert_eq!(row(queued).0, "ready");
    assert_eq!(
        (row(withdrawn).0.as_str(), row(withdrawn).1),
        ("withdrawn", None)
    );
    assert_eq!(row(held).0, "ready");
    assert_eq!(held_rows(&db).len(), 1);
    // Only runs are turns, each its opening message's number.
    let turns: Vec<i64> = conn
        .prepare("SELECT id FROM turns WHERE bot='Bob' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(turns, [run, 900000]);
    // A parked wait names messages in the new form; processes keep theirs.
    let handles: String = conn
        .query_row(
            "SELECT json_type(waiting,'$.handles')||json_extract(waiting,'$.handles')
             FROM turns WHERE id=900000",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(handles, format!(r#"array["Bob/{run}","proc:7"]"#));
    // A quote names the message it copied, and copies just that one.
    let quotes: String = conn
        .query_row(
            "SELECT quotes FROM senders WHERE quotes IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        json!(serde_json::from_str::<Value>(&quotes).unwrap()[0]["message"]),
        json!(steers[1])
    );
    let started = db
        .begin(
            "Dave",
            "d",
            "pass it on",
            true,
            &TurnOptions {
                quotes: vec![quote("Bob", steers[2], false)],
                delivery: Delivery::Queue,
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap();
    assert_eq!(
        started.entry.unwrap()["data"]["quotes"][0]["message"],
        steers[2]
    );
    // The fork's history is whole without its source.
    assert!(read_item(&db, "Fork", forked).is_ok());
    // New numbers follow the old.
    assert!(started.turn > held && started.turn > quoting);
    drop(conn);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A turn's prompts read in the order it took its messages in, and each
/// answers what was said just before it was taken: an attached message
/// sent before a steer may be taken in after it.
#[test]
fn schema_90_names_a_pruned_message_s_node_only_where_its_words_are_clear() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema90-order-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let attach = TurnOptions {
        delivery: Delivery::Attach,
        ..TurnOptions::default()
    };
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let (run, attached, steered, twins) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        let run = db
            .begin(
                "Bob",
                "r",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        // The turn takes the steer before the message attached ahead of it,
        // then two steers with the same words together.
        let attached = (db.begin("Bob", "a", "by the way", true, &attach, allow_provider))
            .unwrap()
            .turn;
        let steered = (db.begin("Bob", "s", "stop", true, &steer, allow_provider))
            .unwrap()
            .turn;
        let usage = ContextUsage::default();
        db.append(run, vec![assistant("one")], &[], None).unwrap();
        db.absorb(run, None, 8 << 20, 4096, usage, false, false)
            .unwrap();
        db.append(run, vec![assistant("two")], &[], None).unwrap();
        db.absorb(run, None, 8 << 20, 4096, usage, false, true)
            .unwrap();
        let mut twins = Vec::new();
        for key in ["t1", "t2"] {
            twins.push(
                (db.begin("Bob", key, "again", true, &steer, allow_provider))
                    .unwrap()
                    .turn,
            );
        }
        db.append(run, vec![assistant("three")], &[], None).unwrap();
        db.absorb(run, None, 8 << 20, 4096, usage, false, true)
            .unwrap();
        db.append(run, vec![assistant("done")], &[], None).unwrap();
        db.finish(run, None).unwrap();
        (run, attached, steered, twins)
    };
    let node_of = |conn: &Connection, id: i64| -> Option<i64> {
        conn.query_row("SELECT node FROM messages WHERE id=?", [id], |r| r.get(0))
            .unwrap()
    };
    let before = Connection::open(&path).unwrap();
    let nodes: Vec<Option<i64>> = [attached, steered]
        .iter()
        .map(|id| node_of(&before, *id))
        .collect();
    assert!(nodes.iter().all(Option::is_some));
    // The steer's node comes before the attached message's.
    assert!(nodes[1] < nodes[0]);
    drop(before);
    // As schema 90 kept them, with every message's events pruned.
    Connection::open(&path)
        .unwrap()
        .older(&format!(
            "DELETE FROM events WHERE turn IN ({a},{s},{t1},{t2})
                OR json_extract(data,'$.steer') IN ({a},{s},{t1},{t2});",
            a = attached,
            s = steered,
            t1 = twins[0],
            t2 = twins[1]
        ))
        .unwrap();
    Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    // Each message whose words only one prompt has gets that prompt's node,
    // whatever order the turn took them in.
    assert_eq!(node_of(&conn, attached), nodes[0]);
    assert_eq!(node_of(&conn, steered), nodes[1]);
    // Two with the same words could be either: neither is named.
    for twin in &twins {
        let (status, turn): (String, Option<i64>) = conn
            .query_row("SELECT status,turn FROM messages WHERE id=?", [twin], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((status.as_str(), turn), ("taken", Some(run)));
        assert_eq!(node_of(&conn, *twin), None);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn prompts_follow_the_order_a_turn_took_its_messages_in() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let run = db
        .begin(
            "Bob",
            "r",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let attach = TurnOptions {
        delivery: Delivery::Attach,
        ..TurnOptions::default()
    };
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let attached = (db.begin("Bob", "a", "by the way", true, &attach, allow_provider))
        .unwrap()
        .turn;
    let steered = (db.begin("Bob", "s", "stop", true, &steer, allow_provider))
        .unwrap()
        .turn;
    assert!(attached < steered);
    db.append(run, vec![assistant("before the steer")], &[], None)
        .unwrap();
    // A call ending with no tools takes the steer alone; the attached
    // message waits for the next call.
    let usage = ContextUsage::default();
    db.absorb(run, None, 8 << 20, 4096, usage, false, false)
        .unwrap();
    db.append(run, vec![assistant("stopping")], &[], None)
        .unwrap();
    db.absorb(run, None, 8 << 20, 4096, usage, false, true)
        .unwrap();
    db.append(run, vec![assistant("done")], &[], None).unwrap();
    db.finish(run, None).unwrap();
    let read = db.prompts("Bob", run, 64 * 1024).unwrap();
    let read = read["prompts"].as_array().unwrap();
    let words: Vec<&str> = read.iter().map(|p| p["text"].as_str().unwrap()).collect();
    assert_eq!(words, ["work", "stop", "by the way"]);
    assert_eq!(read[1]["reply"]["text"], "before the steer");
    assert_eq!(read[2]["reply"]["text"], "stopping");
}

/// A gated call a message lifted waits on past its turn, as a background
/// command: listed with its handle, kept when the turn ends, and its
/// verdict, given later, runs it or ends it, telling the bot at rest.
#[test]
fn a_lifted_call_waits_on_past_its_turn_and_its_verdict_runs_or_ends_it() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (first, s1) = shell_call("fc_1", "s1", "true");
    let (second, s2) = shell_call("fc_2", "s2", "ls");
    let (third, s3) = shell_call("fc_3", "s3", "pwd");
    db.append(
        turn,
        vec![first, second, third],
        &[s1.clone(), s2.clone(), s3.clone()],
        None,
    )
    .unwrap();
    let now = epoch_now();
    // A reviewer serves the first call's gate; no one serves the others',
    // which wait on a person.
    let reviewer = ["manual".to_owned()];
    let (p1, lapse) = db
        .lift(turn, "s1", Some(&s1), None, &reviewer, now)
        .unwrap()
        .unwrap();
    // No gate runs it out, so nothing goes on the schedule.
    assert_eq!(lapse, None);
    let (p2, _) = db
        .lift(turn, "s2", Some(&s2), None, &[], now)
        .unwrap()
        .unwrap();
    let (p3, _) = db
        .lift(turn, "s3", Some(&s3), None, &[], now)
        .unwrap()
        .unwrap();
    // Each call is answered with its handle, so the round is closed and
    // the turn can end.
    let events = db.events("Bob", 0, 256).unwrap()["events"].clone();
    let lifted: Vec<&Value> = (events.as_array().unwrap().iter())
        .filter(|e| e["event"] == "call_lifted")
        .collect();
    assert_eq!(lifted.len(), 3);
    assert_eq!(lifted[0]["data"]["waits_for"], "approval");
    assert_eq!(lifted[0]["data"]["handle"], format!("proc:{p1}"));
    // Each says who holds it, as a waiting turn's status does, and so does
    // the result that answers its call.
    let holders: Vec<&Value> = lifted.iter().map(|e| &e["data"]["holder"]).collect();
    assert_eq!(
        holders,
        [&json!("reviewer"), &json!("person"), &json!("person")]
    );
    let items = stored(&mut db, "Bob");
    let answered = |call: &str| -> Value {
        let output = (items.iter())
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
            .unwrap();
        serde_json::from_str(output["output"].as_str().unwrap()).unwrap()
    };
    assert_eq!(
        answered("s1"),
        json!({"handle":format!("proc:{p1}"),"background":true,"steered":true,
            "waits_for":"approval","holder":"reviewer"})
    );
    assert_eq!(answered("s2")["holder"], "person");
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    // Both still wait, listed for the bot with their handles.
    let listed = db.approvals(Some("Bob"), None, 0, None, 64).unwrap();
    let handles: Vec<&Value> = (listed["approvals"].as_array().unwrap().iter())
        .map(|call| &call["handle"])
        .collect();
    assert_eq!(
        handles,
        [p1, p2, p3]
            .map(|p| json!(format!("proc:{p}")))
            .iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(db.lifted_waiting().unwrap().len(), 3);
    // Waiting, none runs anything: the daemon may exit idle.
    assert_eq!(db.running_processes().unwrap(), 0);
    assert_eq!(
        db.process_result(p1).unwrap().map(|(status, _)| status),
        Some("running".into())
    );
    // Undecided, each waits on with no time of its own.
    assert!(matches!(
        db.lifted_check(p1, now, false).unwrap(),
        Lifted::Waiting(None)
    ));
    // The bot's model and effort change after the turn: the call runs at
    // its turn's.
    let was = db.inspect("Bob").unwrap();
    let ran_at = (
        format!("{}/{}", was.provider, was.model),
        was.effort.clone(),
    );
    assert!(
        db.set_model("Bob", None, &was.provider, "other-model", Some("high"))
            .unwrap()
    );
    // Allowed past its turn: run as its command, unless the daemon holds
    // work back.
    assert_eq!(allow(&mut db, turn, "s1").unwrap().lifted, Some(p1));
    assert!(matches!(
        db.lifted_check(p1, now, true).unwrap(),
        Lifted::Waiting(None)
    ));
    let Lifted::Run(run) = db.lifted_check(p1, now, false).unwrap() else {
        panic!("an allowed call did not run");
    };
    // Run, it is a command that runs.
    assert_eq!(db.running_processes().unwrap(), 1);
    assert_eq!(
        (
            run.process,
            run.turn,
            run.call.call_id.as_str(),
            run.call.arguments.as_str()
        ),
        (p1, turn, "s1", s1.arguments.as_str())
    );
    assert_eq!(run.workspace.as_deref(), Some("/synthetic"));
    assert_eq!((run.model.clone(), run.effort.clone()), ran_at);
    assert!(matches!(
        db.lifted_check(p1, now, false).unwrap(),
        Lifted::Gone
    ));
    // Denied: its command ends so, and the bot at rest is told.
    let denied = db
        .answer(Decision {
            bot: "Bob",
            turn,
            call_id: "s2",
            request: 1,
            tag: None,
            allow: false,
            unreviewed: false,
            reason: Some("not now"),
            by: Some("test"),
            leased: false,
        })
        .unwrap();
    assert_eq!(denied.lifted, Some(p2));
    let Lifted::Ended { result, ready, .. } = db.lifted_check(p2, now, false).unwrap() else {
        panic!("a denied call did not end");
    };
    assert_eq!(
        result,
        json!({"error":"approval_denied","detail":"not now"})
    );
    assert!(ready);
    assert_eq!(
        db.process_result(p2).unwrap(),
        Some(("finished".into(), Some(result.clone())))
    );
    let told = messages_page(&db, "Bob", 0, None, 16, false, false).unwrap();
    let prompts: Vec<&str> = (told["messages"].as_array().unwrap().iter())
        .filter_map(|t| t["prompt_preview"].as_str())
        .collect();
    assert!(
        prompts
            .iter()
            .any(|p| p.contains(&format!("proc:{p2}")) && p.contains("approval_denied")),
        "{prompts:?}"
    );
    // Its agent withdraws one past its turn: it never runs, and a verdict
    // after finds nothing to decide.
    let Some(Lifted::Ended {
        result: withdrawn, ..
    }) = db.lifted_stop("Bob", p3).unwrap()
    else {
        panic!("a waiting call was not withdrawn");
    };
    assert_eq!(withdrawn["error"], "stopped");
    assert_eq!(withdrawn["ran"], false);
    assert!(allow(&mut db, turn, "s3").is_err());
    assert!(db.lifted_waiting().unwrap().is_empty());
    // The run's end is its command's, and its row in the trail ends too,
    // failed as whoever ran it said, though no field of its result says so.
    db.process_finish(
        p1,
        &json!({"url":"https://example.test/","status":404,"text":"gone"}),
        true,
        &[],
        &[],
    )
    .unwrap();
    // Its bot at rest is told it ended with its tool's own fields, as its
    // turn would have read them.
    db.tell_finished("Bob").unwrap();
    let told = messages_page(&db, "Bob", 0, None, 16, false, false).unwrap();
    let prompts: Vec<&str> = (told["messages"].as_array().unwrap().iter())
        .filter_map(|t| t["prompt_preview"].as_str())
        .collect();
    assert!(
        prompts
            .iter()
            .any(|p| p.contains(&format!("proc:{p1}")) && p.contains("gone")),
        "{prompts:?}"
    );
    assert!(db.lifted_waiting().unwrap().is_empty());
    assert_eq!(
        db.approvals(Some("Bob"), None, 0, None, 64).unwrap()["approvals"],
        json!([])
    );
    let trail = db
        .audit(&agent_runtime::store::audit::Query::default())
        .unwrap();
    let outcomes: Vec<(&str, &str)> = (trail["rows"].as_array().unwrap().iter())
        .map(|row| {
            (
                row["call_id"].as_str().unwrap(),
                row["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(outcomes.contains(&("s1", "failed")), "{outcomes:?}");
    assert!(outcomes.contains(&("s2", "denied")), "{outcomes:?}");
}

/// A verdict on a call a message lifted leaves a later turn's denial
/// counts as they are: they are that turn's.
#[test]
fn a_lifted_calls_verdict_leaves_a_later_turns_denials_be() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (first, s1) = shell_call("fc_1", "s1", "true");
    let (second, s2) = shell_call("fc_2", "s2", "ls");
    db.append(turn, vec![first, second], &[s1.clone(), s2.clone()], None)
        .unwrap();
    let now = epoch_now();
    let (p1, _) = db
        .lift(turn, "s1", Some(&s1), None, &[], now)
        .unwrap()
        .unwrap();
    let (p2, _) = db
        .lift(turn, "s2", Some(&s2), None, &[], now)
        .unwrap()
        .unwrap();
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    // A later turn has a denial of its own under the same gate.
    let later = db
        .begin(
            "Bob",
            "later",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let (item, n1) = shell_call("fc_n", "n1", "pwd");
    db.append(later, vec![item], std::slice::from_ref(&n1), None)
        .unwrap();
    let deny = |db: &mut Database, turn: i64, call_id: &str| {
        db.answer(Decision {
            bot: "Bob",
            turn,
            call_id,
            request: 1,
            tag: None,
            allow: false,
            unreviewed: false,
            reason: Some("no"),
            by: Some("test"),
            leased: false,
        })
        .unwrap()
    };
    deny(&mut db, later, "n1");
    assert!(matches!(
        db.approval_start(later, &n1, false, 0).unwrap(),
        Gated::Denied
    ));
    let counts = |db: &Database| {
        let denials = db.inspect("Bob").unwrap().denials;
        let manual = &denials["manual"];
        (manual.turn, manual.in_row, manual.window.count_ones())
    };
    assert_eq!(counts(&db), (later, 1, 1));
    // The earlier turn's lifted calls, allowed and denied: the later
    // turn's counts stand.
    assert!(allow(&mut db, turn, "s1").unwrap().lifted.is_some());
    assert!(matches!(
        db.lifted_check(p1, now, false).unwrap(),
        Lifted::Run(_)
    ));
    assert_eq!(counts(&db), (later, 1, 1));
    deny(&mut db, turn, "s2");
    assert!(matches!(
        db.lifted_check(p2, now, false).unwrap(),
        Lifted::Ended { .. }
    ));
    assert_eq!(counts(&db), (later, 1, 1));
}

/// A lifted call that runs as its command when the daemon stops is cut off
/// with it: its command is lost, and its row in the trail says it was
/// interrupted.
#[test]
fn a_lifted_call_running_when_the_daemon_stops_is_interrupted_in_the_trail() {
    let path = std::env::temp_dir().join(format!("agent-lifted-cut-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let p1 = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let turn = gated_turn(&mut db, None);
        let (first, s1) = shell_call("fc_1", "s1", "sleep 60");
        db.append(turn, vec![first], std::slice::from_ref(&s1), None)
            .unwrap();
        let now = epoch_now();
        let (p1, _) = db
            .lift(turn, "s1", Some(&s1), None, &[], now)
            .unwrap()
            .unwrap();
        db.append(turn, vec![assistant("done")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
        allow(&mut db, turn, "s1").unwrap();
        let Lifted::Run(_) = db.lifted_check(p1, now, false).unwrap() else {
            panic!("an allowed call did not run");
        };
        assert_eq!(trail(&db)[0]["outcome"], "unknown");
        p1
    };
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.process_result(p1).unwrap().map(|(status, _)| status),
        Some("lost".into())
    );
    let rows = trail(&db);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (&rows[0]["call_id"], &rows[0]["outcome"]),
        (&json!("s1"), &json!("interrupted"))
    );
    assert!(rows[0]["ms"].as_i64().is_some_and(|ms| ms >= 0));
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// A call its client answers that a message lifted keeps waiting for that
/// answer past its turn: listed for its client, answered into its command,
/// or stopped by its agent; and across a restart it still waits.
#[test]
fn a_lifted_answered_call_takes_its_answer_or_is_stopped_and_outlives_a_restart() {
    let path = std::env::temp_dir().join(format!("agent-lifted-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let (turn, p1, p2, p3) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create(
            "Lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
        let turn = db
            .begin(
                "Lead",
                "request",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let calls: Vec<ToolCall> = (1..=3)
            .map(|n| ToolCall {
                name: "start".into(),
                call_id: format!("c{n}"),
                arguments: "{}".into(),
                custom: false,
                links: Default::default(),
            })
            .collect();
        db.append(turn, vec![], &calls, None).unwrap();
        for call in &calls {
            db.tool_start(turn, call, false, false).unwrap();
        }
        let now = epoch_now();
        // Each yielded by its client: no step of them waits on a gate, so
        // a message would leave them running.
        assert!(db.lift(turn, "c1", None, None, &[], now).unwrap().is_none());
        let so_far = result("starting");
        let (p1, _) = (db.lift(turn, "c1", None, Some(&so_far), &[], now))
            .unwrap()
            .unwrap();
        let (p2, _) = (db.lift(turn, "c2", None, Some(&so_far), &[], now))
            .unwrap()
            .unwrap();
        let (p3, _) = (db.lift(turn, "c3", None, Some(&so_far), &[], now))
            .unwrap()
            .unwrap();
        db.append(turn, vec![assistant("done")], &[], None).unwrap();
        db.finish(turn, None).unwrap();
        (turn, p1, p2, p3)
    };
    // Reopened, as a restart does: the lifted calls still wait.
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.process_result(p1).unwrap().map(|(status, _)| status),
        Some("running".into())
    );
    let listed = db.tool_calls("sonny", 0, 10).unwrap();
    let ids: Vec<&str> = (listed["calls"].as_array().unwrap().iter())
        .filter_map(|call| call["call_id"].as_str())
        .collect();
    assert_eq!(ids, ["c1", "c2", "c3"]);
    let now = epoch_now();
    db.take_call("Lead", turn, "c1", now).unwrap();
    let answered = db
        .answer_call("Lead", turn, "c1", result("{\"started\":true}"), now)
        .unwrap();
    assert_eq!(answered.lifted, Some(p1));
    let Lifted::Ended { result: ended, .. } = db.lifted_check(p1, now, false).unwrap() else {
        panic!("an answered call did not end");
    };
    assert_eq!(ended, json!({"answer":"{\"started\":true}"}));
    // Its agent stops the other, never answered.
    let Some(Lifted::Ended {
        result: stopped, ..
    }) = db.lifted_stop("Lead", p2).unwrap()
    else {
        panic!("a waiting call was not stopped");
    };
    assert_eq!(stopped["error"], "stopped");
    // Its client may run it without taking it first: it may have run.
    assert_eq!(stopped["ran"], true);
    let Err(late) = db.answer_call("Lead", turn, "c2", result("late"), now) else {
        panic!("a stopped call took an answer");
    };
    assert_eq!(late.code, "stale_turn");
    // So may one its client took.
    db.take_call("Lead", turn, "c3", now).unwrap();
    let Some(Lifted::Ended { result: taken, .. }) = db.lifted_stop("Lead", p3).unwrap() else {
        panic!("a taken call was not stopped");
    };
    assert_eq!(taken["ran"], true);
    // The answered call's row ends with its answer; the stopped ones' rows
    // say they were cut off.
    let ends: Vec<(Value, Value)> = (trail(&db).iter())
        .map(|row| (row["call_id"].clone(), row["outcome"].clone()))
        .collect();
    assert_eq!(
        ends,
        [
            (json!("c3"), json!("interrupted")),
            (json!("c2"), json!("interrupted")),
            (json!("c1"), json!("completed")),
        ]
    );
    assert!(db.lifted_stop("Lead", p1).unwrap().is_none());
    assert!(db.lifted_waiting().unwrap().is_empty());
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// A lifted answered call stays its client's past its turn: a message lifts
/// it only while a step of it waits on a gate, its time goes on the
/// schedule once that step is decided, a step its client asks for is listed for
/// its bot, a prune of its turn leaves it listed and answerable, and its
/// answer ends its row in the audit trail.
#[test]
fn a_lifted_answered_call_keeps_its_time_steps_listing_and_audit_row() {
    let mut db = db();
    let run = Declared {
        name: "run".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: Some(600_000),
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let gate = Gate {
        tag: "manual".into(),
        tools: vec!["run".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![run.clone()]).unwrap()),
            sets: None,
            select: None,
            gate: Some(&gate),
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "run".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    let now = epoch_now();
    // Running, no step of it at a gate: a message leaves it alone.
    assert!(db.lift(turn, "c1", None, None, &[], now).unwrap().is_none());
    // A step asked for while its turn still runs waits on its gate, which
    // a message lifts the call for, and is listed under its call's handle.
    use agent_runtime::store::Step;
    let Step::Pending { .. } = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "0",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            now,
        )
        .unwrap()
        .step
    else {
        panic!("a gated step was decided at once");
    };
    let (process, lapse) = db.lift(turn, "c1", None, None, &[], now).unwrap().unwrap();
    // No time while its step waits on the gate.
    assert_eq!(lapse, None);
    let running = db.approvals(Some("Lead"), None, 0, None, 64).unwrap();
    assert_eq!(running["approvals"][0]["call_id"], "c1/0", "{running}");
    assert_eq!(
        running["approvals"][0]["handle"],
        format!("proc:{process}").as_str(),
        "{running}"
    );
    let every = db.approvals(None, None, 0, None, 64).unwrap();
    assert_eq!(
        every["approvals"][0]["handle"],
        format!("proc:{process}").as_str(),
        "{every}"
    );
    db.answer(Decision {
        bot: "Lead",
        turn,
        call_id: "c1/0",
        request: 1,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    // Let through, the step leaves the gate: the call's time runs again,
    // on the schedule.
    db.step_check("Lead", turn, "c1/0", now, false).unwrap();
    let Lifted::Waiting(Some(lapse)) = db.lifted_check(process, now, false).unwrap() else {
        panic!("a lifted call with a time of its own was not scheduled");
    };
    assert!(lapse > now && lapse <= now + 600_000, "{lapse} {now}");
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    // A step its client asks for past the turn waits for the bot's gate,
    // listed for the bot.
    let Step::Pending { .. } = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            now,
        )
        .unwrap()
        .step
    else {
        panic!("a gated step was decided at once");
    };
    let listed = db.approvals(Some("Lead"), None, 0, None, 64).unwrap();
    let steps: Vec<&str> = (listed["approvals"].as_array().unwrap().iter())
        .filter_map(|call| call["call_id"].as_str())
        .collect();
    assert_eq!(steps, ["c1/1"], "{listed}");
    // Under its call's handle, by bot and by tag alike.
    let handle = format!("proc:{process}");
    assert_eq!(
        listed["approvals"][0]["handle"],
        handle.as_str(),
        "{listed}"
    );
    let tagged = db.approvals(None, Some("manual"), 0, None, 64).unwrap();
    assert_eq!(
        tagged["approvals"][0]["handle"],
        handle.as_str(),
        "{tagged}"
    );
    let every = db.approvals(None, None, 0, None, 64).unwrap();
    assert_eq!(every["approvals"][0]["handle"], handle.as_str(), "{every}");
    // Another bot's listing reads none of it.
    db.create("Other", Some("/synthetic"), binding()).unwrap();
    let other = db.approvals(Some("Other"), None, 0, None, 64).unwrap();
    assert_eq!(other["approvals"], json!([]), "{other}");
    // And it takes its verdict.
    db.answer(Decision {
        bot: "Lead",
        turn,
        call_id: "c1/1",
        request: 1,
        tag: None,
        allow: true,
        unreviewed: false,
        reason: None,
        by: Some("test"),
        leased: false,
    })
    .unwrap();
    assert_eq!(
        db.approvals(Some("Lead"), None, 0, None, 64).unwrap()["approvals"],
        json!([])
    );
    // Later turns push it past what is kept; a prune keeps its call.
    for n in 0..2 {
        let later = db
            .begin(
                "Lead",
                &format!("later-{n}"),
                "later",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(later, vec![assistant("ok")], &[], None).unwrap();
        db.finish(later, None).unwrap();
    }
    db.prune("Lead", 1).unwrap();
    let calls = db.tool_calls("sonny", 0, 10).unwrap();
    let listed: Vec<&str> = (calls["calls"].as_array().unwrap().iter())
        .filter_map(|call| call["call_id"].as_str())
        .collect();
    assert_eq!(listed, ["c1"]);
    db.take_call("Lead", turn, "c1", now).unwrap();
    // Answered with a picture: the picture stays with the words, for a
    // wait on the handle to hand over.
    let photo = noise(64);
    let answer = Outcome {
        parts: vec![agent_runtime::codec::Part::Image(photo.clone())],
        ..result("{\"ran\":true}")
    };
    let answered = db.answer_call("Lead", turn, "c1", answer, now).unwrap();
    assert_eq!(answered.lifted, Some(process));
    let Lifted::Ended { result: ended, .. } = db.lifted_check(process, now, false).unwrap() else {
        panic!("an answered call did not end");
    };
    assert_eq!(ended["answer"], "{\"ran\":true}");
    let parts: Vec<agent_runtime::codec::Part> =
        serde_json::from_value(ended["parts"].clone()).unwrap();
    assert_eq!(parts, [agent_runtime::codec::Part::Image(photo)]);
    let trail = db
        .audit(&agent_runtime::store::audit::Query::default())
        .unwrap();
    let row = (trail["rows"].as_array().unwrap().iter())
        .find(|row| row["call_id"] == "c1" && row["step"].is_null())
        .unwrap_or_else(|| panic!("{trail}"));
    assert_eq!(row["outcome"], "completed", "{row}");
}

/// A message for a turn parked on a verdict wakes it, to lift the call;
/// one that cannot join the turn leaves it parked.
#[test]
fn a_message_for_the_turn_wakes_a_verdict_park() {
    let mut db = db();
    let turn = gated_turn(&mut db, None);
    let (item, call) = shell_call("fc_1", "s1", "true");
    db.append(turn, vec![item], std::slice::from_ref(&call), None)
        .unwrap();
    let now = epoch_now();
    assert!(
        db.suspend_approval(turn, std::slice::from_ref(&call), now, None, None, &[])
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        db.wake("Bob", turn, false).unwrap(),
        Wake::Later(None)
    ));
    assert_eq!(db.steered_park("Bob").unwrap(), None);
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let sent = db
        .begin("Bob", "steer", "stop that", true, &steer, allow_provider)
        .unwrap();
    assert_eq!(db.steered_park("Bob").unwrap(), Some((turn, sent.turn)));
    assert!(matches!(db.wake("Bob", turn, false).unwrap(), Wake::Resume));
}

#[test]
fn retention_keeps_the_ending_of_the_message_it_ends() {
    let mut db = db();
    let mut kept = binding();
    kept.settings.keep_turns = Some(1);
    db.create("Bob", Some("/synthetic"), kept).unwrap();
    // A note for another folder waits through turns that cannot take it.
    let elsewhere = TurnOptions {
        delivery: Delivery::Attach,
        workspace: Some("/elsewhere".into()),
        ..TurnOptions::default()
    };
    let note = db
        .begin("Bob", "n", "fyi", true, &elsewhere, allow_provider)
        .unwrap()
        .turn;
    converse(&mut db, "Bob", 2);
    let status = |db: &Database| -> Value {
        messages_page(db, "Bob", 0, None, 16, false, false).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["message"] == note)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status(&db), "attached");
    // Withdrawn, its ending is still there to publish.
    db.end_queued(note, &Error::new("cancelled")).unwrap();
    db.retain("Bob", Some(note)).unwrap();
    let ended = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["message"] == note && e["event"] == "message_ended");
    assert!(ended, "the ending of the message being ended stays");
    // A later pass takes it with the turns before the ones kept.
    db.retain("Bob", None).unwrap();
    let left = db.events("Bob", 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["message"] == note);
    assert!(!left);
}

#[test]
fn running_commands_are_listed_and_a_detached_one_outlives_a_restart() {
    let path = std::env::temp_dir().join(format!(
        "agent-processes-listed-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let detached = agent_runtime::tools::Detached {
        pid: 4242,
        since: Some(77),
    };
    let (background, terminal, service, ended) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("shop.lead", Some("/synthetic"), binding())
            .unwrap();
        db.create("other", Some("/synthetic"), binding()).unwrap();
        let begin = |db: &mut Database, bot: &str| {
            db.begin(
                bot,
                "r1",
                "work",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn
        };
        let turn = begin(&mut db, "shop.lead");
        let background = db
            .process_start(turn, "shell-1", ProcessKind::Background, "cargo build")
            .unwrap();
        let terminal = db
            .process_start(turn, "tty-1", ProcessKind::Terminal, "python3")
            .unwrap();
        // A command longer than a row keeps is listed by its start.
        let long = format!("npm run dev {}", "x".repeat(4096));
        let service = db
            .process_start(turn, "detach-1", ProcessKind::Detached, &long)
            .unwrap();
        db.process_detached(service, detached, true, "").unwrap();
        // One that ended is not listed, nor one that never recorded its
        // start, which a restart loses.
        let ended = db
            .process_start(turn, "shell-2", ProcessKind::Background, "true")
            .unwrap();
        db.process_finish(ended, &json!({"exit_code":0}), false, &[], &[])
            .unwrap();
        let other = begin(&mut db, "other");
        db.process_start(other, "detach-2", ProcessKind::Detached, "sleep 9")
            .unwrap();
        let listed = db.processes(Some("shop.*"), None).unwrap().processes;
        let handles: Vec<&str> = listed
            .iter()
            .map(|row| row["handle"].as_str().unwrap())
            .collect();
        assert_eq!(
            handles,
            [
                format!("proc:{background}"),
                format!("proc:{terminal}"),
                format!("proc:{service}")
            ]
        );
        assert_eq!(listed[0]["kind"], "background");
        assert_eq!(listed[0]["command"], "cargo build");
        assert_eq!(listed[0]["bot"], "shop.lead");
        assert!(listed[0]["started_ms"].as_i64().unwrap() > 0);
        assert_eq!(listed[0]["pid"], Value::Null);
        assert_eq!(listed[1]["kind"], "terminal");
        assert_eq!(listed[2]["kind"], "detached");
        assert_eq!(listed[2]["pid"], 4242);
        assert_eq!(listed[2]["command"].as_str().unwrap().len(), 512);
        assert_eq!(db.processes(None, None).unwrap().processes.len(), 4);
        assert_eq!(
            db.processes(Some("nobody"), None).unwrap().processes.len(),
            0
        );
        // Pages follow on from a handle, by bot, oldest first.
        let page = db.processes(None, Some(("shop.lead", terminal))).unwrap();
        let rest: Vec<&str> = (page.processes.iter())
            .map(|row| row["bot"].as_str().unwrap())
            .collect();
        assert_eq!(rest, ["shop.lead"], "{page:?}");
        assert!(page.next_after.is_none());
        // The cursor places the page without its row, which may be gone.
        let gone = db.processes(None, Some(("shop.lead", 999_999))).unwrap();
        assert_eq!(gone.processes.len(), 0, "{gone:?}");
        let gone = db.processes(None, Some(("other", 999_999))).unwrap();
        assert_eq!(gone.processes.len(), 3, "{gone:?}");
        // A call a message lifted is listed as waiting until it runs, and
        // then as what it runs, from when it started.
        let raw = Connection::open(&path).unwrap();
        raw.execute(
            "INSERT INTO processes(turn,bot,call_id,status,call) VALUES (?1,'other','lift-1','running',?2)",
            rusqlite::params![
                other,
                json!({"call_id":"lift-1","name":"shell","arguments":"{\"command\":\"make\"}"}).to_string()
            ],
        )
        .unwrap();
        let lifted = raw.last_insert_rowid();
        drop(raw);
        let row = |db: &Database| {
            db.processes(Some("other"), None)
                .unwrap()
                .processes
                .into_iter()
                .find(|row| row["handle"] == format!("proc:{lifted}"))
                .unwrap()
        };
        assert_eq!(
            (row(&db)["kind"].clone(), row(&db)["command"].clone()),
            (json!("call"), json!("make"))
        );
        assert_eq!(row(&db)["started_ms"], Value::Null);
        db.process_running_as(lifted, ProcessKind::Background, "make")
            .unwrap();
        assert_eq!(row(&db)["kind"], "background");
        assert!(row(&db)["started_ms"].as_i64().unwrap() > 0);
        db.process_finish(lifted, &json!({"exit_code":0}), false, &[], &[])
            .unwrap();
        // A fleet past a page is listed a page at a time, every row once.
        for call in 0..agent_runtime::store::PROCESSES_PAGE {
            db.process_start(
                other,
                &format!("many-{call}"),
                ProcessKind::Background,
                "sleep 9",
            )
            .unwrap();
        }
        let first = db.processes(None, None).unwrap();
        assert_eq!(
            first.processes.len() as i64,
            agent_runtime::store::PROCESSES_PAGE
        );
        let after = first.next_after.clone().unwrap();
        let last = first.processes.last().unwrap();
        assert_eq!(after, json!({"bot": last["bot"], "handle": last["handle"]}));
        let id: i64 = after["handle"].as_str().unwrap()["proc:".len()..]
            .parse()
            .unwrap();
        // The row the cursor names ends and goes before the next page.
        db.process_finish(id, &json!({"exit_code":0}), false, &[], &[])
            .unwrap();
        let second = db
            .processes(None, Some((after["bot"].as_str().unwrap(), id)))
            .unwrap();
        assert!(second.next_after.is_none());
        assert_eq!(
            first.processes.len() + second.processes.len(),
            4 + agent_runtime::store::PROCESSES_PAGE as usize
        );
        (background, terminal, service, ended)
    };
    // The daemon stopped: its background command and terminal went with
    // it, the detached command did not, and the next daemon finds it.
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let listed = db.processes(None, None).unwrap().processes;
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["handle"], format!("proc:{service}"));
    let rows = db.detached_running().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].id, rows[0].bot.as_str(), rows[0].call_id.as_str()),
        (service, "shop.lead", "detach-1")
    );
    assert_eq!((rows[0].detached, rows[0].sandboxed), (detached, true));
    assert_eq!(
        db.process_result(background).unwrap().unwrap().0,
        "lost",
        "{terminal} {ended}"
    );
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn an_answered_call_s_end_is_told_once_its_group_commits() {
    let mut db = db();
    let start = Declared {
        name: "start".into(),
        description: "Start.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: None,
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    for bot in ["Lead", "Halted"] {
        db.create(
            bot,
            Some("/synthetic"),
            Binding {
                declared: Some(&ToolList::new(vec![start.clone()]).unwrap()),
                sets: None,
                select: None,
                ..binding()
            },
        )
        .unwrap();
    }
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = (1..=3)
        .map(|n| ToolCall {
            name: "start".into(),
            call_id: format!("c{n}"),
            arguments: "{}".into(),
            custom: false,
            links: Default::default(),
        })
        .collect();
    db.append(turn, vec![], &calls, None).unwrap();
    let mut expires = 0;
    for call in &calls {
        expires = db.tool_start(turn, call, false, false).unwrap()["data"]["expires_ms"]
            .as_u64()
            .unwrap();
    }
    // Another bot's turn waits on its answered call too.
    let halted = db
        .begin(
            "Halted",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(halted, vec![], &calls[..1], None).unwrap();
    db.tool_start(halted, &calls[0], false, false).unwrap();
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = told.clone();
    db.on_call_end(Box::new(move |turn, call_id| {
        sink.lock().unwrap().push((turn, call_id))
    }));
    let heard = |db: &mut Database| {
        db.tell_calls_ended();
        std::mem::take(&mut *told.lock().unwrap())
    };
    // An answer held for the running turn ends its call, told only once
    // the group that held it commits; a group that did not, told nothing.
    db.begin_group().unwrap();
    db.answer_call("Lead", turn, "c2", result("started"), 0)
        .unwrap();
    assert_eq!(told.lock().unwrap().len(), 0, "told before the commit");
    db.abandon_group().unwrap();
    assert_eq!(heard(&mut db), vec![]);
    db.begin_group().unwrap();
    db.answer_call("Lead", turn, "c1", result("started"), 0)
        .unwrap();
    db.commit_group().unwrap();
    assert_eq!(heard(&mut db), vec![(turn, "c1".to_owned())]);
    // Taken by the turn, it is told again: either may come first.
    let taken = db.answer_take(turn, "c1", 0).unwrap();
    assert!(matches!(taken, agent_runtime::store::CallAnswer::Given(_)));
    assert_eq!(heard(&mut db), vec![(turn, "c1".to_owned())]);
    // Still waiting, nothing ends; an answer refused ends nothing either.
    let pending = db.answer_take(turn, "c2", 0).unwrap();
    assert!(matches!(
        pending,
        agent_runtime::store::CallAnswer::Pending { .. }
    ));
    assert!(
        db.answer_call("Lead", turn, "c3", result("late"), expires)
            .is_err()
    );
    assert_eq!(heard(&mut db), vec![]);
    // The turn's end ends every call it leaves unanswered.
    db.finish(turn, Some(&Error::new("cancelled"))).unwrap();
    let mut ended = heard(&mut db);
    ended.retain(|(_, call)| call != "c1");
    ended.sort();
    assert_eq!(
        ended,
        vec![(turn, "c2".to_owned()), (turn, "c3".to_owned())]
    );
    // A pause keeps the call a client answers: the turn waits on for
    // its answer, as it would once parked on it.
    let parked = db
        .suspend_halted(halted, Halt::Pause, (0, 0, 0), None, (false, None, None))
        .unwrap();
    assert!(matches!(parked, agent_runtime::store::Halted::Kept(..)));
    assert_eq!(heard(&mut db), vec![]);
    let waiting = (db.waiting_turns().unwrap().into_iter())
        .find(|w| w.turn == halted)
        .unwrap();
    assert_eq!(
        (waiting.call_id.as_str(), waiting.answer.is_some()),
        ("c1", true)
    );
}

#[test]
fn close_all_closes_names_or_a_patterns_quiet_bots_the_asker_made() {
    use agent_runtime::store::Closing;
    let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
    let lead = db
        .create("shop.lead", Some("/synthetic"), binding())
        .unwrap()
        .0;
    for name in ["shop.fix", "shop.look", "shop.busy"] {
        let made = Binding {
            created_by: Some("shop.lead"),
            created_by_id: Some(lead.bot_id),
            ..binding()
        };
        db.create(name, Some("/synthetic"), made).unwrap();
    }
    db.create("shop.other", Some("/synthetic"), binding())
        .unwrap();
    let turn = |db: &mut Database, bot: &str, id: &str| {
        db.begin(
            bot,
            id,
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    let ran = turn(&mut db, "shop.look", "r1");
    db.finish(ran, None).unwrap();
    let busy = turn(&mut db, "shop.busy", "r1");
    let bots = |answer: &Value, key: &str| -> Vec<String> {
        answer[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["bot"].as_str().unwrap().to_owned())
            .collect()
    };
    let pattern = |no_turn_since_ms, after, limit| Closing::Pattern {
        pattern: "shop.*",
        no_turn_since_ms,
        after,
        limit,
    };
    // No turn since long ago: only those that never ran, of the lead's, the
    // lead itself left open, as a selector never closes the asker; the one
    // it did not make refused.
    let answer = db
        .close_all(&pattern(Some(1), "", 64), Some(lead.bot_id), 1_000)
        .unwrap();
    assert_eq!(bots(&answer, "closed"), ["shop.fix"]);
    assert_eq!(bots(&answer, "refused"), ["shop.lead", "shop.other"]);
    assert_eq!(answer["refused"][1]["error"], "not_permitted");
    assert_eq!(answer["closed"][0]["was_open"], true);
    assert!(answer["next_after"].is_null());
    // No turn since now: the one whose turn ended too, never the one
    // running; a page at a time, closed bots no longer matched.
    let now = i64::MAX;
    let first = db
        .close_all(&pattern(Some(now), "", 1), None, 2_000)
        .unwrap();
    assert_eq!(bots(&first, "closed"), ["shop.lead"]);
    assert_eq!(first["next_after"], "shop.lead");
    let rest = db
        .close_all(&pattern(Some(now), "shop.lead", 64), None, 2_000)
        .unwrap();
    assert_eq!(bots(&rest, "closed"), ["shop.look", "shop.other"]);
    assert!(rest["next_after"].is_null());
    // By name: a running one is closed and names its turn; one closed
    // already keeps its time; one not there is refused.
    let names = ["shop.busy", "shop.fix", "shop.gone"].map(str::to_owned);
    let answer = db
        .close_all(&Closing::Names(&names), Some(lead.bot_id), 3_000)
        .unwrap();
    assert_eq!(bots(&answer, "closed"), ["shop.busy", "shop.fix"]);
    assert_eq!(answer["closed"][0]["running_turn"], busy);
    assert_eq!(answer["closed"][1]["was_open"], false);
    assert_eq!(answer["closed"][1]["closed_ms"], 1_000);
    assert_eq!(
        answer["refused"],
        json!([{"bot": "shop.gone", "error": "bot_not_found"}])
    );
    // Each bot it closed has one `closed` event, with its time; closing
    // one again tells nothing.
    let mut told: Vec<(String, i64)> = db.events_of_kinds(&["closed"], 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            (
                event["bot"].as_str().unwrap().to_owned(),
                event["data"]["closed_ms"].as_i64().unwrap(),
            )
        })
        .collect();
    told.sort();
    assert_eq!(
        told,
        [
            ("shop.busy", 3_000),
            ("shop.fix", 1_000),
            ("shop.lead", 2_000),
            ("shop.look", 2_000),
            ("shop.other", 2_000),
        ]
        .map(|(bot, at)| (bot.to_owned(), at))
    );
    // A bot closes itself only by its name alone.
    let me = ["shop.lead".to_owned()];
    assert_eq!(
        bots(
            &db.close_all(&Closing::Names(&me), Some(lead.bot_id), 4_000)
                .unwrap(),
            "closed"
        ),
        ["shop.lead"]
    );
    assert_eq!(
        db.close_all(&Closing::Names(&[]), None, 4_000)
            .unwrap_err()
            .code,
        "invalid_bot_filter"
    );
    db.finish(busy, None).unwrap();
}

#[test]
fn a_closed_bot_is_listed_only_when_asked_until_a_turn_of_its_starts() {
    let mut db = Database::initialize(Connection::open_in_memory().unwrap()).unwrap();
    for name in ["shop.lead", "shop.fix", "shop.look"] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
    }
    let names = |page: Value| -> Vec<String> {
        page["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(db.close("shop.fix", 1_000).unwrap(), (None, None));
    // Closed again, it keeps the first time it was.
    assert_eq!(db.close("shop.fix", 2_000).unwrap(), (Some(1_000), None));
    assert_eq!(db.inspect("shop.fix").unwrap().closed_ms, Some(1_000));
    assert_eq!(db.inspect("shop.look").unwrap().closed_ms, None);
    // Followers are told once, when it closes: closing it again tells
    // nothing.
    let closed = db.events_of_kinds(&["closed"], 0, 256).unwrap();
    let closed = closed["events"].as_array().unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0]["bot"], "shop.fix");
    assert_eq!(closed[0]["data"]["closed_ms"], 1_000);
    assert_eq!(
        names(
            db.list(None, 64, Some("shop.*"), false, None, true, None)
                .unwrap()
        ),
        ["shop.lead", "shop.look"]
    );
    let all = db
        .list(None, 64, Some("shop.*"), false, None, false, None)
        .unwrap();
    assert_eq!(names(all.clone()), ["shop.fix", "shop.lead", "shop.look"]);
    assert_eq!(all["bots"][0]["closed_ms"], 1_000);
    assert!(all["bots"][1].get("closed_ms").is_none());
    assert_eq!(
        db.close("shop.gone", 1_000).unwrap_err().code,
        "bot_not_found"
    );
    // A turn of its own opens it again.
    let turn = db
        .begin(
            "shop.fix",
            "r1",
            "more work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    assert_eq!(db.inspect("shop.fix").unwrap().closed_ms, None);
    db.finish(turn, None).unwrap();
    assert_eq!(
        names(
            db.list(None, 64, Some("shop.*"), false, None, true, None)
                .unwrap()
        ),
        ["shop.fix", "shop.lead", "shop.look"]
    );
    // Closed while it runs, the close names the turn it is running.
    let running = db
        .begin(
            "shop.look",
            "r2",
            "look again",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    assert_eq!(db.close("shop.look", 4_000).unwrap(), (None, Some(running)));
    db.finish(running, None).unwrap();
}

#[test]
fn schema_105_bots_that_message_with_tools_make_and_close_agents_too() {
    let path = std::env::temp_dir().join(format!("agent-schema105-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for name in ["Bob", "Carol"] {
            db.create(name, Some("/synthetic"), binding()).unwrap();
        }
    }
    // Before 105 no bot was closed, and none made or closed agents, though
    // the store was already at 104.
    let old = Connection::open(&path).unwrap();
    old.before_107(
        "ALTER TABLE bots DROP COLUMN closed_ms;
         UPDATE bots SET tools='shell,wait,history,send_message,list_agents,pause_agents' WHERE name='Bob';
         UPDATE bots SET tools='shell,read' WHERE name='Carol';
         PRAGMA user_version=104;",
    )
    .unwrap();
    drop(old);
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        db.inspect("Bob").unwrap().tools,
        [
            "shell",
            "wait",
            "history",
            "send_message",
            "list_agents",
            "pause_agents",
            "spawn_agent",
            "close_agent"
        ]
    );
    assert_eq!(db.inspect("Carol").unwrap().tools, ["shell", "read"]);
    assert_eq!(db.close("Carol", 5).unwrap(), (None, None));
    assert_eq!(db.inspect("Carol").unwrap().closed_ms, Some(5));
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A call its client yields is lifted with its output so far, and waits on
/// its answer with no deadline: past its tool's own time it still waits,
/// its answer is taken, and it ends answered, the turn still reading the
/// yield after its answer is collected. A tool not declared `yields` does not
/// yield.
#[test]
fn a_yielded_call_waits_on_its_answer_with_no_deadline() {
    let mut db = db();
    let exec = Declared {
        name: "exec".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: Some(1_000),
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: true,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let quick = Declared {
        name: "note".into(),
        yields: false,
        steps: false,
        ..exec.clone()
    };
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            declared: Some(&ToolList::new(vec![exec, quick]).unwrap()),
            sets: None,
            select: None,
            ..binding()
        },
    )
    .unwrap();
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let calls: Vec<ToolCall> = ["exec", "note"]
        .iter()
        .map(|name| ToolCall {
            name: (*name).into(),
            call_id: format!("{name}-1"),
            arguments: "{}".into(),
            custom: false,
            links: Default::default(),
        })
        .collect();
    db.append(turn, vec![], &calls, None).unwrap();
    for call in &calls {
        db.tool_start(turn, call, false, false).unwrap();
    }
    let now = epoch_now();
    let Err(refused) = db.yield_call("Lead", turn, "note-1", &result("so far"), now) else {
        panic!("a call of a tool that does not yield yielded");
    };
    assert_eq!(refused.code, "call_not_yieldable");
    db.take_call("Lead", turn, "exec-1", now).unwrap();
    let yielded = db
        .yield_call("Lead", turn, "exec-1", &result("built 3 of 9"), now)
        .unwrap();
    let handle = yielded.reply["handle"].as_str().unwrap().to_owned();
    let process: i64 = handle.strip_prefix("proc:").unwrap().parse().unwrap();
    let Err(again) = db.yield_call("Lead", turn, "exec-1", &result("x"), now) else {
        panic!("a call yielded twice");
    };
    assert_eq!(again.code, "no_pending_call");
    // Past the tool's own second: still waiting, with no time to schedule.
    let Lifted::Waiting(None) = db.lifted_check(process, now + 60_000, false).unwrap() else {
        panic!("a yielded call ran out of time");
    };
    // A client that took it and stopped is told another took it, not that
    // it ran out of time, so the next runs it on from where it was.
    let Err(taken) = db.take_call("Lead", turn, "exec-1", now + 60_000) else {
        panic!("a yielded call was taken twice");
    };
    assert_eq!(taken.code, "call_taken", "{taken:?}");
    db.answer_call("Lead", turn, "exec-1", result("all 9 built"), now + 60_000)
        .unwrap();
    let Lifted::Ended { result: ended, .. } =
        db.lifted_check(process, now + 60_001, false).unwrap()
    else {
        panic!("a yielded call's answer did not end it");
    };
    assert_eq!(ended["answer"], "all 9 built", "{ended}");
    // Answered and collected before the turn took it: its handle still
    // answers the call, and the turn goes on rather than failing.
    assert!(matches!(
        db.answer_take(turn, "exec-1", now + 60_002).unwrap(),
        agent_runtime::store::CallAnswer::Yielded
    ));
    assert_eq!(
        db.suspend_answer(turn, "exec-1", &[], now + 60_002, None, None)
            .unwrap(),
        None
    );
}

/// Schema 106 marks a yielded call's row; calls waiting when a store
/// upgrades were never yielded.
#[test]
fn schema_106_adds_the_yield_mark() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema106-yielded-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    Connection::open(&path)
        .unwrap()
        .before_107("ALTER TABLE answers DROP COLUMN yielded; PRAGMA user_version=105;")
        .unwrap();
    drop(Database::initialize(Connection::open(&path).unwrap()).unwrap());
    let has: bool = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('answers') WHERE name='yielded')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(has);
    std::fs::remove_file(path).unwrap();
}

/// Schema 107 moves each bot's instructions and compaction instructions
/// out of its row into `bot_instructions`, keeping every bot's own.
#[test]
fn schema_107_moves_instructions_out_of_the_row() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema107-instructions-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let long = "rule ".repeat(8_000);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        let mut bob = binding();
        bob.instructions = &long;
        bob.compaction_instructions = Some("keep decisions");
        db.create("Bob", Some("/synthetic"), bob).unwrap();
        db.create("Carol", Some("/synthetic"), binding()).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .before_107("PRAGMA user_version=106;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let bob = db.inspect("Bob").unwrap();
    assert_eq!(bob.instructions, long);
    assert_eq!(
        bob.compaction_instructions.as_deref(),
        Some("keep decisions")
    );
    let carol = db.inspect("Carol").unwrap();
    assert_eq!(carol.instructions, "test");
    assert_eq!(carol.compaction_instructions, None);
    let conn = Connection::open(&path).unwrap();
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM pragma_table_info('bots')
             WHERE name IN ('instructions','compaction_instructions')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    // The rows a bot keeps follow it: a fork has its own, changed apart
    // from its source's, and a deleted bot takes its own with it.
    db.fork("Bob", "Ben", Fork::default()).unwrap();
    assert!(db.set_instructions("Ben", None, "new rules").unwrap());
    assert_eq!(db.inspect("Ben").unwrap().instructions, "new rules");
    assert_eq!(db.inspect("Bob").unwrap().instructions, long);
    assert_eq!(
        db.set_compaction("Ben", None, Some(None), None).unwrap(),
        vec!["compaction_instructions"]
    );
    assert_eq!(db.inspect("Ben").unwrap().compaction_instructions, None);
    db.delete_bot("Ben").unwrap();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM bot_instructions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2);
    drop(db);
    std::fs::remove_file(path).unwrap();
}

/// A namespace starts the names of the bots its tools make, so it takes a
/// bot name's characters.
#[test]
fn a_namespace_takes_a_bot_names_characters() {
    let mut db = db();
    for namespace in ["my team", "a/b", "é", "shop.*", ""] {
        let made = db.create(
            "Bob",
            Some("/synthetic"),
            Binding {
                settings: Settings {
                    namespace: Some(namespace.to_owned()),
                    ..Settings::default()
                },
                ..binding()
            },
        );
        assert_eq!(made.unwrap_err().code, "invalid_setting", "{namespace:?}");
    }
    let made = db.create(
        "Bob",
        Some("/synthetic"),
        Binding {
            settings: Settings {
                namespace: Some("my-repo_2.web".to_owned()),
                ..Settings::default()
            },
            ..binding()
        },
    );
    assert_eq!(
        made.unwrap().0.settings.namespace.as_deref(),
        Some("my-repo_2.web")
    );
}

/// Schema 108: the group a bot's agent tools list and name bots in is its
/// `namespace` setting. A bot made before keeps the group its name gave
/// it, the name up to its first dot; a bot with none, or with a setting
/// of its own, is left as it was.
#[test]
fn schema_108_keeps_each_bots_first_dot_group_as_its_namespace() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema108-namespace-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for name in ["shop.lead", "shop.fix.look", "Bob", ".lookout"] {
            db.create(name, Some("/synthetic"), binding()).unwrap();
        }
        let own = Binding {
            settings: Settings {
                namespace: Some("web".to_owned()),
                ..Settings::default()
            },
            ..binding()
        };
        db.create("shop.web", Some("/synthetic"), own).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .before_114(
            "UPDATE bots SET settings=json_remove(settings,'$.namespace') WHERE name<>'shop.web';
             PRAGMA user_version=107;",
        )
        .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let namespace = |name: &str| db.inspect(name).unwrap().settings.namespace;
    assert_eq!(namespace("shop.lead").as_deref(), Some("shop"));
    assert_eq!(namespace("shop.fix.look").as_deref(), Some("shop"));
    assert_eq!(namespace("shop.web").as_deref(), Some("web"));
    assert_eq!(namespace("Bob"), None);
    assert_eq!(namespace(".lookout"), None);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// A declared tool that yields, as Sonny's exec, browser and desktop do.
fn yielding_tool(name: &str) -> Declared {
    serde_json::from_value(json!({"name": name, "description": "A tool.",
        "parameters": {"type": "object"}, "answered_by": "sonny", "yields": true,
        "kind": "browser"}))
    .unwrap()
}

/// Schema 109: a declared tool's `lift` is `yields`. A store whose lists
/// still say `lift`, as every store 0.10.1 wrote with a tool that took it
/// does, has each list renamed in place and moved to the digest of its new
/// bytes, the very list a client declaring it now sends; the bots holding
/// it, a keyed creation's record and a kept `configure` follow.
#[test]
fn schema_109_names_a_lifted_tool_yields() {
    let path = std::env::temp_dir().join(format!(
        "agent-schema109-yields-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let tools = vec![yielding_tool("exec"), tool_named("react")];
    let list = ToolList::new(tools.clone()).unwrap();
    let quiet = ToolList::new(vec![tool_named("margin")]).unwrap();
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for (name, declared) in [("lead", &list), ("lead.task", &list), ("quiet", &quiet)] {
            db.create(
                name,
                Some("/synthetic"),
                Binding {
                    declared: Some(declared),
                    sets: None,
                    select: None,
                    request_id: Some("once"),
                    starts_line: false,
                    profile: None,
                    ..binding()
                },
            )
            .unwrap();
        }
    }
    // As 0.10.1 wrote them: the same bytes with `lift` where `yields` is.
    let new_json = list.json().unwrap().to_owned();
    let old_json = new_json.replace("\"yields\":true", "\"lift\":true");
    assert_ne!(old_json, new_json);
    let old_digest = agent_runtime::tools::digest_of(&old_json).to_string();
    let kept = json!({"declare": serde_json::from_str::<Value>(&old_json).unwrap(),
        "model": "synthetic-model"});
    let old = Connection::open(&path).unwrap();
    old.execute(
        "UPDATE tool_lists SET digest=?1,tools=?2 WHERE digest=?3",
        [&old_digest, &old_json, list.digest().unwrap()],
    )
    .unwrap();
    old.execute(
        "UPDATE bots SET declared=?1,creation=json_set(creation,'$.request.declare',?1)
         WHERE declared=?2",
        [&old_digest, list.digest().unwrap()],
    )
    .unwrap();
    old.execute(
        "UPDATE bots SET configure_pending=? WHERE name='lead.task'",
        [kept.to_string()],
    )
    .unwrap();
    old.before_114("PRAGMA user_version=108;").unwrap();
    drop(old);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    for name in ["lead", "lead.task"] {
        let bot = db.inspect(name).unwrap();
        assert_eq!(**bot.declared, tools, "{name}");
        assert_eq!(bot.declared.digest(), list.digest(), "{name}");
    }
    assert_eq!(
        db.inspect("quiet").unwrap().declared.digest(),
        quiet.digest()
    );
    assert_eq!(count(&path, "SELECT COUNT(*) FROM tool_lists"), 2);
    let renamed: String = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT tools FROM tool_lists WHERE digest=?",
            [list.digest().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(renamed, new_json);
    let pending = db
        .kept_configure(db.inspect("lead.task").unwrap().bot_id)
        .unwrap();
    let declare: Vec<Declared> =
        serde_json::from_value(pending.unwrap()["declare"].clone()).unwrap();
    assert_eq!(declare, tools);
    // A resend of the creation, with the list as a client declares it now,
    // is the same request.
    let (again, event) = db
        .create(
            "lead",
            Some("/synthetic"),
            Binding {
                declared: Some(&list),
                sets: None,
                select: None,
                request_id: Some("once"),
                starts_line: false,
                profile: None,
                ..binding()
            },
        )
        .unwrap();
    assert_eq!((again.name.as_str(), event), ("lead", None));
    drop(db);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite.schema-108.backup"));
}

/// A page of one bot's messages, as `messages` read them before it took a
/// selector.
fn messages_page(
    db: &Database,
    bot: &str,
    after: i64,
    before: Option<i64>,
    limit: usize,
    newest: bool,
    waiting: bool,
) -> agent_runtime::Result<Value> {
    db.messages(&agent_runtime::store::Messages {
        bot,
        after,
        before,
        since_ms: None,
        until_ms: None,
        from: None,
        limit,
        newest,
        waiting,
        words: false,
    })
}

#[test]
fn messages_pick_bots_by_pattern_time_and_sender() {
    let mut db = db();
    let by_person = gated_turn(&mut db, None);
    for name in ["shop.a", "shop.b", "web.c"] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
    }
    let send = |db: &mut Database, bot: &str, request: &str, text: &str, options: TurnOptions| {
        db.begin(bot, request, text, false, &options, allow_provider)
            .unwrap()
            .turn
    };
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let person = send(&mut db, "shop.a", "r1", "ship the cart", queue.clone());
    let client = send(
        &mut db,
        "shop.b",
        "r2",
        "a digest",
        TurnOptions {
            origin: Some("lookout".into()),
            ..queue.clone()
        },
    );
    let agent = send(
        &mut db,
        "web.c",
        "r3",
        "check the page",
        TurnOptions {
            from: Some(("Bob".into(), by_person)),
            ..queue.clone()
        },
    );
    let pick = |db: &Database, bot: &str, from: Option<&[&str]>, since_ms: Option<i64>| {
        let page = db
            .messages(&agent_runtime::store::Messages {
                bot,
                after: 0,
                before: None,
                since_ms,
                until_ms: None,
                from: from.map(|from| from.iter().map(|f| f.to_string()).collect()),
                limit: 10,
                newest: true,
                waiting: false,
                words: true,
            })
            .unwrap();
        (page["messages"].as_array().unwrap().iter())
            .map(|m| {
                (
                    m["message"].as_i64().unwrap(),
                    m["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    // Every bot's, newest first, each with its words whole.
    assert_eq!(
        pick(&db, "*", None, None),
        [
            (agent, "check the page".into()),
            (client, "a digest".into()),
            (person, "ship the cart".into()),
            (by_person, "work".into())
        ]
    );
    // A pattern's bots, and only the senders asked for.
    assert_eq!(pick(&db, "shop.*", None, None).len(), 2);
    assert_eq!(
        pick(&db, "*", Some(&["person"]), None),
        [(person, "ship the cart".into()), (by_person, "work".into())]
    );
    assert_eq!(
        pick(&db, "shop.*", Some(&["person"]), None),
        [(person, "ship the cart".into())]
    );
    assert_eq!(
        pick(&db, "*", Some(&["bot"]), None),
        [(agent, "check the page".into())]
    );
    assert_eq!(
        pick(&db, "*", Some(&["client", "bot"]), None),
        [
            (agent, "check the page".into()),
            (client, "a digest".into())
        ]
    );
    // Sent since a time: all of them from the start, none from later.
    assert_eq!(pick(&db, "*", Some(&["person"]), Some(0)).len(), 2);
    let later = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    assert!(pick(&db, "*", None, Some(later)).is_empty());
    // Words too large for any page on their own (JSON writes each U+0001
    // in six bytes) keep what fits, said so, and the next page follows.
    let huge = "\u{1}".repeat(200 * 1024);
    let big = send(&mut db, "web.c", "r4", &huge, queue.clone());
    let page = db
        .messages(&agent_runtime::store::Messages {
            bot: "web.c",
            after: 0,
            before: None,
            since_ms: None,
            until_ms: None,
            from: None,
            limit: 10,
            newest: true,
            waiting: false,
            words: true,
        })
        .unwrap();
    let first = &page["messages"][0];
    assert_eq!(first["message"], big);
    assert_eq!(first["text_cut"], true);
    let kept = first["text"].as_str().unwrap();
    assert!(!kept.is_empty() && huge.starts_with(kept));
    assert!(serde_json::to_vec(&page).unwrap().len() <= 1024 * 1024);
    assert_eq!(page["next_before"], big);
    // A name is one bot's, which must exist; a sender kind must be known.
    let refused = |bot: &str, from: Option<Vec<String>>| {
        db.messages(&agent_runtime::store::Messages {
            bot,
            after: 0,
            before: None,
            since_ms: None,
            until_ms: None,
            from,
            limit: 10,
            newest: false,
            waiting: false,
            words: false,
        })
        .unwrap_err()
        .code
    };
    assert_eq!(refused("shop.z", None), "bot_not_found");
    assert_eq!(
        refused("*", Some(vec!["robot".into()])),
        "invalid_message_filter"
    );
    assert_eq!(refused("*", Some(vec![])), "invalid_message_filter");
}

/// Those still in line by pattern are the pattern's queued and ready
/// messages, paged as the whole list is.
#[test]
fn waiting_messages_by_pattern_are_the_listed_ones_in_line() {
    let mut db = db();
    for name in ["shop.a", "shop.b", "web.c"] {
        db.create(name, Some("/synthetic"), binding()).unwrap();
    }
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let mut sent = 0;
    let mut send = |db: &mut Database, bot: &str| {
        sent += 1;
        (db.begin(
            bot,
            &format!("r{sent}"),
            "hi",
            false,
            &queue,
            allow_provider,
        ))
        .unwrap()
        .turn
    };
    // Each shop bot: one turn done, one running, two behind it; web.c's
    // one is ready and outside the pattern.
    let mut running = 0;
    for bot in ["shop.a", "shop.b"] {
        let done = send(&mut db, bot);
        db.start(done, allow_provider).unwrap();
        db.append(done, vec![assistant("done")], &[], None).unwrap();
        db.finish(done, None).unwrap();
        running = send(&mut db, bot);
        db.start(running, allow_provider).unwrap();
        send(&mut db, bot);
        send(&mut db, bot);
    }
    send(&mut db, "web.c");
    // Ready ones beside the queued ones: shop.b's running turn ends.
    db.append(running, vec![assistant("done")], &[], None)
        .unwrap();
    db.finish(running, None).unwrap();
    let page = |after: i64, before: Option<i64>, limit: usize, newest: bool, waiting: bool| {
        let page = messages_page(&db, "shop.*", after, before, limit, newest, waiting).unwrap();
        (page["messages"].as_array().unwrap().iter())
            .map(|m| {
                (
                    m["message"].as_i64().unwrap(),
                    m["status"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let every = page(0, None, 256, false, false);
    let in_line: Vec<_> = (every.iter())
        .filter(|(_, status)| status == "queued" || status == "ready")
        .cloned()
        .collect();
    // Turns taken in, running and done, beside both kinds in line.
    assert!(
        ["queued", "ready", "running", "completed"]
            .iter()
            .all(|status| every.iter().any(|(_, s)| s == status)),
        "{every:?}"
    );
    assert_eq!(page(0, None, 256, false, true), in_line);
    // Every page, both ways, against the same rows read from the whole list.
    let ids: Vec<i64> = every.iter().map(|(id, _)| *id).collect();
    for &after in [0].iter().chain(&ids) {
        for before in [None].into_iter().chain(ids.iter().map(|&id| Some(id))) {
            for limit in [1, 2, 256] {
                for newest in [false, true] {
                    let mut kept: Vec<_> = (in_line.iter())
                        .filter(|(id, _)| *id > after && before.is_none_or(|b| *id < b))
                        .cloned()
                        .collect();
                    if newest {
                        kept.reverse();
                    }
                    kept.truncate(limit);
                    assert_eq!(
                        page(after, before, limit, newest, true),
                        kept,
                        "after {after} before {before:?} limit {limit} newest {newest}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_message_kept_without_a_time_counts_as_sent_with_the_next_dated_one() {
    let path = std::env::temp_dir().join(format!("agent-undated-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let queue = TurnOptions {
        delivery: Delivery::Queue,
        ..TurnOptions::default()
    };
    let sent: Vec<i64> = (0..4)
        .map(|n| {
            (db.begin("Bob", &format!("r{n}"), "hi", false, &queue, allow_provider))
                .unwrap()
                .turn
        })
        .collect();
    // As a store from before messages had times keeps them: some dated
    // from their events, some whose events retention removed.
    let conn = Connection::open(&path).unwrap();
    for (message, ms) in sent.iter().zip([Some(1000), None, Some(3000), None]) {
        conn.execute(
            "UPDATE messages SET sent_ms=?2 WHERE id=?1",
            rusqlite::params![message, ms],
        )
        .unwrap();
    }
    let range = |since_ms: Option<i64>, until_ms: Option<i64>| {
        let page = db
            .messages(&agent_runtime::store::Messages {
                bot: "Bob",
                after: 0,
                before: None,
                since_ms,
                until_ms,
                from: None,
                limit: 10,
                newest: false,
                waiting: false,
                words: false,
            })
            .unwrap();
        (page["messages"].as_array().unwrap().iter())
            .map(|m| m["message"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(range(Some(1000), None), sent);
    assert_eq!(range(Some(2000), None), sent[1..]);
    assert_eq!(range(None, Some(2000)), sent[..1]);
    assert_eq!(range(Some(3001), None), sent[3..]);
    drop(db);
    let _ = std::fs::remove_file(path);
}

#[test]
fn glob_matches_as_the_store_does() {
    use agent_runtime::store::glob;
    let sqlite = Connection::open_in_memory().unwrap();
    for (pattern, name) in [
        ("shop.*", "shop.lead"),
        ("shop.*", "shop."),
        ("shop.*", "shopx"),
        ("*.lead", "web.lead"),
        ("*", "anything"),
        ("s?op.*", "shop.a"),
        ("shop.[ab]", "shop.a"),
        ("shop.[ab]", "shop.c"),
        ("shop.[a-c]*", "shop.cart"),
        ("shop.[^a]", "shop.a"),
        ("shop.[^a]", "shop.b"),
        ("shop.[b-a]", "shop.b"),
        ("shop.[b-a]", "shop.a"),
        ("shop.[b-a]", "shop.c"),
        ("shop.[]a]", "shop.]"),
        ("shop.[]-a]", "shop.-"),
        ("shop.[]-a]", "shop.b"),
        ("shop.[-a]", "shop.-"),
        ("shop.[a-]", "shop.-"),
        ("shop.[^]a]", "shop.]"),
        ("shop.[^]a]", "shop.b"),
        ("shop.[a-cx-z]", "shop.y"),
        ("shop.[a-c-e]", "shop.d"),
        ("shop.[a-c-e]", "shop.-"),
        ("shop.[ab", "shop.a"),
        ("*[", "x["),
        ("*a*b*", "xaxxbx"),
        ("*a*b", "xaxxbx"),
        ("a.b", "a.b"),
        ("a.b", "a.bc"),
    ] {
        let stored: bool = sqlite
            .query_row("SELECT ?2 GLOB ?1", [pattern, name], |r| r.get(0))
            .unwrap();
        assert_eq!(glob(pattern, name), stored, "{pattern} on {name}");
    }
}

#[test]
fn a_message_in_line_is_replaced_by_its_sender_alone_and_one_taken_in_stays() {
    let mut db = db();
    for bot in ["Bob", "Carol", "Dan"] {
        db.create(bot, Some("/synthetic"), binding()).unwrap();
    }
    let sent = |db: &mut Database, bot: &str, request: &str| {
        db.begin(
            bot,
            request,
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    let (bob, dan) = (sent(&mut db, "Bob", "b"), sent(&mut db, "Dan", "d"));
    let from = |sender: &str, turn: i64, delivery| TurnOptions {
        delivery,
        from: Some((sender.into(), turn)),
        ..TurnOptions::default()
    };
    let running = sent(&mut db, "Carol", "c");
    let first = db
        .begin(
            "Carol",
            "b1",
            "upload as picked",
            true,
            &from("Bob", bob, Delivery::Queue),
            allow_provider,
        )
        .unwrap()
        .turn;
    // Another sender, another bot's message, and a person may not.
    for (bot, options) in [
        ("Carol", from("Dan", dan, Delivery::Queue)),
        ("Carol", TurnOptions::default()),
        ("Dan", from("Bob", bob, Delivery::Queue)),
    ] {
        let refused = db.replace(bot, first, "x", &options).unwrap_err();
        assert!(
            matches!(refused.code.as_str(), "not_permitted" | "turn_not_found"),
            "{refused:?}"
        );
    }
    assert_eq!(db.turn_status("Carol", first).unwrap(), "queued");
    // A send refused after the withdraw leaves the message in line.
    let refused = db.atomic(|db| {
        db.replace("Carol", first, "b2", &from("Bob", bob, Delivery::Queue))?;
        db.begin(
            "Carol",
            "b2",
            "reversed order",
            true,
            &from("Bob", bob, Delivery::Queue),
            |_, _| agent_runtime::fail("provider_not_found"),
        )
    });
    assert_eq!(refused.unwrap_err().code, "provider_not_found");
    assert_eq!(db.turn_status("Carol", first).unwrap(), "queued");
    // Its sender replaces it: withdrawn, kept in history, and the new one
    // waits in its place.
    let replaced = db
        .replace("Carol", first, "b2", &from("Bob", bob, Delivery::Queue))
        .unwrap();
    assert_eq!(
        (replaced.status.as_str(), replaced.turn),
        ("withdrawn", None)
    );
    let second = db
        .begin(
            "Carol",
            "b2",
            "reversed order",
            true,
            &from("Bob", bob, Delivery::Queue),
            allow_provider,
        )
        .unwrap();
    assert_eq!(second.status, "queued");
    assert_eq!(db.turn_status("Carol", first).unwrap(), "withdrawn");
    // A retry of the same send withdraws nothing and answers the same.
    let again = db
        .replace("Carol", first, "b2", &from("Bob", bob, Delivery::Queue))
        .unwrap();
    assert_eq!(again.status, "withdrawn");
    // A steer the running turn took in stays: the new one follows it.
    let steer = db
        .begin(
            "Carol",
            "b3",
            "and the tests",
            true,
            &from("Bob", bob, Delivery::Steer),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.absorb(
        running,
        None,
        8 << 20,
        4096,
        ContextUsage::default(),
        false,
        true,
    )
    .unwrap();
    let taken = db
        .replace("Carol", steer, "b4", &from("Bob", bob, Delivery::Steer))
        .unwrap();
    assert_eq!(
        (taken.status.as_str(), taken.turn),
        ("taken", Some(running))
    );
    assert_eq!(db.turn_status("Carol", steer).unwrap(), "taken");
    // A bot deleted and made again under its name is another sender.
    db.create("Eve", Some("/synthetic"), binding()).unwrap();
    let eve = sent(&mut db, "Eve", "e");
    let note = db
        .begin(
            "Carol",
            "e1",
            "a note",
            true,
            &from("Eve", eve, Delivery::Queue),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(eve, vec![assistant("done")], &[], None).unwrap();
    db.finish(eve, None).unwrap();
    db.delete_bot("Eve").unwrap();
    db.create("Eve", Some("/synthetic"), binding()).unwrap();
    let again = sent(&mut db, "Eve", "e2");
    let refused = db
        .replace("Carol", note, "e3", &from("Eve", again, Delivery::Queue))
        .unwrap_err();
    assert_eq!(refused.code, "not_permitted");
    assert_eq!(db.turn_status("Carol", note).unwrap(), "queued");
}

static STEPPING: std::sync::LazyLock<Vec<String>> =
    std::sync::LazyLock::new(|| vec!["shell".into(), "send_message".into()]);

/// A bot whose declared `run` takes steps, judged by an `auto` gate on
/// `run`, `shell` and its declared `start_task`, under a workspace sandbox
/// when `sandboxed`, with `rules`.
fn stepping_bot(db: &mut Database, sandboxed: bool, rules: Option<agent_runtime::rules::Policy>) {
    let run = Declared {
        name: "run".into(),
        description: "Run.".into(),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        answered_by: Some("sonny".into()),
        expire_ms: Some(600_000),
        grammar: None,
        steps: true,
        gate_daemon_steps: false,
        yields: false,
        inherit: Inherit::All,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let start = Declared {
        name: "start_task".into(),
        steps: false,
        ..run.clone()
    };
    let gate = Gate {
        tag: "auto".into(),
        tools: vec!["run".into(), "shell".into(), "start_task".into()],
        expire_ms: None,
        sets: Vec::new(),
    };
    let mut settings = Settings {
        rules,
        ..Default::default()
    };
    if sandboxed {
        settings.sandbox = Some(agent_runtime::sandbox::Mode::WorkspaceWrite);
    }
    db.create(
        "Lead",
        Some("/synthetic"),
        Binding {
            tools: &STEPPING,
            declared: Some(&ToolList::new(vec![run, start]).unwrap()),
            sets: None,
            select: None,
            gate: Some(&gate),
            settings,
            ..binding()
        },
    )
    .unwrap();
}

/// A turn of `Lead` with its `run` call `c1` waiting for its answer.
fn running_call(db: &mut Database) -> i64 {
    let turn = db
        .begin(
            "Lead",
            "request",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let call = ToolCall {
        name: "run".into(),
        call_id: "c1".into(),
        arguments: "{}".into(),
        custom: false,
        links: Default::default(),
    };
    db.append(turn, vec![], std::slice::from_ref(&call), None)
        .unwrap();
    db.tool_start(turn, &call, false, false).unwrap();
    turn
}

#[test]
fn a_step_naming_the_bots_own_tool_is_decided_by_its_plan() {
    use agent_runtime::store::Step;
    let mut db = db();
    stepping_bot(&mut db, true, None);
    let turn = running_call(&mut db);
    let now = epoch_now();
    let ask = |db: &mut Database, step: &str, tool: &str, arguments: Value| {
        db.step_announce(
            "Lead",
            turn,
            "c1",
            step,
            tool,
            arguments,
            false,
            None,
            Default::default(),
            now,
        )
        .unwrap()
        .step
    };
    // A command its sandbox holds runs unjudged, as the same call from the
    // model would, though the gate names the call's own tool.
    let Step::Decided(inside) = ask(&mut db, "1", "shell", json!({"command": "test -f done"}))
    else {
        panic!("a confined command waited");
    };
    assert_eq!(inside["decision"], "allow", "{inside}");
    // One that leaves the sandbox waits for the gate that names shell.
    let Step::Pending { .. } = ask(
        &mut db,
        "2",
        "shell",
        json!({"command": "make", "sandbox_permissions": "require_escalated"}),
    ) else {
        panic!("an escalated command was not put to its gate");
    };
    // A declared tool judged whole waits as its call from the model does.
    let Step::Pending { .. } = ask(&mut db, "3", "start_task", json!({"name": "watch"})) else {
        panic!("a start was not put to its gate");
    };
    // An agent tool the gate does not name runs unjudged.
    let Step::Decided(sent) = ask(
        &mut db,
        "4",
        "send_message",
        json!({"to": "Other", "message": "hi"}),
    ) else {
        panic!("a message waited");
    };
    assert_eq!(sent["decision"], "allow", "{sent}");
    // A tool the bot may not call is refused.
    let refused = db.step_announce(
        "Lead",
        turn,
        "c1",
        "5",
        "spawn_agent",
        json!({}),
        false,
        None,
        Default::default(),
        now,
    );
    assert_eq!(
        refused.err().map(|e| e.code),
        Some("tool_not_available".to_owned())
    );
    // The waiting ones are listed under the tool each amounts to.
    let listed = db.approvals(Some("Lead"), None, 0, None, 64).unwrap();
    let names: Vec<&str> = (listed["approvals"].as_array().unwrap().iter())
        .filter_map(|call| call["name"].as_str())
        .collect();
    assert_eq!(names, ["shell", "start_task"], "{listed}");
    // A name not the bot's own is judged by its call's gates, as before.
    let Step::Pending { .. } = ask(&mut db, "6", "mcp__s__t", json!({})) else {
        panic!("a client's own step was not put to its call's gate");
    };
}

#[test]
fn a_rule_refuses_a_step_naming_shell_as_it_refuses_the_command() {
    use agent_runtime::store::Step;
    let mut db = db();
    let forbidden = json!({"prefix_rules": [{"pattern": ["rm"], "decision": "forbidden"}]});
    stepping_bot(
        &mut db,
        true,
        Some(serde_json::from_value(forbidden).unwrap()),
    );
    let turn = running_call(&mut db);
    let Step::Decided(denied) = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "1",
            "shell",
            json!({"command": "rm -rf x"}),
            false,
            None,
            Default::default(),
            epoch_now(),
        )
        .unwrap()
        .step
    else {
        panic!("a forbidden command waited");
    };
    assert_eq!(denied["decision"], "deny", "{denied}");
    assert_eq!(denied["error"], "command_forbidden", "{denied}");
    // Its row in the audit trail says so, under shell.
    let trail = db.audit(&Default::default()).unwrap();
    assert_eq!(trail["rows"][0]["tool"], "shell", "{trail}");
    assert_eq!(trail["rows"][0]["outcome"], "denied", "{trail}");
}

#[test]
fn a_held_step_of_a_lifted_call_waits_past_its_turn() {
    use agent_runtime::store::Step;
    // Lifted by a message, its turn then ended or interrupted, or yielded
    // by its client: the call waits on past its turn as background work,
    // and so does its step, for its gates or the person to decide.
    for (yielded, error) in [(false, None), (false, Some("cancelled")), (true, None)] {
        let mut db = db();
        stepping_bot(&mut db, false, None);
        let turn = running_call(&mut db);
        let now = epoch_now();
        let Step::Pending { .. } = db
            .step_announce(
                "Lead",
                turn,
                "c1",
                "0",
                "send",
                json!({}),
                false,
                None,
                Default::default(),
                now,
            )
            .unwrap()
            .step
        else {
            panic!("a gated step was decided at once");
        };
        let so_far = result("so far");
        let (process, _) = db
            .lift(turn, "c1", None, yielded.then_some(&so_far), &[], now)
            .unwrap()
            .unwrap();
        let error = error.map(agent_runtime::Error::new);
        db.finish(turn, error.as_ref()).unwrap();
        let listed = db.approvals(None, None, 0, None, 64).unwrap();
        assert_eq!(
            listed["approvals"][0]["handle"],
            format!("proc:{process}").as_str(),
            "{listed}"
        );
        let events = db.events("Lead", 0, 256).unwrap();
        assert!(
            !(events["events"].as_array().unwrap().iter()).any(|e| e["event"] == "step_decided"),
            "{events}"
        );
    }
}

#[test]
fn a_held_step_its_call_ends_first_is_answered_with_how_it_ended() {
    use agent_runtime::store::Step;
    // Its call answered while it waits: its check says so, as its gates'
    // denial would, rather than finding no step.
    let mut db = db();
    stepping_bot(&mut db, false, None);
    let turn = running_call(&mut db);
    let now = epoch_now();
    let Step::Pending { .. } = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "0",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            now,
        )
        .unwrap()
        .step
    else {
        panic!("a gated step was decided at once");
    };
    db.answer_call("Lead", turn, "c1", result("gave up"), now)
        .unwrap();
    let Step::Decided(ended) = db
        .step_check("Lead", turn, "c1/0", now, false)
        .unwrap()
        .step
    else {
        panic!("an ended step still waits");
    };
    assert_eq!(ended["decision"], "deny", "{ended}");
    assert_eq!(ended["reason"], "the call was answered first", "{ended}");
    assert!(ended.get("denied").is_none(), "{ended}");
    // Told once: a second check finds no step.
    let Err(again) = db.step_check("Lead", turn, "c1/0", now, false) else {
        panic!("an ended step was told twice");
    };
    assert_eq!(again.code, "no_pending_step");
}

#[test]
fn a_held_step_its_stopped_call_ended_after_its_turn_is_told_so() {
    use agent_runtime::store::Step;
    // Lifted, its turn over, then its handle stopped: the step's check is
    // told how it ended, though its turn and its call are gone, and once.
    let mut db = db();
    stepping_bot(&mut db, false, None);
    let turn = running_call(&mut db);
    let now = epoch_now();
    let Step::Pending { .. } = db
        .step_announce(
            "Lead",
            turn,
            "c1",
            "0",
            "send",
            json!({}),
            false,
            None,
            Default::default(),
            now,
        )
        .unwrap()
        .step
    else {
        panic!("a gated step was decided at once");
    };
    let (process, _) = db.lift(turn, "c1", None, None, &[], now).unwrap().unwrap();
    db.finish(turn, None).unwrap();
    db.lifted_stop("Lead", process).unwrap();
    let Err(other) = db.step_check("Other", turn, "c1/0", now, false) else {
        panic!("another bot was told of the step");
    };
    assert_eq!(other.code, "turn_not_found");
    let Step::Decided(ended) = db
        .step_check("Lead", turn, "c1/0", now, false)
        .unwrap()
        .step
    else {
        panic!("a stopped step still waits");
    };
    assert_eq!(ended["reason"], "the call was stopped", "{ended}");
    assert!(db.step_check("Lead", turn, "c1/0", now, false).is_err());
}

/// Schema 110: the profile a bot was composed from, as its client named
/// it, is kept on the bot when it is made, shown by `inspect`, its
/// `created` event and `bots` pages, and kept by a fork; a keyed resend
/// naming another is another request. `configure` names another, or none.
#[test]
fn a_bot_keeps_the_profile_it_was_made_in() {
    let mut db = db();
    let (made, event) = db
        .create(
            "shop.fix",
            Some("/synthetic"),
            Binding {
                profile: Some("reviewer"),
                request_id: Some("fix"),
                ..binding()
            },
        )
        .unwrap();
    assert_eq!(made.profile.as_deref(), Some("reviewer"));
    assert_eq!(event.unwrap()["data"]["profile"], json!("reviewer"));
    db.create("shop.plain", Some("/synthetic"), binding())
        .unwrap();
    let record = serde_json::to_value(db.inspect("shop.plain").unwrap()).unwrap();
    assert!(record.get("profile").is_none(), "{record}");
    let (_, forked) = db
        .fork("shop.fix", "shop.fix-copy", Fork::default())
        .unwrap();
    assert_eq!(forked.unwrap()["data"]["profile"], json!("reviewer"));
    let page = db
        .list(None, 256, Some("shop.*"), false, None, false, None)
        .unwrap();
    let listed = |name: &str| {
        (page["bots"].as_array().unwrap().iter())
            .find(|bot| bot["name"] == name)
            .unwrap()
            .get("profile")
            .cloned()
    };
    assert_eq!(listed("shop.fix"), Some(json!("reviewer")));
    assert_eq!(listed("shop.fix-copy"), Some(json!("reviewer")));
    assert_eq!(listed("shop.plain"), None);
    // The same request again gets the bot it made; another profile is
    // another request.
    let mut again = |profile| {
        db.create(
            "shop.fix",
            Some("/synthetic"),
            Binding {
                profile,
                request_id: Some("fix"),
                ..binding()
            },
        )
    };
    assert_eq!(again(Some("reviewer")).unwrap().1, None);
    let refused = again(Some("task")).unwrap_err();
    assert_eq!(refused.code, "idempotency_conflict");
    assert_eq!(refused.facts.unwrap()["field"], json!("profile"));
    // Named again, or let go.
    assert!(db.set_profile("shop.plain", None, Some("task")).unwrap());
    assert!(!db.set_profile("shop.plain", None, Some("task")).unwrap());
    assert_eq!(
        db.inspect("shop.plain").unwrap().profile.as_deref(),
        Some("task")
    );
    assert!(db.set_profile("shop.fix", None, None).unwrap());
    assert_eq!(db.inspect("shop.fix").unwrap().profile, None);
}

/// Schema 110: a store from before it takes the profile column at start,
/// the bots made before it with none. release/store_down.py takes it back.
#[test]
fn a_store_from_109_takes_profiles_with_none_on_its_bots() {
    let dir = std::env::temp_dir().join(format!("agent-schema110-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("shop.fix", Some("/synthetic"), binding())
            .unwrap();
    }
    // The store as 109 wrote it: what store_down.py's step leaves.
    Connection::open(&path)
        .unwrap()
        .before_114("ALTER TABLE bots DROP COLUMN profile; PRAGMA user_version=109;")
        .unwrap();
    let has_column = || {
        count(
            &path,
            "SELECT COUNT(*) FROM pragma_table_info('bots') WHERE name='profile'",
        )
    };
    assert_eq!(has_column(), 0);
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(
        count(&path, "PRAGMA user_version"),
        i64::from(Database::SCHEMA)
    );
    assert_eq!(has_column(), 1);
    assert_eq!(db.inspect("shop.fix").unwrap().profile, None);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every pass packing makes at `now_ms`, until nothing is due; how many
/// batches it wrote.
fn pack_all(db: &mut Database, now_ms: i64) -> usize {
    let (mut batches, mut from) = (0, 0);
    while let Pack::Batch(batch) = db.to_pack(now_ms, from, true).unwrap() {
        from = batch.bot_id();
        assert!(db.packed(batch).unwrap());
        batches += 1;
    }
    batches
}

/// A store at `name` with Bob, idle a week, and Carol, at work: each
/// turn's answer is long and repeats, so packing frees whole pages and a
/// `VACUUM` the room left inside them. Bob's turns, and what a client
/// reads of his history.
fn shrinkable_store(name: &str) -> (std::path::PathBuf, Vec<i64>, Vec<Value>) {
    let dir = std::env::temp_dir().join(format!("agent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.sqlite");
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let mut turns = Vec::new();
    for index in 0..40 {
        let turn = db
            .begin(
                "Bob",
                &format!("r{index}"),
                &format!("prompt {index}"),
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let words = format!("answer {index} repeats itself. ").repeat(800);
        db.append(turn, vec![assistant(&words), assistant("ok")], &[], None)
            .unwrap();
        db.finish(turn, None).unwrap();
        turns.push(turn);
    }
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE bots SET last_finished_ms=last_finished_ms-? WHERE name='Bob'",
            [PACK_IDLE_MS + 1_000],
        )
        .unwrap();
    let reads = every_read(&mut db, "Bob", &turns);
    drop(db);
    (path, turns, reads)
}

fn remove_store(path: &std::path::Path) {
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A shrink by hand packs every bot due now and rewrites the file without
/// the room inside its pages: the file is smaller, every read of a packed
/// bot gives back what was written, and the store keeps giving freed
/// pages back. Carol's turns, written all the while, all land.
#[tokio::test]
async fn a_shrink_packs_due_bots_and_rewrites_the_file_losslessly() {
    let (path, turns, before) = shrinkable_store("shrink");
    let (store, _publications) = Store::open(&path).await.unwrap();
    let now = epoch_now() as i64;
    let plan = store.shrink_plan(now, |_| Some(u64::MAX)).await.unwrap();
    assert_eq!(plan.found.due_bots, 1);
    assert!(plan.found.due_bytes > 40 * 20_000, "{plan:?}");
    assert!(plan.room().is_ok());
    // Carol works through the shrink, a turn at a time.
    let writing = {
        let store = store.clone();
        tokio::spawn(async move {
            let mut written = Vec::new();
            for index in 0..30 {
                let turn = store
                    .op("begin", move |db| {
                        let turn = db
                            .begin(
                                "Carol",
                                &format!("c{index}"),
                                "hello",
                                true,
                                &TurnOptions::default(),
                                allow_provider,
                            )?
                            .turn;
                        db.append(turn, vec![assistant(&format!("reply {index}"))], &[], None)?;
                        db.finish(turn, None)?;
                        Ok(turn)
                    })
                    .await
                    .unwrap();
                written.push(turn);
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            written
        })
    };
    let shrunk = store.shrink(now, |_| Some(u64::MAX)).await.unwrap();
    let written = writing.await.unwrap();
    assert_eq!(shrunk.packed_bots, 1);
    assert!(shrunk.packed_items >= 40, "{shrunk:?}");
    assert!(shrunk.bytes_after * 2 < shrunk.bytes_before, "{shrunk:?}");
    // Nothing left to pack: a second shrink packs nothing.
    let again = store.shrink(now, |_| Some(u64::MAX)).await.unwrap();
    assert_eq!((again.packed_bots, again.packed_items), (0, 0));
    drop(store);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let reads = every_read(&mut db, "Bob", &turns);
    let carol = (written.iter())
        .map(|turn| db.turn_view("Carol", *turn))
        .collect::<Result<Vec<_>>>()
        .unwrap();
    drop(db);
    let conn = Connection::open(&path).unwrap();
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    assert_eq!(reads, before);
    assert_eq!(carol.len(), 30);
    assert!(
        carol.iter().all(|view| view["status"] == "completed"),
        "{carol:?}"
    );
    assert_eq!(mode, 2);
    assert_eq!(check, "ok");
    remove_store(&path);
}

/// A file system with less free than the `VACUUM` may write there: the
/// shrink is refused before it changes anything, and says what it needs.
#[tokio::test]
async fn a_shrink_without_room_is_refused_and_changes_nothing() {
    let (path, _, _) = shrinkable_store("shrink-no-room");
    let (store, _publications) = Store::open(&path).await.unwrap();
    let now = epoch_now() as i64;
    let file = || std::fs::read(&path).unwrap();
    let before = file();
    let plan = store.shrink_plan(now, |_| Some(1)).await.unwrap();
    assert!(!plan.needs.is_empty());
    assert!(plan.needs.iter().all(|need| need.bytes > 1));
    assert_eq!(plan.json()["room"], false);
    let refused = store.shrink(now, |_| Some(1)).await.unwrap_err();
    assert_eq!(refused.code, "store_shrink_no_room");
    // So with a file system whose room cannot be read.
    let unknown = store.shrink(now, |_| None).await.unwrap_err();
    assert_eq!(unknown.code, "store_shrink_no_room");
    let packed: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM nodes WHERE packed IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(packed, 0);
    assert_eq!(file(), before);
    drop(store);
    remove_store(&path);
}

/// What a client reads of a bot's history, every way it can.
fn every_read(db: &mut Database, name: &str, turns: &[i64]) -> Vec<Value> {
    let mut reads = vec![json!(stored(db, name))];
    for seq in 1..=turns.len() as i64 {
        reads.push(db.history_read(name, seq, 0, 65536).unwrap());
    }
    reads.push(db.history_search(name, "repeats", None, false).unwrap());
    let nodes = db.history_nodes(name, None, 400, None, true).unwrap();
    let ids: Vec<i64> = nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node["node"].as_i64())
        .collect();
    reads.push(nodes);
    reads.push(db.history_items(name, &ids).unwrap());
    for turn in turns {
        reads.push(db.turn_view(name, *turn).unwrap());
    }
    reads
}

#[test]
fn a_new_store_gives_freed_pages_back_from_its_first_write() {
    let path = std::env::temp_dir().join(format!("agent-new-store-{}.sqlite", std::process::id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    // A new store is never rewritten as it opens: its mode holds from the
    // start, or not at all.
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, 2);
    drop(db);
    drop(conn);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// Codex packs a rollout nobody touched for a week, and unpacks one it
/// resumes: a bot with no turn in a week has its items packed, each only
/// when that is smaller, and every read gives back what was written, byte
/// for byte. A bot still at work stays plain; one packed that works again
/// is unpacked, and packed again a week after.
#[test]
fn an_idle_bots_items_are_packed_and_read_back_as_written() {
    let path = std::env::temp_dir().join(format!("agent-pack-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    db.create("Carol", Some("/synthetic"), binding()).unwrap();
    let words = "an answer that repeats itself. ".repeat(300);
    // Words of 4 KiB or more live only in the node they became.
    let long_prompt = "a long prompt that repeats. ".repeat(200);
    let mut turns = Vec::new();
    for (index, prompt) in ["short", long_prompt.as_str(), "tiny"].iter().enumerate() {
        let turn = db
            .begin(
                "Bob",
                &format!("r{index}"),
                prompt,
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(
            turn,
            vec![assistant(&format!("{index} {words}")), assistant("ok")],
            &[],
            None,
        )
        .unwrap();
        db.finish(turn, None).unwrap();
        turns.push(turn);
    }
    let carol = db
        .begin(
            "Carol",
            "c",
            "hello",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(carol, vec![assistant(&words)], &[], None)
        .unwrap();
    let before = every_read(&mut db, "Bob", &turns);
    let conn = Connection::open(&path).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    let packed = || count("SELECT count(*) FROM nodes WHERE packed IS NOT NULL");
    // A week passes for those named: their last turns move back.
    let age = |names: &str| {
        conn.execute(
            &format!(
                "UPDATE bots SET last_finished_ms=last_finished_ms-{} WHERE name IN ({names})",
                PACK_IDLE_MS + 1_000
            ),
            [],
        )
        .unwrap();
    };
    // Within the week nothing is packed, and the next pass is due when
    // Bob's last turn is a week old.
    let now = epoch_now() as i64;
    let Pack::Due(due) = db.to_pack(now, 0, true).unwrap() else {
        panic!("nothing is due yet");
    };
    assert!(due > now && due <= now + PACK_IDLE_MS);
    assert_eq!(packed(), 0);
    age("'Bob'");
    // While a turn runs anywhere, nothing is packed: due, it waits.
    assert!(matches!(db.to_pack(now, 0, false).unwrap(), Pack::Due(due) if due <= now));
    assert!(pack_all(&mut db, now) > 0);
    // The prompts and long answers are packed; "ok" would grow, so it
    // stays plain.
    assert_eq!(packed(), 6);
    assert_eq!(
        count("SELECT count(*) FROM nodes WHERE packed IS NULL AND instr(item,'\"ok\"')>0"),
        3
    );
    assert_eq!(every_read(&mut db, "Bob", &turns), before);
    // Carol's turn runs: none of hers is packed, then or after it ends,
    // until she too has been idle a week.
    assert_eq!(pack_all(&mut db, now), 0);
    // A turn that ends tells packing only when the bot has packed items.
    let shared = db.shared();
    let told = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_millis(10), shared.woken())
                    .await
                    .is_ok()
            })
    };
    db.finish(carol, None).unwrap();
    assert!(!told());
    assert_eq!(pack_all(&mut db, now), 0);
    assert_eq!(packed(), 6);
    // A fork of a packed history reads it whole.
    db.fork("Bob", "Ben", Fork::default()).unwrap();
    assert_eq!(stored(&mut db, "Ben"), stored(&mut db, "Bob"));
    // Bob works again: the turn reads his packed history, and once it
    // ends the next pass, due at once, unpacks it.
    let next = db
        .begin(
            "Bob",
            "r9",
            "again",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.append(next, vec![assistant("again")], &[], None)
        .unwrap();
    db.finish(next, None).unwrap();
    assert!(told());
    let all = stored(&mut db, "Bob");
    assert_eq!(
        all[..before[0].as_array().unwrap().len()],
        before[0].as_array().unwrap()[..]
    );
    assert_eq!(all.len(), before[0].as_array().unwrap().len() + 2);
    let woke = every_read(&mut db, "Bob", &turns);
    let Pack::Due(due) = db.to_pack(now, i64::MAX, true).unwrap() else {
        panic!("a pass from the start finds Bob");
    };
    assert!(due <= now);
    // Unpacking does not wait for turns to end.
    assert!(matches!(db.to_pack(now, 0, false).unwrap(), Pack::Batch(_)));
    assert!(pack_all(&mut db, now) > 0);
    assert_eq!(packed(), 0);
    assert_eq!(
        count("SELECT count(*) FROM bots WHERE packed_node IS NOT NULL AND name='Bob'"),
        0
    );
    assert_eq!(stored(&mut db, "Bob"), all);
    assert_eq!(every_read(&mut db, "Bob", &turns), woke);
    // A week after their last turns, Bob's whole history and Carol's are
    // packed again; Ben, who has had no turn, holds nothing of his own.
    age("'Bob','Carol'");
    assert_eq!(pack_all(&mut db, now), 2);
    assert_eq!(packed(), 10);
    assert_eq!(stored(&mut db, "Bob"), all);
    assert_eq!(
        stored(&mut db, "Ben"),
        before[0].as_array().unwrap().clone()
    );
    drop(conn);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// A history longer than a batch packs and unpacks a stretch at a time,
/// each pass going on where the last ended, and reads back whole between.
#[test]
fn a_long_history_packs_and_unpacks_a_stretch_at_a_time() {
    let path = std::env::temp_dir().join(format!("agent-pack-long-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let mut turns = Vec::new();
    for index in 0..4 {
        let turn = db
            .begin(
                "Bob",
                &format!("r{index}"),
                &format!("turn {index}"),
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        let words = format!("{index} words that come back. ").repeat(24_000);
        db.append(turn, vec![assistant(&words)], &[], None).unwrap();
        db.finish(turn, None).unwrap();
        turns.push(turn);
    }
    let before = every_read(&mut db, "Bob", &turns);
    let conn = Connection::open(&path).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    conn.execute(
        &format!(
            "UPDATE bots SET last_finished_ms=last_finished_ms-{}",
            PACK_IDLE_MS + 1_000
        ),
        [],
    )
    .unwrap();
    let now = epoch_now() as i64;
    assert!(pack_all(&mut db, now) >= 2);
    assert_eq!(
        count("SELECT count(*) FROM nodes WHERE packed IS NOT NULL"),
        8
    );
    assert_eq!(every_read(&mut db, "Bob", &turns), before);
    // It works again (a turn just ended): unpacked a stretch at a time too.
    conn.execute("UPDATE bots SET last_finished_ms=?", [now])
        .unwrap();
    assert!(pack_all(&mut db, now) >= 2);
    assert_eq!(
        count("SELECT count(*) FROM nodes WHERE packed IS NOT NULL"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM bots WHERE packed_node IS NOT NULL"),
        0
    );
    assert_eq!(every_read(&mut db, "Bob", &turns), before);
    drop(conn);
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// A text many bots hold is kept once: instructions, and what the events
/// of kept configures carry, which read back as they were given. A text
/// goes once nothing holds it.
#[test]
fn texts_bots_hold_are_kept_once_and_read_back_whole() {
    let mut db = db();
    let rules = "rule ".repeat(4_000);
    let tools =
        json!([{"name":"exec","description":"d".repeat(2_000),"parameters":{"type":"object"}}]);
    let mut ids = Vec::new();
    for name in ["Bob", "Carol", "Dave"] {
        let mut bot = binding();
        bot.instructions = &rules;
        ids.push(db.create(name, Some("/synthetic"), bot).unwrap().0.bot_id);
    }
    let kept = json!({"instructions": "new rules", "declare": tools,
        "compaction_instructions": "keep it", "settings": {"speed": null}});
    for (name, id) in ["Bob", "Carol"].iter().zip(&ids) {
        db.keep_configure(name, *id, 7, &kept).unwrap();
    }
    db.configure_failed("Bob", &Error::with("provider_unavailable", "gone"))
        .unwrap();
    let events = db
        .events_of_kinds(&["configure_pending", "configure_failed"], 0, 256)
        .unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(event["data"]["configure_pending"], kept, "{event}");
        assert!(event["data"].get("texts").is_none());
    }
    assert_eq!(
        db.events("Carol", 0, 256).unwrap()["events"][1]["data"]["configure_pending"],
        kept
    );
    assert_eq!(db.inspect("Dave").unwrap().instructions, rules);
    // A bot's instructions changed and changed back read whole; the old
    // text stays while another bot holds it.
    assert!(db.set_instructions("Dave", None, "mine").unwrap());
    assert_eq!(db.inspect("Dave").unwrap().instructions, "mine");
    assert_eq!(db.inspect("Bob").unwrap().instructions, rules);
    assert!(!db.set_instructions("Dave", None, "mine").unwrap());
    assert_eq!(
        db.set_compaction("Dave", None, Some(Some("short")), None)
            .unwrap(),
        vec!["compaction_instructions"]
    );
    assert_eq!(
        db.inspect("Dave")
            .unwrap()
            .compaction_instructions
            .as_deref(),
        Some("short")
    );
    // Deleting a bot lets go of what only it held; what Carol's event
    // holds stays readable.
    db.delete_bot("Bob").unwrap();
    db.delete_bot("Dave").unwrap();
    let events = db.events_of_kinds(&["configure_pending"], 0, 256).unwrap()["events"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["configure_pending"], kept);
    assert_eq!(db.inspect("Carol").unwrap().instructions, rules);
}

/// The text of a user item in either family.
fn user_text(item: &Value) -> Option<&str> {
    (item["role"] == "user").then_some(())?;
    item["content"][0]["text"].as_str()
}

/// A turn an interrupt ends leaves the model one note after all it holds,
/// as Codex records an interrupted turn: the next turn's request reads the
/// stopped turn, the note, then its own prompt. The note starts no turn,
/// clients are told what it is, and a turn that ends any other way leaves
/// none.
#[test]
fn an_interrupted_turn_leaves_one_note_after_its_items_and_no_other_end_does() {
    for family in [Family::Responses, Family::Anthropic] {
        let mut db = db();
        db.create(
            "Bob",
            Some("/synthetic"),
            Binding {
                family,
                ..binding()
            },
        )
        .unwrap();
        let run = |db: &mut Database, prompt: &str, error: Option<&str>| {
            let turn = db
                .begin(
                    "Bob",
                    prompt,
                    prompt,
                    true,
                    &TurnOptions::default(),
                    allow_provider,
                )
                .unwrap()
                .turn;
            db.append(turn, vec![assistant(&format!("{prompt} reply"))], &[], None)
                .unwrap();
            db.finish(turn, error.map(Error::new).as_ref()).unwrap();
        };
        run(&mut db, "first", None);
        run(&mut db, "second", Some("provider_failed"));
        run(&mut db, "third", Some("process_interrupted"));
        let notes = |db: &mut Database| {
            (stored(db, "Bob").iter())
                .filter(|item| user_text(item) == Some(agent_runtime::store::STOPPED))
                .count()
        };
        assert_eq!(notes(&mut db), 0);
        run(&mut db, "stopped", Some("cancelled"));
        let head = db.inspect("Bob").unwrap().head.unwrap();
        assert_eq!(db.inspect("Bob").unwrap().status, "interrupted");
        let read = db.history_items("Bob", &[head]).unwrap();
        assert_eq!(read["items"][0]["stop_note"], true);
        assert_eq!(
            user_text(&read["items"][0]["item"]),
            Some(agent_runtime::store::STOPPED)
        );
        // No one sent it.
        for field in ["from", "origin", "person", "message", "handle"] {
            assert!(read["items"][0].get(field).is_none(), "{field}");
        }
        run(&mut db, "next", None);
        let history = stored(&mut db, "Bob");
        let words: Vec<&str> = history.iter().filter_map(user_text).collect();
        assert_eq!(
            words,
            [
                "first",
                "second",
                "third",
                "stopped",
                agent_runtime::store::STOPPED,
                "next"
            ]
        );
        // The stopped turn's reply, then the note, then the next prompt.
        let at = (history.iter())
            .position(|item| user_text(item) == Some(agent_runtime::store::STOPPED))
            .unwrap();
        assert_eq!(
            history[at - 1]["content"][0]["text"],
            "stopped reply",
            "{history:?}"
        );
        assert_eq!(user_text(&history[at + 1]), Some("next"));
        // It starts no turn: the history holds five turns, the note in the
        // stopped one's.
        let nodes = db.history_nodes("Bob", None, 400, None, false).unwrap();
        let turns: std::collections::BTreeSet<i64> = (nodes["nodes"].as_array().unwrap().iter())
            .filter_map(|node| node["turn"].as_i64())
            .collect();
        assert_eq!(turns.len(), 5);
        let listed = (nodes["nodes"].as_array().unwrap().iter())
            .find(|node| node["node"] == head)
            .unwrap();
        let stopped = (db.history_items("Bob", &[head - 1]).unwrap()["items"][0]["item"]["content"]
            [0]["text"])
            .clone();
        assert_eq!(stopped, "stopped reply");
        assert_eq!(
            listed["turn"],
            (nodes["nodes"].as_array().unwrap().iter())
                .find(|node| node["node"] == head - 1)
                .unwrap()["turn"]
        );
        // Only it is marked.
        let ids: Vec<i64> = (nodes["nodes"].as_array().unwrap().iter())
            .filter_map(|node| node["node"].as_i64())
            .collect();
        let marked: Vec<i64> = (db.history_items("Bob", &ids).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter())
        .filter(|entry| entry["stop_note"] == true)
        .filter_map(|entry| entry["node"].as_i64())
        .collect();
        assert_eq!(marked, [head]);
    }
}

/// Schema 115 marks the note an interrupted turn leaves: a store from 114
/// opens with nothing marked and marks the next one.
#[test]
fn schema_115_marks_stop_notes() {
    let path = std::env::temp_dir().join(format!("agent-schema115-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
    }
    // As 114 had it: no `stop_notes`.
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE stop_notes; PRAGMA user_version=114;")
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    db.finish(turn, Some(&Error::new("cancelled"))).unwrap();
    let head = db.inspect("Bob").unwrap().head.unwrap();
    assert_eq!(
        db.history_items("Bob", &[head]).unwrap()["items"][0]["stop_note"],
        true
    );
    drop(db);
    let _ = std::fs::remove_file(&path);
}

/// Schema 114 keeps the texts bots hold once: a store from 113 reads the
/// same after, and release/store_down.py takes it back.
#[test]
fn schema_114_keeps_texts_once() {
    let path = std::env::temp_dir().join(format!("agent-schema114-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let rules = "rule ".repeat(4_000);
    let kept = json!({"instructions": "new rules", "declare": [{"name":"exec"}]});
    let (before, events) = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        for name in ["Bob", "Carol"] {
            let mut bot = binding();
            bot.instructions = &rules;
            bot.compaction_instructions = Some("keep decisions");
            db.create(name, Some("/synthetic"), bot).unwrap();
        }
        let id = db.inspect("Bob").unwrap().bot_id;
        db.keep_configure("Bob", id, 7, &kept).unwrap();
        let events = db.events("Bob", 0, 256).unwrap()["events"].clone();
        (db.inspect("Carol").unwrap(), events)
    };
    // As 113 wrote it: texts whole in their rows and events.
    let old = Connection::open(&path).unwrap();
    old.before_114(&format!(
        "UPDATE events SET data=json_set(json_remove(data,'$.texts'),
            '$.configure_pending',json('{}')) WHERE kind='configure_pending';
         PRAGMA user_version=113;",
        kept
    ))
    .unwrap();
    drop(old);
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    let after = db.inspect("Carol").unwrap();
    assert_eq!(after.instructions, before.instructions);
    assert_eq!(
        after.compaction_instructions,
        before.compaction_instructions
    );
    assert_eq!(db.events("Bob", 0, 256).unwrap()["events"], events);
    let conn = Connection::open(&path).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    // Two bots' rules and compaction instructions, and the event's two.
    assert_eq!(count("SELECT count(*) FROM texts"), 4);
    assert_eq!(
        count("SELECT count(*) FROM events WHERE json_type(data,'$.texts') IS NOT NULL"),
        1
    );
    // The store gives freed pages back to the disk from then on.
    assert_eq!(count("PRAGMA auto_vacuum"), 2);
    drop(db);
    drop(conn);
    let _ = std::fs::remove_file(&path);
}

/// A message may name the speed its turn runs at, as it names its effort:
/// the turn runs at it and its events say it, a resend with another is
/// another request, and a steer joining a running turn keeps it for the
/// bot's next turn as a `configure`'s `speed` setting.
#[test]
fn a_turn_runs_at_the_speed_its_message_names_and_a_steer_keeps_it() {
    use agent_runtime::provider::Speed;
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    let at = |speed, delivery| TurnOptions {
        speed: Some(speed),
        delivery,
        ..TurnOptions::default()
    };
    let running = db
        .begin(
            "Bob",
            "r0",
            "work",
            true,
            &at(Speed::Ultrafast, Delivery::Queue),
            allow_provider,
        )
        .unwrap();
    assert_eq!(running.entry.unwrap()["data"]["speed"], "ultrafast");
    assert_eq!(
        db.context(running.turn).unwrap().speed,
        Some(Speed::Ultrafast)
    );
    let error = db
        .begin(
            "Bob",
            "r0",
            "work",
            true,
            &at(Speed::Fast, Delivery::Queue),
            allow_provider,
        )
        .unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.facts.unwrap()["field"].clone()),
        ("idempotency_conflict", json!("speed"))
    );
    // Queued behind it at standard, and at the bot's own with none named.
    let queued = db
        .begin(
            "Bob",
            "q1",
            "later",
            true,
            &at(Speed::Standard, Delivery::Queue),
            allow_provider,
        )
        .unwrap();
    assert_eq!(queued.entry.unwrap()["data"]["speed"], "standard");
    // A steer's speed is the bot's own from its next turn.
    let steered = db
        .begin(
            "Bob",
            "s1",
            "faster",
            true,
            &at(Speed::Fast, Delivery::Steer),
            allow_provider,
        )
        .unwrap();
    assert!(steered.carried);
    let kept = |db: &Database| db.inspect("Bob").unwrap().configure_pending;
    assert_eq!(kept(&db), Some(json!({"settings": {"speed": "fast"}})));
    // An effort after it keeps the speed kept before.
    db.begin(
        "Bob",
        "s2",
        "harder",
        true,
        &TurnOptions {
            effort: Some("xhigh".into()),
            delivery: Delivery::Steer,
            ..TurnOptions::default()
        },
        allow_provider,
    )
    .unwrap();
    assert_eq!(
        kept(&db),
        Some(
            json!({"settings": {"speed": "fast"}, "model": "openai/synthetic-model",
            "effort": "xhigh"})
        )
    );
    db.finish(running.turn, None).unwrap();
    let (accepted, _) = db.start(queued.turn, allow_provider).unwrap();
    assert_eq!(accepted["data"]["speed"], "standard");
    assert_eq!(
        db.context(queued.turn).unwrap().speed,
        Some(Speed::Standard)
    );
    // Each run lists the speed its message named.
    let turns = db.turns("Bob", 0, None, 8, false).unwrap()["turns"].clone();
    let named: Vec<&Value> = (turns.as_array().unwrap().iter())
        .map(|turn| &turn["speed"])
        .collect();
    assert_eq!(named, [&json!("ultrafast"), &json!("standard")]);
    // One that names none runs at the bot's own.
    db.create("Ann", Some("/synthetic"), binding()).unwrap();
    let plain = db
        .begin(
            "Ann",
            "r0",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap();
    assert_eq!(plain.entry.unwrap()["data"]["speed"], "standard");
    assert_eq!(db.context(plain.turn).unwrap().speed, None);
}

/// Schema 116 keeps the speed a message names, and the turn it opens: a
/// store from 115 opens with both, its earlier turns at their bots' own.
#[test]
fn schema_116_keeps_each_messages_speed() {
    let path = std::env::temp_dir().join(format!("agent-schema116-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let earlier = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic"), binding()).unwrap();
        db.begin(
            "Bob",
            "r0",
            "work",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn
    };
    // As 115 had them: no `speed` on either.
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "ALTER TABLE messages DROP COLUMN speed; ALTER TABLE turns DROP COLUMN speed;
             PRAGMA user_version=115;",
        )
        .unwrap();
    let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    assert_eq!(db.context(earlier).unwrap().speed, None);
    db.finish(earlier, None).unwrap();
    let turn = db
        .begin(
            "Bob",
            "r1",
            "work",
            true,
            &TurnOptions {
                speed: Some(agent_runtime::provider::Speed::Fast),
                ..TurnOptions::default()
            },
            allow_provider,
        )
        .unwrap()
        .turn;
    assert_eq!(
        db.context(turn).unwrap().speed,
        Some(agent_runtime::provider::Speed::Fast)
    );
    drop(db);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn schema_123_reads_its_forks_and_the_relations_store_down_left_beside_it() {
    let path = std::env::temp_dir().join(format!("agent-relations-{}.sqlite", std::process::id()));
    let kept = format!("{}.relations.jsonl", path.display());
    let _ = std::fs::remove_file(&path);
    let node = {
        let mut db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
        db.create("Bob", Some("/synthetic/bob"), binding()).unwrap();
        let turn = db
            .begin(
                "Bob",
                "r1",
                "first",
                true,
                &TurnOptions::default(),
                allow_provider,
            )
            .unwrap()
            .turn;
        db.append(turn, vec![assistant("answer one")], &[], None)
            .unwrap();
        let node = db.finish(turn, None).unwrap().last().unwrap()["data"]["checkpoint"]
            .as_i64()
            .unwrap();
        db.fork("Bob", "Copy", Fork::default()).unwrap();
        db.fork("Copy", "Third", Fork::default()).unwrap();
        node
    };
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE relations; DROP TABLE forks; PRAGMA user_version=123;")
        .unwrap();
    // What store_down.py wrote: one relation on Bob's reply, one on a
    // node since freed, a fork whose bot is gone, and Copy's fork, which
    // read relations up to 5 whose bots are gone too.
    let row = |id: i64, on: i64| {
        json!({"id":id,"bot_id":1,"kind":"reaction","node":on,"call_id":null,"at":on,
            "message":null,"body":"{\"key\":\"+1\"}","author":null,"request_id":null,"written_ms":5})
    };
    std::fs::write(
        &kept,
        format!(
            "{}\n{}\n{}\n{}\n{}\n",
            row(1, node),
            row(2, node + 1000),
            // Taken in from a message since deleted: its entries hold it.
            json!({"id":3,"bot_id":1,"kind":"note","node":node,"call_id":null,"at":node,
                "message":999,"body":null,"author":null,"request_id":null,"written_ms":5}),
            json!({"bot_id":99,"source":1,"node":node,"upto":2,"fork":true}),
            json!({"bot_id":2,"source":1,"node":node,"upto":5,"fork":true})
        ),
    )
    .unwrap();
    let db = Database::initialize(Connection::open(&path).unwrap()).unwrap();
    for bot in ["Bob", "Copy", "Third"] {
        let listed = db
            .relations(bot, &["reaction".to_owned()], None, None, 64)
            .unwrap();
        assert_eq!(
            listed["relations"],
            json!([{"id":1,"kind":"reaction","node":node,"at":node,"written_ms":5,
                "body":{"key":"+1"}}]),
            "{bot}"
        );
        let read = db.history_items(bot, &[node]).unwrap();
        assert_eq!(
            read["items"][0]["relations"][0], listed["relations"][0],
            "{bot}"
        );
    }
    let noted = db
        .relations("Bob", &["note".to_owned()], None, None, 64)
        .unwrap();
    assert_eq!(noted["relations"].as_array().unwrap().len(), 1, "{noted}");
    // The next relation is numbered past what Copy reads.
    let next: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='relations'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(next, 5);
    let _ = std::fs::remove_file(&kept);
    let _ = std::fs::remove_file(&path);
}

/// A lead's turn of notes and the replies it answered them with, no tool
/// rounds: the prompt, then `count` times a reply of about `reply` bytes in
/// `family`'s shape and a note steered in after it. The prompt, the notes.
fn notes_and_replies_turn(
    db: &mut Database,
    family: Family,
    count: usize,
    reply: usize,
) -> (i64, Vec<i64>) {
    let turn = db
        .begin(
            "Bob",
            "lead",
            "watch the tasks",
            true,
            &TurnOptions::default(),
            allow_provider,
        )
        .unwrap()
        .turn;
    let prompt = db.inspect("Bob").unwrap().head.unwrap();
    let steer = TurnOptions {
        delivery: Delivery::Steer,
        ..TurnOptions::default()
    };
    let mut notes = Vec::new();
    for n in 0..count {
        let words = format!("noted {n} {}", "w".repeat(reply));
        let item = match family {
            Family::Responses => assistant(&words),
            Family::Anthropic => serde_json::to_vec(
                &json!({"role":"assistant","content":[{"type":"text","text":words}]}),
            )
            .unwrap()
            .into(),
        };
        db.append(turn, vec![item], &[], None).unwrap();
        db.begin(
            "Bob",
            &format!("note{n}"),
            &format!("note {n} from a task"),
            true,
            &steer,
            allow_provider,
        )
        .unwrap();
        let absorbed = db
            .absorb(
                turn,
                None,
                8 << 20,
                4096,
                ContextUsage::default(),
                false,
                true,
            )
            .unwrap();
        notes.push(absorbed.outcomes[0].1["node"].as_i64().unwrap());
    }
    db.append(turn, vec![assistant("done")], &[], None).unwrap();
    db.finish(turn, None).unwrap();
    (prompt, notes)
}

fn binding_for(family: Family) -> Binding<'static> {
    Binding {
        family,
        compaction_instructions: Some("Summarize."),
        ..binding()
    }
}

#[test]
fn a_turn_of_notes_and_replies_is_cut_before_a_note_that_follows_a_reply() {
    // A lead answers each note in words and calls no tool: the turn has no
    // round start and no two messages in a row, yet a cut may fall before
    // any note, the prompt kept beside the tail, on either family.
    for family in [Family::Responses, Family::Anthropic] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding_for(family))
            .unwrap();
        let (prompt, notes) = notes_and_replies_turn(&mut db, family, 8, 2000);
        let plan = compaction_plan(&db, "Bob", 5000, 64 << 10, 256)
            .unwrap()
            .unwrap();
        assert_eq!(plan.pinned, Some(prompt), "{family:?}");
        assert!(notes.contains(&plan.cut), "{family:?}");
        let limit = ContextUsage {
            bytes: 64 << 10,
            items: 256,
        };
        db.compact("Bob", &plan, "summary", None, 0, limit, Value::Null)
            .unwrap();
        // The prompt, the notes kept beside it, then the tail from the cut.
        let window = db.window("Bob", 64 << 10, 256).unwrap().unwrap();
        assert_eq!(window.ids.first(), Some(&prompt));
        let at = window.ids.iter().position(|id| *id == plan.cut).unwrap();
        assert!(window.ids[1..at].iter().all(|id| notes.contains(id)));
    }
}

#[test]
fn catch_up_summarizes_a_long_turn_of_notes_and_replies_in_steps() {
    // Dec 7: a small turn, then a turn of notes and replies larger than a
    // step. With no cut inside the long turn, the only step was the small
    // turn, smaller than the summary written for it, refused at every
    // boundary. Each step now ends before a note inside the long turn and
    // installs, with a summary as long as it may be, until the backlog is
    // caught up.
    for family in [Family::Responses, Family::Anthropic] {
        let mut db = db();
        db.create("Bob", Some("/synthetic"), binding_for(family))
            .unwrap();
        converse(&mut db, "Bob", 1);
        let (_, notes) = notes_and_replies_turn(&mut db, family, 60, 3000);
        converse(&mut db, "Bob", 2);
        let limit = ContextUsage {
            bytes: 256 << 10,
            items: 4096,
        };
        let mut steps = 0;
        while let Some(plan) = compaction_plan(&db, "Bob", 1, 48 << 10, 4096).unwrap() {
            assert!(
                !plan.unread,
                "{family:?}: the long turn is read, not skipped"
            );
            let summary = "s".repeat(plan.summary_bytes);
            db.compact("Bob", &plan, &summary, None, 48, limit, Value::Null)
                .unwrap_or_else(|error| panic!("{family:?} step {steps}: {error:?}"));
            steps += 1;
            if !plan.catch_up {
                break;
            }
            // A step a turn, as each turn's end takes one.
            converse(&mut db, "Bob", 10 + steps);
        }
        assert!(steps > 2, "{family:?}: {steps}");
        let window = db.window("Bob", i64::MAX, i64::MAX).unwrap().unwrap();
        assert!(!window.ids.contains(&notes[0]), "{family:?}");
    }
}

#[test]
fn a_summary_is_bounded_by_what_it_replaces() {
    // A first step over one small turn may write no more than the turn:
    // any more would make the view bigger, and the install refuse it.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding_for(Family::Responses))
        .unwrap();
    converse(&mut db, "Bob", 1);
    notes_and_replies_turn(&mut db, Family::Responses, 60, 3000);
    let plan = compaction_plan(&db, "Bob", 1, 48 << 10, 4096)
        .unwrap()
        .unwrap();
    let span: usize = plan.sizes.iter().map(|size| *size as usize).sum();
    assert!(
        plan.summary_bytes <= span,
        "{} > {span}",
        plan.summary_bytes
    );
}

#[test]
fn a_summary_that_does_not_shrink_the_view_says_what_was_weighed() {
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding_for(Family::Responses))
        .unwrap();
    for n in 1..=3 {
        converse(&mut db, "Bob", n);
    }
    let plan = compaction_plan(&db, "Bob", 1, 64 << 10, 256)
        .unwrap()
        .unwrap();
    let limit = ContextUsage {
        bytes: 64 << 10,
        items: 256,
    };
    let error = db
        .compact("Bob", &plan, &"s".repeat(4096), None, 0, limit, Value::Null)
        .unwrap_err();
    assert_eq!(error.code, "compaction_not_smaller");
    let facts = error.facts.unwrap();
    assert!(facts["after_bytes"].as_u64() >= facts["before_bytes"].as_u64());
    assert_eq!(facts["summary_bytes"], 4096);
    assert_eq!(facts["previous_summary_bytes"], 0);
    assert_eq!(facts["span_items"], plan.ids.len());
    for key in ["before_items", "after_items", "span_bytes", "pinned"] {
        assert!(facts.contains_key(key), "{key}");
    }
}

#[test]
fn a_summary_that_lands_as_its_bot_is_deleted_is_refused() {
    // A summary started as a turn ended can land between a deletion's
    // pieces; the deletion has cleared the bot's view and goes on to free
    // the nodes a summary would name, so the summary is refused.
    let mut db = db();
    db.create("Bob", Some("/synthetic"), binding()).unwrap();
    for n in 1..=5 {
        converse(&mut db, "Bob", n);
    }
    let plan = compaction_plan(&db, "Bob", 1, i64::MAX, i64::MAX)
        .unwrap()
        .unwrap();
    let bot = db.inspect("Bob").unwrap();
    let after = agent_runtime::store::AfterTurn {
        turn: 5,
        base: bot.compaction,
        setup: bot.summary_setup(),
    };
    let (id, mut piece) = db.start_delete_bot("Bob", 4).unwrap();
    assert_eq!(piece["done"], false, "{piece}");
    let installed = db.compact_after(
        "Bob",
        &plan,
        "summary",
        None,
        0,
        agent_runtime::store::ContextUsage {
            bytes: 1 << 20,
            items: 1 << 20,
        },
        Value::Null,
        after,
    );
    assert_eq!(installed.unwrap_err().code, "compaction_stale");
    while piece["done"] != true {
        piece = db.delete_bot_piece("Bob", id, None, 4).unwrap();
    }
    assert_eq!(db.inspect("Bob").unwrap_err().code, "bot_not_found");
}

#[test]
fn next_expiry_handles_empty_expired_future_both_and_deleting() {
    let mut db = db();
    // Empty store.
    assert_eq!(db.next_expiry(1_000).unwrap(), (None, false));

    db.create("src", Some("/synthetic"), binding()).unwrap();
    converse(&mut db, "src", 1);
    assert_eq!(db.next_expiry(1_000).unwrap(), (None, false));

    for (name, expire_ms) in [
        ("f1", 10_000),
        ("f2", 20_000),
        ("f3", 30_000),
        ("f4", 40_000),
    ] {
        db.fork(
            "src",
            name,
            Fork {
                expire_ms: Some(expire_ms),
                ..Fork::default()
            },
        )
        .unwrap();
        // Give each fork own turns so `start_delete_bot(..., 1)` leaves it in `deleting`.
        for n in 1..=3 {
            converse(&mut db, name, n);
        }
    }
    let at = |db: &Database, name: &str| db.inspect(name).unwrap().expires_at.unwrap();
    let (t1, t2, t3, t4) = (at(&db, "f1"), at(&db, "f2"), at(&db, "f3"), at(&db, "f4"));
    assert!(t1 < t2 && t2 < t3 && t3 < t4, "{t1} {t2} {t3} {t4}");

    // Future only.
    assert_eq!(db.next_expiry(t1 - 1).unwrap(), (Some(t1), false));
    // Boundary: f1 == now is due; next future is f2.
    assert_eq!(db.next_expiry(t1).unwrap(), (Some(t2), true));
    // Both expired (f1, f2) and future (f3, f4).
    assert_eq!(db.next_expiry(t2 + 1).unwrap(), (Some(t3), true));
    // Expired only.
    assert_eq!(db.next_expiry(t4).unwrap(), (None, true));
    assert_eq!(db.next_expiry(t4 + 10_000).unwrap(), (None, true));

    // Mark earliest due (f1) and earliest future (f3) as deleting: both excluded.
    for name in ["f1", "f3"] {
        let (_, piece) = db.start_delete_bot(name, 1).unwrap();
        assert_eq!(piece["done"], false, "{name} should stay deleting");
    }
    // At now=t1, only deleting f1 is <= now, so due=false and next=f2.
    assert_eq!(db.next_expiry(t1).unwrap(), (Some(t2), false));
    // At now=t2, f2 is due, deleting f3 is skipped, next=f4.
    assert_eq!(db.next_expiry(t2).unwrap(), (Some(t4), true));
    // Mark remaining expiring bots as deleting -> empty result.
    for name in ["f2", "f4"] {
        let (_, piece) = db.start_delete_bot(name, 1).unwrap();
        assert_eq!(piece["done"], false, "{name} should stay deleting");
    }
    assert_eq!(db.next_expiry(t2).unwrap(), (None, false));
}

#[test]
fn relations_matching_handles_prefix_exact_and_wildcard_with_forks() {
    let mut db = db();
    for src in ["p1.src", "p2.src"] {
        db.create(src, Some("/synthetic"), binding()).unwrap();
        converse(&mut db, src, 1);
        let head = db.inspect(src).unwrap().head.unwrap();
        db.relate(
            src,
            head,
            agent_runtime::store::RelatesTo {
                kind: "note".into(),
                node: Some(head),
                call_id: None,
                body: Some(json!({"src": src}).to_string()),
                flag: None,
            },
            &format!("rel-{src}"),
        )
        .unwrap();
    }
    db.fork("p1.src", "p1.fork", Fork::default()).unwrap();
    db.fork("p1.src", "p1.del", Fork::default()).unwrap();
    for n in 1..=3 {
        converse(&mut db, "p1.del", n);
    }
    let (_, piece) = db.start_delete_bot("p1.del", 1).unwrap();
    assert_eq!(piece["done"], false, "p1.del should stay deleting");
    db.fork("p2.src", "p2.fork", Fork::default()).unwrap();
    db.fork("p1.src", "other.fork", Fork::default()).unwrap();

    let kinds = vec!["note".to_owned()];
    let bots_in = |pattern: &str| {
        let page = db.relations(pattern, &kinds, None, None, 64).unwrap();
        let mut bots: Vec<String> = page["relations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["bot"].as_str().unwrap_or(pattern).to_owned())
            .collect();
        bots.sort();
        bots
    };

    // Prefix glob seeks bots(name) and includes forks in p1.*, excluding deleting.
    assert_eq!(bots_in("p1.*"), vec!["p1.fork", "p1.src"]);
    assert_eq!(bots_in("p2.*"), vec!["p2.fork", "p2.src"]);
    assert_eq!(bots_in("other.*"), vec!["other.fork"]);
    // Exact name lookup (single-bot path).
    assert_eq!(bots_in("p1.fork"), vec!["p1.fork"]);
    // Wildcard and prefixless glob scan forks directly.
    assert_eq!(
        bots_in("*"),
        vec!["other.fork", "p1.fork", "p1.src", "p2.fork", "p2.src"]
    );
    assert_eq!(bots_in("*.fork"), vec!["other.fork", "p1.fork", "p2.fork"]);
}

#[test]
fn page_without_records_resolves_shared_tool_lists_for_tool_choice_bots() {
    let mut db = db();
    let make = |name: &str| Declared {
        name: name.into(),
        description: format!("{name} tool"),
        parameters: json!({"type":"object"}),
        result: "ok".into(),
        inherit: Inherit::All,
        answered_by: None,
        expire_ms: None,
        grammar: None,
        steps: false,
        gate_daemon_steps: false,
        yields: false,
        kind: None,
        description_sandboxed: None,
        ends_turn: false,
    };
    let set_tools = ToolList::new(vec![make("shared_set_tool")]).unwrap();
    db.declare_set("core", &set_tools, true).unwrap();
    let own_a = ToolList::new(vec![make("own_a")]).unwrap();
    let own_b = ToolList::new(vec![make("own_b")]).unwrap();
    let sets = vec!["core".to_owned()];

    for i in 0..8 {
        let mut b = binding();
        b.declared = Some(if i % 2 == 0 { &own_a } else { &own_b });
        b.sets = Some(&sets);
        db.create(&format!("w{i:02}"), Some("/synthetic"), b)
            .unwrap();
    }

    // Drop local references so weak ToolList interning does not mask DB reloads.
    drop(own_a);
    drop(own_b);

    let light = db.list(None, 32, None, false, None, false, None).unwrap();
    let full = db.records(None, 32, None, false, false).unwrap();
    let light_bots = light["bots"].as_array().unwrap();
    let full_bots = full["bots"].as_array().unwrap();
    assert_eq!(light_bots.len(), 8);
    assert_eq!(full_bots.len(), 8);
    for (i, (l, f)) in light_bots.iter().zip(full_bots.iter()).enumerate() {
        assert_eq!(l["declared_digest"], f["declared_digest"], "bot {i}");
        assert!(l["declared_digest"].as_str().is_some(), "bot {i}");
        assert_eq!(l["sets"], json!(["core"]), "bot {i}");
        let want = if i % 2 == 0 {
            json!(["shared_set_tool", "own_a"])
        } else {
            json!(["shared_set_tool", "own_b"])
        };
        assert_eq!(f["declared"], want, "bot {i}");
    }
}
