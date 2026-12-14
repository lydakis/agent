use super::*;
use serde_json::json;

const NAME: &str = "shop.audit";

fn subject() -> Value {
    json!({"name": NAME, "bot_id": 12, "head": 71, "running_turn": 23,
        "status":"waiting", "created_by":"shop.lead", "created_by_id":1,
        "waiting_on":{"handles":["shop.test/6","proc:23"],"any":true,
            "deadline_ms":222,"pending":["private"]},
        "last":{"turn":21,"status":"failed","error":"private"}})
}

fn page(bot: Value) -> Value {
    json!({"bots":[bot],"cursor": 140})
}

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
    let reading = sample(&nodes(), &data);
    assert_eq!(reading["step"], "Compare revised results");
    assert_eq!(reading["node"], 70);
    assert_eq!(reading["turn"], 23);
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
    ambiguous["items"][1]["item"]["arguments"] = json!(r#"{"steps":["[>] First","[>] Second"]}"#);
    assert!(sample(&nodes(), &ambiguous).is_null());
}

#[test]
fn only_the_board_can_say_what_work_is_still_held() {
    let mut posts = vec![
        json!({"by":"shop.lead","title":"Audit the exports","board":"shop/check","do":"open"}),
        json!({"do":"take","by":NAME,"by_id":12}),
    ];
    let held = |posts: &[Value]| holding("exports", NAME, 12, posts);
    let item = json!(held(&posts));
    assert_eq!(item["thread"], "exports");
    assert_eq!(item["revision"], 2);
    assert_eq!(item["title"], "Audit the exports");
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

// The real client protocol; no subscription, acknowledgement, global listing,
// per-child lookups or history walks. The response window, not fleet size,
// bounds all returned data.
pub(crate) async fn service(reply: impl Fn(&Value) -> Value + Send + 'static) -> Arc<Client> {
    Client::connect(&listen(1, reply)).await.unwrap().0
}

fn listen(reads: usize, reply: impl Fn(&Value) -> Value + Send + 'static) -> std::path::PathBuf {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (root, dir) = crate::testing::fixture();
    std::fs::create_dir(&dir).unwrap();
    let socket = dir.join("d");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        for _ in 0..reads {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let ready = json!({"event":"ready","protocol":agent_client::PROTOCOL,
            "store":{"identity":"file-1","lineage":"store-1"}});
            write
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let ask: Value = serde_json::from_str(&line).unwrap();
                if ask["op"] == "hello" {
                    continue;
                }
                let out = json!({"id":ask["id"],"result":reply(&ask)});
                if write
                    .write_all(format!("{out}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        drop(root);
    });
    socket
}

#[tokio::test]
async fn a_drill_reads_the_unpinned_child_not_a_replacement_under_its_name() {
    use ratatui::crossterm::event::KeyCode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    // A private socket stand-in, with a populated name list at two sizes.
    // Same clipped display and two picked subjects; no performance claim
    // about the daemon or an actual fleet follows from this fixture.
    for size in [3, 4096] {
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        let children: Vec<_> = (0..size).map(|n| format!("shop.work{n:04}")).collect();
        let socket = listen(2, move |ask| {
            count.fetch_add(1, Ordering::SeqCst);
            if ask["names"] == json!([NAME]) {
                return page(subject());
            }
            if ask["names"] == json!(["shop.work0000"]) {
                return page(json!({"name":"shop.work0000","bot_id":502}));
            }
            match ask["op"].as_str().unwrap() {
                "history_nodes" => nodes(),
                "history_items" => plan("[>] Compare revised results"),
                "bots" => {
                    assert_eq!(ask["created_by_id"], 12);
                    let limit = ask["limit"].as_u64().unwrap() as usize;
                    assert_eq!(limit, 3);
                    let rows = children
                        .iter()
                        .take(limit)
                        .enumerate()
                        .map(|(i, name)| {
                            json!({
                              "name":name,"created_by_id":12,"created_by":NAME,"bot_id":500+i,
                              "status":if i==1{"held"}else{"idle"}
                            })
                        })
                        .collect::<Vec<_>>();
                    let next = (size > limit).then_some(&children[limit - 1]);
                    json!({"bots":rows,"cursor":142,"next_after":next})
                }
                _ => panic!("unexpected request: {ask}"),
            }
        });
        let (_root, store) = crate::testing::fixture();
        let wake = Arc::new(Notify::new());
        let mut view = Detail::open(
            &socket,
            &store,
            Some(wake.clone()),
            NAME,
            Some((12, "store-1", "file-1")),
            12,
        );
        assert!(!view.landed());
        tokio::time::timeout(Duration::from_secs(4), wake.notified())
            .await
            .unwrap();
        assert!(view.landed());

        for width in [24, 44, 100] {
            let lines = view.lines(width, 12);
            assert!(lines.len() <= 12 && lines.iter().all(|l| l.width() <= width));
            let mut buf =
                ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width as u16, 12));
            let area = buf.area;
            ratatui::widgets::Widget::render(
                ratatui::widgets::Paragraph::new(lines),
                area,
                &mut buf,
            );
            let row = |n| {
                (0..width as u16)
                    .map(|x| buf[(x, n)].symbol())
                    .collect::<String>()
            };
            assert!(row(0).starts_with("Work"));
            assert!(row(1).starts_with(NAME));
            assert_eq!(row(2).trim_end(), "Turn 23 · open");
            assert_eq!(row(9).trim_end(), "  shop.work0000 · open");
            assert_eq!(row(10).trim_end(), "  shop.work0001 · held");
            if width == 24 {
                assert_eq!(row(3).trim_end(), "Wait · any of shop.test…");
                assert_eq!(row(5).trim_end(), "Turn plan · 23 · Compar…");
            } else {
                assert_eq!(row(3).trim_end(), "Wait · any of shop.test/6, proc:23");
                assert_eq!(row(5).trim_end(), "Turn plan · 23 · Compare revised results");
            }
            if width == 100 && size > 3 {
                assert_eq!(
                    row(8).trim_end(),
                    "Children sample · 0 with turn · 3 open without · 0 closed"
                );
            }
        }
        // The first eight detail rows are evidence, the ninth a child.
        for _ in 0..8 {
            view.press(KeyCode::Down);
        }
        // Neither a change of width nor a change of selection rereads.
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        view.press(KeyCode::Char('i'));
        tokio::time::timeout(Duration::from_secs(4), wake.notified())
            .await
            .unwrap();
        assert_eq!(view.lines(80, 12)[1].to_string(), STALE);
        assert_eq!(seen.load(Ordering::SeqCst), 6);
    }
}

