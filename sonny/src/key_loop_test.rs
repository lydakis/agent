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
    first_draw: Option<Box<dyn FnOnce() -> std::io::Result<()> + Send>>,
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
        if let Some(before) = self.first_draw.take() {
            before()?;
        }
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
                "store": {"identity":"held-store"}, "providers": {}});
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
        draft: None,
        reopened: false,
        updated_from: None,
        land: false,
        land_ask: None,
        turn: None,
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
        first_draw: None,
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
        first_draw: None,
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
        first_draw: None,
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
        first_draw: None,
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
        first_draw: None,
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
    assert!(app.typed_ahead.is_empty());
    assert!(app.lookup.as_ref().unwrap().visible());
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
    let (client, _events, _tell, _asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    app.switching_to = Some(("calc.fix".into(), Instant::now()));
    for c in "ⓚⓔⓟⓣ".chars() {
        app.key(key(KeyCode::Char(c))).await;
    }
    tell.send(Switching::To("calc.fix".into(), Some(22)))
        .unwrap();
    app.switch_came();
    assert_eq!(app.switch_to.as_deref(), Some("calc.fix"));
    assert!(app.quit);
    let drafts = switch_draft::Drafts::leaving(&mut app, "calc.fix");
    assert!(app.typed_ahead.is_empty());
    assert_eq!(drafts.queued_text(), "ⓚⓔⓟⓣ");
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
    tell.send(Switching::To("calc.fix".into(), Some(22)))
        .unwrap();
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

/// One poll through the real switch race, while the writer of the next
/// chunk still owns it. No scheduling delay is evidence of a paint.
async fn still_opening<F: Future>(mut waiting: std::pin::Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await
}

#[tokio::test]
async fn an_edit_and_mute_land_before_the_second_chunk_even_on_failure_or_escape() {
    for end in ["open", "short", "cancel"] {
        let (client, _events, _tell, asked, socket) =
            held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
        let mut source = window(client.clone(), socket.clone());
        source.bot = "alpha.lead".into();
        source.input.set("alpha-kept");
        source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
        source.next_id = Some(22);
        source.switch_picked("beta.lead".into());
        assert!(source.quit);
        let mut drafts = switch_draft::Drafts::leaving(&mut source, "beta.lead");
        let mut destination = window(client.clone(), socket);
        destination.bot = "beta.lead".into();
        destination.recipient = switch_draft::Identity::new(client.identity(), Some(22));
        assert_eq!(drafts.expected(), destination.recipient);
        assert_eq!(drafts.store(), Some("held-store"));
        let (last, rest) = tokio::sync::mpsc::channel(1);
        destination.page = Some(Some(History {
            after: 0,
            every: false,
            older: None,
            nodes: (1..=DRAW_CHUNK as i64 + 1).collect(),
            turns: HashMap::new(),
            page: Some(PageRead {
                rest: Some(rest),
                ..Default::default()
            }),
        }));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut terminal = Terminal::new(Probe {
            first_draw: None,
            screen: ratatui::backend::TestBackend::new(100, 30),
            frames: frames.clone(),
        })
        .unwrap();
        let mutes = std::cell::Cell::new(0);
        let (keys, receive) = tokio::sync::mpsc::unbounded_channel();
        let got = {
            let load = async {
                destination.draw_newest().await;
                destination.confirm_history()
            };
            let draw = |opening: &switch_draft::Opening| {
                opening.paint(terminal.backend_mut()).unwrap();
                Ok(())
            };
            let waiting = drafts.during(load, receive, draw, || mutes.set(mutes.get() + 1));
            tokio::pin!(waiting);
            still_opening(waiting.as_mut()).await;
            assert!(frames.lock().unwrap().is_empty());
            keys.send(Event::Paste("guarded".into())).unwrap();
            keys.send(key(KeyCode::F(9))).unwrap();
            keys.send(key(KeyCode::Enter)).unwrap();
            still_opening(waiting.as_mut()).await;
            assert_eq!(mutes.get(), 1);
            let echo = screen_now(&frames);
            assert!(
                echo.contains("beta.lead")
                    && echo.contains("› guarded")
                    && !echo.contains("alpha-kept")
            );
            if end != "cancel" {
                last.send((Vec::new(), end == "short")).await.unwrap();
            }
            if end == "short" {
                still_opening(waiting.as_mut()).await;
                let failed = screen_now(&frames);
                assert!(failed.contains("could not read") && failed.contains("› guarded"));
            }
            if end != "open" {
                keys.send(key(KeyCode::Esc)).unwrap();
                keys.send(Event::Paste("!".into())).unwrap();
                keys.send(key(KeyCode::Enter)).unwrap();
            }
            waiting.await.unwrap()
        };
        if let Some(((), mut arriving)) = got {
            assert_eq!(end, "open");
            let mut keys = arriving.keys.take().unwrap();
            destination.drafts = drafts;
            assert!(arriving.land(&mut destination, &mut keys));
            assert_eq!(&*destination.input, "guarded");
            assert!(keys.is_empty());
        } else {
            assert_ne!(end, "open");
            if end == "cancel" {
                // Drop the cancelled App as the ending runtime does.
                assert!(last.is_closed());
            }
            assert_eq!(drafts.queued_text(), "alpha-kept!");
        }
        assert!(
            destination.typed_ahead.is_empty()
                && destination.writes.is_empty()
                && destination.lane.is_none()
        );
        assert!(asked.lock().unwrap().iter().all(|(_, q)| !matches!(
            q["op"].as_str(),
            Some("submit" | "steer" | "approve" | "answer")
        )));
    }
}

#[tokio::test]
async fn a_failed_switch_in_the_first_batch_cannot_send_the_suffix_to_the_source() {
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut app = window(client, socket);
    app.recipient = switch_draft::Identity::new(app.client.identity(), Some(11));
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    })
    .unwrap();
    let (keys, receive) = tokio::sync::mpsc::unbounded_channel();
    app.input.set("/switch b");
    for event in [
        key(KeyCode::Enter),
        key(KeyCode::Char('o')),
        key(KeyCode::Char('k')),
        key(KeyCode::Enter),
    ] {
        keys.send(event).unwrap();
    }
    let failed = async {
        loop {
            let shown = screen_now(&frames);
            if shown.contains("already") && shown.contains("› ok") {
                return;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = app.run(&mut terminal, &mut events, receive) => panic!("left instead of holding the draft: {result:?}"),
            () = failed => {}
        }
    }).await.unwrap();
    assert!(
        app.input.is_empty()
            && app.typed_ahead.is_empty()
            && app.lane.is_none()
            && app.writes.is_empty()
    );
    assert!(asked.lock().unwrap().iter().all(|(_, q)| !matches!(
        q["op"].as_str(),
        Some("submit" | "steer" | "approve" | "answer")
    )));
}

