//! The Sonic half: one voice session for one window. It streams the mic to
//! Sonic, plays Sonic's speech, tells the window what the person said and
//! which tools the voice model called, and passes the window's text in.
//!
//! A connection lasts at most eight minutes, so the session moves to a new
//! one as Pipecat's Nova Sonic service does: after about six minutes it
//! opens the next at the next quiet moment or when the voice next starts
//! talking, asks the window for its agent's conversation as it stands, and
//! switches once nobody is talking and that has come. Mic audio is never
//! replayed: the old stream may already have acted on it.
//! The new connection is told what a new session is, as Codex tells a
//! voice it starts: the agent's conversation as background, never the
//! voice's past turns as its own. Sonic's history holds words only, not
//! the calls that sent them, so replayed turns would show the voice saying
//! it sends and never sending. Only what was said since the voice last
//! sent goes with the background, as a transcript. A connection lost is
//! replaced the same way: the window is asked again, and the replacement
//! takes over once it has answered. A call's result that comes in before
//! a replacement takes over has the window asked again, so what the call
//! sent is in what it is told.
//!
//! Text from the window that comes mid-switch waits for the new
//! connection, and text that comes while Sonic answers, while its speech
//! still plays or while it hears the person waits until it is done, then
//! goes in as one block.
//!
//! Sonic ends a connection that hears no audio for 55 seconds, so while
//! the mic sends nothing, as when the link lending it drops, silence goes
//! in its place.
use crate::audio::{self, AudioLink, FromAudio, MIC_FRAME, ToAudio};
use crate::events;
use crate::frames::{Admission, CallIds, Ended, FromWindow, Start, State, ToWindow};
use crate::levels::Meter;
use crate::log::{note, took};
use crate::sonic::{Connection, Down, Endpoint, Failure};
use base64::Engine;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// When the next connection is due, when it must be switched to whatever
/// is going on, and how long to wait for quiet.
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
/// How long the mic may send nothing before silence goes in its place.
const STALL: Duration = Duration::from_secs(1);
/// How long one frame of mic audio lasts: 32 ms.
const FRAME: Duration = Duration::from_millis(MIC_FRAME as u64 * 1000 / audio::MIC_RATE as u64);

/// The text history a new connection is given, at most.
pub const HISTORY_BYTES: usize = 200 * 1024;
/// What heads the talk since the voice last sent, told with the background.
pub const TALK_HEADER: &str = "Voice conversation since the last request was sent to the agent:";
/// Only audio not yet sent, up to three seconds. Never discard its head.
pub const HELD_FRAMES: usize =
    audio::HANDOFF.as_secs() as usize * audio::MIC_RATE as usize / MIC_FRAME;
const SCREEN_BYTES: usize = 16 * 1024;
const REPEAT: &str = "voice couldn't catch up; restart /voice and repeat";

/// The old connection is sealed. The new one can warm up, but gets
/// neither user history nor mic until pending submissions have settled.
struct Refresh {
    serial: u64,
    pending: bool,
    since: Instant,
    seal: Instant,
}

impl Refresh {
    fn deadline(&self) -> Instant {
        self.since + audio::HANDOFF
    }
}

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
    /// Its number in the session, from 1, as the log names it.
    number: u64,
    /// The sizes of what it was told, for the log.
    told: String,
    blocks: HashMap<String, Block>,
    /// Closed already: draining what is left.
    closed: bool,
}