#[tokio::test]
async fn a_large_history_payload_is_unknown_not_current_work() {
    let client = service(|ask| match ask["op"].as_str().unwrap() {
        "history_nodes" => nodes(),
        "history_items" => {
            let mut items = plan("[>] Not displayable");
            items["items"][2]["item"]["content"] = json!("x".repeat(128 * 1024));
            items
        }
        "bots" if ask["created_by_id"] == 12 => json!({"bots":[],"cursor":140}),
        "bots" => page(subject()),
        _ => panic!("unexpected request"),
    })
    .await;
    let (_root, store) = crate::testing::fixture();
    let row = read(&client, &store, &json!({"agent":NAME}), Access::Window)
        .await
        .unwrap();
    assert!(row.focus.is_none());
    assert!(json!(row).to_string().len() < 2048);
}

#[tokio::test]
async fn one_scoped_read_is_the_same_sample_in_the_tool_and_on_screen() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for size in [3, 4] {
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        let client = service(move |ask| {
            assert!(count.fetch_add(1, Ordering::SeqCst) < 5);
            match ask["op"].as_str().unwrap() {
                "bots" if ask["names"] == json!([NAME]) => page(subject()),
                "bots" if ask["created_by_id"] == 12 => {
                    assert!(ask["open"].is_null());
                    assert!(ask["active"].is_null());
                    assert_eq!(ask["limit"], 3);
                    let children = (0..size)
                        .take(3)
                        .map(|i| {
                            let mut child = json!({"name":format!("shop.test{i}"),"bot_id":20+i,
                            "created_by":NAME,"created_by_id":12});
                            if i == 0 {
                                child["running_turn"] = json!(4)
                            }
                            if i == 2 {
                                child["closed_ms"] = json!(0)
                            }
                            child
                        })
                        .collect::<Vec<_>>();
                    let next = (size > 3).then_some("shop.test2");
                    json!({"bots":children,"cursor":140,"next_after":next})
                }
                "history_nodes" => {
                    assert_eq!(ask["bot"], NAME);
                    assert_eq!(ask["from"], 71);
                    assert!(ask["limit"].as_u64().unwrap() <= 16);
                    nodes()
                }
                "history_items" => {
                    assert_eq!(ask["bot"], NAME);
                    assert_eq!(ask["nodes"], json!([71, 70, 69]));
                    plan("[>] Compare revised results")
                }
                _ => panic!("unexpected read: {ask}"),
            }
        })
        .await;
        let (_root, dir) = crate::testing::fixture();
        crate::title::note(&dir, NAME, 12, "Check the first extract").unwrap();
        let options = json!({"agent":NAME,"limit":3});
        let view = read(&client, &dir, &options, Access::Window).await.unwrap();
        let result = json!(view);
        assert_eq!(result["subject"]["bot_id"], 12);
        assert_eq!(result["subject"]["store"], "store-1");
        assert_eq!(result["original_title"], "Check the first extract");
        assert_eq!(result["turn"], 23);
        assert_eq!(result["last"]["turn"], 21);
        assert_eq!(result["wait"]["any"], true);
        assert_eq!(result["wait"]["handles"], json!(["shop.test/6", "proc:23"]));
        assert_eq!(result["focus"]["step"], "Compare revised results");
        assert_eq!(result["children"]["rows"].as_array().unwrap().len(), 3);
        assert_eq!(result["children"]["partial"], size > 3);
        assert_eq!(result["children"]["rows"][2]["closed"], true);
        assert!(result["authority"].is_null());
        assert!(!result.to_string().contains("private"));
        let lines = view.lines(80);
        let words = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(words.contains("Compare revised results"), "{words}");
        assert!(!words.contains("private"));
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        for width in [1, 12, 40, 120] {
            assert!(view.lines(width).iter().all(|line| line.width() <= width));
        }
    }
}