#[tokio::test]
async fn escape_after_a_carry_is_ready_restores_the_source_and_only_defers_the_new_words() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut source = window(client.clone(), socket.clone());
    source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
    source.input.set("source");
    source.quotes.push(Quote {
        said: "quoted".into(),
    });
    source.next_id = Some(22);
    source.carry_draft = true;
    let mut drafts = switch_draft::Drafts::leaving(&mut source, "beta.lead");
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let ((), mut arriving) = drafts
        .during(async { Ok(()) }, receive, |_| Ok(()), || {})
        .await
        .unwrap()
        .unwrap();
    send.send(Event::Paste("new".into())).unwrap();
    send.send(key(KeyCode::Enter)).unwrap();
    send.send(key(KeyCode::Esc)).unwrap();
    let mut abandoned = window(client.clone(), socket.clone());
    abandoned.drafts = drafts;
    let mut keys = arriving.keys.take().unwrap();
    assert!(!arriving.land(&mut abandoned, &mut keys));
    assert!(abandoned.input.is_empty() && abandoned.quotes.is_empty());
    let mut drafts = abandoned.drafts;
    let (_keep, receive) = tokio::sync::mpsc::unbounded_channel();
    let ((), mut returning) = drafts
        .during(async { Ok(()) }, receive, |_| Ok(()), || {})
        .await
        .unwrap()
        .unwrap();
    let mut back = window(client.clone(), socket);
    back.drafts = drafts;
    back.recipient = switch_draft::Identity::new(client.identity(), Some(11));
    let mut keys = returning.keys.take().unwrap();
    assert!(returning.land(&mut back, &mut keys));
    assert_eq!(&*back.input, "source");
    assert_eq!(back.quotes[0].said, "quoted");
    back.next_id = Some(22);
    back.carry_draft = true;
    let drafts = switch_draft::Drafts::leaving(&mut back, "beta.lead");
    assert_eq!(drafts.queued_text(), "new");
}

/// A new lead's first message can be too long for an argument. It
/// belongs to exactly the lead made, and after Esc is only a draft.
#[tokio::test]
async fn a_new_leads_first_message_can_only_act_on_the_confirmed_creation_receipt() {
    for end in ["ready", "cancel", "replaced", "other-store", "early-escape"] {
        let (client, _events, _tell, asked, socket) =
            held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
        let mut source = window(client.clone(), socket.clone());
        source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
        let brief = "x".repeat(200_000);
        let target = switch_draft::Identity::new(client.identity(), Some(22)).unwrap();
        source.next_id = Some(target.id());
        source.first_to = Some(switch_draft::First {
            who: target.clone(),
            text: brief.clone(),
        });
        source.switch_to = Some("new".into());
        source.quit = true;
        let mut other = window(client.clone(), socket);
        other.bot = "new".into();
        other.recipient = match end {
            "replaced" => switch_draft::Identity::new(client.identity(), Some(33)),
            "other-store" => switch_draft::Identity::new(Some("other"), Some(22)),
            _ => Some(target),
        };
        if end == "early-escape" {
            source.lookup = Some(switch_draft::Opening::new("new".into(), Default::default()));
            source.stay_here();
            assert!(source.first_to.is_none() && source.switch_to.is_none() && !source.quit);
            source.next_id = Some(33);
            assert_eq!(
                switch_draft::Drafts::leaving(&mut source, "unrelated").queued_text(),
                ""
            );
        } else {
            let mut drafts = switch_draft::Drafts::leaving(&mut source, "new");
            let (send, receive) = tokio::sync::mpsc::unbounded_channel();
            let ((), mut arriving) = drafts
                .during(async { Ok(()) }, receive, |_| Ok(()), || {})
                .await
                .unwrap()
                .unwrap();
            if end == "cancel" {
                send.send(key(KeyCode::Esc)).unwrap();
            }
            other.drafts = drafts;
            let mut keys = arriving.keys.take().unwrap();
            assert_eq!(arriving.land(&mut other, &mut keys), end == "ready");
            if end == "ready" {
                assert!(other.lane.is_none() && other.writes.is_empty());
                other.instruct = Some("new instructions".into());
                other.configure_window();
                assert!(other.first_to.is_none());
            }
            other.beside_done().await;
        }
        let asked = asked.lock().unwrap();
        let sends: Vec<_> = asked.iter().filter(|(_, q)| q["op"] == "submit").collect();
        if end == "ready" {
            let writes: Vec<_> = asked
                .iter()
                .filter_map(|(_, q)| q["op"].as_str())
                .filter(|op| matches!(*op, "configure" | "submit"))
                .collect();
            assert_eq!(writes, ["configure", "submit"]);
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].1["bot_id"], 22);
            assert_eq!(sends[0].1["prompt"], brief);
        } else {
            assert!(sends.is_empty() && other.lane.is_none() && source.lane.is_none());
        }
    }
}

