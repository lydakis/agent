//! Deterministic raw wire-byte benchmark for `sonny-voice`.
//!
//! Runs `voice`'s real GPT-Live WebSocket client (`live`) and Amazon Nova Sonic
//! HTTP/2 bidirectional event-stream client (`sonic` / `session`) against local
//! mock servers behind a byte-transparent raw TCP proxy (`AtomicU64` tx/rx).
//!
//! Prints one JSON object to stdout:
//! `{"voice_live_ws":{"tx_bytes":...,"rx_bytes":...,"total_bytes":...,"wall_ms":...},"voice_sonic_h2":{...}}`

#[allow(dead_code, unused_imports)]
#[path = "../src/audio.rs"]
mod audio;
#[allow(dead_code, unused_imports)]
#[path = "../src/devices.rs"]
mod devices;
#[allow(dead_code, unused_imports)]
#[path = "../src/events.rs"]
mod events;
#[allow(dead_code, unused_imports)]
#[path = "../src/eventstream.rs"]
mod eventstream;
#[allow(dead_code, unused_imports)]
#[path = "../src/frames.rs"]
mod frames;
#[allow(dead_code, unused_imports)]
#[path = "../src/levels.rs"]
mod levels;
#[allow(dead_code, unused_imports)]
#[path = "../src/live.rs"]
mod live;
#[allow(dead_code, unused_imports)]
#[path = "../src/lock.rs"]
mod lock;
#[allow(dead_code, unused_imports)]
#[path = "../src/log.rs"]
mod log;
#[allow(dead_code, unused_imports)]
#[path = "../src/session.rs"]
mod session;
#[allow(dead_code, unused_imports)]
#[path = "../src/sonic.rs"]
mod sonic;

use agent_client::aws::{Aws, Keys};
use audio::{AudioEnd, AudioLink, FromAudio, MIC_FRAME, MIC_RATE, SPEAK_RATE, ToAudio};
use base64::Engine;
use bytes::Bytes;
use eventstream::{Decoder, Value as Header};
use frames::{FromWindow, Silence, Start, State, ToWindow, Tool};
use futures_util::{SinkExt, StreamExt};
use live::{Endpoint as LiveEndpoint, Live};
use serde_json::{Value, json};
use session::{Session, Timing};
use sonic::Endpoint as SonicEndpoint;
use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const PROXY_BUF: usize = 65_536;

/// Realistic startup context (~2 KiB) representing an active coding session.
const BENCH_CONTEXT: &str = "<startup_context>\n\
User:\n\
Check why the provider streaming latency regressed after the connection-pool change \
in src/provider.rs and verify whether the daemon socket replay still stays bounded.\n\
Assistant:\n\
I inspected src/provider.rs and src/server/hub.rs. The connection pool now keeps idle \
HTTP/2 streams warm per provider instance, and the follower replay cursor advances in \
fixed 64 KiB pages without holding the storage lock across async awaits. Running the \
focused regression tests for provider pacing, SSE framing, and slow-consumer backoff.\n\
User:\n\
Also summarize the remaining items in docs/NEXT.md for the voice and link benchmarks \
so we can compare wire bytes before and after compression.\n\
Assistant:\n\
Noted. I checked voice/src/live.rs and voice/src/session.rs: GPT-Live resamples 16 kHz \
mic frames to 24 kHz PCM16 base64 JSON events over WebSocket, while Nova Sonic streams \
16 kHz PCM16 base64 JSON chunks inside SigV4-signed AWS event-stream frames over HTTP/2. \
Ready to report test results once the suite finishes.\n\
</startup_context>";

/// Byte-transparent TCP proxy counting raw bytes in both directions.
struct RawTcpProxy {
    port: u16,
    tx: Arc<AtomicU64>,
    rx: Arc<AtomicU64>,
}

