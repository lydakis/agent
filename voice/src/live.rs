//! The GPT-Live half: one voice session for one window on OpenAI's
//! GPT-Live, as Codex's `/voice` runs it (realtime v3 with client
//! delegation), over the documented WebSocket, `v1/live/sessions`.
//!
//! GPT-Live listens and speaks at once and decides itself when to hand a
//! request to the agent: each `session.delegation.created` is the window's
//! `send`, told after the person's words that led to it. It takes no tools
//! of its own. What the window says back goes to the delegation as
//! commentary (said aloud) and a call's result as thinking (not said),
//! 500 bytes an append as Codex chunks them.
//!
//! The mic comes at 16 kHz and speech is played at 24 kHz, and GPT-Live
//! takes one rate both ways, so the mic is resampled to 24 kHz here and
//! the audio half and the link stay as they are. A session has no
//! eight-minute cap, so there is no continuation: GPT-Live swaps its own
//! engine as its context fills.
use crate::audio::{self, AudioLink, FromAudio, SPEAK_RATE, ToAudio};
use crate::devices::Rate;
use crate::frames::{Ended, FromWindow, Role, Said, Start, State, ToWindow};
use crate::levels::Meter;
use crate::session::{Outcome, open};
use crate::sonic::Failure;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

/// OpenAI's GPT-Live sessions.
pub const URL: &str = "wss://api.openai.com/v1/live/sessions";
/// The most one append carries, as Codex chunks its context appends.
pub const APPEND_BYTES: usize = 500;
/// How long the mic has to send its first audio.
const FIRST_MIC: Duration = Duration::from_secs(5);
/// How long connecting, and `session.started`, may take; Sonic's
/// connection too.
pub const CONNECT: Duration = Duration::from_secs(10);
/// The mic heard while the session starts, sent once it has: OpenAI asks
/// that the opening speech be kept through the setup.
const OPENING_SECONDS: usize = 5;
/// How long a stop waits for `session.closed`, within the two seconds
/// the window gives a helper to stop.
const CLOSING: Duration = Duration::from_secs(1);

trait Io: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Io for T {}
type Socket = WebSocketStream<Pin<Box<dyn Io>>>;
/// A session being connected to.
type Connecting = Pin<Box<dyn std::future::Future<Output = Result<Socket, Failure>> + Send>>;

/// Where sessions go: OpenAI with an API key, or a stand-in.
pub struct Endpoint {
    pub url: url::Url,
    pub key: String,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl Endpoint {
    /// OpenAI, signed in with `key`.
    pub fn openai(key: String) -> Result<Endpoint, String> {
        let url = url::Url::parse(URL).map_err(|e| e.to_string())?;
        Endpoint::at(url, key)
    }

    /// `url` (`ws://` or `wss://`), signed in with `key`.
    pub fn at(url: url::Url, key: String) -> Result<Endpoint, String> {
        let tls = match url.scheme() {
            "wss" => Some(Arc::new(tls()?)),
            "ws" => None,
            other => return Err(format!("{other} is no WebSocket scheme")),
        };
        Ok(Endpoint { url, key, tls })
    }

    async fn connect(&self) -> Result<Socket, Failure> {
        let host = (self.url.host_str()).ok_or_else(|| Failure::new("network", "no host"))?;
        let port =
            (self.url.port_or_known_default()).ok_or_else(|| Failure::new("network", "no port"))?;
        let tcp = tokio::net::TcpStream::connect((host, port))
            .await
            .map_err(|e| Failure::new("network", e.to_string()))?;
        let _ = tcp.set_nodelay(true);
        let io: Pin<Box<dyn Io>> = match &self.tls {
            Some(tls) => {
                let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                    .map_err(|_| Failure::new("network", "the host is no TLS server name"))?;
                let tls = tokio_rustls::TlsConnector::from(tls.clone())
                    .connect(name, tcp)
                    .await
                    .map_err(|e| Failure::new("network", e.to_string()))?;
                Box::pin(tls)
            }
            None => Box::pin(tcp),
        };
        let mut request = (self.url.as_str().into_client_request())
            .map_err(|e| Failure::new("network", e.to_string()))?;
        let bearer = format!("Bearer {}", self.key);
        request.headers_mut().insert(
            "authorization",
            bearer
                .parse()
                .map_err(|_| Failure::new("no_credentials", "the key can't go in a header"))?,
        );
        match tokio_tungstenite::client_async(request, io).await {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(refused(response.status().as_u16())),
            Err(e) => Err(Failure::new("network", e.to_string())),
        }
    }
}

/// An upgrade OpenAI refused, by its status.
fn refused(status: u16) -> Failure {
    let code = match status {
        401 | 403 => "access_denied",
        404 => "model_unavailable",
        429 => "throttled",
        _ => "network",
    };
    Failure::new(code, format!("HTTP {status}"))
}

/// TLS with this machine's trusted roots, as the runtime's providers have it.
fn tls() -> Result<rustls::ClientConfig, String> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|e| e.to_string())?
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The most history `session.start` takes: 128 messages.
pub const INPUT_MESSAGES: usize = 128;
/// And 8,192 tokens of them, counted as Codex estimates its own initial
/// items for GPT-Live: four bytes a token.
pub const INPUT_BYTES: usize = 8_192 * 4;