/// Send inside the backend, not before run(): the normal pre-draw drain
/// has already happened. Neither a successful flush nor a failed first
/// attempt can promote the buffered Enter to a submit.
#[tokio::test]
async fn a_switch_keeps_the_editor_through_the_first_successful_frame() {
    let _switch = SWITCH_VOICE.lock().await;
    for fail in [false, true] {
        let (client, mut events, _tell, asked, socket) =
            held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
        let mut source = window(client.clone(), socket.clone());
        source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
        source.next_id = Some(22);
        let mut drafts = switch_draft::Drafts::leaving(&mut source, "other");
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        send.send(Event::Paste("pending".into())).unwrap();
        let ((), mut arriving) = drafts
            .during(async { Ok(()) }, receive, |_| Ok(()), || {})
            .await
            .unwrap()
            .unwrap();
        let keys = arriving.keys.take().unwrap();
        let mut target = window(client.clone(), socket);
        target.bot = "other".into();
        target.options.embedded = true;
        target.recipient = switch_draft::Identity::new(client.identity(), Some(22));
        target.drafts = drafts;
        target.arriving = Some(arriving);
        let frames = Arc::new(Mutex::new(Vec::new()));
        let during = send.clone();
        let mut terminal = Terminal::new(Probe {
            first_draw: Some(Box::new(move || {
                during.send(key(KeyCode::Enter)).unwrap();
                during.send(Event::Paste("xy".into())).unwrap();
                during.send(key(KeyCode::Left)).unwrap();
                during.send(key(KeyCode::Char('!'))).unwrap();
                during.send(key(KeyCode::Enter)).unwrap();
                if fail {
                    return Err(std::io::Error::other("first draw failed"));
                }
                Ok(())
            })),
            screen: ratatui::backend::TestBackend::new(80, 24),
            frames: frames.clone(),
        })
        .unwrap();
        let shown = async {
            while !screen_now(&frames).contains("pendingx!y") {
                assert!(
                    asked
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|(_, q)| q["op"] != "submit"),
                    "pre-frame Enter acted (failed draw: {fail})"
                );
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = target.run(&mut terminal, &mut events, keys) => panic!("{result:?}"),
                () = shown => {}
            }
        })
        .await
        .unwrap();
        assert_eq!(&*target.input, "pendingx!y");
        assert!(target.typed_ahead.is_empty() && target.staged.is_empty());
        assert_eq!(target.sending, 0);
        target.key(key(KeyCode::Enter)).await;
        target.beside_done().await;
        let sends: Vec<_> = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, q)| q["op"] == "submit")
            .map(|(_, q)| (q["bot_id"].clone(), q["prompt"].clone()))
            .collect();
        assert_eq!(sends, [(json!(22), json!("pendingx!y"))]);
    }
}

#[tokio::test]
async fn escape_in_the_first_draw_cancels_the_carry_and_first_message_authority() {
    let _switch = SWITCH_VOICE.lock().await;
    for first in [false, true] {
        let (client, mut events, _tell, asked, socket) =
            held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
        let mut source = window(client.clone(), socket.clone());
        source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
        source.next_id = Some(22);
        source.input.set("source");
        source.input.select(2, 4);
        source.quotes.push(Quote {
            said: "quoted".into(),
        });
        let mut target = window(client.clone(), socket);
        target.bot = "other".into();
        target.options.embedded = true;
        target.recipient = switch_draft::Identity::new(client.identity(), Some(22));
        target.running = Some(Running {
            turn: 1,
            started: Instant::now(),
            phase: "working".into(),
            note: false,
            effort: None,
            acted: true,
            paced: None,
        });
        assert!(target.tab_status().is_some() && target.told.is_none());
        target.kept.focused = Some(true);
        target.catchup = catchup::Tracker::at(12);
        target.commit_said(12, vec![Line::from("• Earlier.")]);
        target.commit_said(22, vec![Line::from("• Still unread.")]);
        if first {
            source.first_to = Some(switch_draft::First {
                who: target.recipient.clone().unwrap(),
                text: "brief".into(),
            });
        } else {
            source.carry_draft = true;
        }
        let mut drafts = switch_draft::Drafts::leaving(&mut source, "other");
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        send.send(Event::Paste("draft".into())).unwrap();
        let ((), mut arriving) = drafts
            .during(async { Ok(()) }, receive, |_| Ok(()), || {})
            .await
            .unwrap()
            .unwrap();
        let keys = arriving.keys.take().unwrap();
        target.drafts = drafts;
        target.arriving = Some(arriving);
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut terminal = Terminal::new(Probe {
            first_draw: Some(Box::new(move || {
                for code in [
                    KeyCode::Backspace,
                    KeyCode::Enter,
                    KeyCode::Esc,
                    KeyCode::Enter,
                ] {
                    send.send(key(code)).unwrap();
                }
                Ok(())
            })),
            screen: ratatui::backend::TestBackend::new(80, 24),
            frames: frames.clone(),
        })
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            target.run(&mut terminal, &mut events, keys),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(target.input.is_empty() && target.quotes.is_empty() && target.first_to.is_none());
        assert!(target.told.is_none(), "the preview published a tab status");
        assert!(screen_now(&frames).contains("Still unread."));
        assert_eq!(target.catchup.through(), 12, "Esc cancelled the preview");
        assert!(target.lane.is_none() && target.start_job.is_none());
        assert!(asked.lock().unwrap().is_empty());
        if !first {
            assert!(screen_now(&frames).contains("sourdraftce"));
        }
        // Positive control: exactly this viewport counts once active.
        target.draw_conversation(&mut terminal, true).unwrap();
        assert_eq!(target.catchup.through(), 22);
        let mut drafts = target.drafts;
        let (_keep, receive) = tokio::sync::mpsc::unbounded_channel();
        let ((), mut arriving) = drafts
            .during(async { Ok(()) }, receive, |_| Ok(()), || {})
            .await
            .unwrap()
            .unwrap();
        let mut keys = arriving.keys.take().unwrap();
        source.drafts = drafts;
        assert!(arriving.land(&mut source, &mut keys));
        assert_eq!(&*source.input, "source");
        assert_eq!(source.input.position(), (4, Some(2)));
        assert_eq!(source.quotes[0].said, "quoted");
        source.next_id = Some(22);
        let saved = switch_draft::Drafts::leaving(&mut source, "other").queued_text();
        assert_eq!(saved, if first { "briefdraf" } else { "draf" });
    }
}