/// A connection Sonic took, with the names its setup gave it.
struct Opened {
    conn: Connection,
    number: u64,
    told: String,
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
    connections: u64,
    /// What was said since the voice last sent, oldest first, each line by
    /// who said it: what a new connection is told beside the background.
    talk: VecDeque<String>,
    talk_bytes: usize,
    /// The voice called `send`: the talk before it is let go once the
    /// person's side next speaks, the voice's words about that call with it.
    sent: bool,
    /// The window was asked for its agent's conversation as it stands, for
    /// the next connection, and has not yet answered.
    background_due: bool,
    /// A call's result came in while the window read its agent's
    /// conversation, which may then not hold what the call sent: it is
    /// asked again once it answers.
    background_stale: bool,
    /// A bounded suffix of the window's updates since the last snapshot.
    screen: VecDeque<String>,
    screen_bytes: usize,
    refresh: Option<Refresh>,
    capture: audio::Capture,
    /// Never sent to any connection. While catching up, continue
    /// capturing, then drain at most one frame every half-frame.
    unsent: VecDeque<Vec<i16>>,
    pace: Instant,
    /// A send requires new unconsumed speech on this connection. IDs
    /// never regain authority, even when a response arrives late.
    words: bool,
    /// Audible input already sent which may still be mid-utterance.
    sounded: Option<Instant>,
    audible_frames: u8,
    speech_at: Option<Instant>,
    /// Between Name/unmute and the following Fence. The mic may have
    /// confirmed the cut first; do not send it to the old stream.
    leaving: Option<Instant>,
    calls: CallIds,
    /// Text from the window not yet sent: before the first connection,
    /// while one is being switched to, or while Sonic answers or hears the
    /// person ([`Self::flush`]); each marked when it is a turn's reply.
    queued: Vec<(String, bool)>,
    /// Tool calls waiting for the person's words that led to them.
    held: Vec<ToWindow>,
    /// A transcript of the person has begun and its final words have not
    /// yet come.
    hearing: bool,
    /// Sonic is making an answer, from its first block until the answer
    /// ends in a turn's end, a tool call or the person speaking over it.
    answering: bool,
    /// The person typed: Sonic's speech is not played until it hears the
    /// person, as Codex's speaker stays quiet until the voice answers newer
    /// spoken input.
    hushed: bool,
    /// When the speech received so far ends playing: Sonic makes speech
    /// faster than it plays, so its answer ends well before it is heard.
    playing_until: Instant,
    /// Tool calls the window has not answered: id to the connection's
    /// number.
    pending: HashMap<String, u64>,
    muted: bool,
    speaking: bool,
    shown: Option<State>,
    last_said: Instant,
    /// The window's meter: what the mic heard and the speech as played.
    meter: Meter,
    /// When the mic last sent audio, and, while it sends none, the time up
    /// to which silence has gone in its place.
    mic_at: Instant,
    silent_to: Option<Instant>,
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
            connections: 0,
            talk: VecDeque::new(),
            talk_bytes: 0,
            sent: false,
            background_due: false,
            background_stale: false,
            screen: VecDeque::new(),
            screen_bytes: 0,
            refresh: None,
            capture: audio::Capture::default(),
            unsent: VecDeque::new(),
            pace: Instant::now(),
            words: false,
            sounded: None,
            audible_frames: 0,
            speech_at: None,
            leaving: None,
            calls: Default::default(),
            queued: Vec::new(),
            held: Vec::new(),
            hearing: false,
            answering: false,
            hushed: false,
            playing_until: Instant::now(),
            pending: HashMap::new(),
            muted: false,
            speaking: false,
            shown: None,
            last_said: Instant::now(),
            meter: Meter::default(),
            mic_at: Instant::now(),
            silent_to: None,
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

    /// What was said in the talk, kept for the next connection until the
    /// voice next sends.
    fn remember(&mut self, role: &'static str, text: &str) {
        if role == "USER" && std::mem::take(&mut self.sent) {
            self.talk.clear();
            self.talk_bytes = 0;
        }
        let speaker = if role == "USER" { "User" } else { "Assistant" };
        let line = format!("\n\n{speaker}:\n{text}");
        self.talk_bytes += line.len();
        self.talk.push_back(line);
        self.trim();
    }

    /// The talk kept within the cap, the background told with it counted.
    fn trim(&mut self) {
        let separator = if self.start.context.is_empty() { 0 } else { 2 };
        let cap = HISTORY_BYTES.saturating_sub(
            self.start.context.len() + separator + TALK_HEADER.len() + self.screen_bytes,
        );
        while self.talk_bytes > cap {
            let line = self.talk.pop_front().expect("the bytes belong to the talk");
            self.talk_bytes -= line.len();
        }
    }

    /// The talk since the voice last sent, as Codex writes a conversation
    /// in its startup context: `User:` and `Assistant:`.
    fn talk_since_sent(&self) -> Option<String> {
        if self.sent || self.talk.is_empty() {
            return None;
        }
        let mut text = String::with_capacity(TALK_HEADER.len() + self.talk_bytes);
        text.push_str(TALK_HEADER);
        for line in &self.talk {
            text.push_str(line);
        }
        Some(text)
    }