impl RawTcpProxy {
    async fn start(upstream_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tx = Arc::new(AtomicU64::new(0));
        let rx = Arc::new(AtomicU64::new(0));
        let tx_bg = Arc::clone(&tx);
        let rx_bg = Arc::clone(&rx);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(upstream) = TcpStream::connect(("127.0.0.1", upstream_port)).await else {
                    continue;
                };
                let tx_c = Arc::clone(&tx_bg);
                let rx_c = Arc::clone(&rx_bg);
                tokio::spawn(async move {
                    let (mut cr, mut cw) = client.into_split();
                    let (mut ur, mut uw) = upstream.into_split();
                    let c2u = tokio::spawn(async move {
                        let mut buf = vec![0u8; PROXY_BUF];
                        loop {
                            match cr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    tx_c.fetch_add(n as u64, Ordering::Relaxed);
                                    if uw.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        let _ = uw.shutdown().await;
                    });
                    let u2c = tokio::spawn(async move {
                        let mut buf = vec![0u8; PROXY_BUF];
                        loop {
                            match ur.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    rx_c.fetch_add(n as u64, Ordering::Relaxed);
                                    if cw.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        let _ = cw.shutdown().await;
                    });
                    let _ = tokio::join!(c2u, u2c);
                });
            }
        });
        Self { port, tx, rx }
    }

    fn counts(&self) -> (u64, u64) {
        (
            self.tx.load(Ordering::SeqCst),
            self.rx.load(Ordering::SeqCst),
        )
    }
}

/// Deterministic 3-second synthetic mic fixture at 16 kHz:
/// - 0.0..1.0 s: voiced synthetic speech (harmonics + syllable envelope + noise)
/// - 1.0..2.0 s: silence (0 PCM)
/// - 2.0..3.0 s: second voiced synthetic speech utterance
fn mic_fixture() -> Vec<Vec<i16>> {
    let total_frames = 3 * (MIC_RATE as usize) / MIC_FRAME;
    let third = total_frames / 3;
    let mut frames = Vec::with_capacity(total_frames);
    let mut rng: u64 = 0x5eed_cafe_1234_5678;
    let next_noise = |state: &mut u64| -> f64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let bits = ((*state >> 33) as i32) - (1 << 30);
        f64::from(bits) / f64::from(1 << 30)
    };
    for frame_idx in 0..total_frames {
        let mut frame = vec![0i16; MIC_FRAME];
        let is_silence = (third..2 * third).contains(&frame_idx);
        if !is_silence {
            let f0 = if frame_idx < third { 148.0 } else { 184.0 };
            for (j, slot) in frame.iter_mut().enumerate() {
                let sample_idx = frame_idx * MIC_FRAME + j;
                let t = sample_idx as f64 / f64::from(MIC_RATE);
                let env = 0.35 + 0.65 * (0.5 + 0.5 * (TAU * 4.2 * t).sin());
                let voiced = 0.50 * (TAU * f0 * t).sin()
                    + 0.25 * (TAU * 2.0 * f0 * t + 0.4).sin()
                    + 0.14 * (TAU * 3.0 * f0 * t + 1.1).sin()
                    + 0.07 * (TAU * 5.0 * f0 * t + 0.7).sin()
                    + 0.04 * next_noise(&mut rng);
                let val = (voiced * env * 11_000.0).clamp(-32_767.0, 32_767.0);
                *slot = val as i16;
            }
        }
        frames.push(frame);
    }
    frames
}

/// Deterministic 1.5-second synthetic speaker reply at `sample_rate` Hz.
fn reply_pcm16(sample_rate: u32) -> Vec<i16> {
    let total = (sample_rate as usize * 3) / 2;
    let mut out = Vec::with_capacity(total);
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 0..total {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let noise = (f64::from(((rng >> 33) as i32) - (1 << 30))) / f64::from(1 << 30);
        let t = i as f64 / f64::from(sample_rate);
        let env = 0.40 + 0.60 * (0.5 + 0.5 * (TAU * 3.6 * t).sin());
        let wave = 0.52 * (TAU * 212.0 * t).sin()
            + 0.26 * (TAU * 424.0 * t + 0.3).sin()
            + 0.12 * (TAU * 636.0 * t + 0.9).sin()
            + 0.06 * (TAU * 1060.0 * t + 1.7).sin()
            + 0.04 * noise;
        out.push((wave * env * 10_500.0).clamp(-32_767.0, 32_767.0) as i16);
    }
    out
}

