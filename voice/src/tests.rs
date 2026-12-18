//! The session against a stand-in Sonic: an HTTP/2 server that speaks the
//! event-stream protocol, checks every event's signature in its chain, and
//! answers as a test scripts it, with synthetic audio for the mic.
use crate::audio::{AudioEnd, AudioLink, FromAudio, MIC_FRAME, ToAudio};
use crate::eventstream::{self, Decoder, Value as Header};
use crate::frames::{Ended, FromWindow, Silence, Start, State, ToWindow, Tool};
use crate::session::{Outcome, Session, Timing};
use crate::sonic::{self, Endpoint};
use agent_client::aws::{Aws, Keys};
use base64::Engine;
use bytes::Bytes;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn keys() -> Keys {
    Keys::new(
        "AKIDEXAMPLE".into(),
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        None,
    )
}

/// One connection the stand-in took.
struct Taken {
    path: String,
    /// The input events, in order, as JSON.
    events: mpsc::UnboundedReceiver<Value>,
    /// Output events to send; `None` ends the response.
    say: mpsc::UnboundedSender<Option<Value>>,
    /// Whether the client ended its stream with the signed empty message.
    ended: Arc<AtomicUsize>,
}

impl Taken {
    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("an event in time")
            .expect("the stream still open")
    }

    /// The samples of the next mic audio that goes in, as sent.
    async fn next_audio(&mut self) -> Vec<u8> {
        loop {
            let event = self.next().await;
            if let Some(audio) = event["event"]["audioInput"]["content"].as_str() {
                return B64.decode(audio).unwrap();
            }
        }
    }

    /// The samples of the next mic audio that is not silence. A slow
    /// machine can stall the mic past its second, so silence may go in
    /// before the audio a test sends.
    async fn next_sound(&mut self) -> Vec<i16> {
        loop {
            let samples = crate::audio::from_bytes(&self.next_audio().await);
            if samples.iter().any(|&sample| sample != 0) {
                return samples;
            }
        }
    }

    /// The next event that is not mic audio.
    async fn next_not_audio(&mut self) -> Value {
        loop {
            let event = self.next().await;
            if event["event"].get("audioInput").is_none() {
                return event;
            }
        }
    }

    fn say(&self, event: Value) {
        self.say.send(Some(json!({"event": event}))).unwrap();
    }

    /// Ends the stream with Sonic's exception `kind` and its `message`.
    fn refuse(&self, kind: &str, message: &str) {
        let said = json!({"exception": kind, "message": message});
        self.say.send(Some(said)).unwrap();
    }

    /// A chunk whose event can't be read.
    fn garble(&self) {
        self.say.send(Some(json!({"garbled": true}))).unwrap();
    }
}

struct Mock {
    port: u16,
    taken: mpsc::UnboundedReceiver<Taken>,
    bad_signatures: Arc<AtomicUsize>,
    accepts: Arc<AtomicUsize>,
}

impl Mock {
    async fn take(&mut self) -> Taken {
        tokio::time::timeout(Duration::from_secs(5), self.taken.recv())
            .await
            .expect("a connection in time")
            .unwrap()
    }
}

/// A stand-in Sonic. `refuse` answers every request with that status and
/// error type instead.
async fn mock(refuse: Option<(u16, &'static str)>) -> Mock {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (taken_tx, taken) = mpsc::unbounded_channel();
    let bad = Arc::new(AtomicUsize::new(0));
    let bad_signatures = Arc::clone(&bad);
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = Arc::clone(&accepts);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let _ = socket.set_nodelay(true);
            accepts_bg.fetch_add(1, Ordering::SeqCst);
            let taken_tx = taken_tx.clone();
            let bad = Arc::clone(&bad);
            tokio::spawn(async move {
                let mut h2 = h2::server::handshake(socket).await.unwrap();
                while let Some(Ok((request, mut respond))) = h2.accept().await {
                    if let Some((status, kind)) = refuse {
                        let response = http::Response::builder()
                            .status(status)
                            .header(
                                "x-amzn-errortype",
                                format!("{kind}:http://internal.amazon.com/coral/"),
                            )
                            .body(())
                            .unwrap();
                        let mut send = respond.send_response(response, false).unwrap();
                        let said = json!({"message": format!("{kind} in Bedrock's words")});
                        let _ = send.send_data(Bytes::from(said.to_string()), true);
                        continue;
                    }
                    let path = request.uri().path().to_owned();
                    let auth = request.headers()["authorization"]
                        .to_str()
                        .unwrap()
                        .to_owned();
                    assert_eq!(
                        request.headers()["content-type"],
                        "application/vnd.amazon.eventstream"
                    );
                    let seed = auth.rsplit("Signature=").next().unwrap().to_owned();
                    let (events_tx, events) = mpsc::unbounded_channel();
                    let (say, mut said) = mpsc::unbounded_channel::<Option<Value>>();
                    let ended = Arc::new(AtomicUsize::new(0));
                    taken_tx
                        .send(Taken {
                            path,
                            events,
                            say: say.clone(),
                            ended: Arc::clone(&ended),
                        })
                        .unwrap();
                    let mut body = request.into_body();
                    let bad = Arc::clone(&bad);
                    let (first_tx, first) = tokio::sync::oneshot::channel::<()>();
                    let mut first_tx = Some(first_tx);
                    let end_response = say.clone();
                    tokio::spawn(async move {
                        let aws = Aws::fixed("us-east-1", "bedrock", keys());
                        let mut prior = seed;
                        let mut decoder = Decoder::default();
                        while let Some(Ok(bytes)) = body.data().await {
                            let _ = body.flow_control().release_capacity(bytes.len());
                            decoder.push(&bytes);
                            while let Ok(Some(outer)) = decoder.next() {
                                let Some(Header::Timestamp(ms)) = outer.header(":date").cloned()
                                else {
                                    bad.fetch_add(1, Ordering::SeqCst);
                                    continue;
                                };
                                let date = eventstream::encode_headers(&[(
                                    ":date".into(),
                                    Header::Timestamp(ms),
                                )]);
                                let at = UNIX_EPOCH + Duration::from_millis(ms as u64);
                                let want =
                                    aws.sign_event(&keys(), at, &prior, &date, &outer.payload);
                                let got = match outer.header(":chunk-signature") {
                                    Some(Header::Bytes(bytes)) => {
                                        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
                                    }
                                    _ => String::new(),
                                };
                                if got != want {
                                    bad.fetch_add(1, Ordering::SeqCst);
                                }
                                prior = want;
                                if outer.payload.is_empty() {
                                    // Sonic ends its side once the client has.
                                    ended.fetch_add(1, Ordering::SeqCst);
                                    let _ = end_response.send(None);
                                    continue;
                                }
                                let mut inner = Decoder::default();
                                inner.push(&outer.payload);
                                let inner = inner.next().unwrap().unwrap();
                                let chunk: Value = serde_json::from_slice(&inner.payload).unwrap();
                                let json = B64.decode(chunk["bytes"].as_str().unwrap()).unwrap();
                                let _ = events_tx.send(serde_json::from_slice(&json).unwrap());
                                if let Some(first_tx) = first_tx.take() {
                                    let _ = first_tx.send(());
                                }
                            }
                        }
                    });
                    tokio::spawn(async move {
                        // As Bedrock may: no answer until the session is
                        // started.
                        if first.await.is_err() {
                            return;
                        }
                        let response = http::Response::builder().status(200).body(()).unwrap();
                        let mut send = respond.send_response(response, false).unwrap();
                        while let Some(event) = said.recv().await {
                            let Some(event) = event else {
                                let _ = send.send_data(Bytes::new(), true);
                                return;
                            };
                            let json = |kind: &str, name: &str| {
                                vec![
                                    (":message-type".into(), Header::String(kind.into())),
                                    (name.into(), Header::String(String::new())),
                                    (
                                        ":content-type".into(),
                                        Header::String("application/json".into()),
                                    ),
                                ]
                            };
                            let message = match event["exception"].as_str() {
                                Some(exception) => {
                                    let mut headers = json("exception", ":exception-type");
                                    headers[1].1 = Header::String(exception.into());
                                    let said = json!({"message": event["message"]});
                                    eventstream::Message {
                                        headers,
                                        payload: said.to_string().into_bytes(),
                                    }
                                }
                                None => {
                                    let bytes = match event["garbled"] == true {
                                        true => "not base64".to_owned(),
                                        false => B64.encode(event.to_string()),
                                    };
                                    let mut headers = json("event", ":event-type");
                                    headers[1].1 = Header::String("chunk".into());
                                    eventstream::Message {
                                        headers,
                                        payload: json!({"bytes": bytes}).to_string().into_bytes(),
                                    }
                                }
                            };
                            if send
                                .send_data(Bytes::from(message.encode()), false)
                                .is_err()
                            {
                                return;
                            }
                        }
                    });
                }
            });
        }
    });
    Mock {
        port,
        taken,
        bad_signatures,
        accepts,
    }
}