    /// A tool call told to the window: a call to send ends the talk the
    /// next connection is told.
    fn tell_tool(&mut self, live: &Live, tool: ToWindow) {
        if let ToWindow::Tool { name, id, .. } = &tool
            && name == "send"
        {
            if !self.words {
                self.pending.remove(id);
                let result = self.name("result");
                let why = events::result_json("not sent: no new spoken words");
                for event in events::tool_result(&live.prompt, &result, id, &why) {
                    live.conn.send(&event);
                }
                return;
            }
            self.sent = true;
        }
        self.words = false;
        self.tell(tool);
    }

    fn keep(&mut self, text: String) {
        if !text.is_empty() {
            self.screen_bytes += text.len() + 2;
            self.screen.push_back(text);
            while self.screen_bytes > SCREEN_BYTES {
                self.screen_bytes -= self.screen.pop_front().unwrap().len() + 2;
            }
            self.trim();
        }
    }

    fn update(&mut self, text: String, serial: u64, pending: bool) {
        self.keep(text);
        let now = Instant::now();
        let since = self.refresh.as_ref().map_or(now, |r| r.since);
        self.refresh = Some(Refresh {
            serial,
            pending,
            since,
            seal: (now + Duration::from_millis(125)).min(since + Duration::from_millis(500)),
        });
    }

    /// The next connection, opened to continue the talk: the window is
    /// asked for its agent's conversation as it stands, which it takes
    /// over with.
    fn renew(&mut self) -> oneshot::Receiver<Result<Opened, Failure>> {
        self.ask_background();
        self.open()
    }

    /// The window asked for its agent's conversation as it stands.
    fn ask_background(&mut self) {
        self.background_due = true;
        self.tell(ToWindow::Background);
    }

    /// The window's answer, its agent's conversation, the next connection's
    /// background; asked for again if a call's result came in meanwhile.
    fn background(&mut self, context: String) {
        self.screen.clear();
        self.screen_bytes = 0;
        self.start.context = context;
        self.background_due = false;
        self.trim();
        if std::mem::take(&mut self.background_stale) {
            self.ask_background();
        }
    }

    /// Starts a connection: opened in the background, so the mic and the
    /// window go on meanwhile. Its setup, the instructions as its system
    /// prompt, goes up as it opens, ahead of Sonic's answer, as the AWS
    /// SDKs' examples send `sessionStart` before they await the output.
    /// The background, the talk since the voice last sent and the mic's
    /// block go in only once it is the one in use ([`Self::switched`]), so
    /// a connection opened ahead has them as they stand when it takes over,
    /// the answer then being said and the agent the window went to
    /// included: Sonic takes history only before audio starts.
    fn open(&mut self) -> oneshot::Receiver<Result<Opened, Failure>> {
        self.open_with(None)
    }

