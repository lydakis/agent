//! The window's loop never waits on the daemon: with every request the
//! daemon answers held back, typing, deleting and scrolling still show at
//! once, and the transcript catches up in order once the reads come back.

use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// How long the stand-in daemon holds back every answer.
const HELD: Duration = Duration::from_secs(5);

/// A screen that keeps every frame drawn on it: when it was drawn, and
/// what the row under the cursor said left of the cursor, which is what
/// the composer shows typed.
struct Probe {
    screen: ratatui::backend::TestBackend,
    frames: Arc<Mutex<Vec<(Instant, String, String)>>>,
}

impl Probe {
    fn typed_now(&mut self) -> (String, String) {
        let at = self.screen.get_cursor_position().unwrap_or_default();
        let buffer = self.screen.buffer();
        let width = buffer.area.width;
        let row = |y: u16| -> String {
            (0..width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
        };
        let typed: String = row(at.y).chars().take(at.x as usize).collect();
        let whole = (0..buffer.area.height)
            .map(row)
            .collect::<Vec<_>>()
            .join("\n");
        (typed, whole)
    }
}

impl std::io::Write for Probe {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Backend for Probe {
    type Error = std::io::Error;
    fn draw<'a, I>(&mut self, content: I) -> std::io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        let Ok(()) = self.screen.draw(content);
        Ok(())
    }
    fn hide_cursor(&mut self) -> std::io::Result<()> {
        let Ok(()) = self.screen.hide_cursor();
        Ok(())
    }
    fn show_cursor(&mut self) -> std::io::Result<()> {
        let Ok(()) = self.screen.show_cursor();
        Ok(())
    }
    fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
        let Ok(at) = self.screen.get_cursor_position();
        Ok(at)
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> std::io::Result<()> {
        let Ok(()) = self.screen.set_cursor_position(position);
        Ok(())
    }
    fn clear(&mut self) -> std::io::Result<()> {
        let Ok(()) = self.screen.clear();
        Ok(())
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> std::io::Result<()> {
        let Ok(()) = self.screen.clear_region(clear_type);
        Ok(())
    }
    fn size(&self) -> std::io::Result<ratatui::layout::Size> {
        let Ok(size) = self.screen.size();
        Ok(size)
    }
    fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
        let Ok(size) = self.screen.window_size();
        Ok(size)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let (typed, whole) = self.typed_now();
        (self.frames.lock().unwrap()).push((Instant::now(), typed, whole));
        Ok(())
    }
    fn scroll_region_up(
        &mut self,
        region: std::ops::Range<u16>,
        lines: u16,
    ) -> std::io::Result<()> {
        let Ok(()) = self.screen.scroll_region_up(region, lines);
        Ok(())
    }
    fn scroll_region_down(
        &mut self,
        region: std::ops::Range<u16>,
        lines: u16,
    ) -> std::io::Result<()> {
        let Ok(()) = self.screen.scroll_region_down(region, lines);
        Ok(())
    }
}

/// The items bot `b` has, by node: a turn the person started and the
/// agent's reply to it, `reply`.
fn kept(reply: &str) -> Value {
    json!([
        {"node": 0, "message": 0, "item": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "An earlier question"}]}},
        {"node": 1, "message": 1, "item": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Count the tallies"}]}},
        {"node": 2, "item": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text",
                "text": reply}]}},
    ])
}

/// A daemon that holds back every answer by `held`, each on its own, and
/// sends the events `told` gives it on the first connection; the bot's
/// items are `items`, its nodes as `history_nodes` lists them `nodes`.
/// A window that connects again is answered the same way, its follow
/// live at once. What it was asked is in the list.
async fn held_daemon(
    held: Duration,
    items: Value,
    nodes: Value,
) -> (
    Arc<Client>,
    Events,
    tokio::sync::mpsc::UnboundedSender<Value>,
    Arc<Mutex<Vec<(Instant, Value)>>>,
    PathBuf,
) {
    held_daemon_for(held, items, nodes, |_| true).await
}

/// [`held_daemon`], holding back only the answers to the requests whose
/// op `holds` says: the rest are answered at once.
async fn held_daemon_for(
    held: Duration,
    items: Value,
    nodes: Value,
    holds: fn(&str) -> bool,
) -> (
    Arc<Client>,
    Events,
    tokio::sync::mpsc::UnboundedSender<Value>,
    Arc<Mutex<Vec<(Instant, Value)>>>,
    PathBuf,
) {
    static STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sonny-held-{}-{}",
        std::process::id(),
        STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("agent.sock");
    // One left by an earlier run under the same process id.
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let (tell, told) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        let mut told = Some(told);
        let message = Arc::new(std::sync::atomic::AtomicI64::new(1));
        while let Ok((stream, _)) = listener.accept().await {
            let (read, write) = stream.into_split();
            let write = Arc::new(tokio::sync::Mutex::new(write));
            let ready = json!({"event": "ready", "protocol": agent_client::PROTOCOL,
                "providers": {}});
            (write.lock().await)
                .write_all(format!("{ready}\n").as_bytes())
                .await
                .unwrap();
            if let Some(mut told) = told.take() {
                let events = write.clone();
                tokio::spawn(async move {
                    while let Some(event) = told.recv().await {
                        let line = format!("{event}\n");
                        let _ = events.lock().await.write_all(line.as_bytes()).await;
                    }
                });
            }
            let (log, items, nodes, message) =
                (log.clone(), items.clone(), nodes.clone(), message.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let asked: Value = serde_json::from_str(&line).unwrap();
                    log.lock().unwrap().push((Instant::now(), asked.clone()));
                    let result = match asked["op"].as_str() {
                        Some("history_items") => json!({"items": items.as_array().into_iter()
                            .flatten()
                            .filter(|entry| asked["nodes"].as_array().into_iter().flatten()
                                .any(|node| *node == entry["node"]))
                            .cloned()
                            .collect::<Vec<_>>()}),
                        Some("history_nodes") => json!({"nodes": nodes, "next_from": null}),
                        Some("submit") => json!({"message":
                            message.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1}),
                        Some("inspect") => json!({"name": "b"}),
                        Some("bots") => json!({"bots": [{"name": "b", "bot_id": 1}]}),
                        _ => json!({}),
                    };
                    let answer = json!({"id": asked["id"], "result": result});
                    let follow = (asked["op"] == "follow").then(|| asked["bot"].clone());
                    let write = write.clone();
                    let held = match holds(asked["op"].as_str().unwrap_or_default()) {
                        true => held,
                        false => Duration::ZERO,
                    };
                    tokio::spawn(async move {
                        tokio::time::sleep(held).await;
                        let mut write = write.lock().await;
                        let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
                        if let Some(bot) = follow {
                            let live = json!({"event": "follow_live", "bot": bot});
                            let _ = write.write_all(format!("{live}\n").as_bytes()).await;
                        }
                    });
                }
            });
        }
    });
    let (client, events) = Client::connect(&socket).await.unwrap();
    (client, events, tell, asked, socket)
}

fn window(client: Arc<Client>, socket: PathBuf) -> App {
    let options = Options {
        store: PathBuf::new(),
        socket,
        bot: None,
        new: false,
        model: None,
        workspace: None,
        layout: false,
        rex_host: None,
        sound: false,
        side: None,
        embedded: false,
        window_place: None,
        lead: project::Pick::Last,
        send: None,
        draft: None,
        reopened: false,
        updated_from: None,
        land: false,
        before: None,
        by_setting: false,
    };
    App::new(client, "b", &json!({"name": "b"}), options)
}

fn key(code: KeyCode) -> Event {
    Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE))
}

/// `key` sent to the window, timed as it goes: the window may take it and
/// draw it before the sender runs again, so a time read after the send can
/// fall after the frame that showed it.
fn press(keys: &tokio::sync::mpsc::UnboundedSender<Event>, key: Event) -> Instant {
    let at = Instant::now();
    keys.send(key).unwrap();
    at
}