fn start() -> Start {
    Start {
        protocol: 1,
        model: "amazon.nova-2-5-sonic".into(),
        region: Some("us-east-1".into()),
        voice: "matthew".into(),
        silence: Silence::Medium,
        name: Some("lead".into()),
        microphone: None,
        speaker: None,
        instructions: "You are the voice of the agent in this window.".into(),
        tools: vec![Tool {
            name: "send".into(),
            description: "Gives the agent the person's own words.".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }],
        audio: json!("local"),
        context: String::new(),
        listen: None,
    }
}

struct Run {
    window: mpsc::UnboundedSender<FromWindow>,
    seen: mpsc::UnboundedReceiver<ToWindow>,
    audio: AudioEnd,
    done: tokio::task::JoinHandle<Outcome>,
    /// The window's names the helper said it took ([`ToWindow::Named`]),
    /// which [`Run::seen`] passes over.
    named: usize,
}

impl Run {
    async fn seen(&mut self) -> ToWindow {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), self.seen.recv())
                .await
                .expect("a frame in time")
                .expect("the session still running");
            match frame {
                ToWindow::Named => self.named += 1,
                frame => return frame,
            }
        }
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
}

fn run(mock: &Mock, timing: Timing) -> Run {
    run_with(mock, timing, start())
}

fn run_with(mock: &Mock, timing: Timing, start: Start) -> Run {
    run_reading(mock, timing, start, None)
}

/// A session that reads aloud through `polly`, when given.
fn run_reading(
    mock: &Mock,
    timing: Timing,
    start: Start,
    polly: Option<crate::polly::Endpoint>,
) -> Run {
    let endpoint = Endpoint {
        base: url::Url::parse(&format!("http://127.0.0.1:{}", mock.port)).unwrap(),
        http: sonic::client().unwrap(),
        aws: Arc::new(Aws::fixed("us-east-1", "bedrock", keys())),
    };
    let (link, audio): (AudioLink, AudioEnd) = AudioLink::pair(64);
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let (window, window_rx) = mpsc::unbounded_channel();
    let reader = polly.map(|polly| {
        let speaker = link.to.clone();
        crate::listen::Reader::new(Arc::new(polly), "Matthew".into(), seen_tx.clone(), speaker)
    });
    let session = Session::new(start, Arc::new(endpoint), timing, seen_tx, link, reader);
    let done = tokio::spawn(session.run(window_rx));
    Run {
        window,
        seen,
        audio,
        done,
        named: 0,
    }
}

fn kind(event: &Value) -> &str {
    event["event"].as_object().unwrap().keys().next().unwrap()
}

/// Reads the setup a new connection gets, through its audio block.
async fn setup(taken: &mut Taken) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = taken.next().await;
        let audio = event["event"]["contentStart"]["type"] == "AUDIO";
        events.push(event);
        if audio {
            return events;
        }
    }
}

/// The window's answer to the helper asking for its agent's conversation
/// as it stands.
async fn answer_background(run: &mut Run, context: &str) {
    while run.seen().await != ToWindow::Background {}
    run.window
        .send(FromWindow::Background {
            context: context.into(),
        })
        .unwrap();
}

/// The text of each block a connection's setup told, by role, and
/// interactive or not, its pieces joined.
fn told_blocks(events: &[Value]) -> Vec<(String, bool, String)> {
    let mut blocks: Vec<(String, bool, String)> = Vec::new();
    for event in events {
        let start = &event["event"]["contentStart"];
        if start["type"] == "TEXT" {
            let role = start["role"].as_str().unwrap().to_owned();
            blocks.push((role, start["interactive"] == true, String::new()));
        }
        if let Some(text) = event["event"]["textInput"]["content"].as_str() {
            blocks.last_mut().unwrap().2.push_str(text);
        }
    }
    blocks
}