#[tokio::test]
async fn an_upgrade_keeps_buffered_enter_closed_across_a_failed_first_frame() {
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let store = socket.with_file_name("state");
    let mut source = window(client.clone(), socket.clone());
    source.options.store = store.clone();
    source.recipient = switch_draft::Identity::new(client.identity(), Some(11));
    let picture = attach::Picture {
        media_type: "image/png",
        data: vec![8, 9],
    };
    let made = picture.clone();
    source.prepare(move || Ok(Some(made)));
    source.all_ready().await;
    let path = source.save_upgrade().unwrap().unwrap();
    let mut target = window(client, socket);
    target.options.store = store;
    target.options.draft = Some(path.clone());
    target.recipient = source.recipient.clone();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: Some(Box::new(|| Err(std::io::Error::other("first draw failed")))),
        screen: ratatui::backend::TestBackend::new(80, 24),
        frames: frames.clone(),
    })
    .unwrap();
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    send.send(key(KeyCode::Enter)).unwrap();
    let shown = async {
        while !screen_now(&frames).contains("[Image #1]") {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5),async {
        tokio::select!{
            result=target.run(&mut terminal,&mut events,receive)=>panic!("left instead of restoring: {result:?}"),
            ()=shown=>{}
        }
    }).await.unwrap();
    assert!(!path.exists());
    assert_eq!(target.pictures, vec![Some(picture)]);
    assert!(target.typed_ahead.is_empty() && target.writes.is_empty() && target.lane.is_none());
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, q)| q["op"] != "submit")
    );
}

#[tokio::test]
async fn an_upgrade_recovers_a_late_refusal_before_the_snapshot() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut app = window(client, socket);
    let sent = app.message(
        "refused".into(),
        None,
        (false, false),
        &[],
        Then::Composed {
            typed: "refused".into(),
            pictures: vec![],
            answering: None,
            quotes: vec![Quote {
                said: "kept".into(),
            }],
        },
    );
    app.write(async move {
        tokio::task::yield_now().await;
        Wrote::Sent(vec![(sent, Err("late refusal".into()))])
    });
    app.finish_writes().await;
    assert_eq!(&*app.input, "refused");
    assert_eq!(app.quotes[0].said, "kept");
    assert!(app.writes.is_empty() && app.lane.is_none() && asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn recovery_has_priority_over_busy_or_reopen_status_and_names_the_whole_file() {
    let (client, _events, _tell, _asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut app = window(client, socket);
    app.running = Some(Running {
        turn: 1,
        started: Instant::now(),
        phase: "working".into(),
        note: false,
        effort: None,
        acted: true,
        paced: None,
    });
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(80, 24),
        frames: frames.clone(),
    })
    .unwrap();
    app.send_waiting = Some(true);
    app.prepare_upgrade_input();
    assert!(app.send_waiting.is_none());
    app.upgraded = true;
    app.upgrade_problem = Some("upgrade paused: not enough room".into());
    app.retry_upgrade = Some("updated-program".into());
    let refresh = || Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
    app.key(refresh()).await;
    assert!(!app.quit && app.reopen_on.is_none());
    app.input.set("/margin");
    app.key(key(KeyCode::Tab)).await;
    app.key(key(KeyCode::Enter)).await;
    app.send_waiting = Some(true);
    app.prepared().await;
    assert_eq!(&*app.input, "/margin");
    assert!(app.send_waiting.is_none() && app.lane.is_none() && app.writes.is_empty());
    app.draw(&mut terminal).unwrap();
    let paused = screen_now(&frames);
    assert!(
        paused.contains("keep this window open") && !paused.contains("reopen this window"),
        "{paused}"
    );
    assert!(paused.contains("ctrl+l retry upgrade") && paused.contains("› /margin"));
    app.upgrade_visible = true;
    app.key(Event::FocusLost).await;
    app.key(Event::FocusGained).await;
    app.key(Event::Resize(81, 24)).await;
    assert!(!app.quit);
    app.key(refresh()).await;
    assert!(app.quit && app.retry_upgrade.is_none());
    assert_eq!(app.reopen_on.take(), Some(PathBuf::from("updated-program")));
    assert_eq!(&*app.input, "/margin");
    app.quit = false;
    app.upgraded = false;
    let path = format!("/tmp/{}/state.draft-148-12345678", "a".repeat(110));
    app.upgrade_problem = Some(format!("unbound draft: recover unsent words from {path}"));
    app.draw(&mut terminal).unwrap();
    let shown = screen_now(&frames);
    assert!(
        shown.contains("unbound draft") && shown.contains("esc back"),
        "{shown}"
    );
    app.key(key(KeyCode::Esc)).await;
    assert!(app.upgrade_problem.is_none() && !app.quit);
    assert!(
        shown.split_whitespace().collect::<String>().contains(&path),
        "{shown}"
    );
}

