//! The GPT-Live session against a stand-in: a WebSocket server that takes
//! the documented client events and answers as a test scripts it, with
//! synthetic audio for the mic.
use crate::audio::{self, AudioEnd, AudioLink, FromAudio, MIC_FRAME, SPEAK_RATE, ToAudio};
use crate::frames::{Ended, FromWindow, Silence, Start, State, ToWindow};
use crate::live::{self, Endpoint, Live};
use crate::session::Outcome;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
/// Said to the stand-in, a ping.
const PING: &str = "ping";

/// Holds a connection's writes while closed: a writer stuck on a slow
/// network, its reads going on.
#[derive(Default)]
pub(super) struct Gate {
    closed: std::sync::atomic::AtomicBool,
    held: std::sync::atomic::AtomicBool,
    waker: futures_util::task::AtomicWaker,
}

impl Gate {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn open(&self) {
        self.closed.store(false, Ordering::SeqCst);
        self.waker.wake();
    }

    /// Whether a write has waited on it since it closed.
    fn held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }
}

pub(super) struct Gated<T>(pub T, pub Arc<Gate>);

impl<T: AsyncRead + Unpin> AsyncRead for Gated<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Gated<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.1.waker.register(cx.waker());
        if self.1.closed.load(Ordering::SeqCst) {
            self.1.held.store(true, Ordering::SeqCst);
            return Poll::Pending;
        }
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// One session the stand-in took.
struct Taken {
    authorization: String,
    events: mpsc::UnboundedReceiver<Value>,
    say: mpsc::UnboundedSender<Value>,
}

impl Taken {
    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("an event in time")
            .expect("the session still open")
    }

    /// The next event that is not mic audio.
    async fn next_not_audio(&mut self) -> Value {
        loop {
            let event = self.next().await;
            if event["type"] != "session.input_audio.append" {
                return event;
            }
        }
    }

    fn say(&self, event: Value) {
        self.say.send(event).unwrap();
    }
}