#[tokio::test]
async fn a_session_opens_silent_with_the_background_as_the_person_s_history() {
    let mut mock = mock(None).await;
    let context = format!(
        "<startup_context>\n{} clone\n</startup_context>",
        "é".repeat(30 * 1024)
    );
    let told = Start {
        context: context.clone(),
        ..start()
    };
    let run = run_with(&mock, Timing::default(), told);
    run.mic(0).await;
    let mut taken = mock.take().await;
    let events = setup(&mut taken).await;
    // The system prompt is the profile alone; the background is one block
    // of history, the person's and not interactive, in pieces of at most
    // 50 KB, as Sonic's content filter takes in history what it refuses in
    // a system prompt.
    assert_eq!(
        told_blocks(&events),
        [
            ("SYSTEM".into(), false, start().instructions),
            ("USER".into(), false, context)
        ]
    );
    assert!(
        (events.iter())
            .filter_map(|event| event["event"]["textInput"]["content"].as_str())
            .all(|piece| piece.len() <= crate::events::TEXT_INPUT_BYTES)
    );
    // Nothing is asked of Sonic: only the mic's audio follows until the
    // person speaks.
    for _ in 0..3 {
        run.mic(0).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(event) = taken.events.try_recv() {
        assert_eq!(kind(&event), "audioInput", "{event}");
    }
    run.window.send(FromWindow::Stop).unwrap();
}

fn user_final(taken: &Taken, id: &str) {
    taken.say(
        json!({"contentStart": {"contentId": id, "type": "TEXT", "role": "USER",
        "additionalModelFields": "{\"generationStage\":\"FINAL\"}"}}),
    );
}

#[tokio::test]
async fn a_session_sets_up_as_sonic_documents_streams_the_mic_and_signs_every_event() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    // Words said while it connects are kept and go in once it has.
    run.mic(7).await;
    let mut taken = mock.take().await;
    assert_eq!(
        taken.path,
        "/model/amazon.nova-2-5-sonic/invoke-with-bidirectional-stream"
    );
    let events = setup(&mut taken).await;
    let kinds: Vec<&str> = events.iter().map(kind).collect();
    assert_eq!(
        kinds,
        [
            "sessionStart",
            "promptStart",
            "contentStart",
            "textInput",
            "contentEnd",
            "contentStart"
        ]
    );
    assert_eq!(
        events[0]["event"]["sessionStart"]["turnDetectionConfiguration"]["endpointingSensitivity"],
        "MEDIUM"
    );
    let prompt = &events[1]["event"]["promptStart"];
    assert_eq!(prompt["audioOutputConfiguration"]["voiceId"], "matthew");
    assert_eq!(
        prompt["toolConfiguration"]["tools"][0]["toolSpec"]["name"],
        "send"
    );
    assert_eq!(events[2]["event"]["contentStart"]["role"], "SYSTEM");
    assert_eq!(
        events[3]["event"]["textInput"]["content"],
        start().instructions
    );
    let audio = &events[5]["event"]["contentStart"];
    assert_eq!(audio["audioInputConfiguration"]["sampleRateHertz"], 16000);
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    let first = taken.next().await;
    let samples = B64
        .decode(first["event"]["audioInput"]["content"].as_str().unwrap())
        .unwrap();
    assert_eq!(crate::audio::from_bytes(&samples), vec![7; MIC_FRAME]);
    run.mic(9).await;
    let next = taken.next().await;
    assert_eq!(
        next["event"]["audioInput"]["contentName"],
        audio["contentName"]
    );
    run.window.send(FromWindow::Stop).unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: Ended::Stopped,
            to: None
        }
    );
    assert_eq!(run.done.await.unwrap(), Outcome::Stopped);
    let closing: Vec<String> = [taken.next().await, taken.next().await, taken.next().await]
        .iter()
        .map(|e| kind(e).to_owned())
        .collect();
    assert_eq!(closing, ["contentEnd", "promptEnd", "sessionEnd"]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(taken.ended.load(Ordering::SeqCst), 1);
    assert_eq!(mock.bad_signatures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_tool_call_waits_for_the_words_that_led_to_it_and_its_result_goes_back() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    // A speculative transcript, then the tool call, then the final words.
    taken.say(
        json!({"contentStart": {"contentId": "s", "type": "TEXT", "role": "USER",
        "additionalModelFields": "{\"generationStage\":\"SPECULATIVE\"}"}}),
    );
    taken.say(json!({"textOutput": {"contentId": "s", "role": "USER", "content": "run the tes"}}));
    taken.say(
        json!({"contentEnd": {"contentId": "s", "type": "TEXT", "stopReason": "PARTIAL_TURN"}}),
    );
    taken.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t1", "content": "{}"}}));
    user_final(&taken, "u");
    taken
        .say(json!({"textOutput": {"contentId": "u", "role": "USER", "content": "run the tests"}}));
    taken.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Heard {
            text: "run the tests".into()
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::Tool {
            id: "t1".into(),
            name: "send".into(),
            input: json!({}),
            talk: "user: run the tests".into(),
        }
    );
    run.window
        .send(FromWindow::ToolResult {
            id: "t1".into(),
            content: "sent".into(),
        })
        .unwrap();
    let start = taken.next_not_audio().await;
    let config = &start["event"]["contentStart"]["toolResultInputConfiguration"];
    assert_eq!(config["toolUseId"], "t1");
    let result = taken.next_not_audio().await;
    assert_eq!(
        result["event"]["toolResult"]["content"],
        r#"{"result":"sent"}"#
    );
    assert_eq!(kind(&taken.next_not_audio().await), "contentEnd");
    // A tool call with no words pending goes at once.
    taken.say(json!({"toolUse": {"toolName": "stay_silent", "toolUseId": "t2", "content": "{\"why\":1}"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Tool {
            id: "t2".into(),
            name: "stay_silent".into(),
            input: json!({"why": 1}),
            talk: String::new(),
        }
    );
    // The next send carries both sides said since the last, as Codex's
    // `transcript_delta`: a silent call between them ends nothing.
    taken.say(
        json!({"contentStart": {"contentId": "a", "type": "TEXT", "role": "ASSISTANT",
        "additionalModelFields": "{\"generationStage\":\"FINAL\"}"}}),
    );
    taken.say(
        json!({"textOutput": {"contentId": "a", "role": "ASSISTANT", "content": "Tests too?"}}),
    );
    taken.say(json!({"contentEnd": {"contentId": "a", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert!(matches!(run.seen().await, ToWindow::Said { .. }));
    user_final(&taken, "v");
    taken.say(json!({"textOutput": {"contentId": "v", "role": "USER", "content": "and the docs"}}));
    taken.say(json!({"contentEnd": {"contentId": "v", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert!(matches!(run.seen().await, ToWindow::Heard { .. }));
    taken.say(json!({"toolUse": {"toolName": "stay_silent", "toolUseId": "t3", "content": "{}"}}));
    assert!(matches!(run.seen().await, ToWindow::Tool { talk, .. } if talk.is_empty()));
    taken.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t4",
        "content": "{\"prompt\":\"Run the tests and the docs.\"}"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Tool {
            id: "t4".into(),
            name: "send".into(),
            input: json!({"prompt": "Run the tests and the docs."}),
            talk: "assistant: Tests too?\nuser: and the docs".into(),
        }
    );
    // Said to this agent and not sent, then the window goes to another:
    // sent to neither, as only a send carries words (George, 12-15).
    user_final(&taken, "w");
    taken.say(json!({"textOutput": {"contentId": "w", "role": "USER",
        "content": "Keep the old store private."}}));
    taken.say(json!({"contentEnd": {"contentId": "w", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert!(matches!(run.seen().await, ToWindow::Heard { .. }));
    run.window
        .send(FromWindow::Name {
            name: "reviewer".into(),
            context: String::new(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    user_final(&taken, "x");
    taken.say(
        json!({"textOutput": {"contentId": "x", "role": "USER", "content": "Rename the flag."}}),
    );
    taken.say(json!({"contentEnd": {"contentId": "x", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert!(matches!(run.seen().await, ToWindow::Heard { .. }));
    taken.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t5",
        "content": "{\"prompt\":\"Rename the flag.\"}"}}));
    assert!(matches!(run.seen().await,
        ToWindow::Tool { talk, .. } if talk == "user: Rename the flag."));
    assert_eq!(mock.bad_signatures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn speech_plays_and_the_person_speaking_over_it_flushes_it() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    let speech: Vec<i16> = (0..2400).map(|n| (n % 100) as i16).collect();
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(json!({"audioOutput": {"contentId": "a",
        "content": B64.encode(crate::audio::to_bytes(&speech))}}));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(speech));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    taken.say(json!({"textOutput": {"contentId": "x", "role": "ASSISTANT", "content": "{ \"interrupted\" : true }"}}));
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    // What the voice said, finally, is told but not drawn.
    taken.say(
        json!({"contentStart": {"contentId": "f", "type": "TEXT", "role": "ASSISTANT",
        "additionalModelFields": "{\"generationStage\":\"FINAL\"}"}}),
    );
    taken.say(json!({"textOutput": {"contentId": "f", "role": "ASSISTANT", "content": "On it."}}));
    taken.say(json!({"contentEnd": {"contentId": "f", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Said {
            text: "On it.".into()
        }
    );
}

#[tokio::test]
async fn typing_silences_the_voice_and_keeps_the_replies_waiting_as_screen_text() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    let speech = |sample: i16| vec![sample; 2400];
    let audio = |id: &str, sample: i16| {
        json!({"audioOutput": {"contentId": id,
            "content": B64.encode(crate::audio::to_bytes(&speech(sample)))}})
    };
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(audio("a", 7));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(speech(7)));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    // Told while Sonic talks, these wait; the person types.
    let inject = |text: &str, reply| FromWindow::Inject {
        text: text.into(),
        reply,
    };
    run.window
        .send(inject("[agent] Older answer.", true))
        .unwrap();
    run.window.send(inject("[ask] #1 Ship it?", false)).unwrap();
    run.window.send(FromWindow::Typed).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    // The rest of the answer under way is not played; once it ends, the
    // question goes in and the reply that waited does not: it is screen
    // text for the next connection.
    taken.say(audio("a", 8));
    taken.say(json!({"contentEnd": {"contentId": "a", "type": "AUDIO", "stopReason": "END_TURN"}}));
    taken.next_not_audio().await;
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[ask] #1 Ship it?"
    );
    // What it says of the question is not played either: only the
    // person's words bring the voice back, as Codex's.
    taken.say(json!({"contentStart": {"contentId": "b", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(audio("b", 9));
    taken.say(json!({"contentEnd": {"contentId": "b", "type": "AUDIO", "stopReason": "END_TURN"}}));
    user_final(&taken, "u");
    taken.say(json!({"textOutput": {"contentId": "u", "role": "USER", "content": "Ship it."}}));
    taken.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT", "stopReason": "END_TURN"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Heard {
            text: "Ship it.".into()
        }
    );
    taken.say(json!({"contentStart": {"contentId": "c", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(audio("c", 10));
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(speech(10)));
}

#[tokio::test]
async fn screen_text_opens_one_connection_that_takes_over_at_a_quiet_moment_with_it() {
    let mut mock = mock(None).await;
    let timing = Timing {
        quiet: Duration::from_millis(50),
        ..Timing::default()
    };
    let (run, mut first) = listening(&mut mock, timing).await;
    for text in ["[typed] Run the tests", "[agent] All 40 pass."] {
        run.window
            .send(FromWindow::Screen { text: text.into() })
            .unwrap();
    }
    let mut second = mock.take().await;
    let events = setup(&mut second).await;
    // Told as history, never interactive: nothing is asked of Sonic.
    assert_eq!(
        told_blocks(&events),
        [
            ("SYSTEM".into(), false, start().instructions),
            (
                "USER".into(),
                false,
                "[typed] Run the tests\n[agent] All 40 pass.".into()
            )
        ]
    );
    let mut closing = Vec::new();
    while closing.len() < 3 {
        closing.push(kind(&first.next_not_audio().await).to_owned());
    }
    assert_eq!(closing, ["contentEnd", "promptEnd", "sessionEnd"]);
    // Both came in one connection, and the mic goes on to it alone.
    assert!(mock.taken.try_recv().is_err());
    run.mic(5).await;
    assert_eq!(second.next_sound().await, vec![5; MIC_FRAME]);
}

#[tokio::test]
async fn text_from_the_window_goes_in_as_the_person_s_and_mute_sends_silence() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Tests pass.".into(),
            reply: false,
        })
        .unwrap();
    let start = taken.next_not_audio().await;
    assert_eq!(start["event"]["contentStart"]["role"], "USER");
    assert_eq!(start["event"]["contentStart"]["interactive"], true);
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Tests pass."
    );
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Mute(true));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Muted
        }
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.mic(1234).await;
    let mic = loop {
        let event = taken.next().await;
        if event["event"].get("audioInput").is_some() {
            break event;
        }
    };
    let samples = B64
        .decode(mic["event"]["audioInput"]["content"].as_str().unwrap())
        .unwrap();
    assert!(crate::audio::from_bytes(&samples).iter().all(|s| *s == 0));
}

#[tokio::test]
async fn text_waits_while_sonic_answers_or_hears_the_person_then_goes_as_one_block() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    let inject = |text: &str| FromWindow::Inject {
        text: text.into(),
        reply: false,
    };
    // Sonic answering: what the window sends waits, so it never cuts the
    // answer off.
    taken.say(
        json!({"contentStart": {"contentId": "s", "type": "TEXT", "role": "ASSISTANT",
        "additionalModelFields": "{\"generationStage\":\"SPECULATIVE\"}"}}),
    );
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.window.send(inject("[agent] First.")).unwrap();
    run.window.send(inject("[agent] Second.")).unwrap();
    // A part of the answer ending is not its end.
    taken.say(
        json!({"contentEnd": {"contentId": "a", "type": "AUDIO", "stopReason": "PARTIAL_TURN"}}),
    );
    taken.say(json!({"contentStart": {"contentId": "b", "type": "AUDIO", "role": "ASSISTANT"}}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(event) = taken.events.try_recv() {
        assert!(event["event"].get("audioInput").is_some());
    }
    taken.say(json!({"contentEnd": {"contentId": "b", "type": "AUDIO", "stopReason": "END_TURN"}}));
    let start = taken.next_not_audio().await;
    assert_eq!(start["event"]["contentStart"]["interactive"], true);
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] First.\n[agent] Second."
    );
    taken.next_not_audio().await;
    // The person speaking: it waits for their words to end.
    user_final(&taken, "u");
    taken.say(json!({"textOutput": {"contentId": "u", "content": "and the docs"}}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.window.send(inject("[agent] Third.")).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(event) = taken.events.try_recv() {
        assert!(event["event"].get("audioInput").is_some());
    }
    taken.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT"}}));
    taken.next_not_audio().await;
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Third."
    );
    taken.next_not_audio().await;
    // An answer that is only a tool call ends with it.
    taken.say(
        json!({"contentStart": {"contentId": "t", "type": "TEXT", "role": "ASSISTANT",
        "additionalModelFields": "{\"generationStage\":\"SPECULATIVE\"}"}}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.window.send(inject("[agent] Fourth.")).unwrap();
    taken.say(json!({"contentEnd": {"contentId": "c", "type": "TOOL", "stopReason": "TOOL_USE"}}));
    taken.next_not_audio().await;
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Fourth."
    );
}

#[tokio::test]
async fn past_its_time_a_connection_hands_over_with_the_agent_s_conversation_and_the_talk_since_the_last_send()
 {
    let mut mock = mock(None).await;
    let timing = Timing {
        switch_after: Duration::from_millis(400),
        switch_by: Duration::from_secs(10),
        quiet: Duration::from_millis(50),
    };
    let mut run = run(&mock, timing);
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    let said = |taken: &Taken, id: &str, text: &str| {
        taken.say(
            json!({"contentStart": {"contentId": id, "type": "TEXT", "role": "ASSISTANT",
            "additionalModelFields": "{\"generationStage\":\"FINAL\"}"}}),
        );
        taken.say(json!({"textOutput": {"contentId": id, "content": text}}));
        taken.say(json!({"contentEnd": {"contentId": id, "type": "TEXT"}}));
    };
    // The person asks, the voice sends and says so; the agent answers and
    // the voice asks a question back.
    user_final(&first, "u");
    first.say(json!({"textOutput": {"contentId": "u", "content": "run the tests"}}));
    first.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT"}}));
    first.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t1", "content": "{}"}}));
    said(&first, "f", "On it.");
    run.seen().await;
    assert!(matches!(run.seen().await, ToWindow::Tool { .. }));
    run.seen().await;
    run.window
        .send(FromWindow::ToolResult {
            id: "t1".into(),
            content: "sent".into(),
        })
        .unwrap();
    for _ in 0..3 {
        first.next_not_audio().await;
    }
    run.window
        .send(FromWindow::Inject {
            text: "[agent] All 40 pass.".into(),
            reply: false,
        })
        .unwrap();
    first.next_not_audio().await;
    first.next_not_audio().await;
    first.next_not_audio().await;
    said(&first, "g", "All green. Open a PR?");
    // Past its time and quiet: the next connection opens, and the window
    // is asked for its agent's conversation as it stands.
    loop {
        if run.seen().await == ToWindow::Background {
            break;
        }
    }
    let mut second = mock.take().await;
    // It waits for that, however quiet it is.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut early = Vec::new();
    while let Ok(event) = second.events.try_recv() {
        early.push(event);
    }
    assert!(
        early
            .iter()
            .all(|event| event["event"]["contentStart"]["type"] != "AUDIO")
    );
    run.window
        .send(FromWindow::Background {
            context: "<startup_context>Run the tests: All 40 pass.</startup_context>".into(),
        })
        .unwrap();
    let mut events = early;
    events.extend(setup(&mut second).await);
    // One block as the person's, not interactive: the background, then the
    // talk since the voice last sent, never the voice's turns as its own.
    assert_eq!(
        told_blocks(&events),
        [
            ("SYSTEM".into(), false, start().instructions),
            (
                "USER".into(),
                false,
                format!(
                    "<startup_context>Run the tests: All 40 pass.</startup_context>\n\n{}\n\nUser:\n[agent] All 40 pass.\n\nAssistant:\nAll green. Open a PR?",
                    crate::session::TALK_HEADER
                )
            )
        ]
    );
    // The first is closed once the second has the talk.
    let mut closing = Vec::new();
    while closing.len() < 3 {
        let event = first.next_not_audio().await;
        closing.push(kind(&event).to_owned());
    }
    assert_eq!(closing, ["contentEnd", "promptEnd", "sessionEnd"]);
    // The first already heard the mic: the second gets only the mic from
    // now on.
    run.mic(5).await;
    assert_eq!(second.next_sound().await, vec![5; MIC_FRAME]);
    // Text that comes after goes to the second.
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Done.".into(),
            reply: false,
        })
        .unwrap();
    second.next_not_audio().await;
    assert_eq!(
        second.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Done."
    );
    // Nothing of the switch but the ask is shown to the window.
    assert!(run.seen.try_recv().is_err());
    assert_eq!(mock.bad_signatures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sonic_continuation_history_counts_the_formatted_words_against_its_byte_limit() {
    use crate::session::{HISTORY_BYTES, TALK_HEADER};

    let mut mock = mock(None).await;
    let run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    for text in ["old", "new"] {
        run.window
            .send(FromWindow::Inject {
                text: text.into(),
                reply: false,
            })
            .unwrap();
        loop {
            if first.next_not_audio().await["event"]["textInput"]["content"] == text {
                break;
            }
        }
    }
    let latest = format!("\n\n{TALK_HEADER}\n\nUser:\nnew");
    let context = "x".repeat(HISTORY_BYTES - latest.len());
    run.window
        .send(FromWindow::Name {
            name: "next".into(),
            context,
        })
        .unwrap();
    let mut second = mock.take().await;
    let events = setup(&mut second).await;
    let history = &told_blocks(&events)[1].2;
    assert_eq!(history.len(), HISTORY_BYTES);
    assert!(history.ends_with(&latest));
    run.window
        .send(FromWindow::Name {
            name: "last".into(),
            context: format!("{}é", "x".repeat(HISTORY_BYTES - 1)),
        })
        .unwrap();
    let mut third = mock.take().await;
    let events = setup(&mut third).await;
    assert_eq!(told_blocks(&events)[1].2.len(), HISTORY_BYTES - 1);
}

#[tokio::test]
async fn a_refused_connection_ends_the_session_with_bedrock_s_error_type() {
    for (status, kind, code) in [
        (403, "AccessDeniedException", "access_denied"),
        (429, "ThrottlingException", "throttled"),
        (400, "ValidationException", "refused"),
    ] {
        let mock = mock(Some((status, kind))).await;
        let mut run = run(&mock, Timing::default());
        run.mic(0).await;
        assert_eq!(
            run.seen().await,
            ToWindow::State {
                state: State::Connecting
            }
        );
        assert_eq!(
            run.seen().await,
            ToWindow::error(code, format!("{kind} in Bedrock's words"))
        );
        assert_eq!(
            run.seen().await,
            ToWindow::Ended {
                reason: Ended::Error,
                to: None
            }
        );
    }
}

#[tokio::test]
async fn a_connection_lost_is_replaced_and_a_newer_voice_takes_the_mic() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    first.say.send(None).unwrap();
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    // Talk with the agent the window shows.
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Done.".into(),
            reply: false,
        })
        .unwrap();
    for _ in 0..3 {
        second.next_not_audio().await;
    }
    // A window going to another agent: the talk goes on, on a connection
    // that takes over as a continuation does, told that agent's
    // conversation and the talk since the voice last sent, and the voice
    // model is told who it talks with now, as the window's text is told. Gone on to another before that connection took over, it
    // takes over told the newer one.
    let name = |name: &str, context: &str| FromWindow::Name {
        name: name.into(),
        context: format!("<startup_context>{context}</startup_context>"),
    };
    run.window.send(name("builder", "Build it.")).unwrap();
    run.window
        .send(name("reviewer", "Review the diff."))
        .unwrap();
    let mut third = mock.take().await;
    let events = setup(&mut third).await;
    assert_eq!(
        told_blocks(&events)[..2],
        [
            ("SYSTEM".into(), false, start().instructions),
            (
                "USER".into(),
                false,
                format!(
                    "<startup_context>Review the diff.</startup_context>\n\n{}\n\nUser:\n[agent] Done.",
                    crate::session::TALK_HEADER
                )
            )
        ]
    );
    let start = third.next_not_audio().await;
    assert_eq!(start["event"]["contentStart"]["role"], "USER");
    assert_eq!(start["event"]["contentStart"]["interactive"], true);
    // What waited goes in as one block, so the second never cuts off
    // Sonic's answer to the first.
    assert_eq!(
        third.next_not_audio().await["event"]["textInput"]["content"],
        "[window] builder\n[window] reviewer"
    );
    third.next_not_audio().await;
    // The connection before is closed as it hands over.
    let mut closing = Vec::new();
    while closing.len() < 3 {
        closing.push(kind(&second.next_not_audio().await).to_owned());
    }
    assert_eq!(closing, ["contentEnd", "promptEnd", "sessionEnd"]);
    // A frame this helper doesn't know changes nothing.
    run.window.send(FromWindow::Unknown).unwrap();
    run.audio
        .to
        .send(FromAudio::Moved(Some("planner".into())))
        .await
        .unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: Ended::Moved,
            to: Some("planner".into())
        }
    );
    assert_eq!(
        run.done.await.unwrap(),
        Outcome::Moved(Some("planner".into()))
    );
}

#[tokio::test]
async fn a_connection_lost_after_a_send_is_replaced_with_the_agent_s_conversation_as_it_stands() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    // The person asks and the voice sends; then the link goes.
    user_final(&first, "u");
    first.say(json!({"textOutput": {"contentId": "u", "content": "run the tests"}}));
    first.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT"}}));
    first.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t1", "content": "{}"}}));
    first.say(json!({"completionEnd": {}}));
    while !matches!(run.seen().await, ToWindow::Tool { .. }) {}
    run.window
        .send(FromWindow::ToolResult {
            id: "t1".into(),
            content: "sent".into(),
        })
        .unwrap();
    first.say.send(None).unwrap();
    // The window is asked for its agent's conversation, which now holds
    // the request, and the replacement waits for it.
    assert_eq!(run.seen().await, ToWindow::Background);
    let mut second = mock.take().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut early = Vec::new();
    while let Ok(event) = second.events.try_recv() {
        early.push(event);
    }
    assert!(
        early
            .iter()
            .all(|event| event["event"]["contentStart"]["type"] != "AUDIO")
    );
    run.window
        .send(FromWindow::Background {
            context: "<startup_context>User:\nrun the tests</startup_context>".into(),
        })
        .unwrap();
    let mut events = early;
    events.extend(setup(&mut second).await);
    assert_eq!(
        told_blocks(&events),
        [
            ("SYSTEM".into(), false, start().instructions),
            (
                "USER".into(),
                false,
                "<startup_context>User:\nrun the tests</startup_context>".into()
            )
        ]
    );
}

#[tokio::test]
async fn a_device_failure_ends_the_session_with_its_code() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    setup(&mut mock.take().await).await;
    run.seen().await;
    run.seen().await;
    run.audio
        .to
        .send(FromAudio::DeviceError("mic_denied", "not allowed".into()))
        .await
        .unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::error("mic_denied", "not allowed")
    );
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: Ended::Error,
            to: None
        }
    );
}

#[tokio::test]
async fn successful_prefetch_does_not_authorize_expired_keys_after_the_mic_prompt() {
    let mut expired = keys();
    expired.expires = Some(UNIX_EPOCH);
    let endpoint = Endpoint {
        base: url::Url::parse("http://127.0.0.1:0").unwrap(),
        http: sonic::client().unwrap(),
        aws: Arc::new(Aws::fixed("us-east-1", "bedrock", expired)),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Ok(())).unwrap();
    let Err(error) = endpoint.open("test", &[], Some(rx)).await else {
        panic!("expired keys should stop the connection")
    };
    assert_eq!(error.code, "no_credentials");
    assert_eq!(error.detail, "provider_aws_credentials_expired");
}

#[tokio::test(start_paused = true)]
async fn the_voice_waits_on_the_person_asked_for_the_mic_however_long_they_take() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    run.audio.to.send(FromAudio::Asking).await.unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Asking
        }
    );
    // Ten minutes unanswered: still waiting, nothing said, Sonic not asked.
    tokio::time::advance(Duration::from_secs(600)).await;
    tokio::task::yield_now().await;
    assert!(run.seen.try_recv().is_err());
    assert!(mock.taken.try_recv().is_err());
    // Answered: starting again, and the mic is looked for from then.
    run.audio.to.send(FromAudio::Answered).await.unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_mic_answered_for_that_never_sends_ends_the_session_as_one_never_asked_for() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.seen().await;
    run.audio.to.send(FromAudio::Asking).await.unwrap();
    run.seen().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    run.audio.to.send(FromAudio::Answered).await.unwrap();
    run.seen().await;
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_eq!(
        run.seen().await,
        ToWindow::error("device_lost", "no audio came from the mic")
    );
    assert!(mock.taken.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_mic_that_never_sends_ends_the_session_before_sonic_is_asked() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_eq!(
        run.seen().await,
        ToWindow::error("device_lost", "no audio came from the mic")
    );
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: Ended::Error,
            to: None
        }
    );
    assert!(mock.taken.try_recv().is_err());
}

#[tokio::test]
async fn a_connection_opened_as_the_answer_starts_takes_over_with_that_answer() {
    let mut mock = mock(None).await;
    let timing = Timing {
        switch_after: Duration::from_millis(200),
        switch_by: Duration::from_secs(10),
        quiet: Duration::from_millis(50),
    };
    let mut run = run(&mock, timing);
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    user_final(&first, "u");
    first.say(json!({"textOutput": {"contentId": "u", "content": "what changed"}}));
    first.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT"}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Heard {
            text: "what changed".into()
        }
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    // The answer starts: the next connection opens now, before its words.
    first.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    first.say(json!({"audioOutput": {"contentId": "a",
        "content": B64.encode(crate::audio::to_bytes(&[1; 240]))}}));
    let mut second = mock.take().await;
    first.say(
        json!({"contentStart": {"contentId": "f", "type": "TEXT", "role": "ASSISTANT",
        "additionalModelFields": "{\"generationStage\":\"FINAL\"}"}}),
    );
    first.say(json!({"textOutput": {"contentId": "f", "content": "Two files."}}));
    first.say(json!({"contentEnd": {"contentId": "f", "type": "TEXT"}}));
    first.say(json!({"contentEnd": {"contentId": "a", "type": "AUDIO"}}));
    loop {
        if run.seen().await == ToWindow::Background {
            break;
        }
    }
    run.window
        .send(FromWindow::Background {
            context: String::new(),
        })
        .unwrap();
    // It takes over at the quiet after the answer, the answer in its talk.
    let events = setup(&mut second).await;
    assert_eq!(
        told_blocks(&events)[1].2,
        format!(
            "{}\n\nUser:\nwhat changed\n\nAssistant:\nTwo files.",
            crate::session::TALK_HEADER
        )
    );
}

#[tokio::test]
async fn a_send_made_as_the_next_connection_waits_is_in_the_conversation_it_is_told() {
    let mut mock = mock(None).await;
    let timing = Timing {
        switch_after: Duration::from_millis(200),
        switch_by: Duration::from_secs(10),
        quiet: Duration::from_millis(50),
    };
    let mut run = run(&mock, timing);
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    // The answer starts: the next connection opens, and the window answers
    // with its agent's conversation as it stands.
    first.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    let mut second = mock.take().await;
    answer_background(&mut run, "<startup_context>Before.</startup_context>").await;
    // Then the person asks and the voice sends, before it takes over.
    first.say(json!({"contentEnd": {"contentId": "a", "type": "AUDIO"}}));
    user_final(&first, "u");
    first.say(json!({"textOutput": {"contentId": "u", "content": "run the tests"}}));
    first.say(json!({"contentEnd": {"contentId": "u", "type": "TEXT"}}));
    first.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t1", "content": "{}"}}));
    first.say(json!({"completionEnd": {}}));
    while !matches!(run.seen().await, ToWindow::Tool { .. }) {}
    run.window
        .send(FromWindow::ToolResult {
            id: "t1".into(),
            content: "sent".into(),
        })
        .unwrap();
    // The window is asked again, as what it said holds nothing of that.
    answer_background(
        &mut run,
        "<startup_context>User:\nrun the tests</startup_context>",
    )
    .await;
    let events = setup(&mut second).await;
    assert_eq!(
        told_blocks(&events)[1],
        (
            "USER".into(),
            false,
            "<startup_context>User:\nrun the tests</startup_context>".into()
        )
    );
}

#[tokio::test]
async fn a_replacement_closed_before_a_word_ends_the_session() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    first.say.send(None).unwrap();
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    second.say.send(None).unwrap();
    let ToWindow::Error { code, .. } = run.seen().await else {
        panic!("not an error")
    };
    assert_eq!(code, "network");
    assert_eq!(run.done.await.unwrap(), Outcome::Failed("network".into()));
}

/// A session listening on its first connection, whose window then went
/// to another agent: the connection for it, which never takes over, as no
/// quiet moment comes.
async fn switching(mock: &mut Mock) -> (Run, Taken, Taken) {
    let timing = Timing {
        quiet: Duration::from_secs(60),
        switch_by: Duration::from_secs(60),
        ..Timing::default()
    };
    let (run, first) = listening(mock, timing).await;
    run.window
        .send(FromWindow::Name {
            name: "reviewer".into(),
            context: "<startup_context>Review the diff.</startup_context>".into(),
        })
        .unwrap();
    let next = mock.take().await;
    (run, first, next)
}

#[tokio::test]
async fn sonic_refusing_the_connection_for_the_agent_the_window_went_to_ends_the_session() {
    let mut mock = mock(None).await;
    let (mut run, _first, next) = switching(&mut mock).await;
    let said = "This request has been blocked by our content filters.";
    next.refuse("validationException", said);
    assert_eq!(run.seen().await, ToWindow::error("refused", said));
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: Ended::Error,
            to: None
        }
    );
    // Never opened again.
    assert!(mock.taken.try_recv().is_err());
}