/// The time from each key to the first frame that shows what it typed.
/// A key taken together with the keys after it shows in the frame that
/// shows them: one drawn once a later key of the same run of typing was
/// pressed, showing what that key typed.
fn latencies(sent: &[(Instant, String)], frames: &[(Instant, String, String)]) -> Vec<Duration> {
    let composer = |row: &str| row.split_once("› ").map(|(_, typed)| typed.to_owned());
    sent.iter()
        .enumerate()
        .map(|(k, (at, typed))| {
            // This key and the later ones that only add to what it typed.
            let run: Vec<&(Instant, String)> = sent[k..]
                .iter()
                .take_while(|(_, later)| !typed.is_empty() && later.starts_with(typed.as_str()))
                .collect();
            let shown = frames.iter().find(|(drawn, row, _)| {
                drawn >= at
                    && composer(row).is_some_and(|shown| {
                        shown == *typed
                            || (run.iter())
                                .any(|(pressed, later)| drawn >= pressed && shown == *later)
                    })
            });
            match shown {
                Some((drawn, ..)) => *drawn - *at,
                None => Duration::MAX,
            }
        })
        .collect()
}

fn percentile(sorted: &[Duration], at: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * at).round() as usize]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_and_scrolling_never_wait_on_a_daemon_that_holds_every_answer() {
    let nodes = json!([{"node": 0, "turn": 0}]);
    let (client, mut events, tell, asked, socket) = held_daemon(
        HELD,
        kept("First tally done\nSecond tally done\nAll tallies counted"),
        nodes,
    )
    .await;
    let mut app = window(client, socket);
    // Older items to read as the view nears the first row drawn.
    app.older = Some(1);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let began = Instant::now();
    let drive = async {
        // The agent's turn starts, streams its reply and ends: each event
        // that needs a read waits 5 s for it.
        let streamed = [
            "First tally done\n",
            "Second tally done\n",
            "All tallies counted",
        ];
        tell.send(json!({"event": "accepted", "bot": "b", "turn": 1,
            "data": {"node": 1}}))
            .unwrap();
        for piece in streamed {
            tell.send(
                json!({"event": "text_delta", "bot": "b", "turn": 1, "item": 0,
                "text": piece}),
            )
            .unwrap();
        }
        tell.send(json!({"event": "message", "bot": "b", "turn": 1,
            "data": {"node": 2}}))
            .unwrap();
        tell.send(json!({"event": "turn_finished", "bot": "b", "turn": 1,
            "data": {"status": "completed"}}))
            .unwrap();
        // Meanwhile the person types, deletes, scrolls and types on.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut sent: Vec<(Instant, String)> = Vec::new();
        let mut typed = String::new();
        let notch = |kind| {
            Event::Mouse(event::MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        };
        for (at, c) in "the tallies look right".chars().enumerate() {
            typed.push(c);
            sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
            tokio::time::sleep(Duration::from_millis(40)).await;
            if at % 5 == 4 {
                typed.pop();
                sent.push((press(&keys, key(KeyCode::Backspace)), typed.clone()));
                tokio::time::sleep(Duration::from_millis(40)).await;
                keys.send(notch(event::MouseEventKind::ScrollUp)).unwrap();
                keys.send(notch(event::MouseEventKind::ScrollDown)).unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
        // Sent: the composer empties at once, and the message shows
        // where it will land while the daemon holds its answer.
        let entered = press(&keys, key(KeyCode::Enter));
        sent.push((entered, String::new()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut more = String::new();
        for c in "and more".chars() {
            more.push(c);
            sent.push((press(&keys, key(KeyCode::Char(c))), more.clone()));
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        // The reads come back: the transcript catches up.
        tokio::time::sleep(HELD * 3).await;
        for _ in 0.."and more".len() {
            keys.send(key(KeyCode::Backspace)).unwrap();
        }
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        (sent, typed, entered)
    };
    let (ran, (sent, typed, entered)) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    let mut waited = latencies(&sent, &frames);
    waited.sort();
    let p99 = percentile(&waited, 0.99);
    let worst = *waited.last().unwrap();
    eprintln!(
        "keys {} p50 {:?} p99 {:?} worst {:?}; reads asked {}; {:?} in all",
        waited.len(),
        percentile(&waited, 0.5),
        p99,
        worst,
        asked.lock().unwrap().len(),
        began.elapsed(),
    );
    at_once(worst, HELD);
    // What was sent showed at once, staged, and went to the daemon.
    let staged = frames.iter().find(|(at, row, whole)| {
        *at >= entered && row.ends_with("› ") && whole.contains(typed.as_str())
    });
    let staged_in = staged.map(|(at, ..)| *at - entered);
    assert!(
        staged_in.is_some_and(|took| took < HELD / 2),
        "staged after {staged_in:?}, the daemon holding every answer {HELD:?}"
    );
    let submitted = (asked.lock().unwrap().iter())
        .find(|(_, asked)| asked["op"] == "submit")
        .map(|(_, asked)| asked["prompt"].clone());
    assert_eq!(submitted, Some(json!(typed)));
    // The older page and the turn drew, in order: what came before, the
    // person's words, then the reply.
    let whole = &frames.last().unwrap().2;
    let screen = app.screen.texts().join("\n");
    let earlier = screen.find("An earlier question");
    let said = screen.find("Count the tallies");
    let replied = screen.find("All tallies counted");
    assert!(
        earlier.is_some() && said.is_some() && replied.is_some(),
        "{screen}\n---\n{whole}"
    );
    assert!(earlier < said && said < replied, "{screen}");
}

/// How long the stand-in daemon holds the read a stream waits behind.
const STREAM_HELD: Duration = Duration::from_secs(2);

/// A reply of `pieces` lines streamed fast behind an event whose read the
/// daemon holds 2 s, while the person types: the window after it quit,
/// what it drew, the keys, and the lines.
async fn stream_behind_a_held_read(
    pieces: usize,
) -> (
    App,
    Vec<(Instant, String, String)>,
    Vec<(Instant, String)>,
    Vec<String>,
    Arc<Mutex<Vec<(Instant, Value)>>>,
) {
    let lines: Vec<String> = (0..pieces).map(|n| format!("tally {n:05}\n")).collect();
    let reply = lines.concat();
    let items = json!([
        {"node": 1, "message": 1, "item": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Count the tallies"}]}},
        {"node": 2, "item": {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": reply.trim_end()}]}},
    ]);
    let nodes = json!([{"node": 2}, {"node": 1}]);
    let held = STREAM_HELD;
    let (client, mut events, tell, asked, socket) = held_daemon(held, items, nodes).await;
    let mut app = window(client, socket);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let drive = async {
        // The turn's start needs a read the daemon holds; every piece of
        // the reply comes behind it at once.
        tell.send(json!({"event": "accepted", "bot": "b", "turn": 1,
            "data": {"node": 1}}))
            .unwrap();
        for piece in &lines {
            tell.send(json!({"event": "text_delta", "bot": "b", "turn": 1,
                "item": 0, "text": piece}))
                .unwrap();
        }
        tell.send(json!({"event": "message", "bot": "b", "turn": 1,
            "data": {"node": 2}}))
            .unwrap();
        tell.send(json!({"event": "turn_finished", "bot": "b", "turn": 1,
            "data": {"status": "completed"}}))
            .unwrap();
        // The person types while the read is held, while the pieces are
        // taken after it, and while the window catches up, until the
        // reply's last line shows.
        let last = lines.last().unwrap().trim_end().to_owned();
        let shown = || {
            let frames = frames.lock().unwrap();
            frames
                .last()
                .is_some_and(|(_, _, whole)| whole.contains(&last))
        };
        let mut sent: Vec<(Instant, String)> = Vec::new();
        let mut typed = String::new();
        let typing = Instant::now();
        while (typing.elapsed() < held * 3 || !shown())
            && typing.elapsed() < Duration::from_secs(45)
        {
            for c in "tallies".chars() {
                typed.push(c);
                sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            // Cleared, so the words stay on one row.
            typed.clear();
            let cleared = Event::Key(event::KeyEvent::new(
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
            ));
            sent.push((press(&keys, cleared), typed.clone()));
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        // Everything heard, or caught up from history, the window quits.
        tokio::time::sleep(held).await;
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        sent
    };
    let (ran, sent) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    (app, frames, sent, lines, asked)
}

/// A key showed before the answer held back could have come. A loop that
/// waited on that answer shows a key typed as it was asked only once the
/// answer comes, so a key showing in under half the hold did not wait on
/// it. That holds on a loaded machine, whose scheduler can stop any
/// thread a few hundred milliseconds, where a figure in milliseconds
/// fails: the latencies are printed for the record instead.
fn at_once(worst: Duration, held: Duration) {
    assert!(
        worst < held / 2,
        "a key waited {worst:?}, the answer held back {held:?}"
    );
}

/// Keys showed at once, and the reply is there whole, every line once and
/// in order, after the person's words.
fn keys_and_reply_whole(
    app: &App,
    frames: &[(Instant, String, String)],
    sent: &[(Instant, String)],
    lines: &[String],
) {
    keys_at_once(frames, sent, STREAM_HELD);
    reply_whole(app, lines);
}

/// Every key showed at once.
fn keys_at_once(frames: &[(Instant, String, String)], sent: &[(Instant, String)], held: Duration) {
    let mut waited = latencies(sent, frames);
    waited.sort();
    let p99 = percentile(&waited, 0.99);
    let worst = *waited.last().unwrap();
    eprintln!(
        "keys {} p50 {:?} p99 {:?} worst {:?}",
        waited.len(),
        percentile(&waited, 0.5),
        p99,
        worst,
    );
    at_once(worst, held);
}

/// The reply is there whole, every line once and in order, after the
/// person's words.
fn reply_whole(app: &App, lines: &[String]) {
    let screen = app.screen.texts().join("\n");
    let mut from = screen
        .find("Count the tallies")
        .expect("the person's words");
    for line in lines {
        let line = line.trim_end();
        let at = screen[from..]
            .find(line)
            .unwrap_or_else(|| panic!("{line} missing or out of order"));
        from += at + line.len();
        assert!(!screen[from..].contains(line), "{line} drawn twice");
    }
}

/// How many times the window connected again, following its agent anew
/// each time (the test's own connection is followed from the start). The
/// follow of every other project is on a connection of its own.
fn reconnects(asked: &Mutex<Vec<(Instant, Value)>>) -> usize {
    let asked = asked.lock().unwrap();
    asked
        .iter()
        .filter(|(_, asked)| asked["op"] == "follow" && asked["bot"] != "*.*")
        .count()
}

/// A reply streamed fast behind an event whose read the daemon holds: the
/// window takes one event at a time (its type holds no more), the rest
/// waiting in the connection's bounded queue, which holds them all here
/// with no reconnect; keys show at once throughout; and the reply ends
/// whole and in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fast_stream_behind_a_held_read_stays_bounded_and_lands_in_order() {
    let (app, frames, sent, lines, asked) = stream_behind_a_held_read(3_000).await;
    assert_eq!(
        reconnects(&asked),
        0,
        "the connection's queue held the stream"
    );
    keys_and_reply_whole(&app, &frames, &sent, &lines);
}

/// More than the connection's queue holds behind a held read: the
/// connection lets go, as it does for any reader that falls behind, and
/// the window connects again and draws what it missed from history,
/// whole and in order; keys show at once throughout, the catching up read
/// beside the loop as every other read is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_past_the_connection_s_queue_is_caught_up_from_history() {
    let (app, frames, sent, lines, asked) = stream_behind_a_held_read(6_000).await;
    assert_eq!(reconnects(&asked), 1, "connected again once");
    keys_and_reply_whole(&app, &frames, &sent, &lines);
}

/// How long the stand-in browser takes to draw a page: as a cold Chrome
/// can.
const DRAWING: Duration = Duration::from_secs(3);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_never_waits_on_a_page_the_browser_is_slow_to_draw() {
    use resvg::tiny_skia;
    // A window that draws pictures, as Kitty's does, and a browser that
    // takes 3 s to draw a page: a cold one, its first time.
    term::draws_pictures(true);
    let dir = std::env::temp_dir().join(format!("sonny-slow-page-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut page = tiny_skia::Pixmap::new(64, 32).unwrap();
    page.fill(tiny_skia::Color::BLACK);
    page.save_png(dir.join("drawn.png")).unwrap();
    let browser = dir.join("chrome");
    crate::testing::script(
        &browser,
        &format!(
            "#!/bin/sh\nsleep {}\n\
             for a; do case $a in --screenshot=*) cp '{drawn}' \"${{a#--screenshot=}}\";; esac; done\n",
            DRAWING.as_secs(),
            drawn = dir.join("drawn.png").display(),
        ),
    );
    *crate::html::STAND_IN.lock().unwrap() = Some(browser);
    // A page no earlier run kept drawn.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let reply = format!("Here is the page\n```html\n<h1>{nonce}</h1>\n```\nThat was the page");
    let nodes = json!([{"node": 0, "turn": 0}]);
    let (client, mut events, tell, _, socket) =
        held_daemon(Duration::ZERO, kept(&reply), nodes).await;
    let mut app = window(client, socket);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    // On a thread of its own: a window that stops to draw stops whatever
    // runs on its own thread too, and the keys must come meanwhile.
    let streamed = reply.clone();
    let drive = tokio::spawn(async move {
        tell.send(json!({"event": "accepted", "bot": "b", "turn": 1,
            "data": {"node": 1}}))
            .unwrap();
        for line in streamed.split_inclusive('\n') {
            tell.send(
                json!({"event": "text_delta", "bot": "b", "turn": 1, "item": 0,
                "text": line}),
            )
            .unwrap();
        }
        tell.send(json!({"event": "message", "bot": "b", "turn": 1,
            "data": {"node": 2}}))
            .unwrap();
        tell.send(json!({"event": "turn_finished", "bot": "b", "turn": 1,
            "data": {"status": "completed"}}))
            .unwrap();
        // The person types on while the page is drawn.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut sent: Vec<(Instant, String)> = Vec::new();
        let mut typed = String::new();
        for c in "the page looks right".chars() {
            typed.push(c);
            sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        // Drawn by now: it takes the row that stood for it.
        tokio::time::sleep(DRAWING * 2).await;
        for _ in 0..typed.len() {
            keys.send(key(KeyCode::Backspace)).unwrap();
        }
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        sent
    });
    let ran = tokio::time::timeout(
        Duration::from_secs(60),
        app.run(&mut terminal, &mut events, taken),
    )
    .await
    .expect("the window quit");
    let sent = drive.await.unwrap();
    term::draws_pictures(false);
    *crate::html::STAND_IN.lock().unwrap() = None;
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    let mut waited = latencies(&sent, &frames);
    waited.sort();
    let p99 = percentile(&waited, 0.99);
    let worst = *waited.last().unwrap();
    eprintln!(
        "keys {} p50 {:?} p99 {:?} worst {:?}",
        waited.len(),
        percentile(&waited, 0.5),
        p99,
        worst,
    );
    at_once(worst, DRAWING);
    // The reply showed at once, a row standing for its page; then the page
    // in that row's place, the words around it as they were. The words come
    // one delta at a time, so a frame may show the row before the words
    // after it have come: some frame shows both.
    let waiting: Vec<_> = frames
        .iter()
        .filter(|(.., whole)| whole.contains("drawing the page…"))
        .collect();
    assert!(
        waiting
            .iter()
            .any(|(.., whole)| whole.contains("That was the page")),
        "{} frames showed the row standing for the page, the first {:?}; the last frame {:?}",
        waiting.len(),
        waiting.first(),
        frames.last()
    );
    let screen = app.screen.texts().join("\n");
    assert!(!screen.contains("drawing the page…"), "{screen}");
    let (before, picture, after) = (
        screen.find("Here is the page"),
        screen.find(crate::image::PLACEHOLDER),
        screen.find("That was the page"),
    );
    assert!(
        before.is_some() && picture.is_some() && after.is_some(),
        "{screen}"
    );
    assert!(before < picture && picture < after, "{screen}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Letters that came while the window was busy are typed before the next
/// frame, not one frame each, and every key still lands in order: a key
/// that is not a letter waits for the frame, then counts as it always did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn letters_already_waiting_are_one_frame_and_land_in_order() {
    let nodes = json!([{"node": 0, "turn": 0}]);
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::from_millis(10), kept("Done"), nodes).await;
    let mut app = window(client, socket);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(400, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    // Every key is waiting before the window looks at one: 200 letters
    // (some Shift-held, some wide), a step left, a backspace, more.
    let burst: String = "Héllo 漢字 World ".chars().cycle().take(200).collect();
    for c in burst.chars() {
        let mut press = event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        if c.is_uppercase() {
            press.modifiers = KeyModifiers::SHIFT;
        }
        keys.send(Event::Key(press)).unwrap();
    }
    keys.send(key(KeyCode::Left)).unwrap();
    keys.send(key(KeyCode::Backspace)).unwrap();
    for c in "ok".chars() {
        keys.send(key(KeyCode::Char(c))).unwrap();
    }
    keys.send(key(KeyCode::Enter)).unwrap();
    let mut expected: Vec<char> = burst.chars().collect();
    let last = expected.pop().unwrap();
    expected.pop();
    expected.extend("ok".chars());
    expected.push(last);
    let expected: String = expected.into_iter().collect();
    let drive = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
    };
    let (ran, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    // One frame a key would be more than the 200 letters alone.
    assert!(frames.len() < 50, "{} frames for 210 keys", frames.len());
    let submitted = (asked.lock().unwrap().iter())
        .find(|(_, asked)| asked["op"] == "submit")
        .map(|(_, asked)| asked["prompt"].clone());
    assert_eq!(submitted, Some(json!(expected)));
}

/// The commands that read the daemon before they show anything (`/switch`
/// and the list it opens, `/context`, `/audit`, `/usage`, a side chat, a
/// reaction on a reply the window no longer keeps) leave the window to
/// the person meanwhile: each is taken at once, and shows what it read
/// once that comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_that_read_the_daemon_never_hold_the_window() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    for command in [
        "/switch",
        "/switch other",
        "/context",
        "/audit",
        "/usage",
        "/side what is left?",
    ] {
        // Typed, as the person does: each command moves on from the last.
        let at = Instant::now();
        for c in command.chars() {
            app.key(key(KeyCode::Char(c))).await;
        }
        app.key(key(KeyCode::Enter)).await;
        // A card's first read is one look round away, as the loop reads a
        // card that has a view to read.
        if app.pane.as_ref().is_some_and(pane::Pane::is_card) && app.watch.is_some() {
            app.reread().await;
        }
        at_once(at.elapsed(), HELD);
        assert!(app.input.is_empty(), "{command}");
        // `/switch` alone opens its list at once, reading: the person
        // closes it and goes on.
        if command == "/switch" {
            assert!(
                app.agents
                    .as_ref()
                    .is_some_and(|agents| agents.reading.is_some())
            );
            app.key(key(KeyCode::Esc)).await;
            assert!(app.agents.is_none());
        }
        // The window showing the agent named while it reads which one, or
        // a view opened at once with the keys, is left with Esc, as the
        // person would.
        if app.switching_to.is_some() || app.pane_keys {
            app.key(key(KeyCode::Esc)).await;
        }
    }
    let at = Instant::now();
    app.press_row("react/2").await;
    at_once(at.elapsed(), HELD);
    // What each read, once it comes back: the reply picked to react to.
    app.beside_done().await;
    assert_eq!(
        app.react_to
            .as_ref()
            .map(|(node, first)| (*node, first.as_str())),
        Some((2, "A reply"))
    );
    let ops: Vec<Value> = (asked.lock().unwrap().iter())
        .map(|(_, asked)| asked["op"].clone())
        .collect();
    for op in ["bots", "inspect", "audit", "history_items"] {
        assert!(ops.contains(&json!(op)), "{op} in {ops:?}");
    }
    // The context card and the list `/switch` read, asked for before the
    // person typed on, never took the window: what they did since stands.
    assert!(app.context_read.is_none());
    assert!(app.agents.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_switch_list_opens_at_once_and_fills_in_as_it_is_read() {
    async fn type_in(app: &mut App, line: &str) {
        for c in line.chars() {
            app.key(key(KeyCode::Char(c))).await;
        }
    }
    let (client, _events, _tell, _asked, socket) =
        held_daemon(Duration::from_millis(300), kept("A reply"), json!([])).await;
    // Every agent: the list opens at once, reading from the key, and
    // typing narrows it while it fills in; once read, it reads no more.
    let mut app = window(client.clone(), socket.clone());
    type_in(&mut app, "/switch").await;
    let at = Instant::now();
    app.key(key(KeyCode::Enter)).await;
    let since = (app.agents.as_ref()).and_then(|agents| agents.reading);
    assert!(since.is_some_and(|since| since >= at));
    type_in(&mut app, "zz").await;
    assert!(app.input.is_empty());
    app.beside_done().await;
    let agents = app.agents.as_ref().expect("the list stays open");
    assert!(agents.reading.is_none() && agents.failed.is_none());
    assert_eq!(agents.filter(), "zz");
    // Closed before it was read: it opens no more.
    let mut app = window(client, socket);
    type_in(&mut app, "/switch").await;
    app.key(key(KeyCode::Enter)).await;
    app.key(key(KeyCode::Esc)).await;
    app.beside_done().await;
    assert!(app.agents.is_none());
}

/// The `/switch` list read in parts (the Rulebook's Reading): `/switch
/// NAME` found in none opens the list it narrows to, reading from the
/// key; the sign stands under the rows once half a second is out, and a
/// read that fails says why in its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_switch_list_reads_from_the_key_and_a_failure_shows_in_its_place() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let bots = [
        json!({"name": "calc.lead", "workspace": "/w"}),
        json!({"name": "calc.fix", "workspace": "/w"}),
    ];
    let me = app.bot.clone();
    let part = |whole| {
        let (agents, pick) =
            switch::listed(&bots, |_| false, |_| None, &me, Some("calc"), "/w", None);
        Switching::List {
            typed: "fix".into(),
            agents,
            pick,
            closed: Default::default(),
            picks: None,
            whole,
        }
    };
    let (first, second) = (part(false), part(false));
    // Named, found in none: the list opens narrowed, reading since the key.
    let key = Instant::now() - reading::SHOW_AFTER * 2;
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    app.switching_to = Some(("fix".into(), key));
    tell.send(first).unwrap();
    app.switch_came();
    assert!(app.switching_to.is_none());
    let agents = app.agents.as_ref().expect("the list opens");
    assert_eq!(agents.reading, Some(key));
    assert_eq!(agents.chosen().as_deref(), Some("calc.fix"));
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    app.draw(&mut terminal).unwrap();
    let shown = screen_now(&frames);
    let fix = shown.find("calc.fix").expect("the row drawn");
    let sign = shown.find(reading::WORD).expect("the sign drawn");
    assert!(sign > fix, "under the rows:\n{shown}");
    // Another part fills in; then the read fails: why, where the sign was.
    tell.send(second).unwrap();
    tell.send(Switching::Failed("the daemon went away".into()))
        .unwrap();
    app.switch_came();
    assert!(app.switch_reading.is_none() && app.notice.is_none());
    let agents = app.agents.as_ref().expect("the list stays");
    assert_eq!(
        (agents.reading, agents.failed.as_deref()),
        (None, Some("the daemon went away"))
    );
    app.draw(&mut terminal).unwrap();
    let shown = screen_now(&frames);
    assert!(
        shown.contains("could not read the agents: the daemon went away"),
        "{shown}"
    );
    assert!(!shown.contains(reading::WORD), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_while_going_to_another_agent_is_not_an_act_on_this_window() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    app.switching_to = Some(("calc.fix".into(), Instant::now()));
    let acted = app.acted;
    app.key(key(KeyCode::Char('x'))).await;
    // Kept for where the window goes, not typed here, and the list
    // `/switch NAME` may read still shows.
    assert_eq!(app.acted, acted);
    assert!(app.input.is_empty());
    assert_eq!(app.typed_ahead.len(), 1);
    assert!(app.switching_to.is_some());
    // Esc stays here, and what was typed for the other agent goes.
    app.key(key(KeyCode::Esc)).await;
    assert!(app.switching_to.is_none() && app.typed_ahead.is_empty());
}

/// What is typed while `/switch NAME` reads which agent is the next
/// window's first keys once it goes (A chat that loads: "what is typed
/// meanwhile is kept").
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_typed_while_going_to_another_agent_go_with_the_window() {
    let _serial = left_rows::TESTS.lock().await;
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    let pressed = Instant::now() - Duration::from_secs(1);
    app.switching_to = Some(("calc.fix".into(), pressed));
    for c in "ⓚⓔⓟⓣ".chars() {
        app.key(key(KeyCode::Char(c))).await;
    }
    tell.send(Switching::To("calc.fix".into())).unwrap();
    app.switch_came();
    assert_eq!(app.switch_to.as_deref(), Some("calc.fix"));
    assert!(app.quit && app.typed_ahead.is_empty());
    // The next window reads from the key that asked which agent, not
    // from the answer (the Rulebook: counted from the key).
    assert_eq!(SWITCH_KEY.lock().unwrap().take(), Some(pressed));
    // Other tests share the hand-over: only these keys are taken.
    let mut left = KEYS_LEFT.lock().unwrap();
    let ours: String = (left.iter())
        .filter_map(|event| match event {
            Event::Key(pressed) => match pressed.code {
                KeyCode::Char(c) if "ⓚⓔⓟⓣ".contains(c) => Some(c),
                _ => None,
            },
            _ => None,
        })
        .collect();
    left.retain(|event| !matches!(event, Event::Key(pressed) if matches!(pressed.code, KeyCode::Char(c) if "ⓚⓔⓟⓣ".contains(c))));
    assert_eq!(ours, "ⓚⓔⓟⓣ");
}

/// In a pane, the agent `/switch NAME` finds opens in another program's
/// window: what was typed meanwhile is not typed here, on the agent left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_typed_while_a_pane_goes_to_another_agent_stay_off_the_one_left() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    app.options.embedded = true;
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    app.switching_to = Some(("calc.fix".into(), Instant::now()));
    for c in "hi".chars() {
        app.key(key(KeyCode::Char(c))).await;
    }
    app.key(key(KeyCode::Enter)).await;
    tell.send(Switching::To("calc.fix".into())).unwrap();
    app.switch_came();
    assert!(app.switching_to.is_none() && app.switch_to.is_none());
    assert!(
        app.typed_ahead.is_empty(),
        "nothing left to type on the agent left"
    );
    embed::OPENED_HERE
        .lock()
        .unwrap()
        .retain(|asked| asked != "calc.fix");
}

/// `/switch NAME` that finds no such agent leaves the window where it was,
/// and what was typed meanwhile is typed here, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_typed_while_a_switch_fails_are_typed_here() {
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::from_millis(50), kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let mut terminal = Terminal::new(Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: Arc::new(Mutex::new(Vec::new())),
    })
    .unwrap();
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    app.switching_to = Some(("calc.gone".into(), Instant::now()));
    for c in "ok".chars() {
        app.key(key(KeyCode::Char(c))).await;
    }
    app.key(key(KeyCode::Enter)).await;
    tell.send(Switching::Failed("calc.gone is not there".into()))
        .unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let drive = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
    };
    let (ran, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let submitted = (asked.lock().unwrap().iter())
        .find(|(_, asked)| asked["op"] == "submit")
        .map(|(_, asked)| asked["prompt"].clone());
    assert_eq!(submitted, Some(json!("ok")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_pages_wait_for_the_conversation_read_again() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    app.older = Some(1);
    let (send, receive) = tokio::sync::oneshot::channel();
    app.repaint_read = Some((receive, Repainted::Attach));
    // Nothing older is read, or drawn, while the conversation is.
    app.older();
    assert!(app.older_read.is_none());
    drop(send);
    app.repaint_came().await;
    app.older();
    assert!(app.older_read.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_taken_before_the_conversation_is_read_again_lands_after_it() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let (send, receive) = tokio::sync::oneshot::channel();
    app.repaint_read = Some((receive, Repainted::Attach));
    app.unheard = Some(json!({"event": "accepted", "bot": "b", "turn": 1, "data": {"node": 1}}));
    app.hear();
    assert!(app.unheard.is_some() && app.hearing.is_none());
    drop(send);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_way_up_and_a_jump_wait_for_the_conversation_read_again() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let (send, receive) = tokio::sync::oneshot::channel();
    app.repaint_read = Some((receive, Repainted::Attach));
    // Home's way up to the first turn goes on once it lands.
    assert!(app.rereading());
    app.jump = Some((screen::Tag::End(7), 3));
    app.jumped();
    assert!(app.jump == Some((screen::Tag::End(7), 3)));
    drop(send);
    app.repaint_came().await;
    assert!(!app.rereading());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asked_again_while_read_again_the_first_read_draws_it() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(80, 24),
        frames: Arc::new(Mutex::new(Vec::new())),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (send, receive) = tokio::sync::oneshot::channel();
    app.repaint_read = Some((receive, Repainted::Pages(Vec::new(), Vec::new())));
    app.repaint(&mut terminal).unwrap();
    assert!(matches!(app.repaint_read, Some((_, Repainted::Pages(..)))));
    drop(send);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_side_chat_asked_for_is_sent_before_the_window_quits() {
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::from_secs(1), kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let mut terminal = Terminal::new(Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: Arc::new(Mutex::new(Vec::new())),
    })
    .unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    // Asked for, then the window quits at once, while the daemon holds
    // every answer.
    for line in ["/side what is left?", "/quit"] {
        for c in line.chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
    }
    tokio::time::timeout(
        Duration::from_secs(60),
        app.run(&mut terminal, &mut events, taken),
    )
    .await
    .expect("the window quit")
    .unwrap();
    let submitted = (asked.lock().unwrap().iter()).any(|(_, asked)| {
        asked["op"] == "submit"
            && (asked["prompt"].as_str()).is_some_and(|prompt| prompt.contains("what is left?"))
    });
    assert!(submitted, "{:?}", asked.lock().unwrap());
}

/// The places the Rulebook's Reading has not reached yet (28 Nov): each
/// is taken off as its change lands, and the walk below then holds it.
/// A side chat's pane, open at once while the chat is made, waits for a
/// design of its own (29 Nov: a stand-in pane before the chat drew three
/// findings on going back and Esc).
const READING_NOT_BUILT: &[&str] = &["/side"];

/// Writes are not in the rule (the Rulebook's Reading): a pause, a stop or
/// a resume says what it did when the daemon answers.
const WRITES: &[&str] = &["/resume"];

/// Read from this machine's files, not asked of the daemon, so no reply
/// holds the read back: it can land before the first frame, and the
/// empty sentence it draws then says what was read (memory, in a test
/// home that keeps no facts).
const READ_HERE: &[&str] = &["/memory"];

/// What the probe shows now, every row.
fn screen_now(frames: &Mutex<Vec<(Instant, String, String)>>) -> String {
    (frames.lock().unwrap().last())
        .map(|(_, _, whole)| whole.clone())
        .unwrap_or_default()
}

/// The keys that take the window to another agent: the window stays cell
/// for cell as it was until the next one replaces it (the Rulebook's
/// Reading, A chat that loads). A click on an agent's name opens it in the
/// pane or its tab, never in this window, so it is not one of them.
const GOES: &[&str] = &[
    "/switch other",
    "alt+→",
    "alt+←",
    "alt+n",
    "ctrl+g",
    "ctrl+6",
    "← enter",
];

/// The command typed in the composer that goes to another agent: its row
/// clears as the command is taken, and is the only row that may change.
const TYPED: &str = "/switch other";

/// Whether every cell of `was`, style and all, is in `now`, but on a row
/// that held the command typed.
fn kept_whole(was: &ratatui::buffer::Buffer, now: &ratatui::buffer::Buffer) -> bool {
    let area = was.area;
    was.area == now.area
        && (0..area.height).all(|y| {
            let row = |buffer: &ratatui::buffer::Buffer| -> Vec<ratatui::buffer::Cell> {
                (0..area.width).map(|x| buffer[(x, y)].clone()).collect()
            };
            let typed: String = row(was).iter().map(|cell| cell.symbol()).collect();
            typed.contains(TYPED) || row(was) == row(now)
        })
}

/// Every command in the commands' table and every key that takes the
/// window to another agent, with every reply the daemon gives held back
/// (the Rulebook's Reading): the key is taken at once, a command's view
/// draws a new frame at once, a key that goes to another agent leaves the
/// window as it was, and no empty sentence is drawn before a read lands.
/// A command added to the table is walked here with nothing added to
/// this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_command_and_key_to_another_agent_shows_at_once_and_never_none() {
    let _serial = left_rows::TESTS.lock().await;
    let mut keys: Vec<(String, Vec<Event>)> = (COMMANDS.iter())
        .map(|(name, _)| {
            let mut typed: Vec<Event> = name.chars().map(|c| key(KeyCode::Char(c))).collect();
            typed.push(key(KeyCode::Enter));
            (name.to_string(), typed)
        })
        .collect();
    let alt = |code: KeyCode| Event::Key(event::KeyEvent::new(code, KeyModifiers::ALT));
    let ctrl = |c: char| {
        Event::Key(event::KeyEvent::new(
            KeyCode::Char(c),
            KeyModifiers::CONTROL,
        ))
    };
    let named = "/switch other".chars().map(|c| key(KeyCode::Char(c)));
    keys.push((
        "/switch other".into(),
        named.chain([key(KeyCode::Enter)]).collect(),
    ));
    keys.push(("alt+→".into(), vec![alt(KeyCode::Right)]));
    keys.push(("alt+←".into(), vec![alt(KeyCode::Left)]));
    keys.push(("alt+n".into(), vec![alt(KeyCode::Char('n'))]));
    keys.push(("ctrl+g".into(), vec![ctrl('g')]));
    keys.push(("ctrl+6".into(), vec![ctrl('6')]));
    keys.push((
        "← enter".into(),
        vec![key(KeyCode::Left), key(KeyCode::Enter)],
    ));
    let mut failed = Vec::new();
    for (name, pressed) in keys {
        if READING_NOT_BUILT.contains(&name.as_str()) || WRITES.contains(&name.as_str()) {
            continue;
        }
        let (client, _events, _tell, _asked, socket) =
            held_daemon(HELD, kept("A reply"), json!([])).await;
        let mut app = window(client, socket);
        // Another agent to go to, for the keys that go to one: the
        // project's lead and a task in the pane's list, or one open beside.
        let row = |name: &str, group: status::Group| status::Row {
            name: name.into(),
            bot: format!("calc.{name}"),
            state: "idle".into(),
            group,
            maker: "calc.lead".into(),
            ..status::Row::default()
        };
        let rows = [
            row("lead", status::Group::Idle),
            // alt+n goes to the agent that needs the person.
            row(
                "fix",
                match name.as_str() {
                    "alt+n" => status::Group::NeedsYou,
                    _ => status::Group::Working,
                },
            ),
        ];
        if name.starts_with("alt+") {
            app.margin
                .set_agents(status::agents("calc", &rows), &app.bot);
        }
        if name == "ctrl+6" {
            app.options.before = Some("calc.fix".into());
        }
        if name == "ctrl+g" {
            let mut pane = pane::Pane::card("calc.fix", STATUS_KEYS);
            pane.as_agent("calc.fix", false);
            app.open_pane(pane);
        }
        let frames = Arc::new(Mutex::new(Vec::new()));
        let probe = Probe {
            screen: ratatui::backend::TestBackend::new(120, 36),
            frames: frames.clone(),
        };
        let mut terminal = Terminal::new(probe).unwrap();
        app.draw(&mut terminal).unwrap();
        let before = screen_now(&frames);
        let empties = reading::empties();
        let at = Instant::now();
        // The screen as the key that goes finds it, every cell and its
        // style, and the frames since.
        let goes = GOES.contains(&name.as_str());
        let (mut found, mut since) = (before.clone(), 0);
        let mut cells = terminal.backend().screen.buffer().clone();
        let mut restyled = false;
        let last = pressed.len() - 1;
        for (n, event) in pressed.into_iter().enumerate() {
            // Projects, open on its key and reading: another project's
            // row read in, for enter to go to its lead.
            if n == last && name == "← enter" {
                let open = app.projects.as_mut().expect("Projects open");
                let calc = projects::Project {
                    lead: "calc.lead".into(),
                    name: "calc".into(),
                    counts: status::Counts {
                        working: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut view = projects::View::new("calc.lead").showing(&app.bot);
                view.set(vec![calc], now_ms());
                open.view = view;
                open.whole = true;
                app.draw(&mut terminal).unwrap();
            }
            if n == last {
                found = screen_now(&frames);
                since = frames.lock().unwrap().len();
                cells = terminal.backend().screen.buffer().clone();
            }
            app.key(event).await;
            // A card's first read is one look round away, as the loop
            // reads a card that has a view to read.
            if app.pane.as_ref().is_some_and(pane::Pane::is_card) && app.watch.is_some() {
                app.reread().await;
            }
            app.draw(&mut terminal).unwrap();
            restyled |=
                goes && n == last && !kept_whole(&cells, terminal.backend().screen.buffer());
        }
        let took = at.elapsed();
        // Past the half second a sign waits for, the window it left still
        // stands as it was.
        if goes {
            tokio::time::sleep(reading::SHOW_AFTER + Duration::from_millis(100)).await;
            app.draw(&mut terminal).unwrap();
            restyled |= !kept_whole(&cells, terminal.backend().screen.buffer());
        }
        let after = screen_now(&frames);
        let went = app.quit;
        let mut wrong = Vec::new();
        if took >= HELD / 2 {
            wrong.push(format!("waited {took:?}"));
        }
        if goes {
            // Taken: gone, or asking where to.
            if !went && app.switching_to.is_none() && app.switch_reading.is_none() {
                wrong.push("did not go".to_owned());
            }
            // Every frame since the key is the window it found, whole, but
            // for the command typed, which is taken.
            let drawn = frames.lock().unwrap()[since..].to_vec();
            let same = |whole: &str| {
                let (was, now): (Vec<&str>, Vec<&str>) =
                    (found.lines().collect(), whole.lines().collect());
                was.len() == now.len()
                    && was
                        .iter()
                        .zip(&now)
                        .all(|(was, now)| was == now || was.contains(TYPED))
            };
            if let Some((_, _, whole)) = drawn.iter().find(|(_, _, whole)| !same(whole)) {
                wrong.push(format!("changed the window it left:\n{whole}"));
            } else if restyled {
                wrong.push("changed a cell's style in the window it left".to_owned());
            }
        } else if !went && after == before {
            wrong.push("drew nothing new".to_owned());
        }
        // Past half a second from the key, the agent it went to draws its
        // own window, saying it reads, until its read lands.
        if goes
            && went
            && let Some(to) = app.switch_to.clone()
        {
            app.keep_rows();
            let key_at = (SWITCH_KEY.lock().unwrap().take()).unwrap_or(at);
            let drawn_from = frames.lock().unwrap().len();
            let (_keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
            let reads = async {
                tokio::time::sleep_until((key_at + Duration::from_millis(900)).into()).await;
                Ok::<_, String>(())
            };
            let (client, options) = (app.client.clone(), app.options.clone());
            let waiting = || waiting_window(&client, &to, &options, key_at);
            read_drawing(reads, &mut terminal, &mut keys, key_at, false, waiting)
                .await
                .unwrap();
            let window = (frames.lock().unwrap()[drawn_from..].last())
                .map(|(_, _, whole)| whole.clone())
                .unwrap_or_default();
            if !window.contains(reading::WORD)
                || !window.contains(&format!("Message {}", spoken(&to)))
            {
                wrong.push(format!(
                    "drew no window of {to} past half a second:\n{window}"
                ));
            }
            KEYS_LEFT.lock().unwrap().clear();
        }
        if reading::empties() != empties && !READ_HERE.contains(&name.as_str()) {
            wrong.push("said none before its read".to_owned());
        }
        // A read that lands inside half a second shows no sign: none is
        // drawn before then (the Rulebook's Reading, v86).
        let early = (frames.lock().unwrap().iter())
            .filter(|(drawn, ..)| *drawn >= at && *drawn < at + reading::SHOW_AFTER)
            .any(|(_, _, whole)| whole.contains(reading::WORD));
        if early {
            wrong.push("drew the sign inside half a second".to_owned());
        }
        if !wrong.is_empty() {
            failed.push(format!(
                "{name}: {}\n{before}\n----\n{after}",
                wrong.join(", ")
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
}

/// A busy lead's tab: 12,000 rows, and a row under a reply near the top
/// changed again and again (the person's reactions, as a client over ACP
/// writes them) while the person types. Only the rows that changed are
/// laid out again, so no key waits on the 12,000 under them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_never_waits_on_a_row_changed_far_up_a_busy_tab() {
    let (client, mut events, _tell, _asked, socket) =
        held_daemon(Duration::from_millis(10), kept("Done"), json!([])).await;
    let mut app = window(client, socket);
    // The rows, long ones wrapping, and a reply near the top.
    const NODE: i64 = 1_000_000;
    let lines: Vec<Line<'static>> = (0..12_000)
        .map(|i| match i % 3 {
            0 => Line::from(format!("• Row {i} of the lead's long day, ").repeat(3)),
            1 => Line::from(format!("  row {i}")),
            _ => Line::default(),
        })
        .collect();
    // How long laying the whole tab out once takes on this machine now:
    // what a key waited each time a row changed, when every row under a
    // change was laid out again.
    let mut whole = screen::Screen::default();
    whole.push(lines.clone());
    let began = Instant::now();
    whole.height(100);
    let whole = began.elapsed();
    app.screen
        .push_marked(lines, vec![(4, screen::Mark::Tag(screen::Tag::End(NODE)))]);
    // The person's reactions, in the file a client over ACP writes too.
    let home = std::env::temp_dir().join(format!("sonny-busy-tab-{}", std::process::id()));
    let file = home.join(".agent/sonny/reactions/busy.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{}").unwrap();
    app.reactions = reactions::Reactions::kept(&home, "busy").unwrap();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let drive = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut sent: Vec<(Instant, String)> = Vec::new();
        let mut typed = String::new();
        let mut written = 0;
        let began = Instant::now();
        let mut wrote = began;
        let word = "the tallies look right ";
        // Six seconds of typing; the reaction put on and taken off every
        // 300 ms, the window reading it as often as it looks (each second).
        while began.elapsed() < Duration::from_secs(6) {
            for c in word.chars() {
                typed.push(c);
                sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
                tokio::time::sleep(Duration::from_millis(25)).await;
                if wrote.elapsed() >= Duration::from_millis(300) {
                    written += 1;
                    let on = match written % 2 {
                        1 => json!({NODE.to_string(): ["👍"]}),
                        _ => json!({}),
                    };
                    std::fs::write(&file, on.to_string()).unwrap();
                    wrote = Instant::now();
                }
            }
            for _ in word.chars() {
                typed.pop();
                sent.push((press(&keys, key(KeyCode::Backspace)), typed.clone()));
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        // Last put on, and read before the window quits.
        std::fs::write(&file, json!({NODE.to_string(): ["🎉"]}).to_string()).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        (sent, written)
    };
    let (ran, (sent, written)) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let frames = frames.lock().unwrap().clone();
    let mut waited = latencies(&sent, &frames);
    waited.sort();
    let worst = *waited.last().unwrap();
    eprintln!(
        "rows {}, laid out whole in {whole:?}; reactions written {written} times; \
         keys {} p50 {:?} p99 {:?} worst {:?}",
        app.screen.rows(),
        waited.len(),
        percentile(&waited, 0.5),
        percentile(&waited, 0.99),
        worst,
    );
    // The rows are all there, the last reaction under the reply.
    let texts = app.screen.texts();
    assert!(texts.len() > 12_000, "{}", texts.len());
    assert!(texts[5].contains('🎉'), "{:?}", &texts[..8]);
    assert!(
        worst < whole / 2,
        "a key waited {worst:?}, the whole tab laid out in {whole:?}"
    );
}

/// Going to another agent, the window's first frame waits only on the
/// agent and its newest page (the Rulebook's Reading, A chat that loads):
/// with what waits in its line, the calls that wait on the person and
/// its last turn held back, the conversation draws at once. The daemon's
/// events wait until those are in, so one that came meanwhile is drawn
/// once, after them, and is never lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_draws_its_conversation_before_what_it_reads_beside_and_an_event_meanwhile_once() {
    const BESIDE: Duration = Duration::from_secs(2);
    let nodes = json!([{"node": 0, "turn": 0}, {"node": 1, "turn": 1}, {"node": 2, "turn": 1}]);
    let holds = |op: &str| matches!(op, "messages" | "approvals" | "inspect" | "turns");
    let mut items = kept("The tallies are counted");
    items
        .as_array_mut()
        .unwrap()
        .push(json!({"node": 3, "item": {"type": "message",
        "role": "assistant", "content": [{"type": "output_text", "text": "One more tally"}]}}));
    let (client, mut events, tell, asked, socket) =
        held_daemon_for(BESIDE, items, nodes, holds).await;
    let mut app = window(client.clone(), socket);
    app.page = Some(read_conversation(&client, "b", 0, false).await);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let began = Instant::now();
    let drive = async {
        // An item the agent wrote after the page was read, while what the
        // window opened without is still being read.
        tokio::time::sleep(Duration::from_millis(300)).await;
        tell.send(json!({"event": "message", "bot": "b", "turn": 1, "data": {"node": 3}}))
            .unwrap();
        tokio::time::sleep(BESIDE * 2).await;
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
    };
    let opened = async {
        match app.page.take() {
            Some(Some(history)) => app.draw_since(history).await,
            _ => panic!("the page was read"),
        }
        app.open_beside();
        app.run(&mut terminal, &mut events, taken).await
    };
    let (ran, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(opened, drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    let first = frames.first().expect("a frame");
    assert!(
        first.0 - began < BESIDE / 2 && first.2.contains("The tallies are counted"),
        "the first frame, after {:?}, drew:\n{}",
        first.0 - began,
        first.2
    );
    // The event that came meanwhile waited for what was read beside: its
    // item was read only once those were in, and only once.
    let asked = asked.lock().unwrap().clone();
    let beside = (asked.iter())
        .filter(|(_, asked)| holds(asked["op"].as_str().unwrap_or_default()))
        .map(|(at, _)| *at)
        .max()
        .expect("read beside");
    let item_reads: Vec<Instant> = (asked.iter())
        .filter(|(_, asked)| {
            asked["op"] == "history_items"
                && asked["nodes"]
                    .as_array()
                    .is_some_and(|nodes| nodes.contains(&json!(3)))
        })
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(
        item_reads.len(),
        1,
        "node 3 read {} times",
        item_reads.len()
    );
    assert!(
        item_reads[0] >= beside + BESIDE,
        "the event was heard before the reads beside it were in"
    );
    let whole = &frames.last().unwrap().2;
    assert_eq!(whole.matches("One more tally").count(), 1, "{whole}");
}

/// Agent `b`'s window as it was left on a 100-by-30 screen, its
/// conversation kept ([`left_rows`]); and the screen, its frames cleared.
async fn left_window(
    client: &Arc<Client>,
    socket: PathBuf,
) -> (
    Terminal<Probe>,
    Arc<Mutex<Vec<(Instant, String, String)>>>,
    Options,
    Vec<String>,
) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let mut left = window(client.clone(), socket);
    left.screen.push(vec![
        Line::from("› Count the tallies"),
        Line::from(""),
        Line::from("The tallies are counted: 二十 of them"),
    ]);
    left.draw(&mut terminal).unwrap();
    left.keep_rows();
    let drawn = std::mem::take(&mut *frames.lock().unwrap());
    let rows = (drawn.last().unwrap().2.lines())
        .filter(|row| row.contains("tallies"))
        .map(str::to_owned)
        .collect();
    (terminal, frames, left.options.clone(), rows)
}

/// A window whose agent is still read half a second after the key draws
/// itself: before then nothing over the window left; past it the agent's
/// own window, its kept rows as they were and `reading…` on its status
/// row; past two seconds the sign's time; what is typed meanwhile in its
/// composer, and the window's own first keys once read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_read_slowly_draws_itself_past_half_a_second_with_its_kept_rows_and_the_sign() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    let (client, _events, _tell, _asked, socket) = held_daemon(HELD, json!([]), json!([])).await;
    let (mut terminal, frames, options, was) = left_window(&client, socket).await;
    assert_eq!(was.len(), 2);
    let since = Instant::now();
    let (keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reads = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        Ok::<_, String>(())
    };
    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        for c in "hi".chars() {
            keys_tx.send(key(KeyCode::Char(c))).unwrap();
        }
    };
    let waiting = || waiting_window(&client, "b", &options, since);
    let (read, ()) = tokio::join!(
        read_drawing(reads, &mut terminal, &mut keys, since, false, waiting),
        drive
    );
    read.unwrap();
    let frames = frames.lock().unwrap().clone();
    assert!(
        frames
            .iter()
            .all(|(at, ..)| *at - since >= reading::SHOW_AFTER),
        "a frame before half a second"
    );
    let by = |out: Duration| {
        (frames.iter())
            .rfind(|(at, ..)| *at - since <= out)
            .map(|(_, _, whole)| whole.clone())
            .unwrap_or_else(|| panic!("nothing drawn by {out:?}"))
    };
    let rows = |whole: &str| whole.lines().map(str::to_owned).collect::<Vec<_>>();
    let at = |rows: &[String], what: &str| {
        (rows.iter())
            .position(|row| row.contains(what))
            .unwrap_or_else(|| panic!("no {what} in:\n{}", rows.join("\n")))
    };
    // At 0.8 s: the kept rows as they were, the sign under them, the
    // composer under it; nothing of what was not read yet.
    let shown = rows(&by(Duration::from_millis(800)));
    let first = at(&shown, "Count the tallies");
    let kept = at(&shown, "The tallies are counted");
    assert_eq!([shown[first].clone(), shown[kept].clone()].to_vec(), was);
    let sign = at(&shown, "reading…");
    assert!(first < kept && kept < sign);
    assert!(!shown.join("\n").contains("access"), "{}", shown.join("\n"));
    assert!(shown[sign].trim() == "reading…", "{}", shown[sign]);
    assert!(
        at(&shown, "› Message b") > sign,
        "the composer under the sign"
    );
    // At 2.5 s, its time.
    let shown = rows(&by(Duration::from_millis(2500)));
    assert!(
        shown.iter().any(|row| row.trim() == "reading… 2s"),
        "{}",
        shown.join("\n")
    );
    // What was typed at 1 s shows in the composer, and is the window's.
    let last = rows(&frames.last().unwrap().2);
    assert!(
        last.iter().any(|row| row.contains("› hi")),
        "{}",
        last.join("\n")
    );
    let left = std::mem::take(&mut *KEYS_LEFT.lock().unwrap());
    assert_eq!(left.len(), 2);
    left_rows::forget();
}

/// The kept rows are drawn only at the width they were kept at: at another
/// the window waits with an empty conversation, as a first visit does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_rows_at_another_width_are_not_drawn() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    let (client, _events, _tell, _asked, socket) = held_daemon(HELD, json!([]), json!([])).await;
    let (_, _, options, _) = left_window(&client, socket).await;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(70, 30),
        frames: frames.clone(),
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let since = Instant::now();
    let (_keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reads = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        Ok::<_, String>(())
    };
    let waiting = || waiting_window(&client, "b", &options, since);
    read_drawing(reads, &mut terminal, &mut keys, since, false, waiting)
        .await
        .unwrap();
    let whole = frames.lock().unwrap().last().expect("drawn").2.clone();
    assert!(whole.contains("reading…"), "{whole}");
    assert!(!whole.contains("tallies"), "{whole}");
    left_rows::forget();
}

/// The window drawn before its read is laid out as the window read: the
/// agent's key kept as it left lets it find its Zen (and its margin).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_window_waiting_on_its_read_keeps_the_agents_zen_as_left() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    const KEY: &str = "0000-11";
    let (client, _events, _tell, _asked, socket) = held_daemon(HELD, json!([]), json!([])).await;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames,
    };
    let mut terminal = Terminal::new(probe).unwrap();
    let mut left = window(client.clone(), socket);
    left.reactions_key = Some(KEY.into());
    left.screen.push(vec![Line::from("› Count the tallies")]);
    left.draw(&mut terminal).unwrap();
    left.keep_rows();
    zen::set(Some(KEY), Some("the tallies")).unwrap();
    let waiting = waiting_window(&client, "b", &left.options, Instant::now());
    assert_eq!(waiting.reactions_key.as_deref(), Some(KEY));
    assert_eq!(waiting.zen.as_deref(), Some("the tallies"));
    // An agent never left here has none to find until read.
    let never = waiting_window(&client, "c", &left.options, Instant::now());
    assert_eq!(never.reactions_key, None);
    zen::set(Some(KEY), None).unwrap();
    left_rows::forget();
}

/// What the terminal answers while the window waits on its read (its light
/// or dark) is heard then and drawn; the window coming to the front is the
/// window's once read, after what was typed before it, as typed ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_answering_while_the_window_reads_is_heard_and_focus_is_left_for_it() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    let (client, _events, _tell, _asked, socket) = held_daemon(HELD, json!([]), json!([])).await;
    let (mut terminal, frames, options, _) = left_window(&client, socket).await;
    let since = Instant::now();
    let (keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reads = async {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        Ok::<_, String>(())
    };
    let drawn_at = Arc::new(Mutex::new(0));
    let drive = async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        *drawn_at.lock().unwrap() = frames.lock().unwrap().len();
        keys_tx.send(key(KeyCode::Char('h'))).unwrap();
        keys_tx.send(Event::FocusGained).unwrap();
        // Not an answer that changes the theme: what is heard here is
        // the process's for every test.
        keys_tx.send(Event::Reply("\x1b[?997;9n".into())).unwrap();
    };
    let waiting = || waiting_window(&client, "b", &options, since);
    let (read, ()) = tokio::join!(
        read_drawing(reads, &mut terminal, &mut keys, since, false, waiting),
        drive
    );
    read.unwrap();
    // The key drew, and the answer drew again.
    let before = *drawn_at.lock().unwrap();
    assert!(before > 0, "drawn past half a second");
    assert!(frames.lock().unwrap().len() >= before + 2);
    let left = std::mem::take(&mut *KEYS_LEFT.lock().unwrap());
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(matches!(left[0], Event::Key(_)));
    assert!(matches!(left[1], Event::FocusGained));
    left_rows::forget();
}

/// A read that fails says why in the sign's place, until a key; the
/// window then ends as it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_that_fails_says_why_where_the_sign_was() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    let (client, _events, _tell, _asked, socket) = held_daemon(HELD, json!([]), json!([])).await;
    let (mut terminal, frames, options, _) = left_window(&client, socket).await;
    let since = Instant::now();
    let (keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let reads = async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        Err::<(), _>("the daemon went".to_owned())
    };
    let drive = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        keys_tx.send(key(KeyCode::Esc)).unwrap();
    };
    let waiting = || waiting_window(&client, "b", &options, since);
    let (read, ()) = tokio::join!(
        read_drawing(reads, &mut terminal, &mut keys, since, false, waiting),
        drive
    );
    assert_eq!(read, Err("the daemon went".to_owned()));
    let whole = frames.lock().unwrap().last().expect("drawn").2.clone();
    assert!(
        whole.contains("✗ could not read b: the daemon went"),
        "{whole}"
    );
    assert!(!whole.contains("reading…"), "{whole}");
    left_rows::forget();
}

/// An item the agent writes while its window waits on its read, kept rows
/// drawn, arrives once the window is read: drawn once, read once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_while_kept_rows_stand_is_drawn_once_after_the_read() {
    let _serial = left_rows::TESTS.lock().await;
    left_rows::forget();
    KEYS_LEFT.lock().unwrap().clear();
    const READ: Duration = Duration::from_millis(1500);
    let nodes = json!([{"node": 0, "turn": 0}, {"node": 1, "turn": 1}, {"node": 2, "turn": 1}]);
    let holds = |op: &str| matches!(op, "inspect" | "history_nodes");
    let mut items = kept("The tallies are counted: 二十 of them");
    items
        .as_array_mut()
        .unwrap()
        .push(json!({"node": 3, "item": {"type": "message",
        "role": "assistant", "content": [{"type": "output_text", "text": "One more tally"}]}}));
    let (client, mut events, tell, asked, socket) =
        held_daemon_for(READ, items, nodes, holds).await;
    let (mut terminal, frames, options, _) = left_window(&client, socket.clone()).await;
    let since = Instant::now();
    let (keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    let drive = async {
        // Written while the agent and its page are being read.
        tokio::time::sleep(Duration::from_millis(700)).await;
        tell.send(json!({"event": "message", "bot": "b", "turn": 1, "data": {"node": 3}}))
            .unwrap();
        tokio::time::sleep(READ * 2).await;
        for c in "/quit".chars() {
            keys_tx.send(key(KeyCode::Char(c))).unwrap();
        }
        keys_tx.send(key(KeyCode::Enter)).unwrap();
    };
    let opened = async {
        let waiting = || waiting_window(&client, "b", &options, since);
        let reads = first_read(&client, &mut events, "b", 0);
        let read = read_drawing(reads, &mut terminal, &mut keys, since, false, waiting)
            .await
            .unwrap();
        let mut app = window(client.clone(), socket.clone());
        app.stale = true;
        app.page = Some(read.page);
        // The window takes on the keys read since before its read.
        match app.page.take() {
            Some(Some(history)) => app.draw_since(history).await,
            _ => panic!("the page was read"),
        }
        app.open_beside();
        app.run(&mut terminal, &mut events, keys).await
    };
    let (ran, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(opened, drive)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    // The kept rows stood while it was read.
    let waited = (frames.iter())
        .find(|(at, ..)| *at - since < READ)
        .expect("drawn while read");
    assert!(waited.2.contains("The tallies are counted") && waited.2.contains("reading…"));
    let asked = asked.lock().unwrap().clone();
    let reads = (asked.iter())
        .filter(|(_, asked)| {
            asked["op"] == "history_items"
                && asked["nodes"]
                    .as_array()
                    .is_some_and(|nodes| nodes.contains(&json!(3)))
        })
        .count();
    assert_eq!(reads, 1, "node 3 read {reads} times");
    let whole = &frames.last().unwrap().2;
    assert_eq!(whole.matches("One more tally").count(), 1, "{whole}");
    assert!(!whole.contains("reading…"), "{whole}");
    left_rows::forget();
}