#[tokio::test]
async fn a_page_of_private_children_does_not_publish_a_private_continuation() {
    let client = service(|ask| {
        if ask["created_by_id"] == 12 {
            return json!({
                "bots":[{"name":".worker","bot_id":14,"created_by":NAME,"created_by_id":12}],
                "cursor":144,"next_after":".worker"
            });
        }
        if ask["op"] == "history_nodes" {
            return json!({});
        }
        page(subject())
    })
    .await;
    let (_root, dir) = crate::testing::fixture();
    let who = json!({"tools":["history","list_agents"]});
    let result = answer(&client, &dir, &json!({"agent":NAME,"limit":1}), &who)
        .await
        .unwrap();
    assert!(!result.contains(".worker"));
    let value: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(value["children"]["partial"], true);
    assert_eq!(value["children"]["limited"], true);
    assert!(value["next"].is_null());
}

#[tokio::test]
async fn a_reused_name_does_not_inherit_a_selection() {
    let client = service(|_| page(subject())).await;
    let (_root, dir) = crate::testing::fixture();
    for (id, identity) in [(13, "file-1"), (12, "file-2")] {
        let query =
            json!({"agent":NAME,"expect":{"bot_id":id,"store":"store-1","identity":identity}});
        assert!(read(&client, &dir, &query, Access::Window).await.is_err());
    }
    assert!(
        read(&client, &dir, &json!({"agent":"shop.*"}), Access::Window)
            .await
            .is_err()
    );
}

#[test]
fn the_host_read_is_no_wider_than_a_profile_or_restricted_fork() {
    let mut r = json!({"tools":["history","list_agents"],"sets":["sonny.agent"]});
    assert_eq!(access(&r), Some(Access::Agent { boards: true }));
    r["select"] = json!({"remove":["commons"]});
    assert_eq!(access(&r), Some(Access::Agent { boards: false }));
    r["select"] = json!(["agent_work"]);
    assert_eq!(access(&r), Some(Access::Agent { boards: false }));
    r["allowed"] = json!(["agent_work", "list_agents"]);
    assert_eq!(access(&r), None);
    r["allowed"] = json!(null);
    r["tools"] = json!(["history"]);
    assert_eq!(access(&r), None);
}

#[test]
fn tool_reachable_to_agents_not_workflow_workers() {
    use crate::served::Role;
    let has = |role| {
        crate::declared::tools(role)
            .into_iter()
            .find(|t| t["name"] == "agent_work")
    };
    let declared = has(Role::TASK).unwrap();
    assert!(has(Role::LEAD).is_some());
    assert!(has(Role::WORKER).is_none());
    assert!(crate::served::direct_only("agent_work").is_none());
    assert!(declared.to_string().len() < 1024);
}
