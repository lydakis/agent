//! Reading aloud against a stand-in Polly: an HTTP/2 server that speaks the
//! event-stream protocol, checks every event's signature in its chain, and
//! answers each stream as a test scripts it.
use crate::audio::{AudioEnd, AudioLink, FromAudio, ToAudio};
use crate::eventstream::{self, Decoder, Value as Header};
use crate::frames::{FromWindow, Reading, ToWindow};
use crate::listen::{self, Reader};
use crate::polly::{self, Endpoint, PIECE_CHARS};
use crate::session::Outcome;
use agent_client::aws::{Aws, Keys};
use bytes::Bytes;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc;

fn keys() -> Keys {
    Keys::new(
        "AKIDEXAMPLE".into(),
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        None,
    )
}

/// What a stream sent up.
#[derive(Debug, PartialEq)]
pub enum Up {
    Text(String),
    Close,
}

/// What the stand-in says down a stream.
pub enum Say {
    Audio(Vec<i16>),
    Closed,
    Exception(&'static str),
    /// The response ends with no close.
    Ended,
}

/// One stream the stand-in took.
pub struct Taken {
    pub headers: http::HeaderMap,
    path: String,
    up: mpsc::UnboundedReceiver<Up>,
    say: mpsc::UnboundedSender<Say>,
    /// The stream's response is gone: the client let go of it.
    gone: Arc<AtomicUsize>,
}

impl Taken {
    pub async fn next(&mut self) -> Up {
        tokio::time::timeout(Duration::from_secs(5), self.up.recv())
            .await
            .expect("an event in time")
            .expect("the stream still open")
    }

    /// Every piece of text until the stream is closed.
    pub async fn texts(&mut self) -> Vec<String> {
        let mut texts = Vec::new();
        loop {
            match self.next().await {
                Up::Text(text) => texts.push(text),
                Up::Close => return texts,
            }
        }
    }

    pub fn say(&self, say: Say) {
        let _ = self.say.send(say);
    }

    /// The whole of a short reading: its speech, then the end.
    pub async fn speak(&mut self, samples: usize) -> Vec<String> {
        let texts = self.texts().await;
        self.say(Say::Audio(vec![3000; samples]));
        self.say(Say::Closed);
        texts
    }
}

pub struct Mock {
    port: u16,
    taken: mpsc::UnboundedReceiver<Taken>,
    bad_signatures: Arc<AtomicUsize>,
}

impl Mock {
    pub async fn take(&mut self) -> Taken {
        tokio::time::timeout(Duration::from_secs(5), self.taken.recv())
            .await
            .expect("a stream in time")
            .unwrap()
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            base: url::Url::parse(&format!("http://127.0.0.1:{}", self.port)).unwrap(),
            http: crate::sonic::client().unwrap(),
            aws: Arc::new(Aws::fixed("us-east-1", "polly", keys())),
            send_for: Duration::from_secs(9 * 60),
        }
    }
}