#[tokio::test]
async fn one_for_the_agent_the_window_went_to_lost_twice_ends_the_session() {
    let mut mock = mock(None).await;
    let (mut run, _first, next) = switching(&mut mock).await;
    // Lost: opened again, once.
    next.say.send(None).unwrap();
    let again = mock.take().await;
    again.say.send(None).unwrap();
    let ToWindow::Error { code, .. } = run.seen().await else {
        panic!("not an error")
    };
    assert_eq!(code, "network");
    assert_eq!(run.done.await.unwrap(), Outcome::Failed("network".into()));
    assert!(mock.taken.try_recv().is_err());
}

#[tokio::test]
async fn a_tool_call_held_on_a_connection_lost_never_reaches_the_window() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    // Words still coming, so the call waits on them; then the link goes.
    user_final(&first, "u");
    first.say(json!({"toolUse": {"toolName": "send", "toolUseId": "t1", "content": "{}"}}));
    first.say.send(None).unwrap();
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    // The replacement's own turn ends: nothing of the old call comes out.
    user_final(&second, "v");
    second.say(json!({"textOutput": {"contentId": "v", "content": "hello"}}));
    second.say(json!({"contentEnd": {"contentId": "v", "type": "TEXT"}}));
    second.say(json!({"completionEnd": {}}));
    assert_eq!(
        run.seen().await,
        ToWindow::Heard {
            text: "hello".into()
        }
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(run.seen.try_recv().is_err(), "the lost call stays lost");
}

