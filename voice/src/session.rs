//! The Sonic half: one voice session for one window. It streams the mic to
//! Sonic, plays Sonic's speech, tells the window what the person said and
//! which tools the voice model called, and passes the window's text in.
//!
//! A connection lasts at most eight minutes, so the session moves to a new
//! one as Pipecat's Nova Sonic service does: after about six minutes it
//! opens the next at the next quiet moment or when the voice next starts
//! talking, with the conversation so far replayed as text (200 KB at most,
//! starting with the person), and switches once nobody is talking, with
//! the last three seconds of mic audio sent again so words said at the
//! switch reach it. Text from the window that comes mid-switch waits for
//! the new connection, and text that comes while Sonic answers or hears
//! the person waits until it is done, then goes in as one block.
use crate::audio::{self, AudioLink, FromAudio, MIC_FRAME, ToAudio};
use crate::events;
use crate::frames::{Ended, FromWindow, Start, State, ToWindow};
use crate::levels::Meter;
use crate::sonic::{Connection, Down, Endpoint, Failure};
use base64::Engine;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// When the next connection is due, when it must be switched to whatever
/// is going on, and how much is replayed into it.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub switch_after: Duration,
    pub switch_by: Duration,
    /// How long the last word must be past for a quiet moment.
    pub quiet: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            switch_after: Duration::from_secs(6 * 60),
            switch_by: Duration::from_secs(7 * 60 + 30),
            quiet: Duration::from_secs(1),
        }
    }
}

/// How long the mic has to send its first audio.
const FIRST_MIC: Duration = Duration::from_secs(5);

/// The text history a new connection is given, at most.
pub const HISTORY_BYTES: usize = 200 * 1024;
/// The mic audio sent again into a new connection: three seconds.
pub const REPLAY_FRAMES: usize = 3 * audio::MIC_RATE as usize / MIC_FRAME;

/// One content block coming down, as its `contentStart` named it.
struct Block {
    role: String,
    kind: String,
    final_stage: bool,
    text: String,
}

/// A connection in use, or being readied.
struct Live {
    conn: Connection,
    prompt: String,
    audio: String,
    opened: Instant,
    generation: u64,
    blocks: HashMap<String, Block>,
    /// Closed already: draining what is left.
    closed: bool,
}

/// A connection Sonic took, with the names its setup gave it.
struct Opened {
    conn: Connection,
    prompt: String,
    audio: String,
}

pub struct Session {
    start: Start,
    endpoint: Arc<Endpoint>,
    timing: Timing,
    window: mpsc::UnboundedSender<ToWindow>,
    audio: AudioLink,
    names: u64,
    generations: u64,
    /// The conversation as text, oldest first: what a new connection is told.
    history: VecDeque<(&'static str, String)>,
    history_bytes: usize,
    /// The last three seconds of mic audio.
    replay: VecDeque<Vec<i16>>,
    /// Text from the window not yet sent: before the first connection,
    /// while one is being switched to, or while Sonic answers or hears the
    /// person ([`Self::flush`]).
    queued: Vec<String>,
    /// Tool calls waiting for the person's words that led to them.
    held: Vec<ToWindow>,
    /// A transcript of the person has begun and its final words have not
    /// yet come.
    hearing: bool,
    /// Sonic is making an answer, from its first block until the answer
    /// ends in a turn's end, a tool call or the person speaking over it.
    answering: bool,
    /// Tool calls the window has not answered: id to the connection's
    /// generation.
    pending: HashMap<String, u64>,
    muted: bool,
    speaking: bool,
    shown: Option<State>,
    last_said: Instant,
    /// The window's meter: what the mic heard and the speech as played.
    meter: Meter,
}

/// How a session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stopped,
    /// A newer `/voice` took the mic: the name its window gave, if known.
    Moved(Option<String>),
    Failed(String),
}