/// `session.start` for `start`: GPT-Live `model`, the profile, 24 kHz PCM
/// both ways, the voice, client delegation as Codex starts it, and the
/// window's conversation as the session's history.
pub fn session_start(start: &Start, model: &str) -> Value {
    json!({
        "type": "session.start",
        "event_id": "start",
        "session": {
            "model": model,
            "instructions": start.instructions,
            "audio": {
                "format": {"type": "audio/pcm", "rate": SPEAK_RATE},
                "output": {"voice": start.voice},
            },
            "delegation": {"type": "client"},
            "input": input(&start.history),
        },
    })
}

/// `history` as `session.start` takes it: the newest messages that fit
/// GPT-Live's limits, the oldest of them cut to its end when it does not
/// fit whole.
pub fn input(history: &[Said]) -> Vec<Value> {
    let mut room = INPUT_BYTES;
    let mut items = Vec::new();
    for said in history.iter().rev().take(INPUT_MESSAGES) {
        if room == 0 {
            break;
        }
        let mut from = said.text.len().saturating_sub(room);
        while !said.text.is_char_boundary(from) {
            from += 1;
        }
        let text = &said.text[from..];
        room -= text.len();
        let (role, kind) = match said.role {
            Role::User => ("user", "input_text"),
            Role::Assistant => ("assistant", "output_text"),
        };
        items.push(json!({
            "type": "message",
            "role": role,
            "content": [{"type": kind, "text": text}],
        }));
    }
    items.reverse();
    items
}