/// A stand-in Polly. `refuse` answers every request with that status and
/// error type instead.
pub async fn mock(refuse: Option<(u16, &'static str)>) -> Mock {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (taken_tx, taken) = mpsc::unbounded_channel();
    let bad_signatures = Arc::new(AtomicUsize::new(0));
    let bad = Arc::clone(&bad_signatures);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let taken_tx = taken_tx.clone();
            let bad = Arc::clone(&bad);
            tokio::spawn(async move {
                let mut h2 = h2::server::handshake(socket).await.unwrap();
                while let Some(Ok((request, mut respond))) = h2.accept().await {
                    if let Some((status, kind)) = refuse {
                        let response = http::Response::builder()
                            .status(status)
                            .header("x-amzn-errortype", kind)
                            .body(())
                            .unwrap();
                        let mut send = respond.send_response(response, false).unwrap();
                        let said = json!({"message": format!("{kind} in Polly's words")});
                        let _ = send.send_data(Bytes::from(said.to_string()), true);
                        continue;
                    }
                    let (up_tx, up) = mpsc::unbounded_channel();
                    let (say, said) = mpsc::unbounded_channel();
                    let gone = Arc::new(AtomicUsize::new(0));
                    let auth = request.headers()["authorization"].to_str().unwrap();
                    let seed = auth.rsplit("Signature=").next().unwrap().to_owned();
                    let _ = taken_tx.send(Taken {
                        headers: request.headers().clone(),
                        path: request.uri().path().to_owned(),
                        up,
                        say,
                        gone: Arc::clone(&gone),
                    });
                    tokio::spawn(read_up(request.into_body(), seed, up_tx, Arc::clone(&bad)));
                    let response = http::Response::builder().status(200).body(()).unwrap();
                    let send = respond.send_response(response, false).unwrap();
                    tokio::spawn(say_down(send, said, gone));
                }
            });
        }
    });
    Mock {
        port,
        taken,
        bad_signatures,
    }
}

/// Reads a stream's events, checking each signature in its chain.
async fn read_up(
    mut body: h2::RecvStream,
    mut prior: String,
    up: mpsc::UnboundedSender<Up>,
    bad: Arc<AtomicUsize>,
) {
    let aws = Aws::fixed("us-east-1", "polly", keys());
    let mut decoder = Decoder::default();
    while let Some(Ok(bytes)) = body.data().await {
        let _ = body.flow_control().release_capacity(bytes.len());
        decoder.push(&bytes);
        while let Ok(Some(outer)) = decoder.next() {
            let Some(Header::Timestamp(ms)) = outer.header(":date").cloned() else {
                bad.fetch_add(1, Ordering::SeqCst);
                continue;
            };
            let date = eventstream::encode_headers(&[(":date".into(), Header::Timestamp(ms))]);
            let at = UNIX_EPOCH + Duration::from_millis(ms as u64);
            let want = aws.sign_event(&keys(), at, &prior, &date, &outer.payload);
            let got = match outer.header(":chunk-signature") {
                Some(Header::Bytes(bytes)) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
                _ => String::new(),
            };
            if got != want {
                bad.fetch_add(1, Ordering::SeqCst);
            }
            prior = want;
            if outer.payload.is_empty() {
                continue;
            }
            let mut inner = Decoder::default();
            inner.push(&outer.payload);
            let inner = inner.next().unwrap().unwrap();
            assert_eq!(inner.text(":message-type"), Some("event"));
            assert_eq!(inner.text(":content-type"), Some("application/json"));
            let payload: Value = serde_json::from_slice(&inner.payload).unwrap();
            let event = match inner.text(":event-type") {
                Some("TextEvent") => {
                    assert_eq!(payload["TextType"], "text");
                    Up::Text(payload["Text"].as_str().unwrap().to_owned())
                }
                Some("CloseStreamEvent") => Up::Close,
                other => panic!("an event Polly doesn't take: {other:?}"),
            };
            let _ = up.send(event);
        }
    }
}