impl Session {
    pub fn new(
        start: Start,
        endpoint: Arc<Endpoint>,
        timing: Timing,
        window: mpsc::UnboundedSender<ToWindow>,
        audio: AudioLink,
    ) -> Self {
        Session {
            start,
            endpoint,
            timing,
            window,
            audio,
            names: 0,
            generations: 0,
            history: VecDeque::new(),
            history_bytes: 0,
            replay: VecDeque::new(),
            queued: Vec::new(),
            held: Vec::new(),
            hearing: false,
            answering: false,
            pending: HashMap::new(),
            muted: false,
            speaking: false,
            shown: None,
            last_said: Instant::now(),
            meter: Meter::default(),
        }
    }

    fn name(&mut self, what: &str) -> String {
        self.names += 1;
        format!("{what}-{}-{}", std::process::id(), self.names)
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

    /// What was said in the talk, kept for the next connection.
    fn remember(&mut self, role: &'static str, text: &str) {
        // One entry a turn, the person's and Sonic's taking turns, as AWS
        // asks of chat history: words in a row from one side join, as in
        // AWS's own session continuation example.
        match self.history.back_mut() {
            Some((last, said)) if *last == role => {
                said.push(' ');
                said.push_str(text);
                self.history_bytes += 1 + text.len();
            }
            _ => {
                self.history_bytes += text.len();
                self.history.push_back((role, text.to_owned()));
            }
        }
        // Within the cap, and starting with the person, as Sonic takes it.
        while self.history_bytes > HISTORY_BYTES
            || self
                .history
                .front()
                .is_some_and(|(role, _)| *role != "USER")
        {
            let Some((_, text)) = self.history.pop_front() else {
                break;
            };
            self.history_bytes -= text.len();
        }
    }

    /// Starts a connection: opened in the background, so the mic and the
    /// window go on meanwhile. Its setup goes up as it opens, ahead of
    /// Sonic's answer, as the AWS SDKs' examples send `sessionStart`
    /// before they await the output. The talk so far and the mic's block
    /// go in only once it is the one in use ([`Self::switched`]), so a
    /// connection opened ahead has the talk as it stands when it takes
    /// over, the answer then being said included: Sonic takes history only
    /// before audio starts.
    fn open(&mut self) -> oneshot::Receiver<Result<Opened, Failure>> {
        let prompt = self.name("prompt");
        let audio = self.name("audio");
        let system = self.name("system");
        let mut setup = vec![
            events::session_start(self.start.silence),
            events::prompt_start(&prompt, &self.start.voice, &self.start.tools),
        ];
        setup.extend(events::text(
            &prompt,
            &system,
            "SYSTEM",
            false,
            &self.start.told(),
        ));
        let (tx, rx) = oneshot::channel();
        let endpoint = Arc::clone(&self.endpoint);
        let model = self.start.model.clone();
        tokio::spawn(async move {
            let opened = tokio::time::timeout(crate::live::CONNECT, endpoint.open(&model, &setup));
            let opened = (opened.await)
                .unwrap_or_else(|_| Err(Failure::new("network", "connecting timed out")))
                .map(|conn| Opened {
                    conn,
                    prompt,
                    audio,
                });
            let _ = tx.send(opened);
        });
        rx
    }

    /// An opened connection, in use from now or next.
    fn ready(&mut self, opened: Opened) -> Live {
        self.generations += 1;
        Live {
            conn: opened.conn,
            prompt: opened.prompt,
            audio: opened.audio,
            opened: Instant::now(),
            generation: self.generations,
            blocks: HashMap::new(),
            closed: false,
        }
    }

    fn send_mic(live: &Live, samples: &[i16]) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(audio::to_bytes(samples));
        live.conn
            .send(&events::audio_input(&live.prompt, &live.audio, &b64));
    }

    /// Text from the window, as the person's: sent on the connection in
    /// use when it can be, else kept for the next.
    fn told(&mut self, current: Option<&Live>, handing_over: bool, text: String) {
        self.queued.push(text);
        if let Some(live) = current.filter(|_| !handing_over) {
            self.flush(live);
        }
    }

