//! The GPT-Live half: one voice session for one window on OpenAI's
//! GPT-Live, as Codex's `/voice` runs it (realtime v3 with client
//! delegation), over the documented WebSocket, `v1/live/sessions`.
//!
//! GPT-Live listens and speaks at once and decides itself when to hand a
//! request to the agent: each `session.delegation.created` is the window's
//! `send`, told after the person's words that led to it. It takes no tools
//! of its own. What the window says back goes to the delegation as
//! commentary (said aloud) and a call's result as thinking (not said).
//! Screen data is thinking without a delegation, 500 bytes an append.
//!
//! The mic comes at 16 kHz and speech is played at 24 kHz, and GPT-Live
//! takes one rate both ways, so the mic is resampled to 24 kHz here and
//! the audio half and the link stay as they are. A session has no
//! eight-minute cap, so there is no continuation: GPT-Live swaps its own
//! engine as its context fills.
use crate::audio::{self, AudioLink, FromAudio, SPEAK_RATE, ToAudio};
use crate::devices::Rate;
use crate::frames::{Admission, CallIds, Ended, FromWindow, Start, State, ToWindow};
use crate::levels::Meter;
use crate::log::{note, took};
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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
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
    /// Holds the connection's writes while closed.
    #[cfg(test)]
    gate: Option<Arc<tests::Gate>>,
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
        Ok(Endpoint {
            url,
            key,
            tls,
            #[cfg(test)]
            gate: None,
        })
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
        #[cfg(test)]
        let io: Pin<Box<dyn Io>> = match &self.gate {
            Some(gate) => Box::pin(tests::Gated(io, gate.clone())),
            None => io,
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

/// `session.start` for `start`: GPT-Live `model`, the profile, 24 kHz PCM
/// both ways, the voice, and client delegation as Codex starts it, the
/// window's conversation told after the profile as Codex tells it.
pub fn session_start(start: &Start, model: &str) -> Value {
    json!({
        "type": "session.start",
        "event_id": "start",
        "session": {
            "model": model,
            "instructions": start.told(),
            "audio": {
                "format": {"type": "audio/pcm", "rate": SPEAK_RATE},
                "output": {"voice": start.voice},
            },
            "delegation": {"type": "client"},
        },
    })
}

/// One unsplit update in arrival order. Expand no JSON until a writer
/// seat is available, including when context arrives during setup.
enum Update {
    Control(Value),
    Append {
        kind: &'static str,
        reply: bool,
        delegation: Option<String>,
        text: String,
        at: usize,
    },
}

impl Update {
    fn append(kind: &'static str, delegation: Option<String>, text: String) -> Self {
        Self::Append {
            kind,
            reply: false,
            delegation,
            text,
            at: 0,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Control(_) => 0,
            Self::Append {
                text, delegation, ..
            } => text.len() + delegation.as_ref().map_or(0, String::len),
        }
    }

    fn piece(&mut self, event_id: String) -> (Value, bool) {
        match self {
            Self::Control(event) => (event.take(), true),
            Self::Append {
                kind,
                delegation,
                text,
                at,
                ..
            } => {
                let end = text.floor_char_boundary((*at + APPEND_BYTES).min(text.len()));
                let content = &text[*at..end];
                *at = end;
                (
                    json!({
                        "type": format!("session.{kind}.append"),
                        "event_id": event_id,
                        "delegation_id": delegation,
                        "content": content,
                    }),
                    end == text.len(),
                )
            }
        }
    }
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
    /// Delegations are unique in the session, not per spoken turn.
    delegated: CallIds,
    /// Input offsets are approximate. A cut requires both a new mic
    /// frame and a fragment no earlier than the old timeline.
    floor: Option<u64>,
    end_ms: u64,
    samples: u64,
    wait_mic: bool,
    /// The mic heard before the session started.
    opening: VecDeque<Vec<i16>>,
    rate: Rate,
    mic_floats: Vec<f32>,
    mic_resampled: Vec<f32>,
    muted: bool,
    speaking: bool,
    /// The person typed: GPT-Live's speech is not played until it hears
    /// the person, as Codex's speaker stays quiet until the voice answers
    /// newer spoken input.
    hushed: bool,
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
            delegated: Default::default(),
            floor: None,
            end_ms: 0,
            samples: 0,
            wait_mic: false,
            opening: VecDeque::new(),
            rate: Rate::new(audio::MIC_RATE, SPEAK_RATE),
            mic_floats: Vec::new(),
            mic_resampled: Vec::new(),
            muted: false,
            speaking: false,
            hushed: false,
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

    fn cut(&mut self) {
        self.words.clear();
        self.opening.clear();
        self.wait_mic = true;
        self.floor = Some(
            self.floor
                .unwrap_or_default()
                .max(self.end_ms)
                .max(self.samples * 1000 / SPEAK_RATE as u64),
        );
        self.rate.reset();
    }

    fn admitted(&mut self, samples: &[i16]) {
        self.samples += samples.len() as u64;
        if self.wait_mic && samples.iter().any(|s| s.unsigned_abs() > 512) {
            self.wait_mic = false;
        }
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
        let mut conn: Option<LiveConn> = None;
        let mut started = false;
        // When connecting began, as the log counts.
        let mut since = Instant::now();
        let starting = tokio::time::sleep(Duration::MAX);
        tokio::pin!(starting);
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        let mut updates = VecDeque::<Update>::new();
        let mut queued_bytes = 0;
        let mut capture = audio::Capture::default();
        loop {
            if capture.expired() {
                return self.fail(Failure::new("catch_up", audio::UNCONFIRMED));
            }
            // The uplink is FIFO. Never await a seat inside a window
            // command: Typed, Stop, barge-in and the mic stay live at 64.
            let seats = conn
                .as_ref()
                .filter(|_| !updates.is_empty() || !self.opening.is_empty())
                .map(|c| c.events.clone());
            tokio::select! {
                Ok(seat) = async { seats.unwrap().acquire_owned().await },
                    if started && (!updates.is_empty() || !self.opening.is_empty()) => {
                    let event = if let Some(update) = updates.front_mut() {
                        let (event, done) = update.piece(self.event_id());
                        if done {
                            queued_bytes -= update.bytes();
                            updates.pop_front();
                        }
                        event
                    } else {
                        let samples = self.opening.pop_front().unwrap();
                        self.admitted(&samples);
                        mic_event(&samples)
                    };
                    if !conn.as_ref().unwrap().write(&event, seat) {
                        return self.fail(Failure::new("network", "the connection closed"));
                    }
                }
                connected = async { connecting.as_mut().unwrap().await }, if connecting.is_some() => {
                    connecting = None;
                    let ws = match connected {
                        Ok(ws) => ws,
                        Err(failure) => {
                            note!("not connected after {}: {}: {}", took(since.elapsed()), failure.code, failure.detail);
                            return self.fail(failure);
                        }
                    };
                    let hello = session_start(&self.start, &self.model);
                    note!(
                        "connected after {}; session.start: instructions {} bytes",
                        took(since.elapsed()),
                        self.start.told().len()
                    );
                    let live_conn = LiveConn::new(ws, self.audio.from.max_capacity());
                    if !live_conn.send(&hello).await {
                        return self.fail(Failure::new("network", "the connection closed"));
                    }
                    starting.as_mut().reset(Instant::now() + CONNECT);
                    conn = Some(live_conn);
                }
                _ = &mut starting, if conn.is_some() && !started => {
                    note!("no session.started within {}", took(CONNECT));
                    return self.fail(Failure::new("network", "the session didn't start"));
                }
                Some(frame) = window.recv() => {
                    let update = match frame {
                        FromWindow::Stop | FromWindow::InputError(_) => {
                            if let Some(live_conn) = conn.take() {
                                live_conn.close(started).await;
                            }
                            if let FromWindow::InputError(detail) = frame {
                                return self.fail(Failure::new("invalid_frame", detail));
                            }
                            return Outcome::Stopped;
                        }
                        FromWindow::Mute { on } => {
                            self.cut();
                            self.muted = on;
                            let _ = self.audio.to.send(ToAudio::Mute(on));
                            if !on {
                                capture.cut(&self.audio);
                            }
                            let kind = if on { "mute" } else { "unmute" };
                            let event = json!({
                                "type": format!("session.input_audio.{kind}"),
                                "event_id": self.event_id(),
                            });
                            if started {
                                self.show();
                            }
                            Update::Control(event)
                        }
                        FromWindow::Inject { text, reply } => Update::Append {
                            kind: "commentary", reply, delegation: self.delegation.clone(), text, at: 0
                        },
                        FromWindow::ToolResult { id, content } => {
                            Update::append("thinking", Some(id), content)
                        }
                        FromWindow::Screen { text, serial, .. } => {
                            if let Some(serial) = capture.ready(serial) {
                                self.tell(ToWindow::ScreenReady { serial });
                            }
                            Update::append("thinking", None, text)
                        }
                        FromWindow::Fence { serial } => {
                            if let Some(serial) = capture.ready(serial) {
                                self.tell(ToWindow::ScreenReady { serial });
                            }
                            continue;
                        }
                        FromWindow::ScreenOverflow => return self.fail(Failure::new(
                            "catch_up", "voice fell behind; restart /voice and repeat")),
                        // Typing interrupts playback, independently of the
                        // later receipt and its silent context.
                        FromWindow::Typed { .. } => {
                            self.hushed = true;
                            self.cut();
                            self.saying.clear();
                            self.barge_in();
                            for update in &mut updates {
                                if let Update::Append { kind, reply: true, delegation, .. } = update {
                                    *kind = "thinking";
                                    if let Some(id) = delegation.take() {
                                        queued_bytes -= id.len();
                                    }
                                }
                            }
                            continue;
                        }
                        FromWindow::Start(_) => {
                            note!("the window sent start again");
                            self.tell(ToWindow::error("skipped", "a second start from this window"));
                            continue;
                        }
                        // The window name is Sonny's instruction. The
                        // destination's transcript is background data.
                        FromWindow::Name { name, context } => {
                            capture.cut(&self.audio);
                            self.cut();
                            self.delegation = None;
                            if conn.is_none() {
                                self.start.context.clear();
                            }
                            let name = Update::append("instructions", None, crate::frames::window_line(&name));
                            queued_bytes += name.bytes();
                            updates.push_back(name);
                            Update::append("thinking", None, context)
                        }
                        FromWindow::Background { .. } | FromWindow::Unknown => continue,
                    };
                    queued_bytes += update.bytes();
                    if queued_bytes > 256 * 1024 || updates.len() >= 128 {
                        return self.fail(Failure::new("catch_up", "voice fell behind; restart /voice and repeat"));
                    }
                    if !matches!(&update, Update::Append { text, .. } if text.is_empty()) {
                        updates.push_back(update);
                    }
                }
                heard = self.audio.from.recv() => match heard {
                    Some(FromAudio::Captured(epoch)) => {
                        if let Some(serial) = capture.captured(epoch) {
                            self.tell(ToWindow::ScreenReady { serial });
                        }
                    }
                    Some(FromAudio::Mic(_)) if capture.waiting() => {}
                    Some(FromAudio::Mic(frame)) => {
                        if !heard_mic {
                            heard_mic = true;
                            since = Instant::now();
                            note!("connecting to {}", self.endpoint.url);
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
                        self.mic_floats.clear();
                        self.mic_floats
                            .extend(frame.iter().map(|&s| s as f32 / 32768.0));
                        self.mic_resampled.clear();
                        self.rate.push_into(&self.mic_floats, &mut self.mic_resampled);
                        if self.mic_resampled.is_empty() {
                            continue;
                        }
                        let samples: Vec<i16> = self
                            .mic_resampled
                            .iter()
                            .map(|&s| (s * 32768.0).clamp(-32768.0, 32767.0) as i16)
                            .collect();
                        match (conn.as_ref(), started) {
                            (Some(live_conn), true) if self.opening.is_empty() && updates.is_empty() => {
                                match live_conn.send_mic(&samples) {
                                    Ok(true) => self.admitted(&samples),
                                    Ok(false) => {}
                                    Err(()) => return self.fail(Failure::new("network", "the connection closed")),
                                }
                            }
                            _ => {
                                self.opening.push_back(samples);
                                let most = OPENING_SECONDS * SPEAK_RATE as usize;
                                if self.opening.iter().map(Vec::len).sum::<usize>() > most {
                                    return self.fail(Failure::new("catch_up", "voice fell behind; restart /voice and repeat"));
                                }
                            }
                        }
                    }
                    Some(FromAudio::DeviceError(code, detail)) => {
                        return self.fail(Failure::new(code, detail));
                    }
                    Some(FromAudio::Moved(to)) => {
                        if let Some(live_conn) = conn.take() {
                            live_conn.close(started).await;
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
                down = async { conn.as_mut().unwrap().down.recv().await }, if conn.is_some() => {
                    let text = match down {
                        Some(LiveDown::Text(text)) => text,
                        Some(LiveDown::Closed(why)) => {
                            note!("the connection closed after {}: {why}", took(since.elapsed()));
                            return self.fail(Failure::new("network", "the connection closed"));
                        }
                        None => {
                            note!("the connection closed after {}", took(since.elapsed()));
                            return self.fail(Failure::new("network", "the connection closed"));
                        }
                    };
                    // Passed over: the talk goes on.
                    let Ok(event) = serde_json::from_str::<Value>(&text) else {
                        note!("GPT-Live sent an event that can't be read: {text}");
                        self.tell(ToWindow::error("skipped", "a GPT-Live event sonny-voice can't read"));
                        continue;
                    };
                    match self.output(&event) {
                        Next::Go => {}
                        Next::Started => {
                            note!("session started after {}", took(since.elapsed()));
                            started = true;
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

    /// The person spoke over queued speech: drop unplayed audio immediately
    /// and reset the voice meter.
    fn barge_in(&mut self) {
        self.played_by = Instant::now();
        let _ = self.audio.to.send(ToAudio::Flush);
        self.meter.flush();
        if self.speaking {
            self.spoke();
        }
    }

    /// Handles one event from GPT-Live.
    fn output(&mut self, event: &Value) -> Next {
        let text = |key: &str| event[key].as_str().unwrap_or_default();
        match text("type") {
            "session.started" => return Next::Started,
            "session.output_audio.delta" | "session.output_transcript.delta" if self.hushed => {}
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
            "session.input_transcript.delta" => {
                let start = event["start_ms"].as_u64();
                self.end_ms = self
                    .end_ms
                    .max(event["end_ms"].as_u64().or(start).unwrap_or(0));
                if self.wait_mic
                    || self.muted
                    || self
                        .floor
                        .is_some_and(|floor| start.is_none_or(|ms| ms < floor))
                {
                    return Next::Go;
                }
                let delta = text("delta");
                // GPT-Live is full-duplex and emits no separate turn-interrupted
                // event; non-empty input transcript while speech is playing
                // means the person is speaking over it, so flush local audio.
                // Words, not a sound the keys made, also end a hush.
                if !delta.trim().is_empty() {
                    self.hushed = false;
                    if self.speaking {
                        self.barge_in();
                    }
                }
                self.words.push_back(Words {
                    start_ms: start.unwrap_or(0),
                    text: delta.to_owned(),
                });
            }
            "session.output_transcript.delta" => self.saying.push_str(text("delta")),
            "session.delegation.created" => {
                let delegation = &event["delegation"];
                let Some(id) = delegation["id"].as_str() else {
                    return Next::Go;
                };
                if delegation["target"].as_str().is_some_and(|t| t != "client") {
                    return Next::Go;
                }
                match self.delegated.admit(id) {
                    Admission::Ignore => return Next::Go,
                    Admission::Full => {
                        return Next::Failed(Failure::new("catch_up", CallIds::FULL));
                    }
                    Admission::New => {}
                }
                // The words said before the delegation, told first: the
                // ordering the window counts on.
                let offset = event["offset_ms"].as_u64().unwrap_or(u64::MAX);
                if self.muted
                    || self.wait_mic
                    || self
                        .floor
                        .is_some_and(|floor| offset <= floor || offset == u64::MAX)
                {
                    return Next::Go;
                }
                let mut heard = String::new();
                while self.words.front().is_some_and(|w| w.start_ms < offset) {
                    heard.push_str(&self.words.pop_front().unwrap().text);
                }
                let heard = heard.trim();
                if heard.is_empty() {
                    return Next::Go;
                }
                // No transcript interval already used for one delegation
                // may authorize a later one with a different call ID.
                if offset != u64::MAX {
                    self.floor = Some(offset);
                }
                self.tell(ToWindow::Heard {
                    text: heard.to_owned(),
                });
                self.delegation = Some(id.to_owned());
                self.tell(ToWindow::Tool {
                    id: id.to_owned(),
                    name: "send".into(),
                    input: json!({}),
                });
            }
            "session.closed" => {
                let reason = event["reason"].as_str().unwrap_or("closed");
                note!("GPT-Live closed the session: {event}");
                return Next::Failed(Failure::new(
                    "network",
                    format!("GPT-Live ended the session: {reason}"),
                ));
            }
            "error" => {
                let error = &event["error"];
                let text = |key: &str| error[key].as_str().or(event[key].as_str());
                let code = text("code").unwrap_or("error");
                let message = text("message").unwrap_or(code).to_owned();
                note!("GPT-Live: {event}");
                // One command refused: the session goes on. Anything
                // else ends it.
                if text("client_event_id").is_some() {
                    let detail = format!("a message GPT-Live refused: {message}");
                    self.tell(ToWindow::error("skipped", detail));
                    return Next::Go;
                }
                return Next::Failed(Failure::new(
                    failure_code(code, text("type").unwrap_or_default()),
                    message,
                ));
            }
            _ => {}
        }
        Next::Go
    }
}

/// Events other than live mic frames waiting to go up at once, as Codex
/// bounds its text queue (`TEXT_IN_QUEUE_CAPACITY`): past them, the next
/// waits for one to be written.
const EVENTS: usize = 64;

/// What goes up a GPT-Live WebSocket, in order, written by its dedicated
/// uplink task so flushes never stall downlink speech reads. Each holds one
/// of the uplink's seats, a mic seat or an event seat, until it is written.
/// Pongs are tungstenite's own, sent as it reads a ping.
enum LiveUp {
    Event {
        text: String,
        seat: OwnedSemaphorePermit,
    },
    Close,
}

/// What comes down a GPT-Live WebSocket.
enum LiveDown {
    Text(String),
    Closed(String),
}

/// A split WebSocket connection: uplink writer and downlink reader run as
/// independent tasks, matching `sonic::Connection`. What it can't lose (the
/// window's events, setup speech) queues in order, up to `EVENTS` waiting,
/// past which sending waits, as Codex's does; live mic frames past `mic`'s
/// seats are dropped. A write that takes `CONNECT` closes the connection.
struct LiveConn {
    up: mpsc::UnboundedSender<LiveUp>,
    mic: Arc<Semaphore>,
    events: Arc<Semaphore>,
    down: mpsc::UnboundedReceiver<LiveDown>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl LiveConn {
    fn new(ws: Socket, depth: usize) -> Self {
        let (mut sink, mut stream) = ws.split();
        let (up_tx, mut up_rx) = mpsc::unbounded_channel::<LiveUp>();
        let (down_tx, down_rx) = mpsc::unbounded_channel::<LiveDown>();
        let up_err = down_tx.clone();
        let up_task = tokio::spawn(async move {
            while let Some(item) = up_rx.recv().await {
                // Each keeps its seat until it is written.
                let (text, seat) = match item {
                    LiveUp::Event { text, seat } => (text, seat),
                    LiveUp::Close => {
                        let _ = sink.close().await;
                        return;
                    }
                };
                let why = match tokio::time::timeout(CONNECT, sink.send(Message::text(text))).await
                {
                    Ok(Ok(())) => {
                        drop(seat);
                        continue;
                    }
                    Ok(Err(e)) => format!("send error: {e}"),
                    Err(_) => "send timed out".into(),
                };
                let _ = up_err.send(LiveDown::Closed(why));
                return;
            }
        });
        let down_task = tokio::spawn(async move {
            loop {
                match stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        if down_tx.send(LiveDown::Text(text.to_string())).is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let _ = down_tx.send(LiveDown::Closed(format!("close frame: {frame:?}")));
                        return;
                    }
                    Some(Err(e)) => {
                        let _ = down_tx.send(LiveDown::Closed(format!("read error: {e}")));
                        return;
                    }
                    None => {
                        let _ = down_tx.send(LiveDown::Closed("eof".into()));
                        return;
                    }
                    Some(Ok(_)) => continue,
                }
            }
        });
        LiveConn {
            up: up_tx,
            mic: Arc::new(Semaphore::new(depth)),
            events: Arc::new(Semaphore::new(EVENTS)),
            down: down_rx,
            tasks: [up_task, down_task],
        }
    }

    // Control events and speech captured during setup stay in order. A
    // writer that ends drops what waits, freeing every seat.
    async fn send(&self, event: &Value) -> bool {
        let Ok(seat) = self.events.clone().acquire_owned().await else {
            return false;
        };
        self.write(event, seat)
    }

    fn write(&self, event: &Value, seat: OwnedSemaphorePermit) -> bool {
        let text = event.to_string();
        self.up.send(LiveUp::Event { text, seat }).is_ok()
    }

    // Match the device queue: drop a live frame when the writer falls
    // behind, keeping downlink speech and window commands responsive.
    fn send_mic(&self, samples: &[i16]) -> Result<bool, ()> {
        match self.mic.clone().try_acquire_owned() {
            Ok(seat) => {
                let text = mic_event(samples).to_string();
                self.up
                    .send(LiveUp::Event { text, seat })
                    .map(|_| true)
                    .map_err(|_| ())
            }
            Err(_) if self.up.is_closed() => Err(()),
            Err(_) => Ok(false),
        }
    }

    /// Closes the session as OpenAI asks: `session.close`, then whatever
    /// comes until `session.closed`, a moment at most.
    async fn close(mut self, started: bool) {
        if started {
            let close = json!({"type": "session.close", "event_id": "close"});
            // The time a stop has covers a wait for an event seat too.
            let _ = tokio::time::timeout(CLOSING, async {
                if !self.send(&close).await {
                    return;
                }
                while let Some(item) = self.down.recv().await {
                    match item {
                        LiveDown::Text(text)
                            if serde_json::from_str::<Value>(&text)
                                .is_ok_and(|event| event["type"] == "session.closed") =>
                        {
                            return;
                        }
                        LiveDown::Closed(_) => return,
                        LiveDown::Text(_) => {}
                    }
                }
            })
            .await;
        }
        let _ = self.up.send(LiveUp::Close);
        let _ = tokio::time::timeout(Duration::from_millis(200), &mut self.tasks[0]).await;
    }
}

impl Drop for LiveConn {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// What the window is told of an error GPT-Live ended the session with,
/// by its code, else its type: what it was sent refused, or its own
/// failure.
fn failure_code(code: &str, kind: &str) -> &'static str {
    match (code, kind) {
        ("invalid_api_key" | "unauthorized" | "permission_denied", _) => "access_denied",
        ("model_not_found", _) => "model_unavailable",
        ("rate_limit_exceeded" | "session_limit_reached", _) => "throttled",
        (_, "invalid_request_error") => "refused",
        _ => "failed",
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

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