    fn open_with(
        &mut self,
        prefetched: Option<oneshot::Receiver<agent_client::aws::Result<()>>>,
    ) -> oneshot::Receiver<Result<Opened, Failure>> {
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
            &self.start.instructions,
        ));
        self.connections += 1;
        let number = self.connections;
        let told = format!(
            "system {} bytes, {} tools ({} bytes)",
            self.start.instructions.len(),
            self.start.tools.len(),
            serde_json::to_vec(&self.start.tools).map_or(0, |tools| tools.len()),
        );
        note!("connection {number} opening: {told}");
        let (tx, rx) = oneshot::channel();
        let endpoint = Arc::clone(&self.endpoint);
        let model = self.start.model.clone();
        tokio::spawn(async move {
            let since = Instant::now();
            let opened = tokio::time::timeout(
                crate::live::CONNECT,
                endpoint.open(&model, &setup, prefetched),
            );
            let opened = (opened.await)
                .unwrap_or_else(|_| Err(Failure::new("network", "connecting timed out")));
            match &opened {
                Ok(_) => note!("connection {number} open after {}", took(since.elapsed())),
                Err(failure) => note!(
                    "connection {number} not opened after {}: {}: {}; it was told {told}",
                    took(since.elapsed()),
                    failure.code,
                    failure.detail
                ),
            }
            let _ = tx.send(opened.map(|conn| Opened {
                conn,
                number,
                told,
                prompt,
                audio,
            }));
        });
        rx
    }

    /// An opened connection, in use from now or next.
    fn ready(&mut self, opened: Opened) -> Live {
        Live {
            conn: opened.conn,
            prompt: opened.prompt,
            audio: opened.audio,
            opened: Instant::now(),
            number: opened.number,
            told: opened.told,
            blocks: HashMap::new(),
            closed: false,
        }
    }

    fn send_mic(&mut self, live: &Live, samples: &[i16]) {
        // A click can peak in one slice. A possible split command is
        // different: a provider transcript in progress or sustained
        // sound across three 32 ms frames. Neither is speech recognition.
        if samples.iter().any(|s| s.unsigned_abs() > 512) {
            self.sounded = Some(Instant::now());
            self.audible_frames = self.audible_frames.saturating_add(1);
            if self.audible_frames >= 3 {
                self.speech_at = self.sounded;
            }
        } else {
            self.audible_frames = 0;
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(audio::to_bytes(samples));
        live.conn
            .send(&events::audio_input(&live.prompt, &live.audio, &b64));
    }

    /// Text from the window, as the person's: sent on the connection in
    /// use when it can be, else kept for the next.
    fn told(&mut self, current: Option<&Live>, handing_over: bool, text: String, reply: bool) {
        self.queued.push((text, reply));
        if let Some(live) = current.filter(|_| !handing_over) {
            self.flush(live);
        }
    }

    /// What the window sent and is still kept, as one block, unless Sonic
    /// is answering, its speech is still playing, or it hears the person:
    /// Sonic takes text in as the person speaking, so text sent then cuts
    /// its answer off. Codex holds its own request for an answer the same
    /// way while one is under way (`RealtimeResponseCreateQueue`).
    fn flush(&mut self, live: &Live) {
        if self.answering
            || self.leaving.is_some()
            || !self.unsent.is_empty()
            || self.hearing
            || self.queued.is_empty()
            || Instant::now() < self.playing_until
        {
            return;
        }
        let queued = std::mem::take(&mut self.queued);
        let text = (queued.iter().map(|(text, _)| text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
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
        // Warm AWS credentials in the background while the audio device opens
        // so CLI credential export overlaps with the first mic frame; keep the
        // result so any failure is surfaced intact without re-running the CLI.
        // Sonic itself is still asked for nothing until the mic is heard from,
        // so a machine with no mic never opens a session there.
        let (creds_tx, creds_rx) = oneshot::channel();
        let aws = Arc::clone(&self.endpoint.aws);
        tokio::spawn(async move {
            let _ = creds_tx.send(aws.current().await.map(|_| ()));
        });
        let mut prefetch = Some(creds_rx);
        let mut opening = None;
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
        // A connection lost before it took over, since the last took over.
        let mut next_lost = false;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        loop {
            // A typed burst shares one opening, including one already
            // under way for an ordinary renewal. Only the newest serial
            // gets a receipt, ordered before any of its words or calls.
            let mut wake = None;
            if self.capture.expired() {
                return self.fail(Failure::new("catch_up", audio::UNCONFIRMED));
            }
            if self
                .leaving
                .is_some_and(|cut| cut.elapsed() >= audio::HANDOFF)
            {
                return self.fail(Failure::new("catch_up", REPEAT));
            }
            if let Some(refresh) = &self.refresh
                && heard_mic
            {
                let now = Instant::now();
                if now >= refresh.deadline() {
                    return self.fail(Failure::new("catch_up", REPEAT));
                }
                wake = Some(refresh.deadline());
                if !refresh.pending && self.leaving.is_none() && next.is_some() {
                    if now >= refresh.seal {
                        let mut live = next.take().unwrap();
                        self.switched(&mut live);
                        current = Some(live);
                        next_lost = false;
                        self.show();
                        continue;
                    }
                    wake = Some(refresh.seal);
                }
            }
            tokio::select! {
                _ = async { tokio::time::sleep_until(wake.unwrap()).await }, if wake.is_some() => {}
                _ = tokio::time::sleep_until(self.pace), if current.is_some() && self.leaving.is_none() && !self.unsent.is_empty() => {
                    let live = current.as_ref().unwrap();
                    let frame = self.unsent.pop_front().unwrap();
                    self.send_mic(live, &frame);
                    self.pace = Instant::now() + FRAME / 2;
                    if self.unsent.is_empty() {
                        self.flush(live);
                    }
                }
                opened = async { opening.as_mut().unwrap().await }, if opening.is_some() => {
                    opening = None;
                    let conn = match opened {
                        Ok(Ok(conn)) => conn,
                        _ if self.refresh.is_some() => return self.fail(Failure::new("catch_up", REPEAT)),
                        Ok(Err(failure)) => return self.fail(failure),
                        Err(_) => return self.fail(Failure::new("network", "the connection was dropped")),
                    };
                    let mut live = self.ready(conn);
                    if current.is_none() && !self.background_due && self.refresh.is_none() && self.leaving.is_none() {
                        // The first connection, or one for the agent the
                        // window went to with none in use, takes over at
                        // once.
                        self.switched(&mut live);
                        current = Some(live);
                        self.show();
                    } else {
                        // Ahead of its time, or after a loss with the
                        // window still to answer: it waits.
                        next = Some(live);
                    }
                }
                Some(frame) = window.recv() => {
                    let mut since = None;
                    // Flush and seal in the same receive. A typed task
                    // answer interrupts too, but shares no screen here.
                    let frame = if let FromWindow::Typed { screen } = frame {
                        for (text, reply) in std::mem::take(&mut self.queued) {
                            if reply {
                                self.keep(text);
                            } else {
                                self.queued.push((text, false));
                            }
                        }
                        self.hushed = true;
                        self.words = false;
                        self.sounded = None;
                        self.silence();
                        if !screen {
                            continue;
                        }
                        FromWindow::Screen { serial: 0, pending: true, text: String::new() }
                    } else if let FromWindow::Fence { serial } = frame {
                        since = self.leaving.take();
                        let pending = self.refresh.as_ref().is_some_and(|r| r.pending);
                        FromWindow::Screen { serial, pending, text: String::new() }
                    } else {
                        frame
                    };
                    match frame {
                        FromWindow::Stop | FromWindow::InputError(_) => {
                            Self::finish([current, next, draining]).await;
                            if let FromWindow::InputError(detail) = frame {
                                return self.fail(Failure::new("invalid_frame", detail));
                            }
                            return Outcome::Stopped;
                        }
                        FromWindow::Mute { on } => {
                            self.muted = on;
                            self.unsent.clear();
                            self.words = false;
                            self.sounded = None;
                            self.audible_frames = 0;
                            self.speech_at = None;
                            self.hearing = false;
                            self.held.clear();
                            let _ = self.audio.to.send(ToAudio::Mute(on));
                            if !on {
                                self.leaving.get_or_insert_with(Instant::now);
                                self.capture.cut(&self.audio);
                            }
                            if current.is_some() {
                                self.show();
                            }
                        }
                        FromWindow::Inject { text, reply } => self.told(current.as_ref(), next.is_some(), text, reply),
                        FromWindow::Typed { .. } | FromWindow::Fence { .. } => unreachable!(),
                        FromWindow::ScreenOverflow => return self.fail(Failure::new("catch_up", REPEAT)),
                        FromWindow::Screen { serial, pending, text } => {
                            if self.hearing || self.speech_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
                                || text.len() + 2 > SCREEN_BYTES {
                                return self.fail(Failure::new("catch_up", REPEAT));
                            }
                            if let Some(mut old) = current.take() {
                                Self::close(&old);
                                old.closed = true;
                                draining = Some(old);
                                if self.speaking || self.playing_until > Instant::now() {
                                    self.silence();
                                }
                            }
                            self.words = false;
                            self.held.clear();
                            self.pending.clear();
                            self.background_due = false;
                            self.background_stale = false;
                            self.update(text, serial, pending);
                            if let Some(since) = since && let Some(refresh) = &mut self.refresh {
                                refresh.since = refresh.since.min(since);
                            }
                            if heard_mic && opening.is_none() && next.is_none() {
                                opening = Some(self.open());
                            }
                        }
                        // The window went to another agent: the talk goes on,
                        // with that agent's conversation as the background in
                        // place of the one before, and the voice model is told
                        // who it talks with now, as it is told the window's
                        // text. Sonic takes history only as a connection
                        // starts, so the next one, unless one is opened or
                        // opening ahead, is opened now and takes over as a
                        // continuation does, at the first quiet moment.
                        FromWindow::Name { name, context } => {
                            self.capture.cut(&self.audio);
                            self.leaving.get_or_insert_with(Instant::now);
                            self.words = false;
                            self.held.clear();
                            self.hearing = false;
                            self.sounded = None;
                            self.speech_at = None;
                            self.audible_frames = 0;
                            self.unsent.clear();
                            if let Some(refresh) = &mut self.refresh {
                                refresh.pending = false;
                            }
                            self.background(context);
                            self.queued.push((crate::frames::window_line(&name), false));
                            if current.is_some() && next.is_none() && opening.is_none() {
                                opening = Some(self.open());
                            }
                        }
                        // The agent's conversation as it stands, asked for as
                        // the next connection opened.
                        FromWindow::Background { context } => {
                            if self.background_due {
                                self.background(context);
                            }
                        }
                        FromWindow::ToolResult { id, content } => {
                            let Some(number) = self.pending.remove(&id) else { continue };
                            // What the call sent is in the agent's
                            // conversation now: a connection still to take
                            // over is told it as it stands.
                            if next.is_some() || opening.is_some() || current.is_none() {
                                match self.background_due {
                                    true => self.background_stale = true,
                                    false => self.ask_background(),
                                }
                            }
                            // A result for a connection since replaced is dropped:
                            // the new one never made that call.
                            if let Some(live) = current.as_ref().filter(|live| live.number == number) {
                                let name = self.name("result");
                                for event in events::tool_result(&live.prompt, &name, &id, &events::result_json(&content)) {
                                    live.conn.send(&event);
                                }
                            }
                        }
                        FromWindow::Start(_) => {
                            note!("the window sent start again");
                            self.tell(ToWindow::error("skipped", "a second start from this window"));
                        }
                        // Frames this helper doesn't know are ignored.
                        FromWindow::Unknown => {}
                    }
                    // After a loss, the replacement takes over once the
                    // window has said how its agent's conversation stands.
                    if current.is_none() && !self.background_due && self.refresh.is_none() && self.leaving.is_none() && let Some(mut live) = next.take() {
                        note!("connection {} takes over", live.number);
                        next_lost = false;
                        self.switched(&mut live);
                        current = Some(live);
                        self.show();
                    }
                }
                heard = self.audio.from.recv() => match heard {
                    Some(FromAudio::Captured(epoch)) => {
                        if let Some(serial) = self.capture.captured(epoch) {
                            self.tell(ToWindow::ScreenReady {serial});
                        }
                    }
                    Some(FromAudio::Mic(_)) if self.capture.waiting() => {}
                    Some(FromAudio::Mic(frame)) => {
                        self.mic_at = Instant::now();
                        if self.silent_to.take().is_some() {
                            note!("the mic sends again");
                        }
                        if !heard_mic {
                            heard_mic = true;
                            if let Some(refresh) = &mut self.refresh {
                                refresh.since = Instant::now();
                            }
                            opening = Some(self.open_with(prefetch.take()));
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
                        if let Some(live) = &current && self.leaving.is_none() && self.unsent.is_empty() {
                            self.send_mic(live, &frame);
                        } else if self.unsent.len() == HELD_FRAMES || frame.len() > MIC_FRAME {
                            return self.fail(Failure::new("catch_up", REPEAT));
                        } else {
                            self.unsent.push_back(frame);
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
                        Some(Down::Event(_)) if self.leaving.is_some() => continue,
                        Some(Down::Event(event)) => {
                            lost_again = false;
                            let live = current.as_mut().unwrap();
                            let spoke = self.output(live, &event);
                            if spoke == Spoke::CallsFull {
                                return self.fail(Failure::new("catch_up", CallIds::FULL));
                            }
                            if spoke == Spoke::Started
                                && next.is_none() && opening.is_none()
                                && live.opened.elapsed() >= self.timing.switch_after
                            {
                                opening = Some(self.renew());
                            }
                            if next.is_none() {
                                self.flush(live);
                            }
                        }
                        lost => {
                            let live = current.as_ref().unwrap();
                            let failure = match lost {
                                Some(Down::Failed(failure)) => failure,
                                _ => Failure::new("network", "Sonic closed the connection"),
                            };
                            note!(
                                "connection {} ended after {}: {}: {}; it was told {}",
                                live.number,
                                took(live.opened.elapsed()),
                                failure.code,
                                failure.detail,
                                live.told
                            );
                            // Lost again before a word from its
                            // replacement: ended, however it went.
                            if lost_again {
                                return self.fail(failure);
                            }
                            // Lost: the next connection if one is ready, else
                            // a new one, once. As at a renewal, the window
                            // is asked for its agent's conversation as it
                            // stands, which it takes over with: the talk
                            // since the voice last sent is all it is told
                            // besides.
                            lost_again = true;
                            self.speaking = false;
                            current = None;
                            if !self.background_due {
                                self.ask_background();
                            }
                            if next.is_none() && opening.is_none() {
                                opening = Some(self.open());
                            }
                        }
                    }
                }
                down = async { next.as_mut().unwrap().conn.down.recv().await }, if next.is_some() => {
                    let failure = match down {
                        // Nothing is asked of it yet; it only says it is there.
                        Some(Down::Event(_)) => continue,
                        Some(Down::Failed(failure)) => failure,
                        _ => Failure::new("network", "Sonic closed the connection"),
                    };
                    note!(
                        "connection {} ended before it took over: {}: {}",
                        next.as_ref().unwrap().number,
                        failure.code,
                        failure.detail
                    );
                    next = None;
                    if self.refresh.is_some() {
                        return self.fail(Failure::new("catch_up", REPEAT));
                    }
                    // Refused, lost again before one took over, or lost
                    // as it waited to replace one lost: ended, as a
                    // connection refused as it opens ends it.
                    if failure.code != "network" || next_lost || current.is_none() {
                        return self.fail(failure);
                    }
                    // Lost: one for the agent the window went to is opened
                    // again, once.
                    next_lost = true;
                    if !self.queued.is_empty() && opening.is_none() {
                        opening = Some(self.open());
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
                    if !self.unsent.is_empty() || self.leaving.is_some() {
                        continue;
                    }
                    self.fill_silence(live);
                    // Speech that ended playing lets what waited go.
                    if next.is_none() {
                        self.flush(live);
                    }
                    let age = live.opened.elapsed();
                    let quiet = !self.speaking && !self.hearing && self.pending.is_empty()
                        && self.last_said.elapsed() >= self.timing.quiet;
                    if next.is_none() && opening.is_none()
                        && (age >= self.timing.switch_after && quiet || age >= self.timing.switch_by)
                    {
                        opening = Some(self.renew());
                    }
                    // It takes over with the agent's conversation as it
                    // stands, unless the connection in use is out of time.
                    if next.is_some() && (quiet && !self.background_due || age >= self.timing.switch_by) {
                        let mut old = current.take().unwrap();
                        let from = old.number;
                        Self::close(&old);
                        old.closed = true;
                        draining = Some(old);
                        current = next.take();
                        self.speaking = false;
                        next_lost = false;
                        note!("connection {} takes over from {} after {}", current.as_ref().unwrap().number, from, took(age));
                        self.switched(current.as_mut().unwrap());
                        self.show();
                    }
                }
            }
        }
    }

    /// What a connection taking over gets: the background with the talk
    /// since the voice last sent, the mic's block and what the window
    /// sent meanwhile. What waited on the
    /// connection before it is let go: its tool calls are not this one's.
    ///
    /// The background goes as the person's, not interactive, so nothing is
    /// asked of Sonic: in the system prompt, Sonic's content filter refuses
    /// words a conversation may well hold.
    fn switched(&mut self, live: &mut Live) {
        let background = &self.start.context[..self
            .start
            .context
            .floor_char_boundary(HISTORY_BYTES.saturating_sub(self.screen_bytes))];
        let screen = self
            .screen
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        let talk = self.talk_since_sent();
        live.told.push_str(&format!(
            ", background {} bytes, screen {} bytes, talk {} lines ({} bytes), fresh mic {} frames",
            background.len(),
            screen.len(),
            talk.as_ref().map_or(0, |_| self.talk.len()),
            talk.as_ref().map_or(0, String::len),
            self.unsent.len()
        ));
        let told: Vec<&str> = [Some(background), talk.as_deref(), Some(&screen)]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        let told = told.join("\n\n");
        if !told.is_empty() {
            let content = self.name("history");
            for event in events::text(&live.prompt, &content, "USER", false, &told) {
                live.conn.send(&event);
            }
        }
        live.conn
            .send(&events::audio_start(&live.prompt, &live.audio));
        if let Some(refresh) = self.refresh.take()
            && let Some(serial) = self.capture.ready(refresh.serial)
        {
            self.tell(ToWindow::ScreenReady { serial });
        }
        self.pace = Instant::now();
        self.audible_frames = 0;
        self.speech_at = None;
        self.words = false;
        self.sounded = None;
        self.hearing = false;
        self.answering = false;
        self.held.clear();
        self.pending.clear();
        self.flush(live);
    }

    /// While the mic sends nothing, silence in its place, up to now, so
    /// Sonic never goes without audio long enough to end the connection.
    fn fill_silence(&mut self, live: &Live) {
        let now = Instant::now();
        if now.duration_since(self.mic_at) < STALL {
            return;
        }
        let from = *self.silent_to.get_or_insert_with(|| {
            note!(
                "the mic sent nothing for {}: silence goes in its place",
                took(STALL)
            );
            self.mic_at
        });
        let frames = now.duration_since(from).as_millis() / FRAME.as_millis();
        for _ in 0..frames {
            self.send_mic(live, &[0; MIC_FRAME]);
        }
        self.silent_to = Some(from + FRAME * frames as u32);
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
                if role == "USER" && kind == "TEXT" && !self.muted && self.leaving.is_none() {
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
            "audioOutput" if self.hushed => {}
            "audioOutput" => {
                let content = body
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(content) {
                    let samples = audio::from_bytes(&bytes);
                    let lasts = Duration::from_secs_f64(
                        samples.len() as f64 / f64::from(audio::SPEAK_RATE),
                    );
                    self.playing_until = self.playing_until.max(Instant::now()) + lasts;
                    self.meter.speak(&samples);
                    let _ = self.audio.to.send(ToAudio::Speak(samples));
                }
                if !self.speaking {
                    self.speaking = true;
                    self.show();
                }
            }
            "toolUse" => {
                let call = str_of(body, "toolUseId");
                match self.calls.admit(&call) {
                    Admission::Ignore => return Spoke::No,
                    Admission::Full => return Spoke::CallsFull,
                    Admission::New => {}
                }
                let input = (body.get("content").and_then(Value::as_str))
                    .and_then(|content| serde_json::from_str(content).ok())
                    .unwrap_or_else(|| Value::Object(Default::default()));
                let tool = ToWindow::Tool {
                    id: call.clone(),
                    name: str_of(body, "toolName"),
                    input,
                };
                self.pending.insert(call, live.number);
                match self.hearing {
                    true => self.held.push(tool),
                    false => self.tell_tool(live, tool),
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
                        if !text.is_empty()
                            && !self.muted
                            && self.leaving.is_none()
                            && self.sounded.take().is_some()
                        {
                            self.audible_frames = 0;
                            self.speech_at = None;
                            self.words = true;
                            self.hushed = false;
                            self.remember("USER", text);
                            self.tell(ToWindow::Heard {
                                text: text.to_owned(),
                            });
                        }
                        self.release(live);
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
                self.release(live);
            }
            _ => {}
        }
        Spoke::No
    }

    /// The person's words are out: the tool calls they led to go.
    fn release(&mut self, live: &Live) {
        self.hearing = false;
        for tool in std::mem::take(&mut self.held) {
            self.tell_tool(live, tool);
        }
    }

    fn barge_in(&mut self) {
        self.answering = false;
        self.silence();
    }

    /// The speech queued to play dropped, here or on the machine lending
    /// the speaker.
    fn silence(&mut self) {
        self.playing_until = Instant::now();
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
    CallsFull,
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