#[tokio::test]
async fn the_meter_is_told_two_levels_as_they_change_only_while_the_mic_is_open() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Connecting
        }
    );
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    // The person talks. A slice is 100 ms, 1,600 samples: 25 frames of
    // 512 are 8 whole slices, the first frame (silent) among them.
    for _ in 0..24 {
        run.mic(6000).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 6, voice: 0 });
    // The voice answers, three seconds of speech sent at once, and is played a
    // slice at a time as the mic's frames keep the time.
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(json!({"audioOutput": {"contentId": "a",
        "content": B64.encode(crate::audio::to_bytes(&[8192i16; 72_000]))}}));
    assert!(matches!(run.heard_by_audio().await, ToAudio::Speak(_)));
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Speaking
        }
    );
    for _ in 0..25 {
        run.mic(0).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 0, voice: 7 });
    // Talked over: both sound in one slice, then the speech is gone.
    for _ in 0..25 {
        run.mic(6000).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 6, voice: 7 });
    taken.say(json!({"textOutput": {"contentId": "x", "role": "ASSISTANT", "content": "{ \"interrupted\" : true }"}}));
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    for _ in 0..25 {
        run.mic(6000).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 6, voice: 0 });
    // Muted: nothing told, however the mic sounds.
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Muted
        }
    );
    for _ in 0..25 {
        run.mic(6000).await;
    }
    // Open again, once those are heard: told from silence, so the first
    // slice that sounds is.
    tokio::time::sleep(Duration::from_millis(100)).await;
    run.window.send(FromWindow::Mute { on: false }).unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::State {
            state: State::Listening
        }
    );
    for _ in 0..25 {
        run.mic(3000).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 3, voice: 0 });
    // Silence after is told once, and then nothing more.
    for _ in 0..25 {
        run.mic(0).await;
    }
    assert_eq!(run.seen().await, ToWindow::Levels { mic: 0, voice: 0 });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(run.seen.try_recv().is_err());
}