/// A stand-in GPT-Live. `refuse` answers each upgrade with that status.
async fn mock(refuse: Option<u16>) -> (u16, mpsc::UnboundedReceiver<Taken>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (taken_tx, taken) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = socket.set_nodelay(true);
            let taken_tx = taken_tx.clone();
            tokio::spawn(async move {
                let (auth_tx, auth_rx) = std::sync::mpsc::channel();
                #[allow(clippy::result_large_err)]
                let check = move |request: &Request, response: Response| {
                    let auth = request.headers()["authorization"].to_str().unwrap();
                    auth_tx.send(auth.to_owned()).unwrap();
                    match refuse {
                        Some(status) => {
                            Err(http::Response::builder().status(status).body(None).unwrap())
                        }
                        None => Ok(response),
                    }
                };
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await else {
                    return;
                };
                let (mut up, mut down) = ws.split();
                let (events_tx, events) = mpsc::unbounded_channel();
                let (say, mut said) = mpsc::unbounded_channel::<Value>();
                taken_tx
                    .send(Taken {
                        authorization: auth_rx.recv().unwrap(),
                        events,
                        say,
                    })
                    .unwrap();
                tokio::spawn(async move {
                    while let Some(event) = said.recv().await {
                        // A string is sent as it is, read or not; `PING`
                        // goes as a ping.
                        let message = match event {
                            Value::String(text) if text == PING => {
                                Message::Ping(PING.as_bytes().into())
                            }
                            Value::String(text) => Message::text(text),
                            event => Message::text(event.to_string()),
                        };
                        if up.send(message).await.is_err() {
                            return;
                        }
                    }
                });
                while let Some(Ok(message)) = down.next().await {
                    match message {
                        Message::Text(text) => {
                            let _ = events_tx.send(serde_json::from_str(text.as_str()).unwrap());
                        }
                        Message::Pong(data) => {
                            let _ = events_tx.send(
                                json!({"type": "pong", "data": String::from_utf8_lossy(&data)}),
                            );
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    (port, taken)
}

fn start() -> Start {
    Start {
        protocol: crate::frames::PROTOCOL,
        model: "openai/gpt-live-1.1".into(),
        region: None,
        voice: "marin".into(),
        silence: Silence::Medium,
        name: Some("lead".into()),
        microphone: None,
        speaker: None,
        instructions: "You are the voice of the agent in this window.".into(),
        tools: vec![],
        audio: json!("local"),
        context: "<startup_context>\nUser:\nWhy is CI red?\n</startup_context>".into(),
    }
}

struct Run {
    window: mpsc::UnboundedSender<FromWindow>,
    seen: mpsc::UnboundedReceiver<ToWindow>,
    audio: AudioEnd,
    done: tokio::task::JoinHandle<Outcome>,
}

impl Run {
    async fn captured(&mut self) {
        let ToAudio::Cut(serial) = self.heard_by_audio().await else {
            panic!("mic cut")
        };
        self.audio
            .to
            .send(FromAudio::Captured(serial))
            .await
            .unwrap();
    }
    async fn seen(&mut self) -> ToWindow {
        tokio::time::timeout(Duration::from_secs(5), self.seen.recv())
            .await
            .expect("a frame in time")
            .expect("the session still running")
    }

    async fn heard_by_audio(&mut self) -> ToAudio {
        tokio::time::timeout(Duration::from_secs(5), self.audio.from.recv())
            .await
            .expect("audio in time")
            .unwrap()
    }

    async fn mic(&self, sample: i16) {
        self.audio
            .to
            .send(FromAudio::Mic(vec![sample; MIC_FRAME]))
            .await
            .unwrap();
    }

    async fn ended(self) -> (Vec<ToWindow>, Outcome) {
        let outcome = tokio::time::timeout(Duration::from_secs(5), self.done)
            .await
            .expect("ended in time")
            .unwrap();
        let mut seen = self.seen;
        let mut frames = Vec::new();
        while let Ok(frame) = seen.try_recv() {
            frames.push(frame);
        }
        (frames, outcome)
    }
}

fn run(port: u16) -> Run {
    run_gated(port, None)
}

fn run_gated(port: u16, gate: Option<Arc<Gate>>) -> Run {
    let url = url::Url::parse(&format!("ws://127.0.0.1:{port}/v1/live/sessions")).unwrap();
    let mut endpoint = Endpoint::at(url, "sk-test".into()).unwrap();
    endpoint.gate = gate;
    let (link, audio): (AudioLink, AudioEnd) = AudioLink::pair(64);
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let (window, window_rx) = mpsc::unbounded_channel();
    let live = Live::new(
        start(),
        "gpt-live-1.1".into(),
        Arc::new(endpoint),
        seen_tx,
        link,
    );
    let done = tokio::spawn(live.run(window_rx));
    Run {
        window,
        seen,
        audio,
        done,
    }
}

/// A started session: the stand-in's side, the `session.start` it got.
async fn started(run: &mut Run, taken: &mut mpsc::UnboundedReceiver<Taken>) -> (Taken, Value) {
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    run.mic(100).await;
    let mut session = tokio::time::timeout(Duration::from_secs(5), taken.recv())
        .await
        .expect("a session in time")
        .unwrap();
    let hello = session.next().await;
    session.say(json!({"type": "session.started", "session": {"id": "sess_1"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    (session, hello)
}

fn samples(event: &Value) -> usize {
    B64.decode(event["audio"].as_str().unwrap()).unwrap().len() / 2
}

#[tokio::test]
async fn a_session_starts_as_openai_documents_and_streams_the_mic_at_24_khz() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (mut session, hello) = started(&mut run, &mut taken).await;
    assert_eq!(session.authorization, "Bearer sk-test");
    assert_eq!(
        hello,
        json!({
            "type": "session.start",
            "event_id": "start",
            "session": {
                "model": "gpt-live-1.1",
                "instructions": "You are the voice of the agent in this window.\n\n<startup_context>\nUser:\nWhy is CI red?\n</startup_context>",
                "audio": {"format": {"type": "audio/pcm", "rate": 24000}, "output": {"voice": "marin"}},
                "delegation": {"type": "client"},
            },
        })
    );
    // The mic heard while it started goes once it has, and the mic after
    // it: 16 kHz in, 24 kHz out, half as much again.
    for _ in 0..40 {
        run.mic(100).await;
    }
    let mut sent = 0;
    while sent < 41 * MIC_FRAME * 3 / 2 - 2 * 480 {
        let event = session.next().await;
        assert_eq!(event["type"], "session.input_audio.append");
        sent += samples(&event);
    }
    run.window.send(FromWindow::Stop).unwrap();
    assert_eq!(session.next_not_audio().await["type"], "session.close");
    session.say(json!({"type": "session.closed"}));
    let (frames, outcome) = run.ended().await;
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(
        frames.last(),
        Some(&ToWindow::Ended {
            reason: Ended::Stopped,
            to: None
        })
    );
}

#[tokio::test]
async fn a_delegation_is_a_send_told_after_the_words_before_it_and_answers_go_to_it() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (mut session, _) = started(&mut run, &mut taken).await;
    for (delta, start_ms) in [("Run the ", 1000), ("tests.", 1400), (" Thanks", 2600)] {
        session.say(
            json!({"type": "session.input_transcript.delta", "delta": delta,
            "start_ms": start_ms, "end_ms": start_ms + 300}),
        );
    }
    session.say(
        json!({"type": "session.delegation.created", "offset_ms": 2000,
        "delegation": {"id": "del_1", "target": "client"}}),
    );
    assert_eq!(
        run.seen().await,
        ToWindow::Heard {
            text: "Run the tests.".into()
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::Tool {
            id: "del_1".into(),
            name: "send".into(),
            input: json!({}),
        }
    );
    // The call's result is context, not said; the agent's reply is said,
    // 500 bytes an append.
    run.window
        .send(FromWindow::ToolResult {
            id: "del_1".into(),
            content: "sent".into(),
        })
        .unwrap();
    let thinking = session.next_not_audio().await;
    assert_eq!(thinking["type"], "session.thinking.append");
    assert_eq!(thinking["delegation_id"], "del_1");
    assert_eq!(thinking["content"], "sent");
    // Even with a live delegation, the screen is shared context.
    let exchange = format!("[typed] Which one?\n[agent] {}", "é".repeat(301));
    run.window
        .send(FromWindow::Screen {
            text: exchange.clone(),
            pending: false,
            serial: 1,
        })
        .unwrap();
    let mut received = String::new();
    while received.len() < exchange.len() {
        let event = session.next_not_audio().await;
        assert_eq!(event["type"], "session.thinking.append");
        assert_eq!(event["delegation_id"], Value::Null);
        let part = event["content"].as_str().unwrap();
        assert!(part.len() <= live::APPEND_BYTES);
        received.push_str(part);
    }
    assert_eq!(received, exchange);
    assert_eq!(run.seen().await, ToWindow::ScreenReady { serial: 1 });
    let reply = format!("[agent] {}", "é".repeat(300));
    run.window
        .send(FromWindow::Inject {
            text: reply.clone(),
            reply: false,
        })
        .unwrap();
    let mut said = String::new();
    while said.len() < reply.len() {
        let event = session.next_not_audio().await;
        assert_eq!(event["type"], "session.commentary.append");
        assert_eq!(event["delegation_id"], "del_1");
        let piece = event["content"].as_str().unwrap();
        assert!(piece.len() <= live::APPEND_BYTES);
        said.push_str(piece);
    }
    assert_eq!(said, reply);
    // The window goes to another agent: the session goes on, told so as
    // Sonny's own word with that agent's conversation as the background,
    // and what the window says next answers no delegation the agent before
    // was sent.
    run.window
        .send(FromWindow::Name {
            name: "reviewer".into(),
            context: "<startup_context>Two nits.</startup_context>".into(),
        })
        .unwrap();
    let told = session.next_not_audio().await;
    assert_eq!(told["type"], "session.instructions.append");
    assert_eq!(told["delegation_id"], Value::Null);
    assert_eq!(told["content"], "[window] reviewer");
    run.mic(9000).await;
    run.captured().await;
    let background = session.next_not_audio().await;
    assert_eq!(background["type"], "session.thinking.append");
    assert_eq!(
        background["content"],
        "<startup_context>Two nits.</startup_context>"
    );
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Looking.".into(),
            reply: false,
        })
        .unwrap();
    let said = session.next_not_audio().await;
    assert_eq!(said["type"], "session.commentary.append");
    assert_eq!(said["delegation_id"], Value::Null);
    // A different ID is no authority to send old words to a new agent.
    session.say(
        json!({"type": "session.delegation.created", "offset_ms": 3000,
        "delegation": {"id": "del_2", "target": "client"}}),
    );
    for _ in 0..4 {
        run.mic(4000).await;
    }
    while session.next().await["type"] != "session.input_audio.append" {}
    session.say(json!({"type":"session.input_transcript.delta","delta":"Too late.", "start_ms":2400,"end_ms":2600}));
    session.say(json!({"type":"session.input_transcript.delta","delta":"New words.", "start_ms":3200,"end_ms":3600}));
    for id in ["del_1", "del_3"] {
        session.say(json!({"type":"session.delegation.created","offset_ms":4000,
            "delegation":{"id":id,"target":"client"}}));
    }
    loop {
        match run.seen().await {
            ToWindow::Levels { .. } => continue,
            ToWindow::Heard { text } => {
                assert_eq!(text, "New words.");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(run.seen().await, ToWindow::Tool { id, .. } if id == "del_3"));
}

#[tokio::test]
async fn speech_plays_and_the_voice_is_speaking_until_it_has_been_played() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (session, _) = started(&mut run, &mut taken).await;
    // 0.2 s of speech.
    let speech: Vec<u8> = std::iter::repeat_n(7i16.to_le_bytes(), 4800)
        .flatten()
        .collect();
    session.say(json!({"type": "session.output_transcript.delta", "delta": "On it."}));
    session.say(json!({"type": "session.output_audio.delta", "delta": B64.encode(&speech)}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(vec![7; 4800]));
    assert_eq!(
        run.seen().await,
        ToWindow::Said {
            text: "On it.".into()
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
}

#[tokio::test]
async fn typing_silences_the_voice_even_muted_until_it_hears_the_person() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (mut session, _) = started(&mut run, &mut taken).await;
    let speech = |sample: i16| -> Value {
        let bytes: Vec<u8> = std::iter::repeat_n(sample.to_le_bytes(), 48_000)
            .flatten()
            .collect();
        json!({"type": "session.output_audio.delta", "delta": B64.encode(&bytes)})
    };
    session.say(speech(7));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(vec![7; 48_000]));
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Mute(true));
    run.window
        .send(FromWindow::Typed { screen: false })
        .unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    // GPT-Live is told nothing; what it goes on to say is not played.
    session.say(speech(8));
    session.say(json!({"type": "session.output_transcript.delta", "delta": "As I said"}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Told something, it is still not heard, as Codex's speaker stays
    // quiet; nor for a sound the keys made.
    run.window
        .send(FromWindow::Inject {
            text: "[ask] #1 Ship it?".into(),
            reply: false,
        })
        .unwrap();
    loop {
        let event = session.next_not_audio().await;
        if event["type"] == "session.commentary.append" {
            break;
        }
    }
    session.say(
        json!({"type": "session.input_transcript.delta", "delta": " ",
        "start_ms": 100, "end_ms": 200}),
    );
    session.say(speech(9));
    tokio::time::sleep(Duration::from_millis(200)).await;
    session.say(json!({"type":"session.input_transcript.delta","delta":"Old words.","start_ms":230,"end_ms":250}));
    session.say(speech(11));
    run.window.send(FromWindow::Mute { on: false }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Mute(false));
    run.captured().await;
    assert_eq!(
        session.next_not_audio().await["type"],
        "session.input_audio.unmute"
    );
    // The person's fresh mic input and new words bring it back.
    for _ in 0..4 {
        run.mic(4000).await;
    }
    while session.next().await["type"] != "session.input_audio.append" {}
    session.say(
        json!({"type": "session.input_transcript.delta", "delta": "Ship it.",
        "start_ms": 300, "end_ms": 900}),
    );
    session.say(speech(10));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(vec![10; 48_000]));
}

#[tokio::test]
async fn mute_tells_gpt_live_and_sends_no_mic_until_opened_again() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (mut session, _) = started(&mut run, &mut taken).await;
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Mute(true));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Muted
        }
    );
    assert_eq!(
        session.next_not_audio().await["type"],
        "session.input_audio.mute"
    );
    for _ in 0..10 {
        run.mic(5).await;
    }
    run.window.send(FromWindow::Mute { on: false }).unwrap();
    let unmute = session.next().await;
    assert_eq!(unmute["type"], "session.input_audio.unmute");
}

#[tokio::test]
async fn a_refused_key_ends_the_session_as_access_denied() {
    let (port, _taken) = mock(Some(401)).await;
    let run = run(port);
    run.mic(1).await;
    let (frames, outcome) = run.ended().await;
    assert_eq!(outcome, Outcome::Failed("access_denied".into()));
    assert!(frames.contains(&ToWindow::error("access_denied", "HTTP 401")));
}

#[tokio::test]
async fn a_refused_command_or_an_unreadable_event_is_passed_over_and_the_talk_goes_on() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (session, _) = started(&mut run, &mut taken).await;
    session.say(json!({"type": "error", "client_event_id": "e1",
        "error": {"type": "invalid_request_error", "code": "invalid_value", "message": "Content is too long."}}));
    assert_eq!(
        run.seen().await,
        ToWindow::error(
            "skipped",
            "a message GPT-Live refused: Content is too long."
        )
    );
    session.say(json!("{not json"));
    assert_eq!(
        run.seen().await,
        ToWindow::error("skipped", "a GPT-Live event sonny-voice can't read")
    );
    session.say(json!({"type": "session.output_transcript.delta", "delta": "Still here."}));
    session.say(json!({"type": "error",
        "error": {"type": "invalid_request_error", "code": "rate_limit_exceeded", "message": "Too many sessions."}}));
    let (frames, outcome) = run.ended().await;
    assert_eq!(outcome, Outcome::Failed("throttled".into()));
    assert!(frames.contains(&ToWindow::error("throttled", "Too many sessions.")));
}

#[tokio::test]
async fn a_session_error_ends_it_as_refused_or_failed_in_gpt_live_s_words() {
    for (kind, code) in [
        ("invalid_request_error", "refused"),
        ("server_error", "failed"),
    ] {
        let (port, mut taken) = mock(None).await;
        let mut run = run(port);
        let (session, _) = started(&mut run, &mut taken).await;
        session.say(json!({"type": "error",
            "error": {"type": kind, "code": "x", "message": "The instructions are too long."}}));
        let (frames, outcome) = run.ended().await;
        assert_eq!(outcome, Outcome::Failed(code.into()));
        assert!(frames.contains(&ToWindow::error(code, "The instructions are too long.")));
    }
}

#[tokio::test]
async fn a_second_start_is_passed_over() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    started(&mut run, &mut taken).await;
    run.window
        .send(FromWindow::Start(Box::new(start())))
        .unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::error("skipped", "a second start from this window")
    );
}

#[test]
fn pieces_are_cut_at_a_character() {
    let text = format!("{}é", "a".repeat(499));
    let mut update = live::Update::append("thinking", None, text);
    let (event, done) = update.piece("a".into());
    assert!(!done);
    assert_eq!(event["content"], "a".repeat(499));
    let (event, done) = update.piece("b".into());
    assert!(done);
    assert_eq!(event["content"], "é");
}

#[tokio::test]
async fn the_meter_hears_the_mic_and_the_speech_and_is_quiet_while_muted() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (session, _) = started(&mut run, &mut taken).await;
    let loud = crate::levels::height(4000);
    // A tenth of a second of the mic, heard loud.
    for _ in 0..(audio::MIC_RATE as usize / 10).div_ceil(MIC_FRAME) {
        run.mic(4000).await;
    }
    assert_eq!(
        run.seen().await,
        ToWindow::Levels {
            mic: loud,
            voice: 0
        }
    );
    // A tenth of a second of speech at full height, played over the
    // next slice the mic hears.
    let speech: Vec<u8> = std::iter::repeat_n(8192i16.to_le_bytes(), SPEAK_RATE as usize / 10)
        .flatten()
        .collect();
    session.say(json!({"type": "session.output_audio.delta", "delta": B64.encode(&speech)}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    for _ in 0..(audio::MIC_RATE as usize / 10).div_ceil(MIC_FRAME) {
        run.mic(4000).await;
    }
    assert_eq!(
        run.seen().await,
        ToWindow::Levels {
            mic: loud,
            voice: crate::levels::TOP
        }
    );
    // Muted, the meter is not told.
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    loop {
        match run.seen().await {
            ToWindow::State {
                state: State::Muted,
            } => break,
            ToWindow::Levels { .. } | ToWindow::Said { .. } | ToWindow::State { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    for _ in 0..20 {
        run.mic(0).await;
    }
    // Nothing was told while muted: the next frame is the mic opening.
    run.window.send(FromWindow::Mute { on: false }).unwrap();
    assert!(matches!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening | State::Speaking
        }
    ));
}

#[tokio::test]
async fn a_missing_capture_ack_never_authorizes_queued_audio() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (_session, _) = started(&mut run, &mut taken).await;
    run.window
        .send(FromWindow::Name {
            name: "new".into(),
            context: String::new(),
        })
        .unwrap();
    run.window.send(FromWindow::Fence { serial: 9 }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Cut(1));
    run.mic(7000).await;
    tokio::time::pause();
    tokio::time::advance(audio::HANDOFF).await;
    let (frames, outcome) = run.ended().await;
    assert_eq!(outcome, Outcome::Failed("catch_up".into()));
    assert!(frames.iter().any(
        |f| matches!(f, ToWindow::Error {detail,..} if detail.contains("matching voice helpers"))
    ));
    assert!(frames.iter().all(|f| !matches!(
        f,
        ToWindow::ScreenReady { .. } | ToWindow::Heard { .. } | ToWindow::Tool { .. }
    )));
}

#[tokio::test]
async fn a_switch_while_the_session_starts_is_told_once_it_has() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    run.mic(100).await;
    let mut session = tokio::time::timeout(Duration::from_secs(5), taken.recv())
        .await
        .expect("a session in time")
        .unwrap();
    // Asked for with the conversation before: the one switched to is told
    // once the session has started.
    session.next().await;
    run.window
        .send(FromWindow::Name {
            name: "reviewer".into(),
            context: "<startup_context>Review the diff.</startup_context>".into(),
        })
        .unwrap();
    session.say(json!({"type": "session.started", "session": {"id": "sess_1"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    let told = session.next_not_audio().await;
    assert_eq!(told["type"], "session.instructions.append");
    assert_eq!(told["content"], "[window] reviewer");
    let background = session.next_not_audio().await;
    assert_eq!(background["type"], "session.thinking.append");
    assert_eq!(
        background["content"],
        "<startup_context>Review the diff.</startup_context>"
    );
}

#[tokio::test]
async fn barge_in_flushes_local_playback_and_meter_immediately() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (session, _) = started(&mut run, &mut taken).await;

    // 1. GPT-Live full-duplex barge-in via `session.input_transcript.delta`
    //    while 3 seconds of loud speech are queued locally.
    let speech: Vec<u8> = std::iter::repeat_n(8192i16.to_le_bytes(), SPEAK_RATE as usize * 3)
        .flatten()
        .collect();
    session.say(
        json!({"type": "session.output_transcript.delta", "delta": "Starting a long answer."}),
    );
    session.say(json!({"type": "session.output_audio.delta", "delta": B64.encode(&speech)}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    assert!(matches!(run.heard_by_audio().await, ToAudio::Speak(_)));
    // Advance one meter slice so the voice meter is active.
    for _ in 0..(audio::MIC_RATE as usize / 10).div_ceil(MIC_FRAME) {
        run.mic(0).await;
    }
    assert_eq!(
        run.seen().await,
        ToWindow::Levels {
            mic: 0,
            voice: crate::levels::TOP
        }
    );

    let cut = tokio::time::Instant::now();
    session.say(
        json!({"type": "session.input_transcript.delta", "delta": "Wait, stop.", "start_ms": 100}),
    );
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert_eq!(
        run.seen().await,
        ToWindow::Said {
            text: "Starting a long answer.".into()
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    // Cut happened immediately, not after the 3 s playback timer.
    assert!(cut.elapsed() < Duration::from_secs(1));
    // Voice meter dropped to 0 immediately on flush.
    for _ in 0..(audio::MIC_RATE as usize / 10).div_ceil(MIC_FRAME) {
        run.mic(0).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 0, voice: 0 });
}

#[tokio::test]
async fn split_send_and_recv_delivers_downlink_speech_during_large_uplink_burst() {
    let (port, mut taken) = mock(None).await;
    let mut run = run(port);
    let (mut session, _) = started(&mut run, &mut taken).await;

    // Queue a 20 KiB inject (40+ 500-byte commentary chunks) at the same time
    // downlink speech arrives: split tasks let speech play immediately while
    // every chunk still reaches the server in order.
    let big = format!("[agent] {}", "x".repeat(20_000));
    run.window
        .send(FromWindow::Inject {
            text: big.clone(),
            reply: false,
        })
        .unwrap();
    let speech: Vec<u8> = std::iter::repeat_n(42i16.to_le_bytes(), 2400)
        .flatten()
        .collect();
    session.say(json!({"type": "session.output_audio.delta", "delta": B64.encode(&speech)}));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(vec![42; 2400]));

    let mut received = String::new();
    while received.len() < big.len() {
        let ev = session.next_not_audio().await;
        assert_eq!(ev["type"], "session.commentary.append");
        received.push_str(ev["content"].as_str().unwrap());
    }
    assert_eq!(received, big);
}

fn stalled(seats: usize) -> (live::LiveConn, mpsc::UnboundedReceiver<live::LiveUp>) {
    let (up, pending) = mpsc::unbounded_channel();
    let (_down, down) = mpsc::unbounded_channel();
    let conn = live::LiveConn {
        up,
        mic: Arc::new(tokio::sync::Semaphore::new(seats)),
        events: Arc::new(tokio::sync::Semaphore::new(live::EVENTS)),
        down,
        tasks: [tokio::spawn(async {}), tokio::spawn(async {})],
    };
    (conn, pending)
}

/// What the writer takes next, written (its mic seat freed) as it is taken.
fn written(pending: &mut mpsc::UnboundedReceiver<live::LiveUp>) -> String {
    match pending.try_recv() {
        Ok(live::LiveUp::Event { text, .. }) => text,
        _ => panic!("expected an event"),
    }
}

#[tokio::test]
async fn a_stalled_writer_drops_excess_live_mic_frames_and_recovers() {
    let (conn, mut pending) = stalled(1);
    assert_eq!(conn.send_mic(&[1]), Ok(true));
    for _ in 0..100 {
        assert_eq!(conn.send_mic(&[2]), Ok(false));
    }
    assert_eq!(written(&mut pending), live::mic_event(&[1]).to_string());
    assert!(pending.is_empty());
    assert_eq!(conn.send_mic(&[3]), Ok(true));
    assert_eq!(written(&mut pending), live::mic_event(&[3]).to_string());
    drop(pending);
    assert_eq!(conn.send_mic(&[4]), Err(()));
}

/// The window's events queue in order among the mic frames, never
/// dropped, the mic frames past their seats dropped.
#[tokio::test]
async fn a_stalled_writer_keeps_the_window_s_events_in_order() {
    let (conn, mut pending) = stalled(1);
    assert_eq!(conn.send_mic(&[1]), Ok(true));
    let first = json!({"type": "session.commentary.append", "content": "one"});
    let second = json!({"type": "session.commentary.append", "content": "two"});
    assert!(conn.send(&first).await);
    assert_eq!(conn.send_mic(&[2]), Ok(false));
    assert!(conn.send(&second).await);
    assert_eq!(written(&mut pending), live::mic_event(&[1]).to_string());
    assert_eq!(written(&mut pending), first.to_string());
    assert_eq!(written(&mut pending), second.to_string());
    assert!(pending.is_empty());
}

/// As Codex's text queue: past `EVENTS` events waiting, the next waits
/// until one is written, and a writer that ends lets it go, refused.
#[tokio::test]
async fn past_its_events_a_stalled_writer_makes_the_next_wait() {
    let (conn, mut pending) = stalled(1);
    let event = |n: usize| json!({"type": "session.commentary.append", "content": n.to_string()});
    for n in 0..live::EVENTS {
        assert!(conn.send(&event(n)).await);
    }
    let next = event(live::EVENTS);
    let waits = tokio::time::timeout(Duration::from_millis(50), conn.send(&next)).await;
    assert!(waits.is_err());
    assert_eq!(written(&mut pending), event(0).to_string());
    assert!(conn.send(&next).await);
    let last = event(live::EVENTS + 1);
    let send = conn.send(&last);
    tokio::pin!(send);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut send)
            .await
            .is_err()
    );
    drop(pending);
    assert!(!send.await);
}

#[tokio::test]
async fn a_screen_burst_behind_a_held_writer_cannot_hold_the_speaker_open() {
    let (port, mut taken) = mock(None).await;
    let gate = Arc::new(Gate::default());
    let mut run = run_gated(port, Some(gate.clone()));
    let (mut session, _) = started(&mut run, &mut taken).await;
    gate.close();
    // More than twice the writer's non-mic capacity. The screen must
    // yield to playback controls, even before a single seat is freed.
    for serial in 1..=20 {
        run.window
            .send(FromWindow::Screen {
                text: "q".repeat(4000),
                serial,
                pending: false,
            })
            .unwrap();
    }
    for serial in 1..=20 {
        assert_eq!(run.seen().await, ToWindow::ScreenReady { serial });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.held() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer held");
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Earlier.".into(),
            reply: true,
        })
        .unwrap();
    run.window.send(FromWindow::Typed { screen: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    gate.open();
    let mut bytes = 0;
    for _ in 0..160 {
        let part = session.next_not_audio().await;
        assert_eq!(part["type"], "session.thinking.append");
        assert!(part["delegation_id"].is_null());
        bytes += part["content"].as_str().unwrap().len();
    }
    assert_eq!(bytes, 80_000);
    let kept = session.next_not_audio().await;
    assert_eq!(kept["type"], "session.thinking.append");
    assert_eq!(kept["content"], "[agent] Earlier.");
    session.say(json!({"type":"error", "error":{"client_event_id":kept["event_id"], "message":"not accepted"}}));
    assert!(matches!(run.seen().await, ToWindow::Error { code, .. } if code == "skipped"));
}

#[tokio::test]
async fn a_stalled_opening_with_more_mic_than_seats_still_flushes_and_mutes() {
    let (port, mut taken) = mock(None).await;
    let gate = Arc::new(Gate::default());
    let mut run = run_gated(port, Some(gate.clone()));
    run.seen().await;
    run.mic(100).await;
    let mut session = tokio::time::timeout(Duration::from_secs(5), taken.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.next().await["type"], "session.start");
    gate.close();
    for _ in 0..90 {
        run.mic(100).await;
    }
    session.say(json!({"type":"session.started","session":{"id":"held"}}));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.held() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("writer held during opening");
    run.window.send(FromWindow::Typed { screen: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Mute(true));
    gate.open();
    assert_eq!(
        session.next_not_audio().await["type"],
        "session.input_audio.mute"
    );
}

/// A ping is read and the person's first words flush the speaker before
/// the writer moves; once it does, everything goes.
#[tokio::test]
async fn a_held_writer_never_holds_the_person_s_words() {
    let (port, mut taken) = mock(None).await;
    let gate = Arc::new(Gate::default());
    let mut run = run_gated(port, Some(gate.clone()));
    let (mut session, _) = started(&mut run, &mut taken).await;
    let speech: Vec<u8> = std::iter::repeat_n(8192i16.to_le_bytes(), SPEAK_RATE as usize * 3)
        .flatten()
        .collect();
    session.say(json!({"type": "session.output_transcript.delta", "delta": "A long answer."}));
    session.say(json!({"type": "session.output_audio.delta", "delta": B64.encode(&speech)}));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    assert!(matches!(run.heard_by_audio().await, ToAudio::Speak(_)));

    gate.close();
    run.window
        .send(FromWindow::Inject {
            text: "[agent] one".into(),
            reply: false,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.held() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the writer held");
    session.say(json!(PING));
    session.say(
        json!({"type": "session.input_transcript.delta", "delta": "Wait, stop.", "start_ms": 100}),
    );
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert!(gate.held() && gate.closed.load(Ordering::SeqCst));

    gate.open();
    let mut told = Vec::new();
    while told.len() < 2 {
        told.push(session.next_not_audio().await);
    }
    let append = told
        .iter()
        .find(|e| e["type"] == "session.commentary.append")
        .expect("the append");
    assert!(
        append["content"].as_str().unwrap().contains("[agent] one"),
        "{append}"
    );
    assert!(told.iter().any(|e| e["type"] == "pong"), "{told:?}");
}

/// Stopping with the writer held ends in the time a stop has.
#[tokio::test]
async fn a_held_writer_never_holds_a_stop() {
    let (port, mut taken) = mock(None).await;
    let gate = Arc::new(Gate::default());
    let mut run = run_gated(port, Some(gate.clone()));
    let (_session, _) = started(&mut run, &mut taken).await;
    gate.close();
    run.window
        .send(FromWindow::Inject {
            text: "[agent] one".into(),
            reply: false,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.held() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the writer held");
    let stop = tokio::time::Instant::now();
    run.window.send(FromWindow::Stop).unwrap();
    let (_, outcome) = run.ended().await;
    assert!(matches!(outcome, Outcome::Stopped));
    assert!(
        stop.elapsed() < Duration::from_secs(2),
        "{:?}",
        stop.elapsed()
    );
}

/// End-to-end synthetic GPT-Live latency from 48 kHz mic capture through the
/// real `devices.rs` processing thread, `Live`, and loopback WebSocket mock
/// back to resampled 48 kHz speaker output (and transcript-delta barge-in).
/// `cargo test --release -p sonny-voice -- --ignored --nocapture synthetic_live_latency`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn synthetic_live_latency() {
    use crate::devices::SyntheticDevices;

    async fn wait_nonempty(dev: &SyntheticDevices) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dev.playing_len() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for speaker audio"
            );
            tokio::task::yield_now().await;
        }
    }

    async fn wait_empty(dev: &SyntheticDevices) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while dev.playing_len() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for playback flush"
            );
            tokio::task::yield_now().await;
        }
    }

    fn report(label: &str, mut samples: Vec<Duration>) {
        samples.sort();
        let n = samples.len();
        let p50 = samples[n / 2].as_secs_f64() * 1000.0;
        let p95 = samples[(n * 95 / 100).min(n - 1)].as_secs_f64() * 1000.0;
        let max = samples[n - 1].as_secs_f64() * 1000.0;
        println!("{label}: n={n} p50={p50:.2} ms p95={p95:.2} ms max={max:.2} ms");
    }

    let mic_chunk: Vec<f32> = (0..1920)
        .map(|n| 0.25 * (2.0 * std::f32::consts::PI * 300.0 * n as f32 / 48_000.0).sin())
        .collect();
    let reply_pcm: Vec<i16> = vec![4000i16; 960];
    let reply_b64 = B64.encode(audio::to_bytes(&reply_pcm));

    // 1. Cold start: mic capture -> WS connect + session.started -> first speaker audio out.
    let mut cold = Vec::new();
    for i in 0..20usize {
        let (port, mut taken) = mock(None).await;
        let url = url::Url::parse(&format!("ws://127.0.0.1:{port}/v1/live/sessions")).unwrap();
        let endpoint = Endpoint::at(url, "sk-test".into()).unwrap();
        let (link, dev) = SyntheticDevices::open(48_000, 48_000);
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let (window, window_rx) = mpsc::unbounded_channel();
        let live = Live::new(
            start(),
            "gpt-live-1.1".into(),
            Arc::new(endpoint),
            seen_tx,
            link,
        );
        let done = tokio::spawn(live.run(window_rx));
        assert_eq!(
            seen.recv().await,
            Some(ToWindow::State {
                state: State::Connecting
            })
        );
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        dev.stamp_pulled();
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        let mut session = tokio::time::timeout(Duration::from_secs(5), taken.recv())
            .await
            .unwrap()
            .unwrap();
        let _start_ev = session.next().await;
        session.say(json!({"type": "session.started"}));
        loop {
            let ev = session.next().await;
            if ev["type"] == "session.input_audio.append" {
                break;
            }
        }
        session.say(json!({"type": "session.output_audio.delta", "delta": &reply_b64}));
        wait_nonempty(&dev).await;
        cold.push(t0.elapsed());
        let _ = window.send(FromWindow::Stop);
        session.say(json!({"type": "session.closed"}));
        let _ = done.await;
    }
    report("live_cold_start_mic_to_speaker", cold);

    // 2. Steady-state turn + 3. Transcript-delta barge-in on an open GPT-Live session.
    let (port, mut taken) = mock(None).await;
    let url = url::Url::parse(&format!("ws://127.0.0.1:{port}/v1/live/sessions")).unwrap();
    let endpoint = Endpoint::at(url, "sk-test".into()).unwrap();
    let (link, dev) = SyntheticDevices::open(48_000, 48_000);
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let (window, window_rx) = mpsc::unbounded_channel();
    let live = Live::new(
        start(),
        "gpt-live-1.1".into(),
        Arc::new(endpoint),
        seen_tx,
        link,
    );
    let done = tokio::spawn(live.run(window_rx));
    let _ = seen.recv().await;
    dev.stamp_pulled();
    dev.push_mic(&mic_chunk);
    let mut session = taken.recv().await.unwrap();
    let _ = session.next().await;
    session.say(json!({"type": "session.started"}));
    loop {
        if session.next().await["type"] == "session.input_audio.append" {
            break;
        }
    }

    let mut turns = Vec::new();
    for i in 0..30usize {
        dev.clear_playing();
        while session.events.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        dev.stamp_pulled();
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        loop {
            if session.next().await["type"] == "session.input_audio.append" {
                break;
            }
        }
        session.say(json!({"type": "session.output_audio.delta", "delta": &reply_b64}));
        wait_nonempty(&dev).await;
        turns.push(t0.elapsed());
    }
    report("live_steady_mic_to_speaker", turns);

    let mut barge = Vec::new();
    for i in 0..30usize {
        dev.stamp_pulled();
        session.say(json!({"type": "session.output_audio.delta", "delta": &reply_b64}));
        wait_nonempty(&dev).await;
        while session.events.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        loop {
            if session.next().await["type"] == "session.input_audio.append" {
                break;
            }
        }
        session.say(
            json!({"type": "session.input_transcript.delta", "delta": "wait", "start_ms": 100}),
        );
        wait_empty(&dev).await;
        barge.push(t0.elapsed());
    }
    report("live_barge_in_mic_to_clear", barge);

    let _ = window.send(FromWindow::Stop);
    session.say(json!({"type": "session.closed"}));
    let _ = done.await;
}