async fn say_down(
    mut send: h2::SendStream<Bytes>,
    mut said: mpsc::UnboundedReceiver<Say>,
    gone: Arc<AtomicUsize>,
) {
    let headers = |kind: &str, name: &str, value: &str, content: &str| {
        vec![
            (":message-type".to_owned(), Header::String(kind.into())),
            (name.to_owned(), Header::String(value.into())),
            (":content-type".to_owned(), Header::String(content.into())),
        ]
    };
    loop {
        let say = tokio::select! {
            say = said.recv() => say,
            // The client let go: the stream is reset.
            _ = std::future::poll_fn(|cx| send.poll_reset(cx)) => {
                gone.fetch_add(1, Ordering::SeqCst);
                return;
            }
        };
        let Some(say) = say else { return };
        let (message, last) = match say {
            Say::Audio(samples) => (
                eventstream::Message {
                    headers: headers(
                        "event",
                        ":event-type",
                        "AudioEvent",
                        "application/octet-stream",
                    ),
                    payload: crate::audio::to_bytes(&samples),
                },
                false,
            ),
            Say::Closed => (
                eventstream::Message {
                    headers: headers(
                        "event",
                        ":event-type",
                        "StreamClosedEvent",
                        "application/json",
                    ),
                    payload: br#"{"RequestCharacters":12}"#.to_vec(),
                },
                true,
            ),
            Say::Exception(kind) => (
                eventstream::Message {
                    headers: headers("exception", ":exception-type", kind, "application/json"),
                    payload: json!({"message": format!("{kind} in Polly's words")})
                        .to_string()
                        .into_bytes(),
                },
                true,
            ),
            Say::Ended => {
                let _ = send.send_data(Bytes::new(), true);
                return;
            }
        };
        if send.send_data(Bytes::from(message.encode()), last).is_err() || last {
            return;
        }
    }
}

struct Run {
    window: mpsc::UnboundedSender<FromWindow>,
    seen: mpsc::UnboundedReceiver<ToWindow>,
    audio: AudioEnd,
    done: tokio::task::JoinHandle<Outcome>,
    /// The meter's levels, which [`Run::seen`] passes over.
    levels: Vec<u8>,
}

impl Run {
    async fn seen(&mut self) -> ToWindow {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), self.seen.recv())
                .await
                .expect("a frame in time")
                .expect("the session still running");
            match frame {
                ToWindow::Levels { mic, voice } => {
                    assert_eq!(mic, 0);
                    self.levels.push(voice);
                }
                frame => return frame,
            }
        }
    }

    /// The speech played, until a flush or the reading `id` ends.
    async fn played(&mut self) -> ToAudio {
        tokio::time::timeout(Duration::from_secs(5), self.audio.from.recv())
            .await
            .expect("audio in time")
            .unwrap()
    }

    fn read(&self, id: &str, text: &str) {
        let read = FromWindow::Read {
            id: id.into(),
            text: text.into(),
        };
        self.window.send(read).unwrap();
    }
}

fn reading(id: &str, state: Reading) -> ToWindow {
    ToWindow::Reading {
        id: id.into(),
        state,
    }
}

/// A session with no voice model, reading through `endpoint`.
fn run(endpoint: Endpoint) -> Run {
    let (link, audio): (AudioLink, AudioEnd) = AudioLink::pair(64);
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let (window, window_rx) = mpsc::unbounded_channel();
    let reader = Reader::new(
        Arc::new(endpoint),
        "Matthew".into(),
        seen_tx.clone(),
        link.to.clone(),
    );
    let done = tokio::spawn(listen::run(reader, link, seen_tx, window_rx));
    Run {
        window,
        seen,
        audio,
        done,
        levels: Vec::new(),
    }
}