/// A session whose first connection opened, the window told it listens.
async fn listening(mock: &mut Mock, timing: Timing) -> (Run, Taken) {
    let mut run = run(mock, timing);
    run.mic(0).await;
    let mut first = mock.take().await;
    setup(&mut first).await;
    run.seen().await;
    run.seen().await;
    (run, first)
}

#[tokio::test]
async fn sonic_refusing_what_it_was_sent_ends_the_session_in_its_own_words() {
    let mut mock = mock(None).await;
    let (mut run, first) = listening(&mut mock, Timing::default()).await;
    // Refused, a connection is opened again once, with the talk so far.
    let said = "Timed out waiting for audio bytes or interactive content";
    first.refuse("validationException", said);
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    second.refuse("validationException", said);
    assert_eq!(run.seen().await, ToWindow::error("refused", said));
    assert_eq!(run.done.await.unwrap(), Outcome::Failed("refused".into()));
}

#[tokio::test]
async fn sonic_failing_on_its_side_ends_the_session_in_its_own_words() {
    let mut mock = mock(None).await;
    let (mut run, first) = listening(&mut mock, Timing::default()).await;
    let said = "An internal error occurred.";
    first.refuse("internalServerException", said);
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    second.refuse("modelStreamErrorException", said);
    assert_eq!(run.seen().await, ToWindow::error("failed", said));
}