/// G.711 u-law encoder for future-proofing if GPT-Live switches to `audio/pcmu`.
fn encode_ulaw(samples: &[i16]) -> Vec<u8> {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;
    let mut out = Vec::with_capacity(samples.len());
    for &sample in samples {
        let mut pcm = i32::from(sample);
        let sign = if pcm < 0 {
            pcm = -pcm;
            0x80u8
        } else {
            0x00u8
        };
        if pcm > CLIP {
            pcm = CLIP;
        }
        pcm += BIAS;
        let mut exp = 7u8;
        let mut mask = 0x4000;
        while exp > 0 && (pcm & mask) == 0 {
            exp -= 1;
            mask >>= 1;
        }
        let mantissa = ((pcm >> (exp + 3)) & 0x0f) as u8;
        out.push(!(sign | (exp << 4) | mantissa));
    }
    out
}

/// G.711 A-law encoder for future-proofing if GPT-Live switches to `audio/pcma`.
fn encode_alaw(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len());
    for &sample in samples {
        let mut pcm = i32::from(sample);
        let sign = if pcm < 0 {
            pcm = (-pcm).min(32_767);
            0x00u8
        } else {
            0x80u8
        };
        let encoded = if pcm >= 256 {
            let mut exp = 7u8;
            let mut mask = 0x4000;
            while exp > 1 && (pcm & mask) == 0 {
                exp -= 1;
                mask >>= 1;
            }
            let mantissa = ((pcm >> (exp + 3)) & 0x0f) as u8;
            sign | (exp << 4) | mantissa
        } else {
            sign | ((pcm >> 4) as u8)
        };
        out.push(encoded ^ 0x55);
    }
    out
}

// ---- GPT-Live WebSocket benchmark ----

struct LiveTaken {
    events: mpsc::UnboundedReceiver<Value>,
    say: mpsc::UnboundedSender<Value>,
}

async fn mock_live() -> (u16, mpsc::UnboundedReceiver<LiveTaken>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (taken_tx, taken) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let taken_tx = taken_tx.clone();
            tokio::spawn(async move {
                #[allow(clippy::result_large_err)]
                let check = |_req: &Request, resp: Response| Ok(resp);
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await else {
                    return;
                };
                let (mut up, mut down) = ws.split();
                let (events_tx, events) = mpsc::unbounded_channel();
                let (say, mut said) = mpsc::unbounded_channel::<Value>();
                let _ = taken_tx.send(LiveTaken { events, say });
                tokio::spawn(async move {
                    while let Some(event) = said.recv().await {
                        let text = match event {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        if up.send(Message::text(text)).await.is_err() {
                            return;
                        }
                    }
                });
                while let Some(Ok(message)) = down.next().await {
                    if let Message::Text(text) = message
                        && let Ok(val) = serde_json::from_str::<Value>(text.as_str())
                    {
                        let _ = events_tx.send(val);
                    }
                }
            });
        }
    });
    (port, taken)
}