#[tokio::test]
async fn a_retry_needs_a_new_refresh_after_each_failed_save_and_never_sends() {
    let (client, mut events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut app = window(client, socket.clone());
    app.options.store = socket.join("missing/state");
    app.recipient = switch_draft::Identity::new(app.client.identity(), Some(12));
    app.input.set("unsent");
    app.reopen_on = Some("updated-program".into());
    app.quit = true;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(80, 24),
        frames: frames.clone(),
    })
    .unwrap();
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    send.send(ctrl('l')).unwrap();
    let wait = async {
        while !screen_now(&frames).contains("ctrl+l retry upgrade") {
            tokio::task::yield_now().await;
        }
        send.send(key(KeyCode::Tab)).unwrap();
        send.send(key(KeyCode::Enter)).unwrap();
        send.send(key(KeyCode::Char('x'))).unwrap();
        send.send(ctrl('l')).unwrap();
        loop {
            let retried = {
                let kept = frames.lock().unwrap();
                kept.iter()
                    .any(|(_, _, whole)| whole.contains("retrying upgrade"))
                    && kept.last().is_some_and(|(_, _, whole)| {
                        whole.contains("unsentx") && whole.contains("ctrl+l retry upgrade")
                    })
            };
            if retried {
                break;
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5),async {
        tokio::select!{
            result=app.run(&mut terminal,&mut events,receive)=>panic!("lost drafts instead of retrying: {result:?}"),
            ()=wait=>{}
        }
    }).await.unwrap();
    assert_eq!(&*app.input, "unsentx");
    assert!(app.reopen_on.is_none() && app.retry_upgrade.is_some() && !app.quit);
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, q)| q["op"] != "submit")
    );
    app.key(ctrl('c')).await;
    assert!(app.input.is_empty() && !app.quit);
    app.key(ctrl('c')).await;
    assert!(app.quit);
}

#[tokio::test]
async fn only_an_upgrade_carries_the_whole_terminal_and_never_an_action() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let store = socket.with_file_name("state");
    let mut source = window(client.clone(), socket.clone());
    source.options.store = store.clone();
    let who = switch_draft::Identity::new(client.identity(), Some(11));
    source.recipient = who.clone();
    source.input.set("aβc");
    source.input.select(3, 1);
    source.quote("quoted");
    source.begin_lookup("missing".into());
    source
        .lookup
        .as_mut()
        .unwrap()
        .edit(Event::Paste("still here".into()));
    source.stay_here();
    source.begin_lookup("next".into());
    source.next_id = Some(22);
    source
        .typed_ahead
        .extend([Event::Paste("target".into()), key(KeyCode::Enter)]);
    source.prepare_upgrade_input();
    assert!(source.lookup.is_none() && source.switch_to.is_none());
    let mut target = window(client.clone(), socket);
    target.options.store = store.clone();
    target.recipient = who;
    let path = source.save_upgrade().unwrap().unwrap();
    assert_eq!(&*source.input, "aβc");
    assert!(path.exists());
    // Reopening as the wrong agent must not consume the handoff.
    target.recipient = switch_draft::Identity::new(client.identity(), Some(99));
    assert!(target.restore_upgrade(&path).is_err());
    assert!(target.input.is_empty() && path.exists());
    target.recipient = source.recipient.clone();
    let mut interrupted = window(client.clone(), target.options.socket.clone());
    interrupted.options.store = store.clone();
    interrupted.recipient = target.recipient.clone();
    let first = interrupted.restore_upgrade(&path).unwrap();
    assert!(target.restore_upgrade(&path).is_err());
    drop(first); // no first frame: a retry can still recover the whole file
    let installed = target.restore_upgrade(&path).unwrap();
    assert!(path.exists());
    assert_eq!(&*target.input, "aβc");
    assert_eq!(target.input.selection(), Some(1..3));
    assert_eq!(target.quotes, source.quotes);
    assert!(target.lookup.is_none() && target.first_to.is_none() && target.switch_to.is_none());
    assert!(target.lane.is_none() && target.writes.is_empty());
    target.begin_lookup("missing".into());
    let mut input = prompt::Prompt::default();
    target.lookup.take().unwrap().insert_into(&mut input);
    assert_eq!(&*input, "still here");
    target.stay_here();
    target.next_id = Some(22);
    assert_eq!(
        switch_draft::Drafts::leaving(&mut target, "next").queued_text(),
        "target"
    );
    assert!(asked.lock().unwrap().is_empty());
    installed.finish().unwrap();
    assert!(!path.exists());
    source.options.store = store.join("missing/state");
    assert!(source.save_upgrade().is_err());
    assert_eq!(&*source.input, "aβc");
}

#[tokio::test]
async fn capacity_refusal_still_intercepts_enter_and_approval_keys_until_escape() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
    let mut app = window(client, socket);
    app.recipient = switch_draft::Identity::new(app.client.identity(), Some(1));
    app.input.set("source");
    app.next_id = Some(2);
    app.typed_ahead.push(key(KeyCode::Enter));
    app.refuse_switch("other".into());
    app.key(key(KeyCode::Char('y'))).await;
    app.key(key(KeyCode::Enter)).await;
    assert!(app.typed_ahead.is_empty() && app.switching_to.is_some());
    assert!(app.switch_to.is_none() && app.lane.is_none() && app.writes.is_empty());
    app.key(key(KeyCode::Esc)).await;
    assert_eq!(&*app.input, "source");
    assert!(app.switching_to.is_none() && app.next_id.is_none());
    assert!(asked.lock().unwrap().iter().all(|(_, q)| !matches!(
        q["op"].as_str(),
        Some("submit" | "steer" | "approve" | "answer")
    )));
    app.next_id = Some(2);
    assert_eq!(
        switch_draft::Drafts::leaving(&mut app, "other").queued_text(),
        "y"
    );
}