#[tokio::test]
async fn an_answer_that_can_t_be_read_ends_the_session_as_unreadable() {
    let mut mock = mock(None).await;
    let (mut run, first) = listening(&mut mock, Timing::default()).await;
    first.garble();
    let mut second = mock.take().await;
    answer_background(&mut run, "").await;
    setup(&mut second).await;
    second.garble();
    assert_eq!(
        run.seen().await,
        ToWindow::error("unreadable", "an event that can't be read")
    );
    assert_eq!(
        run.done.await.unwrap(),
        Outcome::Failed("unreadable".into())
    );
}

#[tokio::test]
async fn a_second_start_is_passed_over_and_the_talk_goes_on() {
    let mut mock = mock(None).await;
    let (mut run, mut first) = listening(&mut mock, Timing::default()).await;
    run.window
        .send(FromWindow::Start(Box::new(start())))
        .unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::error("skipped", "a second start from this window")
    );
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Done.".into(),
            reply: false,
        })
        .unwrap();
    first.next_not_audio().await;
    assert_eq!(
        first.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Done."
    );
}

#[tokio::test(start_paused = true)]
async fn silence_goes_in_while_the_mic_sends_nothing() {
    const FRAME: Duration = Duration::from_millis(32);
    const TICK: Duration = Duration::from_millis(250);
    const STEP: Duration = Duration::from_secs(1);
    let mut mock = mock(None).await;
    let (run, mut first) = listening(&mut mock, Timing::default()).await;
    // The mic's last frame; what went in before it is not counted.
    let sent = tokio::time::Instant::now();
    run.mic(1).await;
    while first.next_audio().await[..2] != 1i16.to_le_bytes() {}
    let seen = tokio::time::Instant::now();
    // Nothing from the mic for a minute, then the mic back.
    for _ in 0..60 {
        tokio::time::advance(STEP).await;
        tokio::task::yield_now().await;
    }
    // The session starts a fresh stall timer when it processes 7, not
    // when Sonic gets it. While HTTP/2 drains the minute of old frames,
    // the paused clock could otherwise auto-advance into a second stall.
    // Tokio inhibits auto-advance during a blocking task (time::pause).
    // Bound the wait by the mock's usual five seconds, on the real clock.
    let (drained, wait) = std::sync::mpsc::channel();
    let mut hold = tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(5)));
    let back = tokio::time::Instant::now();
    run.mic(7).await;
    let mut silent = 0u32;
    let audio = loop {
        let audio = tokio::select! {
            audio = first.next_audio() => audio,
            _ = &mut hold => panic!("mic did not resume after {silent} silent frames"),
        };
        if audio.iter().any(|byte| *byte != 0) {
            break audio;
        }
        silent += 1;
    };
    let last = tokio::time::Instant::now();
    assert_eq!(&audio[..2], &7i16.to_le_bytes());
    // Sending, processing and observing 7 all share this instant.
    assert_eq!(last - back, Duration::ZERO);
    // Silence stands in for the mic from its last frame, a frame at a
    // time: never ahead of the clock, and never behind it by more than
    // the session's tick and a frame, once it has had the test's step to
    // catch up.
    let covered = FRAME * silent;
    assert!(covered <= last - sent, "{covered:?} of {:?}", last - sent);
    assert!(
        covered + STEP + TICK + FRAME >= back - seen,
        "{covered:?} of {:?}",
        back - seen
    );
    // Only what the mic sends goes in once it is back.
    drained.send(()).unwrap();
    let until = back + Duration::from_millis(100);
    match tokio::time::timeout_at(until, first.events.recv()).await {
        Err(_) => {}
        Ok(None) => panic!("stream closed after the mic resumed"),
        Ok(Some(event)) => panic!("unexpected {} after {:?}", kind(&event), back.elapsed()),
    }
    hold.await.unwrap().unwrap();
    // A stray silence frame still in transit at the deadline would
    // arrive before the next real frame on this same stream.
    run.mic(8).await;
    assert_eq!(&first.next_audio().await[..2], &8i16.to_le_bytes());
}