/// `text` in pieces of at most [`APPEND_BYTES`], cut at a character.
pub fn chunks(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(APPEND_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    out
}

/// What the person said, as GPT-Live transcribed it, piece by piece.
struct Words {
    start_ms: u64,
    text: String,
}

pub struct Live {
    start: Start,
    model: String,
    endpoint: Arc<Endpoint>,
    window: mpsc::UnboundedSender<ToWindow>,
    audio: AudioLink,
    events: u64,
    /// The person's words not yet told, oldest first.
    words: VecDeque<Words>,
    /// What the voice says, told once it has been played.
    saying: String,
    /// The delegation the window's words answer: the latest.
    delegation: Option<String>,
    /// Text from the window before the session started.
    queued: Vec<Value>,
    /// The mic heard before the session started.
    opening: VecDeque<Vec<i16>>,
    rate: Rate,
    muted: bool,
    speaking: bool,
    /// When the speech sent to be played ends, as OpenAI asks the client
    /// to track: GPT-Live marks no end of what it says.
    played_by: Instant,
    shown: Option<State>,
    /// The window's meter: what the mic heard and the speech as played.
    meter: Meter,
}

impl Live {
    pub fn new(
        start: Start,
        model: String,
        endpoint: Arc<Endpoint>,
        window: mpsc::UnboundedSender<ToWindow>,
        audio: AudioLink,
    ) -> Live {
        Live {
            start,
            model,
            endpoint,
            window,
            audio,
            events: 0,
            words: VecDeque::new(),
            saying: String::new(),
            delegation: None,
            queued: Vec::new(),
            opening: VecDeque::new(),
            rate: Rate::new(audio::MIC_RATE, SPEAK_RATE),
            muted: false,
            speaking: false,
            played_by: Instant::now(),
            shown: None,
            meter: Meter::default(),
        }
    }

    fn tell(&self, frame: ToWindow) {
        let _ = self.window.send(frame);
    }

    fn show(&mut self) {
        let state = match (self.muted, self.speaking) {
            (true, _) => State::Muted,
            (false, true) => State::Speaking,
            (false, false) => State::Listening,
        };
        if self.shown != Some(state) {
            // The mic opening: the window's meter starts from silence.
            if open(state) && !self.shown.is_some_and(open) {
                self.meter.quiet();
            }
            self.shown = Some(state);
            self.tell(ToWindow::State { state });
        }
    }

    fn event_id(&mut self) -> String {
        self.events += 1;
        format!("e{}", self.events)
    }

    /// An append of `kind` (`commentary` or `thinking`) to `delegation`,
    /// in pieces.
    fn appends(&mut self, kind: &str, delegation: Option<String>, text: &str) -> Vec<Value> {
        let pieces: Vec<String> = chunks(text).into_iter().map(str::to_owned).collect();
        pieces
            .into_iter()
            .map(|content| {
                json!({
                    "type": format!("session.{kind}.append"),
                    "event_id": self.event_id(),
                    "delegation_id": delegation,
                    "content": content,
                })
            })
            .collect()
    }

    fn connect(&self) -> Connecting {
        let endpoint = Arc::clone(&self.endpoint);
        Box::pin(async move {
            tokio::time::timeout(CONNECT, endpoint.connect())
                .await
                .unwrap_or_else(|_| Err(Failure::new("network", "connecting timed out")))
        })
    }

    /// Runs the session until the window stops it, the mic moves, or it
    /// fails.
    pub async fn run(mut self, mut window: mpsc::UnboundedReceiver<FromWindow>) -> Outcome {
        self.tell(ToWindow::State {
            state: State::Connecting,
        });
        let outcome = self.serve(&mut window).await;
        let (reason, to) = match &outcome {
            Outcome::Stopped => (Ended::Stopped, None),
            Outcome::Moved(to) => (Ended::Moved, to.clone()),
            Outcome::Failed(_) => (Ended::Error, None),
        };
        self.tell(ToWindow::Ended { reason, to });
        outcome
    }

    fn fail(&self, failure: Failure) -> Outcome {
        self.tell(ToWindow::error(failure.code, failure.detail.clone()));
        Outcome::Failed(failure.code.to_owned())
    }

    async fn serve(&mut self, window: &mut mpsc::UnboundedReceiver<FromWindow>) -> Outcome {
        // GPT-Live is asked for nothing until the mic is heard from, so a
        // machine with no mic never opens a session there.
        let mut heard_mic = false;
        let mut asking = false;
        let first_mic = tokio::time::sleep(FIRST_MIC);
        tokio::pin!(first_mic);
        let mut connecting: Option<Connecting> = None;
        let mut socket: Option<Socket> = None;
        let mut started = false;
        let starting = tokio::time::sleep(Duration::MAX);
        tokio::pin!(starting);
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
                connected = async { connecting.as_mut().unwrap().await }, if connecting.is_some() => {
                    connecting = None;
                    let mut ws = match connected {
                        Ok(ws) => ws,
                        Err(failure) => return self.fail(failure),
                    };
                    let hello = session_start(&self.start, &self.model);
                    if ws.send(Message::text(hello.to_string())).await.is_err() {
                        return self.fail(Failure::new("network", "the connection closed"));
                    }
                    starting.as_mut().reset(Instant::now() + CONNECT);
                    socket = Some(ws);
                }
                _ = &mut starting, if socket.is_some() && !started => {
                    return self.fail(Failure::new("network", "the session didn't start"));
                }
                Some(frame) = window.recv() => {
                    let sends = match frame {
                        FromWindow::Stop => {
                            if let Some(ws) = socket.as_mut() {
                                close(ws, started).await;
                            }
                            return Outcome::Stopped;
                        }
                        FromWindow::Mute { on } => {
                            self.muted = on;
                            let _ = self.audio.to.send(ToAudio::Mute(on));
                            let kind = if on { "mute" } else { "unmute" };
                            let event = json!({
                                "type": format!("session.input_audio.{kind}"),
                                "event_id": self.event_id(),
                            });
                            if started {
                                self.show();
                            }
                            vec![event]
                        }
                        FromWindow::Inject { text } => {
                            let delegation = self.delegation.clone();
                            self.appends("commentary", delegation, &text)
                        }
                        FromWindow::ToolResult { id, content } => {
                            self.appends("thinking", Some(id), &content)
                        }
                        FromWindow::Start(_) => {
                            self.tell(ToWindow::error("protocol", "start was sent twice"));
                            vec![]
                        }
                        // The window went to another agent: what it says
                        // from now on answers no delegation made before, and
                        // GPT-Live is told who it talks with, as Sonny's own
                        // word rather than the agent's.
                        // A session's history is fixed at its start, so
                        // a fresh one starts from that agent's conversation,
                        // the old one closed beside it.
                        FromWindow::Name { name, history } => {
                            self.delegation = None;
                            // Words the old session heard and did not send
                            // go with the new one's first send: timed by the
                            // old one's clock, they would hold its sends back.
                            for words in &mut self.words {
                                words.start_ms = 0;
                            }
                            self.start.history = history;
                            let line = crate::frames::window_line(&name);
                            let told = json!({
                                "type": "session.instructions.append",
                                "event_id": self.event_id(),
                                "delegation_id": null,
                                "content": line,
                            });
                            self.queued.push(told);
                            if let Some(mut old) = socket.take() {
                                let was = std::mem::replace(&mut started, false);
                                tokio::spawn(async move { close(&mut old, was).await });
                                let _ = self.audio.to.send(ToAudio::Flush);
                                self.speaking = false;
                                self.saying.clear();
                                self.shown = Some(State::Connecting);
                                self.tell(ToWindow::State { state: State::Connecting });
                            }
                            if heard_mic && connecting.is_none() {
                                connecting = Some(self.connect());
                            }
                            vec![]
                        }
                        FromWindow::Unknown => vec![],
                    };
                    match (socket.as_mut(), started) {
                        (Some(ws), true) => {
                            for event in sends {
                                if ws.send(Message::text(event.to_string())).await.is_err() {
                                    return self.fail(Failure::new("network", "the connection closed"));
                                }
                            }
                        }
                        // Mute and unmute before the start are the mic's
                        // own: GPT-Live starts unmuted and is told then.
                        _ => self.queued.extend(sends),
                    }
                }
                heard = self.audio.from.recv() => match heard {
                    Some(FromAudio::Mic(frame)) => {
                        if !heard_mic {
                            heard_mic = true;
                            connecting = Some(self.connect());
                        }
                        // The meter's levels, told only while the mic is
                        // open and only as they change.
                        if let Some(levels) = self.meter.heard(&frame)
                            && self.shown.is_some_and(open)
                        {
                            self.tell(ToWindow::Levels { mic: levels.mic, voice: levels.voice });
                        }
                        if self.muted {
                            continue;
                        }
                        let floats: Vec<f32> = frame.iter().map(|&s| s as f32 / 32768.0).collect();
                        let samples: Vec<i16> = self.rate.push(&floats).iter()
                            .map(|&s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16)
                            .collect();
                        if samples.is_empty() {
                            continue;
                        }
                        match (socket.as_mut(), started) {
                            (Some(ws), true) => {
                                if ws.send(Message::text(mic_event(&samples).to_string())).await.is_err() {
                                    return self.fail(Failure::new("network", "the connection closed"));
                                }
                            }
                            _ => {
                                self.opening.push_back(samples);
                                let most = OPENING_SECONDS * SPEAK_RATE as usize;
                                while self.opening.iter().map(Vec::len).sum::<usize>() > most {
                                    self.opening.pop_front();
                                }
                            }
                        }
                    }
                    Some(FromAudio::DeviceError(code, detail)) => {
                        return self.fail(Failure::new(code, detail));
                    }
                    Some(FromAudio::Moved(to)) => {
                        if let Some(ws) = socket.as_mut() {
                            close(ws, started).await;
                        }
                        return Outcome::Moved(to);
                    }
                    Some(FromAudio::Asking) if !heard_mic => {
                        asking = true;
                        self.tell(ToWindow::State { state: State::Asking });
                    }
                    Some(FromAudio::Answered) if asking => {
                        asking = false;
                        first_mic.as_mut().reset(Instant::now() + FIRST_MIC);
                        self.tell(ToWindow::State { state: State::Connecting });
                    }
                    Some(FromAudio::Asking | FromAudio::Answered) => {}
                    None => return self.fail(Failure::new("device_lost", "the audio ended")),
                },
                down = async { socket.as_mut().unwrap().next().await }, if socket.is_some() => {
                    let text = match down {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                            return self.fail(Failure::new("network", "the connection closed"));
                        }
                        Some(Ok(_)) => continue,
                    };
                    let Ok(event) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                    match self.output(&event) {
                        Next::Go => {}
                        Next::Started => {
                            started = true;
                            let ws = socket.as_mut().unwrap();
                            let mut sends: Vec<Value> = self.opening.drain(..).map(|s| mic_event(&s)).collect();
                            sends.append(&mut self.queued);
                            for event in sends {
                                if ws.send(Message::text(event.to_string())).await.is_err() {
                                    return self.fail(Failure::new("network", "the connection closed"));
                                }
                            }
                            self.show();
                        }
                        Next::Failed(failure) => return self.fail(failure),
                    }
                }
                _ = &mut first_mic, if !heard_mic && !asking => {
                    return self.fail(Failure::new("device_lost", "no audio came from the mic"));
                }
                _ = tick.tick() => {
                    if self.speaking && Instant::now() >= self.played_by {
                        self.spoke();
                    }
                }
            }
        }
    }

    /// The speech sent has been played: what it said is told.
    fn spoke(&mut self) {
        self.speaking = false;
        let said = std::mem::take(&mut self.saying);
        let said = said.trim();
        if !said.is_empty() {
            self.tell(ToWindow::Said {
                text: said.to_owned(),
            });
        }
        self.show();
    }

    /// Handles one event from GPT-Live.
    fn output(&mut self, event: &Value) -> Next {
        let text = |key: &str| event[key].as_str().unwrap_or_default();
        match text("type") {
            "session.started" => return Next::Started,
            "session.output_audio.delta" => {
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(text("delta"))
                else {
                    return Next::Go;
                };
                let samples = audio::from_bytes(&bytes);
                let length = Duration::from_secs_f64(samples.len() as f64 / SPEAK_RATE as f64);
                self.played_by = self.played_by.max(Instant::now()) + length;
                self.meter.speak(&samples);
                let _ = self.audio.to.send(ToAudio::Speak(samples));
                if !self.speaking {
                    self.speaking = true;
                    self.show();
                }
            }
            "session.input_transcript.delta" => self.words.push_back(Words {
                start_ms: event["start_ms"].as_u64().unwrap_or(0),
                text: text("delta").to_owned(),
            }),
            "session.output_transcript.delta" => self.saying.push_str(text("delta")),
            "session.delegation.created" => {
                let delegation = &event["delegation"];
                let Some(id) = delegation["id"].as_str() else {
                    return Next::Go;
                };
                if delegation["target"].as_str().is_some_and(|t| t != "client") {
                    return Next::Go;
                }
                // The words said before the delegation, told first: the
                // ordering the window counts on.
                let offset = event["offset_ms"].as_u64().unwrap_or(u64::MAX);
                let mut heard = String::new();
                while self.words.front().is_some_and(|w| w.start_ms < offset) {
                    heard.push_str(&self.words.pop_front().unwrap().text);
                }
                let heard = heard.trim();
                if !heard.is_empty() {
                    self.tell(ToWindow::Heard {
                        text: heard.to_owned(),
                    });
                }
                self.delegation = Some(id.to_owned());
                self.tell(ToWindow::Tool {
                    id: id.to_owned(),
                    name: "send".into(),
                    input: json!({}),
                });
            }
            "session.closed" => {
                let reason = event["reason"].as_str().unwrap_or("closed");
                return Next::Failed(Failure::new(
                    "network",
                    format!("GPT-Live ended the session: {reason}"),
                ));
            }
            "error" => {
                let error = &event["error"];
                let code = (error["code"].as_str())
                    .or(event["code"].as_str())
                    .unwrap_or("error");
                let message = (error["message"].as_str())
                    .or(event["message"].as_str())
                    .unwrap_or_default();
                // One command refused: the session goes on. Anything
                // else ends it.
                if event["client_event_id"].is_string() {
                    eprintln!("sonny-voice: GPT-Live refused a command: {code} {message}");
                    return Next::Go;
                }
                return Next::Failed(Failure::new(
                    failure_code(code),
                    format!("{code}: {message}"),
                ));
            }
            _ => {}
        }
        Next::Go
    }
}