#[tokio::test]
async fn readings_play_in_turn_and_the_window_is_told_as_each_starts_and_ends() {
    let mut mock = mock(None).await;
    let mut run = run(mock.endpoint());
    run.read("1", "Hello there.");
    run.read("2", "And again.");
    let mut first = mock.take().await;
    assert_eq!(first.path, "/v1/synthesisStream");
    for (name, value) in [
        ("content-type", "application/vnd.amazon.eventstream"),
        ("x-amzn-engine", "generative"),
        ("x-amzn-outputformat", "pcm"),
        ("x-amzn-samplerate", "16000"),
        ("x-amzn-voiceid", "Matthew"),
    ] {
        assert_eq!(first.headers[name], value, "{name}");
    }
    // The second waits until the speech for the first has all come.
    assert_eq!(first.texts().await, ["Hello there."]);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(mock.taken.try_recv().is_err());
    // A third of a second of speech, at 16 kHz: played at 24 kHz.
    first.say(Say::Audio(vec![3000; 5_333]));
    first.say(Say::Closed);
    let mut second = mock.take().await;
    assert_eq!(second.speak(1_600).await, ["And again."]);
    assert_eq!(run.seen().await, reading("1", Reading::Started));
    assert_eq!(run.seen().await, reading("1", Reading::Ended));
    assert_eq!(run.seen().await, reading("2", Reading::Started));
    assert_eq!(run.seen().await, reading("2", Reading::Ended));
    let mut played = 0;
    while let Ok(ToAudio::Speak(samples)) = run.audio.from.try_recv() {
        played += samples.len();
    }
    // Each reading's speech, at 24 kHz, and the silence after it.
    let tail = 2 * (polly::RATE as usize * 30 / 1000) * 3 / 2;
    assert!(
        played.abs_diff((5_333 + 1_600) * 3 / 2 + tail) < 1_000,
        "{played}"
    );
    // The meter showed the speech as it played, then fell quiet.
    tokio::time::sleep(Duration::from_millis(300)).await;
    run.window.send(FromWindow::Stop).unwrap();
    while !matches!(run.seen().await, ToWindow::Ended { .. }) {}
    assert!(
        run.levels.iter().any(|&voice| voice > 0),
        "{:?}",
        run.levels
    );
    assert_eq!(run.levels.last(), Some(&0));
    assert_eq!(mock.bad_signatures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_long_reading_goes_in_pieces_and_on_a_new_stream_past_a_stream_s_time() {
    let text = format!(
        "{}\n\n{}. {}",
        "a".repeat(2_500),
        "b".repeat(2_500),
        "c ".repeat(1_000)
    );
    // All in one stream, in pieces Polly takes.
    let mut mock = mock(None).await;
    let mut run = run(mock.endpoint());
    run.read("1", &text);
    let mut taken = mock.take().await;
    let texts = taken.speak(160).await;
    assert_eq!(texts.len(), 3);
    assert!(
        texts
            .iter()
            .all(|piece| piece.chars().count() <= PIECE_CHARS)
    );
    assert_eq!(texts.concat(), text);
    assert_eq!(run.seen().await, reading("1", Reading::Started));
    assert_eq!(run.seen().await, reading("1", Reading::Ended));
    // A stream past its time takes no more: each piece on a stream of its
    // own, the reading one.
    let mut endpoint = mock.endpoint();
    endpoint.send_for = Duration::ZERO;
    let mut run = super::listen_tests::run(endpoint);
    run.read("2", &text);
    let mut sent = Vec::new();
    for _ in 0..3 {
        let mut taken = mock.take().await;
        sent.extend(taken.speak(160).await);
    }
    assert_eq!(sent, texts);
    assert_eq!(run.seen().await, reading("2", Reading::Started));
    assert_eq!(run.seen().await, reading("2", Reading::Ended));
    assert!(mock.taken.try_recv().is_err());
}

#[tokio::test]
async fn stopping_drops_the_speech_not_yet_played_and_every_reading_waiting() {
    let mut mock = mock(None).await;
    let mut run = run(mock.endpoint());
    run.read("1", "A long answer.");
    run.read("2", "Next.");
    let mut taken = mock.take().await;
    taken.texts().await;
    // Ten seconds of speech, still coming.
    taken.say(Say::Audio(vec![3000; 160_000]));
    assert!(matches!(run.played().await, ToAudio::Speak(_)));
    assert_eq!(run.seen().await, reading("1", Reading::Started));
    run.window.send(FromWindow::StopReading).unwrap();
    assert_eq!(run.played().await, ToAudio::Flush);
    assert_eq!(run.seen().await, reading("1", Reading::Stopped));
    assert_eq!(run.seen().await, reading("2", Reading::Stopped));
    // Its stream is let go, and the one waiting is never asked for.
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while taken.gone.load(Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < until, "the stream was kept");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(mock.taken.try_recv().is_err());
    // A reading after goes as any other.
    run.read("3", "Again.");
    mock.take().await.speak(160).await;
    assert_eq!(run.seen().await, reading("3", Reading::Started));
    assert_eq!(run.seen().await, reading("3", Reading::Ended));
}

#[tokio::test]
async fn polly_s_refusals_are_told_by_their_type_and_the_next_reading_goes_on() {
    for (status, kind, code) in [
        (403, "AccessDeniedException", "polly_denied"),
        (400, "ValidationException", "polly_unavailable"),
        (400, "ThrottlingException", "polly_throttled"),
        (500, "ServiceFailureException", "polly_failed"),
    ] {
        let mock = mock(Some((status, kind))).await;
        let mut run = run(mock.endpoint());
        run.read("1", "Hello.");
        run.read("2", "Hello.");
        for id in ["1", "2"] {
            assert_eq!(
                run.seen().await,
                ToWindow::error(code, format!("{kind} in Polly's words"))
            );
            assert_eq!(run.seen().await, reading(id, Reading::Failed));
        }
    }
    // An exception on a stream: what it said plays, then it fails.
    for (kind, code) in [
        ("ServiceFailureException", "polly_failed"),
        ("ThrottlingException", "polly_throttled"),
        ("ServiceQuotaExceededException", "polly_failed"),
    ] {
        let mut mock = mock(None).await;
        let mut run = run(mock.endpoint());
        run.read("1", "Hello.");
        let mut taken = mock.take().await;
        taken.texts().await;
        taken.say(Say::Audio(vec![3000; 1_600]));
        taken.say(Say::Exception(kind));
        assert_eq!(run.seen().await, reading("1", Reading::Started));
        assert_eq!(
            run.seen().await,
            ToWindow::error(code, format!("{kind} in Polly's words"))
        );
        assert_eq!(run.seen().await, reading("1", Reading::Failed));
    }
    // A stream that ends with no close: what it said plays, then it fails.
    let mut mock = mock(None).await;
    let mut run = run(mock.endpoint());
    run.read("1", "Hello.");
    let mut taken = mock.take().await;
    taken.texts().await;
    taken.say(Say::Audio(vec![3000; 1_600]));
    taken.say(Say::Ended);
    assert_eq!(run.seen().await, reading("1", Reading::Started));
    assert_eq!(
        run.seen().await,
        ToWindow::error(
            "polly_failed",
            "Polly's stream ended before Polly closed it"
        )
    );
    assert_eq!(run.seen().await, reading("1", Reading::Failed));
}

/// An endpoint nothing is asked of.
fn nowhere() -> Endpoint {
    Endpoint {
        base: url::Url::parse("http://127.0.0.1:9").unwrap(),
        http: crate::sonic::client().unwrap(),
        aws: Arc::new(Aws::fixed("us-east-1", "polly", keys())),
        send_for: Duration::ZERO,
    }
}

#[tokio::test(start_paused = true)]
async fn with_no_voice_model_nothing_waits_on_a_mic() {
    let mut run = run(nowhere());
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(!run.done.is_finished());
    // What only a voice model takes is passed over.
    run.window.send(FromWindow::Typed).unwrap();
    run.window.send(FromWindow::Mute { on: true }).unwrap();
    run.window.send(FromWindow::Stop).unwrap();
    assert_eq!(
        run.seen().await,
        ToWindow::Ended {
            reason: crate::frames::Ended::Stopped,
            to: None
        }
    );
    assert_eq!(run.done.await.unwrap(), Outcome::Stopped);
    // The audio half's own failure ends it with its code.
    let mut run = super::listen_tests::run(nowhere());
    let lost = FromAudio::DeviceError("no_speaker", "gone".into());
    run.audio.to.send(lost).await.unwrap();
    assert_eq!(run.seen().await, ToWindow::error("no_speaker", "gone"));
}