#[tokio::test]
async fn text_waits_until_the_speech_received_has_played() {
    let mut mock = mock(None).await;
    let mut run = run(&mock, Timing::default());
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    // Sonic makes a whole second of speech at once and ends its answer:
    // the speech has not played yet.
    let speech = vec![1i16; crate::audio::SPEAK_RATE as usize];
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(json!({"audioOutput": {"contentId": "a",
        "content": B64.encode(crate::audio::to_bytes(&speech))}}));
    taken.say(json!({"contentEnd": {"contentId": "a", "type": "AUDIO", "stopReason": "END_TURN"}}));
    let since = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Done.".into(),
            reply: false,
        })
        .unwrap();
    let start = taken.next_not_audio().await;
    assert!(since.elapsed() >= Duration::from_millis(900));
    assert_eq!(start["event"]["contentStart"]["interactive"], true);
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Done."
    );
    // Spoken over, what was left of the speech is dropped: text goes at once.
    taken.say(json!({"contentStart": {"contentId": "b", "type": "AUDIO", "role": "ASSISTANT"}}));
    taken.say(json!({"audioOutput": {"contentId": "b",
        "content": B64.encode(crate::audio::to_bytes(&speech))}}));
    taken.say(
        json!({"contentEnd": {"contentId": "b", "type": "AUDIO", "stopReason": "INTERRUPTED"}}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let since = tokio::time::Instant::now();
    run.window
        .send(FromWindow::Inject {
            text: "[agent] Again.".into(),
            reply: false,
        })
        .unwrap();
    taken.next_not_audio().await;
    taken.next_not_audio().await;
    taken.next_not_audio().await;
    assert!(since.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn sonic_reuses_http2_connection_across_switches() {
    let mut mock = mock(None).await;
    let timing = Timing {
        switch_after: Duration::from_secs(60),
        switch_by: Duration::from_secs(120),
        quiet: Duration::from_millis(50),
    };
    let (run, mut first) = listening(&mut mock, timing).await;
    // Wait until the first connection has consumed a mic frame.
    run.mic(0).await;
    first.next_audio().await;
    // Trigger an agent switch: the second stream reuses the warm HTTP/2 TCP
    // connection instead of opening a fresh socket.
    run.window
        .send(FromWindow::Name {
            name: "reviewer".into(),
            context: "<startup_context>Reviewing.</startup_context>".into(),
        })
        .unwrap();
    let mut second = mock.take().await;
    setup(&mut second).await;
    // Send a distinctive live marker frame and confirm it reaches the second stream.
    run.mic(77).await;
    loop {
        let samples = crate::audio::from_bytes(&second.next_audio().await);
        if samples[0] == 77 {
            break;
        }
    }
    assert_eq!(
        mock.accepts.load(Ordering::SeqCst),
        1,
        "expected HTTP/2 connection reuse across switches"
    );
    assert_eq!(mock.bad_signatures.load(Ordering::SeqCst), 0);
}

/// End-to-end synthetic Sonic latency from 48 kHz mic capture through the real
/// `devices.rs` processing thread, `Session`, and loopback HTTP/2 mock Sonic
/// back to resampled 48 kHz speaker output (or playback clear on barge-in).
/// `cargo test --release -p sonny-voice -- --ignored --nocapture synthetic_voice_latency`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn synthetic_voice_latency() {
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

    // 40 ms @ 48 kHz (1,920 samples) guarantees >= 1 full 32 ms (512-sample)
    // 16 kHz mic frame through Rubato + Sonora APM.
    let mic_chunk: Vec<f32> = (0..1920)
        .map(|n| 0.25 * (2.0 * std::f32::consts::PI * 300.0 * n as f32 / 48_000.0).sin())
        .collect();
    let reply_pcm: Vec<i16> = vec![4000i16; 960];
    let reply_b64 = B64.encode(crate::audio::to_bytes(&reply_pcm));

    // 1. Cold start: mic capture -> first speaker audio out.
    let mut cold = Vec::new();
    for i in 0..20usize {
        let mut mock = mock(None).await;
        let (link, dev) = SyntheticDevices::open(48_000, 48_000);
        let endpoint = Endpoint {
            base: url::Url::parse(&format!("http://127.0.0.1:{}", mock.port)).unwrap(),
            http: sonic::client().unwrap(),
            aws: Arc::new(Aws::fixed("us-east-1", "bedrock", keys())),
        };
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let (window, window_rx) = mpsc::unbounded_channel();
        let session = Session::new(
            start(),
            Arc::new(endpoint),
            Timing::default(),
            seen_tx,
            link,
            None,
        );
        let done = tokio::spawn(session.run(window_rx));
        assert_eq!(
            seen.recv().await,
            Some(ToWindow::State {
                state: State::Connecting
            })
        );
        // Stagger uniformly across a 10 ms phase window.
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        dev.stamp_pulled();
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        let mut taken = mock.take().await;
        setup(&mut taken).await;
        taken.next_audio().await;
        taken
            .say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
        taken.say(json!({"audioOutput": {"contentId": "a", "content": &reply_b64}}));
        wait_nonempty(&dev).await;
        cold.push(t0.elapsed());
        let _ = window.send(FromWindow::Stop);
        let _ = done.await;
    }
    report("sonic_cold_start_mic_to_speaker", cold);

    // 2. Steady-state turn + 3. Barge-in on an open Sonic session.
    let mut mock = mock(None).await;
    let (link, dev) = SyntheticDevices::open(48_000, 48_000);
    let endpoint = Endpoint {
        base: url::Url::parse(&format!("http://127.0.0.1:{}", mock.port)).unwrap(),
        http: sonic::client().unwrap(),
        aws: Arc::new(Aws::fixed("us-east-1", "bedrock", keys())),
    };
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let (window, window_rx) = mpsc::unbounded_channel();
    let timing = Timing {
        switch_after: Duration::from_secs(600),
        switch_by: Duration::from_secs(900),
        quiet: Duration::from_millis(1),
    };
    let session = Session::new(start(), Arc::new(endpoint), timing, seen_tx, link, None);
    let done = tokio::spawn(session.run(window_rx));
    let _ = seen.recv().await;
    dev.stamp_pulled();
    dev.push_mic(&mic_chunk);
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    taken.next_audio().await;
    taken.say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));

    let mut turns = Vec::new();
    for i in 0..30usize {
        dev.clear_playing();
        while taken.events.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        dev.stamp_pulled();
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        taken.next_audio().await;
        taken.say(json!({"audioOutput": {"contentId": "a", "content": &reply_b64}}));
        wait_nonempty(&dev).await;
        turns.push(t0.elapsed());
    }
    report("sonic_steady_mic_to_speaker", turns);

    let mut barge = Vec::new();
    for i in 0..30usize {
        dev.stamp_pulled();
        taken.say(json!({"audioOutput": {"contentId": "a", "content": &reply_b64}}));
        wait_nonempty(&dev).await;
        while taken.events.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        taken.next_audio().await;
        taken.say(json!({"textOutput": {"contentId": "x", "role": "ASSISTANT", "content": "{ \"interrupted\" : true }"}}));
        wait_empty(&dev).await;
        barge.push(t0.elapsed());
    }
    report("sonic_barge_in_mic_to_clear", barge);

    // 4. Agent switch over pooled HTTP/2: stream open + post-switch mic -> speaker.
    let mut switch_open = Vec::new();
    let mut switches = Vec::new();
    for i in 0..10usize {
        dev.clear_playing();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let t_open = std::time::Instant::now();
        window
            .send(FromWindow::Name {
                name: format!("reviewer-{i}"),
                context: "<startup_context>Reviewing.</startup_context>".into(),
            })
            .unwrap();
        let mut next_taken = mock.take().await;
        switch_open.push(t_open.elapsed());
        setup(&mut next_taken).await;
        while next_taken.events.try_recv().is_ok() {}
        tokio::time::sleep(Duration::from_millis((i % 10) as u64 + 1)).await;
        dev.stamp_pulled();
        let t0 = std::time::Instant::now();
        dev.push_mic(&mic_chunk);
        next_taken.next_audio().await;
        next_taken
            .say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
        next_taken.say(json!({"audioOutput": {"contentId": "a", "content": &reply_b64}}));
        wait_nonempty(&dev).await;
        switches.push(t0.elapsed());
        next_taken.say(
            json!({"contentEnd": {"contentId": "a", "type": "AUDIO", "stopReason": "END_TURN"}}),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        taken = next_taken;
    }
    let _ = taken;
    report("sonic_switch_stream_open", switch_open);
    report("sonic_switch_mic_to_speaker", switches);
    println!(
        "sonic_switch_tcp_accepts: {} (across 11 streams)",
        mock.accepts.load(Ordering::SeqCst)
    );
    let _ = window.send(FromWindow::Stop);
    let _ = done.await;
}

#[tokio::test]
async fn a_reading_and_the_voice_never_talk_at_once_and_the_person_speaking_stops_it() {
    use crate::frames::Reading;
    use crate::listen_tests::Say;
    let mut mock = mock(None).await;
    let mut polly = crate::listen_tests::mock(None).await;
    let mut run = run_reading(&mock, Timing::default(), start(), Some(polly.endpoint()));
    run.mic(0).await;
    let mut taken = mock.take().await;
    setup(&mut taken).await;
    run.seen().await;
    run.seen().await;
    let reading = |id: &str, state| ToWindow::Reading {
        id: id.into(),
        state,
    };
    // The voice talking: a reading drops its speech still to play.
    let speech: Vec<i16> = (0..2400).map(|n| (n % 100) as i16).collect();
    let say_speech = |taken: &Taken| {
        taken
            .say(json!({"contentStart": {"contentId": "a", "type": "AUDIO", "role": "ASSISTANT"}}));
        taken.say(json!({"audioOutput": {"contentId": "a",
            "content": B64.encode(crate::audio::to_bytes(&speech))}}));
        taken.say(
            json!({"contentEnd": {"contentId": "a", "type": "AUDIO", "stopReason": "END_TURN"}}),
        );
    };
    say_speech(&taken);
    assert_eq!(run.heard_by_audio().await, ToAudio::Speak(speech.clone()));
    let read = |id: &str| FromWindow::Read {
        id: id.into(),
        text: "Hello there.".into(),
    };
    run.window.send(read("1")).unwrap();
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    let mut stream = polly.take().await;
    assert_eq!(stream.texts().await, ["Hello there."]);
    // While it plays, the voice's speech is not played and the window's
    // words for it wait.
    stream.say(Say::Audio(vec![3000; 8_000]));
    assert!(matches!(run.heard_by_audio().await, ToAudio::Speak(_)));
    while run.seen().await != reading("1", Reading::Started) {}
    let inject = FromWindow::Inject {
        text: "[agent] Done.".into(),
        reply: true,
    };
    run.window.send(inject).unwrap();
    say_speech(&taken);
    tokio::time::sleep(Duration::from_millis(150)).await;
    while let Ok(event) = taken.events.try_recv() {
        assert!(event["event"].get("audioInput").is_some(), "{event}");
    }
    stream.say(Say::Closed);
    while let Ok(played) = run.audio.from.try_recv() {
        assert_ne!(played, ToAudio::Speak(speech.clone()));
    }
    // Once it has played, they go.
    assert_eq!(run.seen().await, reading("1", Reading::Ended));
    taken.next_not_audio().await;
    assert_eq!(
        taken.next_not_audio().await["event"]["textInput"]["content"],
        "[agent] Done."
    );
    // The person speaking stops a reading, the speech not yet played
    // dropped.
    run.window.send(read("2")).unwrap();
    let mut stream = polly.take().await;
    stream.texts().await;
    stream.say(Say::Audio(vec![3000; 160_000]));
    while run.seen().await != reading("2", Reading::Started) {}
    while let Ok(played) = run.audio.from.try_recv() {
        assert!(matches!(played, ToAudio::Speak(_) | ToAudio::Flush));
    }
    user_final(&taken, "u");
    assert_eq!(run.heard_by_audio().await, ToAudio::Flush);
    assert_eq!(run.seen().await, reading("2", Reading::Stopped));
}

#[tokio::test]
async fn a_read_from_a_window_that_set_no_listen_is_passed_over() {
    let mut mock = mock(None).await;
    let (mut run, _first) = listening(&mut mock, Timing::default()).await;
    let read = FromWindow::Read {
        id: "1".into(),
        text: "Hello.".into(),
    };
    run.window.send(read).unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::error("skipped", "a read from a window that set no listen")
    );
}