#[tokio::test]
async fn a_named_lookup_and_both_escape_paths_cover_the_previous_draft_immediately() {
    for settling in [true, false] {
        let (client, _events, _tell, asked, socket) =
            held_daemon(Duration::ZERO, kept("reply"), json!([])).await;
        let mut source = window(client, socket);
        source.bot = "alpha.lead".into();
        source.recipient = switch_draft::Identity::new(source.client.identity(), Some(11));
        source.input.set("mine\nsecond");
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut terminal = Terminal::new(Probe {
            first_draw: None,
            screen: ratatui::backend::TestBackend::new(60, 22),
            frames: frames.clone(),
        })
        .unwrap();
        source.draw(&mut terminal).unwrap();
        source.begin_lookup("beta.lead".into());
        assert_eq!(source.lookup.as_ref().unwrap().bottom, source.bottom_at);
        assert!(source.bottom_at.is_some());
        source
            .key(Event::Paste(
                "other1\nother2\nother3\nother4\nother5".into(),
            ))
            .await;
        source.key(key(KeyCode::Enter)).await;
        source.draw(&mut terminal).unwrap();
        let before = screen_now(&frames);
        assert!(
            before.contains("other1") && before.contains("other5") && before.contains("beta.lead")
        );
        let (send, mut keys) = tokio::sync::mpsc::unbounded_channel();
        if settling {
            source.typed_ahead.push(key(KeyCode::Esc));
            assert!(
                !source
                    .settle_switch("beta.lead".into(), &mut terminal, &mut keys)
                    .await
                    .unwrap()
            );
        } else {
            source.next_id = Some(22);
            let mut drafts = switch_draft::Drafts::leaving(&mut source, "beta.lead");
            send.send(key(KeyCode::Esc)).unwrap();
            let mut paint = |opening: &switch_draft::Opening| {
                opening.paint(terminal.backend_mut()).unwrap();
                Ok(())
            };
            assert!(
                drafts
                    .during(async { Ok(()) }, keys, &mut paint, || {})
                    .await
                    .unwrap()
                    .is_none()
            );
            // First paint of the return trip, with no further input.
            let (_keep, keys) = tokio::sync::mpsc::unbounded_channel();
            let _ = drafts
                .during(async { Ok(()) }, keys, paint, || {})
                .await
                .unwrap()
                .unwrap();
        }
        let back = screen_now(&frames);
        assert!(
            back.contains("alpha.lead") && !back.contains("beta.lead") && !back.contains("other"),
            "{back}"
        );
        if !settling {
            assert!(back.contains("mine") && back.contains("second"), "{back}");
        }
        assert!(asked.lock().unwrap().iter().all(|(_, q)| !matches!(
            q["op"].as_str(),
            Some("submit" | "steer" | "approve" | "answer")
        )));
    }
}

/// Same backend and App drawing as a window on the PTY, including the
/// handoff of the input receiver. No sleeps or clock budget decide safety.
#[tokio::test]
async fn first_edit_during_a_switch_is_unsent_until_a_fresh_key_in_the_new_window() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(Duration::ZERO, kept("A reply"), json!([])).await;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    })
    .unwrap();
    let mut source = window(client.clone(), socket.clone());
    source.bot = "alpha.lead".into();
    source.input.set("keep this in alpha");
    source.draw(&mut terminal).unwrap();
    let baseline = terminal.backend().screen.buffer().clone();
    source.switch_to = Some("beta.lead".into());
    source.draw(&mut terminal).unwrap();
    assert_eq!(terminal.backend().screen.buffer(), &baseline);

    let mut pending = switch_draft::Opening::new("beta.lead".into(), Default::default());
    pending.bottom = source.bottom_at;
    pending.edit(key(KeyCode::Char('y')));
    pending.paint(terminal.backend_mut()).unwrap();
    // The old rows stay; the words are in the composer and the line above
    // it names where they will go.
    let echo = screen_now(&frames);
    let old_rows = |shown: &str| shown.lines().take(20).collect::<Vec<_>>().join("\n");
    assert_eq!(old_rows(&echo), old_rows(&screen_of(&baseline)));
    assert!(
        echo.contains("reading beta.lead…") && echo.contains("› y"),
        "{echo}"
    );
    assert!(!echo.contains("keep this in alpha"), "{echo}");
    pending.edit(Event::Paste("es".into()));
    pending.paint(terminal.backend_mut()).unwrap();
    pending.edit(key(KeyCode::Enter));
    pending.paint(terminal.backend_mut()).unwrap();
    let held = screen_now(&frames);
    assert!(held.contains("not sent yet: beta.lead is still being read") && held.contains("› yes"));

    let mut destination = window(client, socket);
    destination.bot = "beta.lead".into();
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    send.send(key(KeyCode::Char('!'))).unwrap();
    send.send(key(KeyCode::Enter)).unwrap();
    let kept = source.input.to_string();
    source.lookup = Some(pending);
    let mut drafts = switch_draft::Drafts::leaving(&mut source, "beta.lead");
    let ((), mut arriving) = drafts
        .during(async { Ok(()) }, receive, |_| Ok(()), || {})
        .await
        .unwrap()
        .unwrap();
    destination.drafts = drafts;
    let mut keys = arriving.keys.take().unwrap();
    assert!(arriving.land(&mut destination, &mut keys));
    destination.draw(&mut terminal).unwrap();
    assert!(screen_now(&frames).contains("› yes!"));
    assert_eq!(kept, "keep this in alpha");
    assert_eq!(&*destination.input, "yes!");
    assert!(keys.is_empty() && destination.typed_ahead.is_empty());
    assert!(destination.lane.is_none() && destination.writes.is_empty());
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, q)| q["op"] != "submit")
    );
    destination.key(key(KeyCode::Enter)).await;
    destination.beside_done().await;
    let sent: Vec<_> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, q)| q["op"] == "submit")
        .map(|(_, q)| (q["bot"].clone(), q["prompt"].clone()))
        .collect();
    assert_eq!(sent, [(json!("beta.lead"), json!("yes!"))]);
}