async fn bench_voice_live(mic: &[Vec<i16>]) -> Value {
    let started_at = Instant::now();
    let (mock_port, mut taken_rx) = mock_live().await;
    let proxy = RawTcpProxy::start(mock_port).await;

    let start = Start {
        protocol: 1,
        model: "openai/gpt-live-1.1".into(),
        region: None,
        voice: "marin".into(),
        silence: Silence::Medium,
        name: Some("lead".into()),
        microphone: None,
        speaker: None,
        instructions: "You are the voice of the coding agent in this window. Keep answers crisp."
            .into(),
        tools: vec![],
        audio: json!("local"),
        context: BENCH_CONTEXT.into(),
    };
    let url = url::Url::parse(&format!("ws://127.0.0.1:{}/v1/live/sessions", proxy.port)).unwrap();
    let endpoint = LiveEndpoint::at(url, "sk-nbr-bench".into()).unwrap();
    let (link, mut audio): (AudioLink, AudioEnd) = AudioLink::pair(64);
    let (seen_tx, mut seen) = mpsc::unbounded_channel::<ToWindow>();
    let (window, window_rx) = mpsc::unbounded_channel::<FromWindow>();
    let live = Live::new(
        start,
        "gpt-live-1.1".into(),
        Arc::new(endpoint),
        seen_tx,
        link,
    );
    let done = tokio::spawn(live.run(window_rx));

    // Wait for Connecting, then send first mic frame to trigger connect.
    let state = tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .expect("live connecting")
        .expect("window open");
    assert_eq!(
        state,
        ToWindow::State {
            state: State::Connecting
        }
    );
    audio.to.send(FromAudio::Mic(mic[0].clone())).await.unwrap();

    let mut session = tokio::time::timeout(Duration::from_secs(5), taken_rx.recv())
        .await
        .expect("live mock accept")
        .expect("live taken");
    let hello = tokio::time::timeout(Duration::from_secs(5), session.events.recv())
        .await
        .expect("session.start")
        .expect("events open");
    assert_eq!(hello["type"], "session.start");

    // Inspect requested audio format so mock works even if an NBR PR changes rate or codec.
    let fmt = &hello["session"]["audio"]["format"];
    let fmt_type = fmt["type"].as_str().unwrap_or("audio/pcm");
    let fmt_rate = fmt["rate"].as_u64().unwrap_or(u64::from(SPEAK_RATE)) as u32;

    session
        .say
        .send(json!({"type": "session.started", "session": {"id": "sess_nbr_1"}}))
        .unwrap();
    let state = tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .expect("live listening")
        .expect("window open");
    assert_eq!(
        state,
        ToWindow::State {
            state: State::Listening
        }
    );

    // Feed remaining 149 mic frames (total 3.0 s: 1 s speech, 1 s silence, 1 s speech).
    for frame in &mic[1..] {
        audio.to.send(FromAudio::Mic(frame.clone())).await.unwrap();
    }

    // Drain audio channel + wait until mock stops receiving input_audio frames for 80 ms.
    // Works identically whether VAD/silence suppression drops silence frames or sends all 150.
    let mut audio_events = 0usize;
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let quiet = Duration::from_millis(if audio_events == 0 { 500 } else { 80 });
        let rem = drain_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(quiet.min(rem), session.events.recv()).await {
            Ok(Some(ev)) => {
                if ev["type"] == "session.input_audio.append" {
                    audio_events += 1;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    assert!(audio_events > 0, "expected live mic audio events");

    // Mock speaker reply: 1.5 s synthetic speech in 15 × 100 ms chunks + transcript deltas.
    let reply_samples = reply_pcm16(fmt_rate);
    let reply_chunks = 15usize;
    let chunk_samples = reply_samples.len() / reply_chunks;
    let transcript_chunks = [
        "I checked the provider ",
        "streaming metrics and ",
        "daemon replay pages. ",
        "The HTTP/2 pool stays warm ",
        "and all regression checks pass.",
    ];
    for piece in transcript_chunks {
        session
            .say
            .send(json!({"type": "session.output_transcript.delta", "delta": piece}))
            .unwrap();
    }
    for c in 0..reply_chunks {
        let slice = &reply_samples[c * chunk_samples..(c + 1) * chunk_samples];
        let payload = match fmt_type {
            "audio/pcmu" => B64.encode(encode_ulaw(slice)),
            "audio/pcma" => B64.encode(encode_alaw(slice)),
            _ => B64.encode(audio::to_bytes(slice)),
        };
        session
            .say
            .send(json!({"type": "session.output_audio.delta", "delta": payload}))
            .unwrap();
    }

    // Wait until all 15 speaker reply chunks reach the audio end.
    let mut heard_samples = 0usize;
    let want_samples = chunk_samples * reply_chunks;
    let speak_deadline = Instant::now() + Duration::from_secs(5);
    while heard_samples < want_samples {
        let rem = speak_deadline.saturating_duration_since(Instant::now());
        let msg = tokio::time::timeout(rem, audio.from.recv())
            .await
            .expect("live reply audio in time")
            .expect("audio channel open");
        if let ToAudio::Speak(pcm) = msg {
            heard_samples += pcm.len();
        }
    }

    // Clean shutdown.
    window.send(FromWindow::Stop).unwrap();
    let close_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rem = close_deadline.saturating_duration_since(Instant::now());
        let ev = tokio::time::timeout(rem, session.events.recv())
            .await
            .expect("session.close in time")
            .expect("events open");
        if ev["type"] == "session.close" {
            break;
        }
    }
    let _ = session.say.send(json!({"type": "session.closed"}));
    let _ = tokio::time::timeout(Duration::from_secs(5), done)
        .await
        .expect("live session ended");
    tokio::time::sleep(Duration::from_millis(30)).await;

    let (tx, rx) = proxy.counts();
    let wall_ms = started_at.elapsed().as_secs_f64() * 1000.0;
    json!({
        "tx_bytes": tx,
        "rx_bytes": rx,
        "total_bytes": tx + rx,
        "wall_ms": (wall_ms * 100.0).round() / 100.0,
    })
}

// ---- Amazon Nova Sonic HTTP/2 benchmark ----

fn aws_keys() -> Keys {
    Keys::new(
        "AKIDEXAMPLE".into(),
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        None,
    )
}

struct SonicTaken {
    events: mpsc::UnboundedReceiver<Value>,
    say: mpsc::UnboundedSender<Option<Value>>,
}

async fn mock_sonic() -> (u16, mpsc::UnboundedReceiver<SonicTaken>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (taken_tx, taken) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let taken_tx = taken_tx.clone();
            tokio::spawn(async move {
                let Ok(mut h2) = h2::server::handshake(socket).await else {
                    return;
                };
                while let Some(Ok((request, mut respond))) = h2.accept().await {
                    let auth = request.headers()["authorization"]
                        .to_str()
                        .unwrap()
                        .to_owned();
                    let seed = auth.rsplit("Signature=").next().unwrap().to_owned();
                    let (events_tx, events) = mpsc::unbounded_channel();
                    let (say, mut said) = mpsc::unbounded_channel::<Option<Value>>();
                    let _ = taken_tx.send(SonicTaken {
                        events,
                        say: say.clone(),
                    });
                    let mut body = request.into_body();
                    let (first_tx, first) = tokio::sync::oneshot::channel::<()>();
                    let mut first_tx = Some(first_tx);
                    let end_response = say.clone();
                    tokio::spawn(async move {
                        let aws = Aws::fixed("us-east-1", "bedrock", aws_keys());
                        let mut prior = seed;
                        let mut decoder = Decoder::default();
                        while let Some(Ok(bytes)) = body.data().await {
                            let _ = body.flow_control().release_capacity(bytes.len());
                            decoder.push(&bytes);
                            while let Ok(Some(outer)) = decoder.next() {
                                if let Some(Header::Timestamp(ms)) = outer.header(":date").cloned()
                                {
                                    let date = eventstream::encode_headers(&[(
                                        ":date".into(),
                                        Header::Timestamp(ms),
                                    )]);
                                    let at = UNIX_EPOCH + Duration::from_millis(ms as u64);
                                    prior = aws.sign_event(
                                        &aws_keys(),
                                        at,
                                        &prior,
                                        &date,
                                        &outer.payload,
                                    );
                                }
                                if outer.payload.is_empty() {
                                    let _ = end_response.send(None);
                                    continue;
                                }
                                let mut inner = Decoder::default();
                                inner.push(&outer.payload);
                                if let Ok(Some(inner)) = inner.next()
                                    && let Ok(chunk) =
                                        serde_json::from_slice::<Value>(&inner.payload)
                                    && let Some(b64) = chunk["bytes"].as_str()
                                    && let Ok(raw) = B64.decode(b64)
                                    && let Ok(val) = serde_json::from_slice::<Value>(&raw)
                                {
                                    let _ = events_tx.send(val);
                                    if let Some(tx) = first_tx.take() {
                                        let _ = tx.send(());
                                    }
                                }
                            }
                        }
                    });
                    tokio::spawn(async move {
                        if first.await.is_err() {
                            return;
                        }
                        let response = http::Response::builder().status(200).body(()).unwrap();
                        let Ok(mut send) = respond.send_response(response, false) else {
                            return;
                        };
                        while let Some(event) = said.recv().await {
                            let Some(event) = event else {
                                let _ = send.send_data(Bytes::new(), true);
                                return;
                            };
                            let headers = vec![
                                (":message-type".into(), Header::String("event".into())),
                                (":event-type".into(), Header::String("chunk".into())),
                                (
                                    ":content-type".into(),
                                    Header::String("application/json".into()),
                                ),
                            ];
                            let message = eventstream::Message {
                                headers,
                                payload: json!({"bytes": B64.encode(event.to_string())})
                                    .to_string()
                                    .into_bytes(),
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
    (port, taken)
}

async fn bench_voice_sonic(mic: &[Vec<i16>]) -> Value {
    let started_at = Instant::now();
    let (mock_port, mut taken_rx) = mock_sonic().await;
    let proxy = RawTcpProxy::start(mock_port).await;

    let start = Start {
        protocol: 1,
        model: "amazon.nova-2-5-sonic".into(),
        region: Some("us-east-1".into()),
        voice: "matthew".into(),
        silence: Silence::Medium,
        name: Some("lead".into()),
        microphone: None,
        speaker: None,
        instructions: "You are the voice of the coding agent in this window. Keep answers crisp."
            .into(),
        tools: vec![Tool {
            name: "send".into(),
            description: "Gives the agent the person's own words.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
        }],
        audio: json!("local"),
        context: BENCH_CONTEXT.into(),
    };
    let endpoint = SonicEndpoint {
        base: url::Url::parse(&format!("http://127.0.0.1:{}", proxy.port)).unwrap(),
        http: sonic::client().unwrap(),
        aws: Arc::new(Aws::fixed("us-east-1", "bedrock", aws_keys())),
    };
    let (link, mut audio): (AudioLink, AudioEnd) = AudioLink::pair(64);
    let (seen_tx, mut seen) = mpsc::unbounded_channel::<ToWindow>();
    let (window, window_rx) = mpsc::unbounded_channel::<FromWindow>();
    let session = Session::new(start, Arc::new(endpoint), Timing::default(), seen_tx, link);
    let done = tokio::spawn(session.run(window_rx));

    let state = tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .expect("sonic connecting")
        .expect("window open");
    assert_eq!(
        state,
        ToWindow::State {
            state: State::Connecting
        }
    );
    audio.to.send(FromAudio::Mic(mic[0].clone())).await.unwrap();

    let mut taken = tokio::time::timeout(Duration::from_secs(5), taken_rx.recv())
        .await
        .expect("sonic mock accept")
        .expect("sonic taken");

    // Read setup events until audio contentStart, noting requested output sample rate.
    let mut output_rate = SPEAK_RATE;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), taken.events.recv())
            .await
            .expect("sonic setup event")
            .expect("sonic open");
        if let Some(rate) =
            ev["event"]["promptStart"]["audioOutputConfiguration"]["sampleRateHertz"].as_u64()
        {
            output_rate = rate as u32;
        }
        if ev["event"]["contentStart"]["type"] == "AUDIO" {
            break;
        }
    }

    let state = tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .expect("sonic listening")
        .expect("window open");
    assert_eq!(
        state,
        ToWindow::State {
            state: State::Listening
        }
    );

    // Feed remaining 149 mic frames (total 3.0 s: 1 s speech, 1 s silence, 1 s speech).
    for frame in &mic[1..] {
        audio.to.send(FromAudio::Mic(frame.clone())).await.unwrap();
    }

    // Drain audioInput events until quiet for 80 ms (works with or without silence gating).
    let mut audio_events = 0usize;
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let quiet = Duration::from_millis(if audio_events == 0 { 500 } else { 80 });
        let rem = drain_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(quiet.min(rem), taken.events.recv()).await {
            Ok(Some(ev)) => {
                if ev["event"].get("audioInput").is_some() {
                    audio_events += 1;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    assert!(audio_events > 0, "expected sonic mic audioInput events");

    // Mock speaker reply: 1.5 s synthetic speech in 15 × 100 ms chunks + final assistant text.
    let reply_samples = reply_pcm16(output_rate);
    let reply_chunks = 15usize;
    let chunk_samples = reply_samples.len() / reply_chunks;
    taken
        .say
        .send(Some(json!({"event": {"contentStart": {
            "contentId": "a1", "type": "AUDIO", "role": "ASSISTANT"
        }}})))
        .unwrap();
    for c in 0..reply_chunks {
        let slice = &reply_samples[c * chunk_samples..(c + 1) * chunk_samples];
        taken
            .say
            .send(Some(json!({"event": {"audioOutput": {
                "contentId": "a1",
                "content": B64.encode(audio::to_bytes(slice))
            }}})))
            .unwrap();
    }
    taken
        .say
        .send(Some(json!({"event": {"contentStart": {
            "contentId": "t1", "type": "TEXT", "role": "ASSISTANT",
            "additionalModelFields": "{\"generationStage\":\"FINAL\"}"
        }}})))
        .unwrap();
    taken
        .say
        .send(Some(json!({"event": {"textOutput": {
            "contentId": "t1",
            "content": "I checked the provider streaming metrics and daemon replay pages. All checks pass."
        }}})))
        .unwrap();
    taken
        .say
        .send(Some(
            json!({"event": {"contentEnd": {"contentId": "t1", "type": "TEXT"}}}),
        ))
        .unwrap();
    taken
        .say
        .send(Some(
            json!({"event": {"contentEnd": {"contentId": "a1", "type": "AUDIO"}}}),
        ))
        .unwrap();

    // Wait until all 15 reply audio chunks reach audio.from.
    let mut heard_samples = 0usize;
    let want_samples = chunk_samples * reply_chunks;
    let speak_deadline = Instant::now() + Duration::from_secs(5);
    while heard_samples < want_samples {
        let rem = speak_deadline.saturating_duration_since(Instant::now());
        let msg = tokio::time::timeout(rem, audio.from.recv())
            .await
            .expect("sonic reply audio in time")
            .expect("audio channel open");
        if let ToAudio::Speak(pcm) = msg {
            heard_samples += pcm.len();
        }
    }

    // Clean shutdown.
    window.send(FromWindow::Stop).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), done)
        .await
        .expect("sonic session ended");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (tx, rx) = proxy.counts();
    let wall_ms = started_at.elapsed().as_secs_f64() * 1000.0;
    json!({
        "tx_bytes": tx,
        "rx_bytes": rx,
        "total_bytes": tx + rx,
        "wall_ms": (wall_ms * 100.0).round() / 100.0,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mic = mic_fixture();
    let voice_live_ws = bench_voice_live(&mic).await;
    let voice_sonic_h2 = bench_voice_sonic(&mic).await;
    let out = json!({
        "voice_live_ws": voice_live_ws,
        "voice_sonic_h2": voice_sonic_h2,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
}