    /// What the window sent and is still kept, as one block, unless Sonic
    /// is answering or hearing the person: Sonic takes text in as the
    /// person speaking, so text sent then cuts its answer off. Codex holds
    /// its own request for an answer the same way while one is under way
    /// (`RealtimeResponseCreateQueue`).
    fn flush(&mut self, live: &Live) {
        if self.answering || self.hearing || self.queued.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.queued).join("\n");
        self.remember("USER", &text);
        self.inject(live, &text);
    }

    fn inject(&mut self, live: &Live, text: &str) {
        let content = self.name("text");
        for event in events::text(&live.prompt, &content, "USER", true, text) {
            live.conn.send(&event);
        }
    }

    /// Closes each connection and waits a moment for the closing to reach
    /// Sonic, so no session is left open there.
    async fn finish(lives: [Option<Live>; 3]) {
        let mut lives: Vec<Live> = lives.into_iter().flatten().collect();
        for live in &lives {
            if !live.closed {
                Self::close(live);
            }
        }
        let waits = (lives.iter_mut()).map(|live| live.conn.finish(Duration::from_secs(1)));
        futures_util::future::join_all(waits).await;
    }

    /// Closes a connection never used, beside the session.
    fn let_go(live: Live) {
        tokio::spawn(Self::finish([Some(live), None, None]));
    }

    fn close(live: &Live) {
        for event in events::close(&live.prompt, &live.audio) {
            live.conn.send(&event);
        }
        live.conn.end();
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

    async fn serve(&mut self, window: &mut mpsc::UnboundedReceiver<FromWindow>) -> Outcome {
        // Sonic is asked for nothing until the mic is heard from, so a
        // machine with no mic never opens a session there.
        let mut opening = None;
        // The connection opening was told a background since replaced.
        let mut stale_opening = false;
        let mut heard_mic = false;
        // The system asking the person for the mic: the voice waits on
        // their answer for as long as it takes, and the mic's first word
        // is looked for once they give it.
        let mut asking = false;
        let first_mic = tokio::time::sleep(FIRST_MIC);
        tokio::pin!(first_mic);
        let mut current: Option<Live> = None;
        let mut next: Option<Live> = None;
        let mut draining: Option<Live> = None;
        // A connection lost without a word since the last one opened.
        let mut lost_again = false;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                opened = async { opening.as_mut().unwrap().await }, if opening.is_some() => {
                    opening = None;
                    let conn = match opened {
                        Ok(Ok(conn)) => conn,
                        Ok(Err(failure)) => return self.fail(failure),
                        Err(_) => return self.fail(Failure::new("network", "the connection was dropped")),
                    };
                    let live = self.ready(conn);
                    if std::mem::take(&mut stale_opening) {
                        Self::let_go(live);
                        opening = Some(self.open());
                        continue;
                    }
                    if current.is_none() {
                        // The first connection, one after a loss, or one
                        // for the agent the window went to, takes over at
                        // once.
                        self.switched(&live);
                        current = Some(live);
                        self.show();
                    } else {
                        next = Some(live);
                    }
                }
                Some(frame) = window.recv() => match frame {
                    FromWindow::Stop => {
                        Self::finish([current, next, draining]).await;
                        return Outcome::Stopped;
                    }
                    FromWindow::Mute { on } => {
                        self.muted = on;
                        let _ = self.audio.to.send(ToAudio::Mute(on));
                        if current.is_some() {
                            self.show();
                        }
                    }
                    FromWindow::Inject { text } => self.told(current.as_ref(), next.is_some(), text),
                    // The window went to another agent: the talk goes on,
                    // with that agent's conversation as the background in
                    // place of the one before, and the voice model is told
                    // who it talks with now, as it is told the window's
                    // text. Sonic takes its system prompt only as a
                    // connection starts, so the next one is opened now and
                    // takes over as a continuation does, at the first quiet
                    // moment. One opened or opening ahead was told the
                    // background before, so it is let go.
                    FromWindow::Name { name, context } => {
                        self.start.context = context;
                        self.queued.push(crate::frames::window_line(&name));
                        if let Some(stale) = next.take() {
                            Self::let_go(stale);
                        }
                        match opening.is_some() {
                            true => stale_opening = true,
                            false if current.is_some() => opening = Some(self.open()),
                            false => {}
                        }
                    }
                    FromWindow::ToolResult { id, content } => {
                        let Some(generation) = self.pending.remove(&id) else { continue };
                        // A result for a connection since replaced is dropped:
                        // the new one never made that call.
                        if let Some(live) = current.as_ref().filter(|live| live.generation == generation) {
                            let name = self.name("result");
                            for event in events::tool_result(&live.prompt, &name, &id, &events::result_json(&content)) {
                                live.conn.send(&event);
                            }
                        }
                    }
                    FromWindow::Start(_) => {
                        self.tell(ToWindow::error("protocol", "start was sent twice"));
                    }
                    // Frames this helper doesn't know are ignored.
                    FromWindow::Unknown => {}
                },
                heard = self.audio.from.recv() => match heard {
                    Some(FromAudio::Mic(frame)) => {
                        if !heard_mic {
                            heard_mic = true;
                            opening = Some(self.open());
                        }
                        let frame = match self.muted {
                            // Sonic needs audio all along: silence while muted.
                            true => vec![0; frame.len()],
                            false => frame,
                        };
                        // The meter's levels, told only while the mic is
                        // open and only as they change.
                        if let Some(levels) = self.meter.heard(&frame)
                            && self.shown.is_some_and(open)
                        {
                            self.tell(ToWindow::Levels { mic: levels.mic, voice: levels.voice });
                        }
                        if let Some(live) = &current {
                            Self::send_mic(live, &frame);
                        }
                        self.replay.push_back(frame);
                        if self.replay.len() > REPLAY_FRAMES {
                            self.replay.pop_front();
                        }
                    }
                    Some(FromAudio::DeviceError(code, detail)) => {
                        return self.fail(Failure::new(code, detail));
                    }
                    Some(FromAudio::Moved(to)) => {
                        Self::finish([current, next, draining]).await;
                        return Outcome::Moved(to);
                    }
                    Some(FromAudio::Asking) if !heard_mic => {
                        asking = true;
                        self.tell(ToWindow::State { state: State::Asking });
                    }
                    Some(FromAudio::Answered) if asking => {
                        asking = false;
                        first_mic.as_mut().reset(tokio::time::Instant::now() + FIRST_MIC);
                        self.tell(ToWindow::State { state: State::Connecting });
                    }
                    Some(FromAudio::Asking | FromAudio::Answered) => {}
                    None => return self.fail(Failure::new("device_lost", "the audio ended")),
                },
                down = async { current.as_mut().unwrap().conn.down.recv().await }, if current.is_some() => {
                    match down {
                        Some(Down::Event(event)) => {
                            lost_again = false;
                            let live = current.as_mut().unwrap();
                            if self.output(live, &event) == Spoke::Started
                                && next.is_none() && opening.is_none()
                                && live.opened.elapsed() >= self.timing.switch_after
                            {
                                opening = Some(self.open());
                            }
                            if next.is_none() {
                                self.flush(live);
                            }
                        }
                        // Lost again before a word from its replacement:
                        // ended, however it went.
                        Some(Down::Failed(failure)) if lost_again => return self.fail(failure),
                        Some(Down::Closed) | None if lost_again => {
                            return self.fail(Failure::new("network", "the connection closed again"));
                        }
                        Some(Down::Failed(_)) | Some(Down::Closed) | None => {
                            // Lost: the next connection if one is ready, else
                            // a new one, once.
                            lost_again = true;
                            self.speaking = false;
                            current = next.take();
                            match &current {
                                Some(live) => self.switched(live),
                                None if opening.is_none() => opening = Some(self.open()),
                                None => {}
                            }
                        }
                    }
                }
                down = async { next.as_mut().unwrap().conn.down.recv().await }, if next.is_some() => {
                    match down {
                        // Nothing is asked of it yet; it only says it is there.
                        Some(Down::Event(_)) => {}
                        // Lost: one for the agent the window went to is
                        // opened again at once.
                        _ => {
                            next = None;
                            if !self.queued.is_empty() && opening.is_none() {
                                opening = Some(self.open());
                            }
                        }
                    }
                }
                down = async { draining.as_mut().unwrap().conn.down.recv().await }, if draining.is_some() => {
                    if !matches!(down, Some(Down::Event(_))) {
                        draining = None;
                    }
                }
                _ = &mut first_mic, if !heard_mic && !asking => {
                    return self.fail(Failure::new("device_lost", "no audio came from the mic"));
                }
                _ = tick.tick() => {
                    let Some(live) = &current else { continue };
                    let age = live.opened.elapsed();
                    let quiet = !self.speaking && !self.hearing && self.pending.is_empty()
                        && self.last_said.elapsed() >= self.timing.quiet;
                    if next.is_none() && opening.is_none()
                        && (age >= self.timing.switch_after && quiet || age >= self.timing.switch_by)
                    {
                        opening = Some(self.open());
                    }
                    if next.is_some() && (quiet || age >= self.timing.switch_by) {
                        let mut old = current.take().unwrap();
                        Self::close(&old);
                        old.closed = true;
                        draining = Some(old);
                        current = next.take();
                        self.speaking = false;
                        self.switched(current.as_ref().unwrap());
                        self.show();
                    }
                }
            }
        }
    }

    /// What a connection taking over gets: the talk so far, the mic's
    /// block with its last seconds of audio, and what the window sent
    /// meanwhile. What waited on the connection before it is let go: its
    /// tool calls are not this one's.
    fn switched(&mut self, live: &Live) {
        let history: Vec<(&'static str, String)> = self.history.iter().cloned().collect();
        for (role, text) in history {
            let content = self.name("history");
            for event in events::text(&live.prompt, &content, role, false, &text) {
                live.conn.send(&event);
            }
        }
        live.conn
            .send(&events::audio_start(&live.prompt, &live.audio));
        for frame in &self.replay {
            Self::send_mic(live, frame);
        }
        self.hearing = false;
        self.answering = false;
        self.held.clear();
        self.pending.clear();
        self.flush(live);
    }

    fn fail(&mut self, failure: Failure) -> Outcome {
        self.tell(ToWindow::error(failure.code, failure.detail.clone()));
        Outcome::Failed(failure.code.to_owned())
    }

    /// Handles one output event of the connection in use.
    fn output(&mut self, live: &mut Live, event: &Value) -> Spoke {
        let Some((name, body)) = event
            .get("event")
            .and_then(Value::as_object)
            .and_then(|event| event.iter().next())
        else {
            return Spoke::No;
        };
        let id = body
            .get("contentId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match name.as_str() {
            "contentStart" => {
                let role = str_of(body, "role");
                let kind = str_of(body, "type");
                let stage = (body.get("additionalModelFields").and_then(Value::as_str))
                    .and_then(|fields| serde_json::from_str::<Value>(fields).ok())
                    .and_then(|fields| fields.get("generationStage")?.as_str().map(str::to_owned));
                if role == "USER" && kind == "TEXT" {
                    self.hearing = true;
                }
                let started = role == "ASSISTANT" && kind == "AUDIO";
                // An answer's blocks: its planned words and its speech, not
                // the transcript of what was said that follows them.
                if role == "ASSISTANT" && (started || stage.as_deref() == Some("SPECULATIVE")) {
                    self.answering = true;
                }
                live.blocks.insert(
                    id.to_owned(),
                    Block {
                        role,
                        kind,
                        final_stage: stage.as_deref() != Some("SPECULATIVE"),
                        text: String::new(),
                    },
                );
                if started {
                    return Spoke::Started;
                }
            }
            "textOutput" => {
                let content = str_of(body, "content");
                if interrupted(&content) {
                    self.barge_in();
                } else if let Some(block) = live.blocks.get_mut(id) {
                    block.text.push_str(&content);
                }
            }
            "audioOutput" => {
                let content = body
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(content) {
                    let samples = audio::from_bytes(&bytes);
                    self.meter.speak(&samples);
                    let _ = self.audio.to.send(ToAudio::Speak(samples));
                }
                if !self.speaking {
                    self.speaking = true;
                    self.show();
                }
            }
            "toolUse" => {
                let input = (body.get("content").and_then(Value::as_str))
                    .and_then(|content| serde_json::from_str(content).ok())
                    .unwrap_or_else(|| Value::Object(Default::default()));
                let tool = ToWindow::Tool {
                    id: str_of(body, "toolUseId"),
                    name: str_of(body, "toolName"),
                    input,
                };
                self.pending
                    .insert(str_of(body, "toolUseId"), live.generation);
                match self.hearing {
                    true => self.held.push(tool),
                    false => self.tell(tool),
                }
            }
            "contentEnd" => {
                let stop = str_of(body, "stopReason");
                if stop == "INTERRUPTED" {
                    self.barge_in();
                }
                if stop == "TOOL_USE" || stop == "END_TURN" && str_of(body, "type") == "AUDIO" {
                    self.answering = false;
                }
                let Some(block) = live.blocks.remove(id) else {
                    return Spoke::No;
                };
                let text = block.text.trim();
                match (block.role.as_str(), block.kind.as_str(), block.final_stage) {
                    ("USER", "TEXT", true) => {
                        if !text.is_empty() {
                            self.remember("USER", text);
                            self.tell(ToWindow::Heard {
                                text: text.to_owned(),
                            });
                        }
                        self.release();
                    }
                    ("ASSISTANT", "TEXT", true) if !text.is_empty() => {
                        self.remember("ASSISTANT", text);
                        self.last_said = Instant::now();
                        self.tell(ToWindow::Said {
                            text: text.to_owned(),
                        });
                    }
                    ("ASSISTANT", "AUDIO", _) => {
                        self.last_said = Instant::now();
                        if self.speaking {
                            self.speaking = false;
                            self.show();
                        }
                    }
                    _ => {}
                }
            }
            "completionEnd" => {
                self.answering = false;
                self.release();
            }
            _ => {}
        }
        Spoke::No
    }

    /// The person's words are out: the tool calls they led to go.
    fn release(&mut self) {
        self.hearing = false;
        for tool in std::mem::take(&mut self.held) {
            self.tell(tool);
        }
    }

    fn barge_in(&mut self) {
        self.answering = false;
        let _ = self.audio.to.send(ToAudio::Flush);
        self.meter.flush();
        if self.speaking {
            self.speaking = false;
            self.show();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Spoke {
    No,
    Started,
}

/// Whether the mic is open in `state`: the meter is drawn.
pub fn open(state: State) -> bool {
    matches!(state, State::Listening | State::Speaking)
}

fn str_of(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Sonic's mark that the person spoke over it: `{ "interrupted" : true }`
/// as the text of the voice's reply.
fn interrupted(content: &str) -> bool {
    content.trim_start().starts_with('{')
        && serde_json::from_str::<Value>(content)
            .ok()
            .and_then(|value| value.get("interrupted")?.as_bool())
            == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sonic_s_own_mark_is_a_barge_in() {
        assert!(interrupted(r#"{ "interrupted" : true }"#));
        assert!(!interrupted("I was interrupted"));
        assert!(!interrupted(r#"{"interrupted": false}"#));
    }
}