/// A failed named lookup is not permission to type into, approve on,
/// or submit to the agent behind it. The person can still see the words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_named_switch_keeps_input_out_of_the_source_and_its_actions() {
    let (client, _events, _tell, asked, socket) =
        held_daemon(HELD, kept("A reply"), json!([])).await;
    let mut app = window(client, socket);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(100, 30),
        frames: frames.clone(),
    })
    .unwrap();
    app.input.set("source");
    let (tell, told) = tokio::sync::mpsc::unbounded_channel();
    app.switch_reading = Some((app.acted, false, told));
    app.switching_to = Some(("calc.gone".into(), Instant::now()));
    app.key(key(KeyCode::Char('y'))).await;
    app.key(Event::Paste("es!".into())).await;
    app.key(key(KeyCode::Enter)).await;
    app.draw(&mut terminal).unwrap();
    let shown = screen_now(&frames);
    assert!(
        shown.contains("calc.gone") && shown.contains("› yes!"),
        "{shown}"
    );
    tell.send(Switching::Failed("calc.gone is not there".into()))
        .unwrap();
    app.switch_came();
    app.draw(&mut terminal).unwrap();
    let shown = screen_now(&frames);
    assert!(
        shown.contains("not there") && shown.contains("› yes!"),
        "{shown}"
    );
    assert!(app.typed_ahead.is_empty());
    assert_eq!(&*app.input, "source");
    assert!(app.switch_to.is_none() && app.lane.is_none());
    app.key(key(KeyCode::Esc)).await;
    app.draw(&mut terminal).unwrap();
    assert_eq!(&*app.input, "source");
    assert!(app.typed_ahead.is_empty() && app.switching_to.is_none());
    assert!(
        tell.send(Switching::To("calc.gone".into(), Some(22)))
            .is_err()
    );
    assert!(asked.lock().unwrap().iter().all(|(_, request)| !matches!(
        request["op"].as_str(),
        Some("submit" | "approve" | "answer")
    )));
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
        first_draw: None,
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
        first_draw: None,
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
/// home that keeps no facts, and the problems beside a test store that
/// has none).
const READ_HERE: &[&str] = &["/memory", "/problems"];