/// What the window is told of an error GPT-Live ended the session with.
fn failure_code(code: &str) -> &'static str {
    match code {
        "invalid_api_key" | "unauthorized" | "permission_denied" => "access_denied",
        "model_not_found" => "model_unavailable",
        "rate_limit_exceeded" | "session_limit_reached" => "throttled",
        _ => "network",
    }
}

enum Next {
    Go,
    Started,
    Failed(Failure),
}

fn mic_event(samples: &[i16]) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(audio::to_bytes(samples));
    json!({"type": "session.input_audio.append", "audio": b64})
}

/// Closes the session as OpenAI asks: `session.close`, then whatever
/// comes until `session.closed`, a moment at most.
async fn close(ws: &mut Socket, started: bool) {
    if started {
        let close = json!({"type": "session.close", "event_id": "close"});
        if ws.send(Message::text(close.to_string())).await.is_ok() {
            let _ = tokio::time::timeout(CLOSING, async {
                while let Some(Ok(message)) = ws.next().await {
                    if let Message::Text(text) = message
                        && serde_json::from_str::<Value>(text.as_str())
                            .is_ok_and(|event| event["type"] == "session.closed")
                    {
                        return;
                    }
                }
            })
            .await;
        }
    }
    let _ = ws.close(None).await;
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