/// What the probe shows now, every row.
fn screen_of(buffer: &ratatui::buffer::Buffer) -> String {
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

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
            first_draw: None,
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
/// changed again and again (the person's reactions, as the daemon tells
/// of them) while the person types. Only the rows that changed are
/// laid out again, so no key waits on the 12,000 under them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_never_waits_on_a_row_changed_far_up_a_busy_tab() {
    let (client, mut events, tell, _asked, socket) =
        held_daemon(Duration::from_millis(10), kept("Done"), json!([])).await;
    let mut app = window(client, socket);
    // The rows, long ones wrapping, and a reply near the top.
    const NODE: i64 = 1_000_000;
    // The person's reactions, as the daemon tells of them.
    let related = |id: i64, key: &str, off: bool| {
        json!({"event": "related", "bot": "b", "data": {"id": id, "kind": "reaction",
            "node": NODE, "at": NODE, "body": {"key": key, "off": off}}})
    };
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
    let frames = Arc::new(Mutex::new(Vec::new()));
    let probe = Probe {
        first_draw: None,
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
        // 300 ms.
        while began.elapsed() < Duration::from_secs(6) {
            for c in word.chars() {
                typed.push(c);
                sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
                tokio::time::sleep(Duration::from_millis(25)).await;
                if wrote.elapsed() >= Duration::from_millis(300) {
                    written += 1;
                    tell.send(related(written, "👍", written % 2 == 0)).unwrap();
                    wrote = Instant::now();
                }
            }
            for _ in word.chars() {
                typed.pop();
                sent.push((press(&keys, key(KeyCode::Backspace)), typed.clone()));
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        // Last put on, and drawn before the window quits.
        tell.send(related(written + 1, "👍", true)).unwrap();
        tell.send(related(written + 2, "🎉", false)).unwrap();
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
    // A key waiting on the whole tab's layout waits after each reaction
    // written, a dozen keys or more; so the keys bar the 1% slowest stay
    // under half of it. One key the machine held (a CI host stopping the
    // process for a few hundred ms) is not that, and is no layout to fix.
    let p99 = percentile(&waited, 0.99);
    assert!(
        p99 < whole / 2,
        "p99 {p99:?} (worst {worst:?}) of {} keys, reactions written {written} times, \
         the whole tab laid out in {whole:?}",
        waited.len()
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
        first_draw: None,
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

/// Key to paint in the window itself, under the event rate of a heavy box
/// (bench/load_profile.json): the busiest sampled hour's events, at its
/// 99th-percentile second, reach the window as its lead streams a reply,
/// while the person types. Per key: the time to the frame that shows it,
/// the daemon's events the window took meanwhile, and the frames and
/// screen cells it drew meanwhile. Ignored, so `cargo test` passes it by;
/// run it on a release build before and after a change to the key path:
///
///     cargo test --release -p sonny key_to_paint -- --ignored --nocapture
///
/// Prints `key_to_paint keys N events_per_s E`, then one line per measure
/// with its p50, p90, p99 and worst.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn key_to_paint() {
    let profile: Value =
        serde_json::from_str(include_str!("../../bench/load_profile.json")).unwrap();
    let hours = profile["writes_sample_hours"].as_object().unwrap();
    let busiest = (hours.values())
        .max_by_key(|hour| hour["events"].as_u64().unwrap())
        .unwrap();
    let per_s = &busiest["rows_per_s"];
    let rate = busiest["events"].as_f64().unwrap() / 3600.0 * per_s["p99"].as_f64().unwrap()
        / per_s["mean"].as_f64().unwrap();
    let every = Duration::from_secs_f64(1.0 / rate);
    let (client, mut events, tell, _, socket) = held_daemon_for(
        Duration::ZERO,
        kept("The earlier reply"),
        json!([{"node": 0, "turn": 0}]),
        |_| false,
    )
    .await;
    let mut app = window(client, socket);
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut terminal = Terminal::new(Probe {
        first_draw: None,
        screen: ratatui::backend::TestBackend::new(150, 40),
        frames: frames.clone(),
    })
    .unwrap();
    let (keys, taken) = tokio::sync::mpsc::unbounded_channel();
    let told = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The lead's turns: each starts, streams its reply a piece at a time,
    // runs a tool and ends, one event every `every`; the rest of the box's
    // events reach the window as other bots'.
    let stream = {
        let (told, stop) = (told.clone(), stop.clone());
        async move {
            let mut turn = 1;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let lead = [
                    json!({"event": "accepted", "bot": "b", "turn": turn, "data": {"node": turn * 10}}),
                    json!({"event": "tool_started", "bot": "b", "turn": turn,
                        "data": {"call_id": "c", "name": "shell", "arguments": "{}"}}),
                    json!({"event": "tool_completed", "bot": "b", "turn": turn,
                        "data": {"call_id": "c", "failed": false}}),
                ];
                for k in 0..40 {
                    let event = match k {
                        _ if let Some(event) = lead.get(k) => event.clone(),
                        39 => json!({"event": "turn_finished", "bot": "b", "turn": turn,
                            "data": {"status": "completed"}}),
                        k if k % 2 == 0 => json!({"event": "text_delta", "bot": "b", "turn": turn,
                            "item": 0, "text": format!("Line {k} of turn {turn} goes on a while.\n")}),
                        k => json!({"event": "usage", "bot": format!("other{k}"), "turn": turn,
                            "data": {"input_tokens": 1, "output_tokens": 1}}),
                    };
                    let _ = tell.send(event);
                    told.lock().unwrap().push(Instant::now());
                    tokio::time::sleep(every).await;
                }
                turn += 1;
            }
        }
    };
    let drive = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut sent: Vec<(Instant, String)> = Vec::new();
        for round in 0..10 {
            let mut typed = String::new();
            for c in "the tallies look right".chars() {
                typed.push(c);
                sent.push((press(&keys, key(KeyCode::Char(c))), typed.clone()));
                tokio::time::sleep(Duration::from_millis(30 + round)).await;
            }
            for _ in 0..typed.len() {
                keys.send(key(KeyCode::Backspace)).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for c in "/quit".chars() {
            keys.send(key(KeyCode::Char(c))).unwrap();
        }
        keys.send(key(KeyCode::Enter)).unwrap();
        sent
    };
    let (ran, sent, ()) = tokio::time::timeout(Duration::from_secs(120), async {
        tokio::join!(app.run(&mut terminal, &mut events, taken), drive, stream)
    })
    .await
    .expect("the window quit");
    ran.unwrap();
    let frames = frames.lock().unwrap().clone();
    let told = told.lock().unwrap().clone();
    let waited = latencies(&sent, &frames);
    // What the window did between each key and its paint.
    let between = |at: Instant, took: Duration| {
        let until = at + took;
        let drawn: Vec<&(Instant, String, String)> = (frames.iter())
            .filter(|(drawn, ..)| *drawn >= at && *drawn <= until)
            .collect();
        // Cells each frame changed, from the one on screen at the key.
        let before = frames.iter().rfind(|(drawn, ..)| *drawn < at);
        let shown: Vec<_> = before.into_iter().chain(drawn.iter().copied()).collect();
        let cells: usize = (shown.windows(2))
            .map(|pair| {
                (pair[0].2.chars().zip(pair[1].2.chars()))
                    .filter(|(a, b)| a != b)
                    .count()
            })
            .sum();
        let events = told.iter().filter(|t| **t >= at && **t <= until).count();
        (events, drawn.len(), cells)
    };
    let per_key: Vec<(Duration, usize, usize, usize)> = (sent.iter().zip(&waited))
        .filter(|(_, took)| **took != Duration::MAX)
        .map(|((at, _), took)| {
            let (events, drawn, cells) = between(*at, *took);
            (*took, events, drawn, cells)
        })
        .collect();
    eprintln!(
        "key_to_paint keys {} shown {} events_per_s {rate:.0}",
        sent.len(),
        per_key.len()
    );
    let line = |name: &str, mut values: Vec<f64>| {
        values.sort_by(f64::total_cmp);
        let at = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
        eprintln!(
            "key_to_paint {name} p50 {:.2} p90 {:.2} p99 {:.2} worst {:.2}",
            at(0.5),
            at(0.9),
            at(0.99),
            values[values.len() - 1]
        );
    };
    line(
        "ms",
        per_key.iter().map(|k| k.0.as_secs_f64() * 1000.0).collect(),
    );
    line("events", per_key.iter().map(|k| k.1 as f64).collect());
    line("frames", per_key.iter().map(|k| k.2 as f64).collect());
    line("cells", per_key.iter().map(|k| k.3 as f64).collect());
    assert_eq!(per_key.len(), sent.len(), "every key showed");
}
